//! 轻量 HTTPS 客户端（Windows 原生 WinHTTP）、URL / 镜像拼接与零依赖 JSON 解析。

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::AtomicBool;

/// HTTP 响应结果。
#[derive(Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// HTTP 请求错误类型。
#[derive(Debug)]
pub enum HttpError {
    Cancelled,
    Status(u16),
    Message(String),
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HttpError::Cancelled => write!(f, "下载已取消"),
            HttpError::Status(code) => write!(f, "服务器返回状态码 HTTP {code}"),
            HttpError::Message(msg) => write!(f, "{msg}"),
        }
    }
}

/// 从 GitHub Releases JSON 解析出的资产信息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedAsset {
    pub name: String,
    pub download_url: String,
    pub size: Option<u64>,
    pub sha256: Option<String>,
}

/// 从 GitHub Releases JSON 解析出的发布信息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedRelease {
    pub tag_name: String,
    pub name: String,
    pub body: String,
    pub html_url: String,
    pub draft: bool,
    pub prerelease: bool,
    pub asset: Option<ParsedAsset>,
}

/// 解析后的 HTTP(S) URL 组件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedUrl {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub path_and_query: String,
}

pub fn parse_url(raw: &str) -> Result<ParsedUrl, String> {
    let trimmed = raw.trim();
    let (https, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("不支持的协议地址：{trimmed}"));
    };

    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err(format!("无效的主机名：{trimmed}"));
    }

    let default_port = if https { 443 } else { 80 };
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        // IPv6 字面量 `[::1]:8080`
        let end = stripped.find(']').ok_or_else(|| format!("无效的 IPv6 地址：{trimmed}"))?;
        let host = &stripped[..end];
        let after = &stripped[end + 1..];
        let port = if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>().map_err(|_| format!("无效端口：{trimmed}"))?
        } else {
            default_port
        };
        (host.to_string(), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p.parse::<u16>().map_err(|_| format!("无效端口：{trimmed}"))?;
        (h.to_string(), port)
    } else {
        (authority.to_string(), default_port)
    };

    if host.is_empty() {
        return Err(format!("无效的主机名：{trimmed}"));
    }

    Ok(ParsedUrl {
        https,
        host,
        port,
        path_and_query: path_and_query.to_string(),
    })
}

/// 将原始 GitHub 下载链接套用镜像前缀或 `{url}` 模板。
pub fn apply_mirror(raw_url: &str, mirror: &str) -> Option<String> {
    let m = mirror.trim();
    if m.is_empty() {
        return None;
    }
    if !(m.starts_with("https://") || m.starts_with("http://")) {
        return None;
    }
    if m.contains("{url}") {
        return Some(m.replace("{url}", raw_url));
    }
    if m.ends_with('/') {
        Some(format!("{m}{raw_url}"))
    } else {
        Some(format!("{m}/{raw_url}"))
    }
}

/// 提取 URL 主机名用于界面展示当前下载节点（例如 `github.com` / `ghfast.top`）。
pub fn host_label(url: &str) -> String {
    parse_url(url)
        .map(|u| u.host)
        .unwrap_or_else(|_| "远程服务器".to_string())
}

// ---------------------------------------------------------------------------
// 极简零依赖 JSON 解析器（完整支持 UTF-16 代理对与 GitHub Release API 结构）
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum JsonValue {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<JsonValue>),
    Object(HashMap<String, JsonValue>),
}

impl JsonValue {
    fn as_str(&self) -> Option<&str> {
        match self {
            JsonValue::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            JsonValue::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        match self {
            JsonValue::Number(n) if *n >= 0.0 && n.is_finite() => Some(*n as u64),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            JsonValue::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }

    fn as_object(&self) -> Option<&HashMap<String, JsonValue>> {
        match self {
            JsonValue::Object(m) => Some(m),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, String> {
        if depth > 64 {
            return Err("JSON 嵌套过深".to_string());
        }
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(depth + 1),
            Some(b'[') => self.parse_array(depth + 1),
            Some(b'"') => self.parse_string().map(JsonValue::String),
            Some(b't') => self.expect_literal(b"true", JsonValue::Bool(true)),
            Some(b'f') => self.expect_literal(b"false", JsonValue::Bool(false)),
            Some(b'n') => self.expect_literal(b"null", JsonValue::Null),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            _ => Err(format!("JSON 语法错误（位置 {}）", self.pos)),
        }
    }

    fn expect_literal(&mut self, lit: &[u8], val: JsonValue) -> Result<JsonValue, String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(format!("JSON 字面量错误（位置 {}）", self.pos))
        }
    }

    fn parse_number(&mut self) -> Result<JsonValue, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while let Some(b) = self.peek() {
            if b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-') {
                self.pos += 1;
            } else {
                break;
            }
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "JSON 数字编码错误".to_string())?;
        let n = s.parse::<f64>().map_err(|_| format!("无效 JSON 数字：{s}"))?;
        Ok(JsonValue::Number(n))
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err("JSON Unicode 转义不完整".to_string());
        }
        let s = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
            .map_err(|_| "JSON Unicode 转义编码错误".to_string())?;
        let val = u16::from_str_radix(s, 16).map_err(|_| format!("无效 Unicode 转义：\\u{s}"))?;
        self.pos += 4;
        Ok(val)
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err("预期引号".to_string());
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self.bytes.get(self.pos).ok_or("JSON 转义意外结束")?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            // 高代理项：紧跟低代理项 `\uXXXX`
                            if self.bytes.get(self.pos..self.pos + 2) == Some(b"\\u") {
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if (0xDC00..=0xDFFF).contains(&low) {
                                    let cp = 0x10000
                                        + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                                    if let Some(ch) = char::from_u32(cp) {
                                        out.push(ch);
                                    }
                                }
                            }
                        } else if let Some(ch) = char::from_u32(code as u32) {
                            out.push(ch);
                        }
                    }
                    _ => return Err(format!("未知 JSON 转义字符：\\{}", esc as char)),
                }
            } else {
                // 按 UTF-8 字符推进，避免拆断多字节中文
                let rest = std::str::from_utf8(&self.bytes[self.pos..])
                    .map_err(|_| "JSON 非法 UTF-8 字节".to_string())?;
                let ch = rest.chars().next().ok_or("JSON 字符串意外结束")?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        Err("JSON 字符串未闭合".to_string())
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue, String> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err(format!("JSON 数组语法错误（位置 {}）", self.pos)),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue, String> {
        self.pos += 1; // '{'
        let mut map = HashMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(format!("JSON 对象缺少冒号（位置 {}）", self.pos));
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(map));
                }
                _ => return Err(format!("JSON 对象语法错误（位置 {}）", self.pos)),
            }
        }
    }
}

/// 从 GitHub `/releases/latest` JSON 解析发布元数据与目标 `.exe` 资产（含原生 `digest` 字段）。
pub fn parse_release_json(text: &str) -> Result<ParsedRelease, String> {
    let mut parser = JsonParser::new(text);
    let root = parser.parse_value(0)?;
    let obj = root.as_object().ok_or("Release 响应不是 JSON 对象")?;

    let tag_name = obj
        .get("tag_name")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("Release 缺少 tag_name 字段")?
        .to_string();

    let name = obj
        .get("name")
        .and_then(JsonValue::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("PetitPlanet FPS+ {tag_name}"));

    let body = obj
        .get("body")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .replace("\r\n", "\n");

    let html_url = obj
        .get("html_url")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    let draft = obj.get("draft").and_then(JsonValue::as_bool).unwrap_or(false);
    let prerelease = obj
        .get("prerelease")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);

    let asset = obj
        .get("assets")
        .and_then(JsonValue::as_array)
        .and_then(select_target_asset);

    Ok(ParsedRelease {
        tag_name,
        name,
        body,
        html_url,
        draft,
        prerelease,
        asset,
    })
}

fn select_target_asset(assets: &[JsonValue]) -> Option<ParsedAsset> {
    let mut parsed_exes = Vec::new();
    for item in assets {
        let Some(m) = item.as_object() else { continue };
        let Some(name) = m.get("name").and_then(JsonValue::as_str) else { continue };
        let Some(url) = m
            .get("browser_download_url")
            .and_then(JsonValue::as_str)
            .filter(|u| !u.is_empty())
        else {
            continue;
        };
        if !name.to_ascii_lowercase().ends_with(".exe") {
            continue;
        }
        let size = m.get("size").and_then(JsonValue::as_u64);
        let sha256 = m
            .get("digest")
            .and_then(JsonValue::as_str)
            .and_then(parse_sha256_digest);
        parsed_exes.push(ParsedAsset {
            name: name.to_string(),
            download_url: url.to_string(),
            size,
            sha256,
        });
    }

    // 优先匹配 `PetitPlanetFPS+.exe`，其次任意 `.exe`
    if let Some(exact) = parsed_exes
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("PetitPlanetFPS+.exe"))
    {
        return Some(exact.clone());
    }
    parsed_exes.into_iter().next()
}

/// 解析 GitHub Release asset 原生 `digest` 字段（格式 `"sha256:<64位hex>"`）。
pub fn parse_sha256_digest(raw: &str) -> Option<String> {
    let s = raw.trim();
    let hex = s
        .strip_prefix("sha256:")
        .or_else(|| s.strip_prefix("SHA256:"))
        .unwrap_or(s)
        .trim();
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(hex.to_ascii_lowercase())
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Windows 原生 WinHTTP 实现（自动系统代理、TLS 1.2/1.3、流式下载进度与取消）
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
mod winhttp_impl {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::Ordering;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Networking::WinHttp::{
        WinHttpAddRequestHeaders, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen,
        WinHttpOpenRequest, WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData,
        WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
        WINHTTP_ADDREQ_FLAG_ADD, WINHTTP_ADDREQ_FLAG_REPLACE, WINHTTP_FLAG_SECURE,
        WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2, WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3,
        WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS,
        WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WINHTTP_OPTION_SECURE_PROTOCOLS,
        WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_LOCATION,
        WINHTTP_QUERY_STATUS_CODE,
    };

    const USER_AGENT: &str = concat!("PetitPlanetFPS+/", env!("CARGO_PKG_VERSION"));

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct HInternet(*mut core::ffi::c_void);

    impl HInternet {
        fn new(raw: *mut core::ffi::c_void) -> Option<Self> {
            if raw.is_null() { None } else { Some(Self(raw)) }
        }
    }

    impl Drop for HInternet {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    fn open_session(timeout_ms: u32) -> Result<HInternet, HttpError> {
        let ua = to_wide(USER_AGENT);
        let session = HInternet::new(unsafe {
            WinHttpOpen(
                ua.as_ptr(),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                null(),
                null(),
                0,
            )
        })
        .or_else(|| {
            HInternet::new(unsafe {
                WinHttpOpen(
                    ua.as_ptr(),
                    WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                    null(),
                    null(),
                    0,
                )
            })
        })
        .ok_or_else(|| {
            HttpError::Message(format!("初始化网络会话失败（WinError {}）", unsafe {
                GetLastError()
            }))
        })?;

        let t = timeout_ms.min(i32::MAX as u32) as i32;
        unsafe {
            WinHttpSetTimeouts(session.0, t, t, t, t);
            // 显式启用 TLS 1.2 / 1.3；若老系统不支持 TLS 1.3 则回退仅 TLS 1.2
            let tls12_13: u32 =
                WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2 | WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3;
            if WinHttpSetOption(
                session.0,
                WINHTTP_OPTION_SECURE_PROTOCOLS,
                &tls12_13 as *const u32 as *const _,
                std::mem::size_of::<u32>() as u32,
            ) == 0
            {
                let tls12: u32 = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2;
                WinHttpSetOption(
                    session.0,
                    WINHTTP_OPTION_SECURE_PROTOCOLS,
                    &tls12 as *const u32 as *const _,
                    std::mem::size_of::<u32>() as u32,
                );
            }
        }
        Ok(session)
    }

    fn prepare_request(
        session: &HInternet,
        url: &str,
        headers: &[(&str, &str)],
        follow_redirects: bool,
    ) -> Result<(HInternet, HInternet), HttpError> {
        let parsed = parse_url(url).map_err(HttpError::Message)?;
        let host_w = to_wide(&parsed.host);
        let conn = HInternet::new(unsafe {
            WinHttpConnect(session.0, host_w.as_ptr(), parsed.port, 0)
        })
        .ok_or_else(|| {
            HttpError::Message(format!(
                "连接 {} 失败（WinError {}）",
                parsed.host,
                unsafe { GetLastError() }
            ))
        })?;

        let verb_w = to_wide("GET");
        let path_w = to_wide(&parsed.path_and_query);
        let flags = if parsed.https { WINHTTP_FLAG_SECURE } else { 0 };
        let req = HInternet::new(unsafe {
            WinHttpOpenRequest(
                conn.0,
                verb_w.as_ptr(),
                path_w.as_ptr(),
                null(),
                null(),
                null(),
                flags,
            )
        })
        .ok_or_else(|| {
            HttpError::Message(format!("创建请求失败（WinError {}）", unsafe {
                GetLastError()
            }))
        })?;

        unsafe {
            let policy: u32 = if follow_redirects {
                WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS
            } else {
                WINHTTP_OPTION_REDIRECT_POLICY_NEVER
            };
            WinHttpSetOption(
                req.0,
                WINHTTP_OPTION_REDIRECT_POLICY,
                &policy as *const u32 as *const _,
                std::mem::size_of::<u32>() as u32,
            );
        }

        for (k, v) in headers {
            let line = to_wide(&format!("{k}: {v}\r\n"));
            unsafe {
                WinHttpAddRequestHeaders(
                    req.0,
                    line.as_ptr(),
                    u32::MAX,
                    WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
                );
            }
        }

        let sent = unsafe { WinHttpSendRequest(req.0, null(), 0, null(), 0, 0, 0) };
        if sent == 0 {
            return Err(HttpError::Message(format!(
                "请求 {} 失败（WinError {}）",
                parsed.host,
                unsafe { GetLastError() }
            )));
        }
        let recv = unsafe { WinHttpReceiveResponse(req.0, null_mut()) };
        if recv == 0 {
            return Err(HttpError::Message(format!(
                "等待 {} 响应超时或中断（WinError {}）",
                parsed.host,
                unsafe { GetLastError() }
            )));
        }

        Ok((conn, req))
    }

    fn query_status_code(req: &HInternet) -> Result<u16, HttpError> {
        let mut status: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let ok = unsafe {
            WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                &mut status as *mut u32 as *mut _,
                &mut size,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(HttpError::Message("无法读取 HTTP 状态码".to_string()));
        }
        Ok(status as u16)
    }

    fn query_content_length(req: &HInternet) -> Option<u64> {
        let mut buf = [0u16; 64];
        let mut byte_len = (buf.len() * 2) as u32;
        let ok = unsafe {
            WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_CONTENT_LENGTH,
                null(),
                buf.as_mut_ptr() as *mut _,
                &mut byte_len,
                null_mut(),
            )
        };
        if ok == 0 || byte_len == 0 {
            return None;
        }
        let chars = (byte_len as usize) / 2;
        String::from_utf16_lossy(&buf[..chars]).trim().parse::<u64>().ok()
    }

    fn query_location_header(req: &HInternet) -> Option<String> {
        let mut buf = [0u16; 1024];
        let mut byte_len = (buf.len() * 2) as u32;
        let ok = unsafe {
            WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_LOCATION,
                null(),
                buf.as_mut_ptr() as *mut _,
                &mut byte_len,
                null_mut(),
            )
        };
        if ok == 0 || byte_len == 0 {
            return None;
        }
        let chars = (byte_len as usize) / 2;
        let s = String::from_utf16_lossy(&buf[..chars]).trim().to_string();
        if s.is_empty() { None } else { Some(s) }
    }

    pub fn get_bytes(
        url: &str,
        headers: &[(&str, &str)],
        timeout_ms: u32,
        max_bytes: usize,
    ) -> Result<HttpResponse, HttpError> {
        let session = open_session(timeout_ms)?;
        let (_conn, req) = prepare_request(&session, url, headers, true)?;
        let status = query_status_code(&req)?;

        let mut body = Vec::new();
        let mut chunk = [0u8; 16384];
        loop {
            let mut avail: u32 = 0;
            if unsafe { WinHttpQueryDataAvailable(req.0, &mut avail) } == 0 {
                return Err(HttpError::Message(format!(
                    "读取响应数据失败（WinError {}）",
                    unsafe { GetLastError() }
                )));
            }
            if avail == 0 {
                break;
            }
            let want = (avail as usize).min(chunk.len());
            let mut read_n: u32 = 0;
            if unsafe {
                WinHttpReadData(req.0, chunk.as_mut_ptr() as *mut _, want as u32, &mut read_n)
            } == 0
            {
                return Err(HttpError::Message(format!(
                    "读取响应内容中断（WinError {}）",
                    unsafe { GetLastError() }
                )));
            }
            if read_n == 0 {
                break;
            }
            if body.len() + (read_n as usize) > max_bytes {
                return Err(HttpError::Message("接口响应体积超出安全上限".to_string()));
            }
            body.extend_from_slice(&chunk[..read_n as usize]);
        }

        Ok(HttpResponse { status, body })
    }

    /// 禁止自动跳转，探测 `Location` 响应头（用于 GitHub API 403 限流时的 `/releases/latest` 兜底）。
    pub fn probe_redirect_location(url: &str, timeout_ms: u32) -> Result<Option<String>, HttpError> {
        let session = open_session(timeout_ms)?;
        let (_conn, req) = prepare_request(&session, url, &[], false)?;
        let status = query_status_code(&req)?;
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            Ok(query_location_header(&req))
        } else {
            Err(HttpError::Status(status))
        }
    }

    /// 流式下载文件至 `dest`，支持即时取消与进度回调。
    pub fn download_to_file<F>(
        url: &str,
        dest: &Path,
        timeout_ms: u32,
        cancel: &AtomicBool,
        mut on_progress: F,
    ) -> Result<u64, HttpError>
    where
        F: FnMut(u64, Option<u64>),
    {
        if cancel.load(Ordering::Relaxed) {
            return Err(HttpError::Cancelled);
        }
        let session = open_session(timeout_ms)?;
        let (_conn, req) = prepare_request(
            &session,
            url,
            &[("Accept", "application/octet-stream, */*")],
            true,
        )?;
        let status = query_status_code(&req)?;
        if status != 200 {
            return Err(HttpError::Status(status));
        }

        let total = query_content_length(&req);
        let mut file = File::create(dest)
            .map_err(|e| HttpError::Message(format!("创建临时文件失败：{e}")))?;

        let mut downloaded: u64 = 0;
        let mut buf = [0u8; 32768];
        on_progress(0, total);

        loop {
            if cancel.load(Ordering::Relaxed) {
                drop(file);
                let _ = std::fs::remove_file(dest);
                return Err(HttpError::Cancelled);
            }
            let mut avail: u32 = 0;
            if unsafe { WinHttpQueryDataAvailable(req.0, &mut avail) } == 0 {
                drop(file);
                let _ = std::fs::remove_file(dest);
                return Err(HttpError::Message(format!(
                    "下载流中断（WinError {}）",
                    unsafe { GetLastError() }
                )));
            }
            if avail == 0 {
                break;
            }
            let mut left = avail as usize;
            while left > 0 {
                if cancel.load(Ordering::Relaxed) {
                    drop(file);
                    let _ = std::fs::remove_file(dest);
                    return Err(HttpError::Cancelled);
                }
                let want = left.min(buf.len());
                let mut read_n: u32 = 0;
                if unsafe {
                    WinHttpReadData(req.0, buf.as_mut_ptr() as *mut _, want as u32, &mut read_n)
                } == 0
                {
                    drop(file);
                    let _ = std::fs::remove_file(dest);
                    return Err(HttpError::Message(format!(
                        "下载读取失败（WinError {}）",
                        unsafe { GetLastError() }
                    )));
                }
                if read_n == 0 {
                    break;
                }
                file.write_all(&buf[..read_n as usize]).map_err(|e| {
                    let _ = std::fs::remove_file(dest);
                    HttpError::Message(format!("写入临时文件失败：{e}"))
                })?;
                downloaded += read_n as u64;
                left = left.saturating_sub(read_n as usize);
                on_progress(downloaded, total);
            }
        }

        file.flush()
            .map_err(|e| HttpError::Message(format!("刷盘失败：{e}")))?;

        if let Some(expected_len) = total
            && expected_len > 0
            && downloaded != expected_len
        {
            let _ = std::fs::remove_file(dest);
            return Err(HttpError::Message(format!(
                "下载不完整（已收 {downloaded} / 预期 {expected_len} 字节）"
            )));
        }

        Ok(downloaded)
    }
}

#[cfg(not(target_os = "windows"))]
mod winhttp_impl {
    use super::*;

    pub fn get_bytes(
        _url: &str,
        _headers: &[(&str, &str)],
        _timeout_ms: u32,
        _max_bytes: usize,
    ) -> Result<HttpResponse, HttpError> {
        Err(HttpError::Message("仅支持 Windows 平台".to_string()))
    }

    pub fn probe_redirect_location(_url: &str, _timeout_ms: u32) -> Result<Option<String>, HttpError> {
        Err(HttpError::Message("仅支持 Windows 平台".to_string()))
    }

    pub fn download_to_file<F>(
        _url: &str,
        _dest: &Path,
        _timeout_ms: u32,
        _cancel: &AtomicBool,
        _on_progress: F,
    ) -> Result<u64, HttpError>
    where
        F: FnMut(u64, Option<u64>),
    {
        Err(HttpError::Message("仅支持 Windows 平台".to_string()))
    }
}

pub use winhttp_impl::{download_to_file, get_bytes, probe_redirect_location};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_https_and_local_ports() {
        let u1 = parse_url("https://api.github.com/repos/JianYv6/petitplanet-fps-plus/releases/latest").unwrap();
        assert!(u1.https);
        assert_eq!(u1.host, "api.github.com");
        assert_eq!(u1.port, 443);
        assert_eq!(u1.path_and_query, "/repos/JianYv6/petitplanet-fps-plus/releases/latest");

        let u2 = parse_url("http://127.0.0.1:8080/latest.json").unwrap();
        assert!(!u2.https);
        assert_eq!(u2.host, "127.0.0.1");
        assert_eq!(u2.port, 8080);
        assert_eq!(u2.path_and_query, "/latest.json");

        assert!(parse_url("ftp://example.com/a").is_err());
    }

    #[test]
    fn applies_mirror_prefix_and_template() {
        let raw = "https://github.com/JianYv6/petitplanet-fps-plus/releases/download/v0.5fx/PetitPlanetFPS+.exe";
        assert_eq!(
            apply_mirror(raw, "https://ghfast.top"),
            Some(format!("https://ghfast.top/{raw}"))
        );
        assert_eq!(
            apply_mirror(raw, "https://gh-proxy.com/"),
            Some(format!("https://gh-proxy.com/{raw}"))
        );
        assert_eq!(
            apply_mirror(raw, "https://mirror.demo/?target={url}"),
            Some(format!("https://mirror.demo/?target={raw}"))
        );
        assert_eq!(apply_mirror(raw, ""), None);
        assert_eq!(apply_mirror(raw, "ghfast.top"), None);
    }

    #[test]
    fn parses_github_release_json_with_digest_and_unicode() {
        let sample = r#"{
            "tag_name": "v0.5fx",
            "name": "PetitPlanet FPS+ v0.5fx",
            "draft": false,
            "prerelease": false,
            "html_url": "https://github.com/JianYv6/petitplanet-fps-plus/releases/tag/v0.5fx",
            "body": "> 0.5 修了一个 bug\r\n- 修复\u0020测试 \uD83D\uDE80",
            "assets": [
                {
                    "name": "PetitPlanetFPS+.exe",
                    "size": 7990123,
                    "digest": "sha256:239c83a9b5d22644e7641325f0bd011122223333444455556666777788889999",
                    "browser_download_url": "https://github.com/JianYv6/petitplanet-fps-plus/releases/download/v0.5fx/PetitPlanetFPS+.exe"
                }
            ]
        }"#;

        let rel = parse_release_json(sample).unwrap();
        assert_eq!(rel.tag_name, "v0.5fx");
        assert_eq!(rel.name, "PetitPlanet FPS+ v0.5fx");
        assert!(rel.body.contains("修复 测试 🚀"));
        let asset = rel.asset.unwrap();
        assert_eq!(asset.name, "PetitPlanetFPS+.exe");
        assert_eq!(asset.size, Some(7990123));
        assert_eq!(
            asset.sha256.as_deref(),
            Some("239c83a9b5d22644e7641325f0bd011122223333444455556666777788889999")
        );
    }

    #[test]
    fn rejects_invalid_sha256_digest() {
        assert!(parse_sha256_digest("sha256:short").is_none());
        assert!(parse_sha256_digest("md5:1234").is_none());
        assert_eq!(
            parse_sha256_digest("SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string())
        );
    }
}
