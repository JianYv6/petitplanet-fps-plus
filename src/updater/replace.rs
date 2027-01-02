//! 更新包完整性校验（纯 Rust SHA-256 + Windows PE 头校验）、原地原子替换与重启交接。

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 最小合法 exe 体积（防误将 404 HTML 或截断文件写入；正常释放包约 7MB）。
const MIN_EXE_SIZE: u64 = 1024;

/// 临时下载文件扩展名标记。
const TMP_SUFFIX: &str = ".update.tmp";
/// 替换期间旧版本 exe 备份后缀。
const OLD_SUFFIX: &str = ".old";
/// 启动参数：通知新版本清理旧版本 `.old` 文件。
pub const CLEANUP_OLD_ARG: &str = "--cleanup-old";

/// 为当前可执行文件构造同目录临时下载路径（如 `PetitPlanetFPS+.exe.update.tmp`）。
pub fn temp_download_path(current_exe: &Path) -> PathBuf {
    let mut os = current_exe.as_os_str().to_os_string();
    os.push(TMP_SUFFIX);
    PathBuf::from(os)
}

/// 为当前可执行文件构造同目录旧版重命名路径（如 `PetitPlanetFPS+.exe.old`）。
pub fn old_backup_path(current_exe: &Path) -> PathBuf {
    let mut os = current_exe.as_os_str().to_os_string();
    os.push(OLD_SUFFIX);
    PathBuf::from(os)
}

/// 检查目标 exe 所在目录是否可写（提前拦截只读盘/受保护目录，避免白下 7MB）。
pub fn ensure_exe_dir_writable(current_exe: &Path) -> Result<(), String> {
    let Some(dir) = current_exe.parent() else {
        return Err("无法解析当前程序所在目录".to_string());
    };
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let probe = dir.join(format!(".pp_update_probe_{}_{nonce}.tmp", std::process::id()));
    match File::create(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        Err(err) => Err(format!(
            "程序所在目录不可写（{err}），请将软件移至普通目录或前往浏览器手动更新"
        )),
    }
}

/// 校验下载完成的临时文件：非空合理体积 + 合法 Windows PE 可执行头 + 可选 SHA-256 严格一致。
pub fn verify_downloaded_exe(path: &Path, expected_sha256: Option<&str>) -> Result<String, String> {
    let meta = fs::metadata(path).map_err(|e| format!("读取下载文件失败：{e}"))?;
    if meta.len() < MIN_EXE_SIZE {
        return Err(format!(
            "下载文件异常过小（{} 字节），可能被网络拦截或返回了错误页面",
            meta.len()
        ));
    }

    verify_pe_header(path)?;
    let actual_sha = sha256_file_hex(path).map_err(|e| format!("计算文件校验值失败：{e}"))?;

    if let Some(expected) = expected_sha256 {
        let want = expected.trim().to_ascii_lowercase();
        if !want.is_empty() && actual_sha != want {
            return Err(format!(
                "SHA-256 校验不通过，文件可能损坏或被篡改（预期 {}…，实际 {}…）",
                &want[..want.len().min(12)],
                &actual_sha[..actual_sha.len().min(12)]
            ));
        }
    }
    Ok(actual_sha)
}

/// 校验文件是否包含合法的 DOS `MZ` 头与 `PE\0\0` 签名。
fn verify_pe_header(path: &Path) -> Result<(), String> {
    let mut f = File::open(path).map_err(|e| format!("打开下载文件失败：{e}"))?;
    let mut head = [0u8; 4096];
    let n = f.read(&mut head).map_err(|e| format!("读取文件头失败：{e}"))?;
    if n < 0x40 || &head[0..2] != b"MZ" {
        return Err("下载文件不是有效的 Windows 可执行程序（缺少 MZ 头）".to_string());
    }
    let pe_off = u32::from_le_bytes([head[0x3C], head[0x3D], head[0x3E], head[0x3F]]) as usize;
    if pe_off + 4 <= n {
        if &head[pe_off..pe_off + 4] != b"PE\0\0" {
            return Err("下载文件不是有效的 Windows PE 可执行程序".to_string());
        }
        return Ok(());
    }
    // 罕见超大 DOS stub：按偏移再精确读 4 字节
    use std::io::{Seek, SeekFrom};
    f.seek(SeekFrom::Start(pe_off as u64))
        .map_err(|_| "下载文件 PE 偏移无效".to_string())?;
    let mut sig = [0u8; 4];
    f.read_exact(&mut sig)
        .map_err(|_| "下载文件 PE 签名截断".to_string())?;
    if &sig != b"PE\0\0" {
        return Err("下载文件不是有效的 Windows PE 可执行程序".to_string());
    }
    Ok(())
}

/// Windows 原地原子替换：
/// 1) 清除残留 `.old`；2) 将当前运行中 exe 重命名为 `.old`；3) 将 `.update.tmp` 重命名为当前 exe；
///
/// 若第 3 步失败，立即把 `.old` 还原回原文件名，保证零损坏。
pub fn apply_downloaded_exe(current_exe: &Path, downloaded_tmp: &Path) -> Result<PathBuf, String> {
    let old_path = old_backup_path(current_exe);
    if old_path.exists() {
        let _ = fs::remove_file(&old_path);
    }

    fs::rename(current_exe, &old_path)
        .map_err(|e| format!("无法重命名当前程序文件（{e}），请检查安全软件拦截或权限"))?;

    if let Err(err) = fs::rename(downloaded_tmp, current_exe) {
        // 关键回滚：还原旧文件
        let _ = fs::rename(&old_path, current_exe);
        return Err(format!("写入新版本文件失败并已回滚：{err}"));
    }

    Ok(old_path)
}

/// 启动替换完成的新版本 exe（继承当前管理员令牌，无二次 UAC 弹窗），并主动清除测试用伪造版本号环境变量。
pub fn spawn_updated_exe(exe_path: &Path, old_path: &Path) -> Result<(), String> {
    let mut cmd = std::process::Command::new(exe_path);
    cmd.arg(CLEANUP_OLD_ARG)
        .arg(old_path)
        .env_remove("PETITPLANET_FAKE_VERSION");
    if let Some(dir) = exe_path.parent() {
        cmd.current_dir(dir);
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("启动新版本失败：{e}"))
}

/// 程序启动时异步清理旧版 `.old` 与中断遗留的 `.update.tmp` 文件（不阻塞主线程）。
pub fn cleanup_old_files_on_startup() {
    let mut targets: Vec<PathBuf> = Vec::new();

    // 1. 解析命令行 `--cleanup-old <path>`
    let mut args = std::env::args_os();
    while let Some(arg) = args.next() {
        if arg == CLEANUP_OLD_ARG
            && let Some(p) = args.next()
        {
            targets.push(PathBuf::from(p));
        }
    }

    // 2. 兜底清理当前 exe 旁的 `.old` 与 `.update.tmp`
    if let Ok(cur) = std::env::current_exe() {
        let old = old_backup_path(&cur);
        if !targets.iter().any(|p| p == &old) {
            targets.push(old);
        }
        let tmp = temp_download_path(&cur);
        if !targets.iter().any(|p| p == &tmp) {
            targets.push(tmp);
        }
    }

    targets.retain(|p| p.exists());
    if targets.is_empty() {
        return;
    }

    let _ = std::thread::Builder::new()
        .name("update-cleanup".into())
        .spawn(move || {
            for attempt in 0..15 {
                let mut remaining = Vec::new();
                for path in &targets {
                    if path.exists() && fs::remove_file(path).is_err() {
                        remaining.push(path.clone());
                    }
                }
                if remaining.is_empty() {
                    break;
                }
                targets = remaining;
                if attempt < 14 {
                    std::thread::sleep(Duration::from_millis(150));
                }
            }
        });
}

// ---------------------------------------------------------------------------
// 纯 Rust FIPS 180-4 SHA-256（零外部依赖、零 unsafe、流式低内存）
// ---------------------------------------------------------------------------

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bits: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bits: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64) * 8);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let block: [u8; 64] = data[..64].try_into().unwrap();
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let total_bits = self.total_bits;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&total_bits.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut hex = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{word:08x}");
        }
        hex
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

#[cfg(test)]
pub fn sha256_bytes_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize_hex()
}

pub fn sha256_file_hex(path: &Path) -> std::io::Result<String> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_fake_pe(payload_tag: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; 2048];
        buf[0] = b'M';
        buf[1] = b'Z';
        buf[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        buf[0x80..0x84].copy_from_slice(b"PE\0\0");
        buf[0x100..0x100 + payload_tag.len()].copy_from_slice(payload_tag);
        buf
    }

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_bytes_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_bytes_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_bytes_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn verify_and_atomic_replace_and_rollback() {
        let root = std::env::temp_dir().join(format!(
            "pp_updater_replace_test_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&root).unwrap();

        let cur = root.join("PetitPlanetFPS+.exe");
        let tmp = temp_download_path(&cur);

        let old_bytes = make_fake_pe(b"OLD_V05");
        let new_bytes = make_fake_pe(b"NEW_V06");
        let new_sha = sha256_bytes_hex(&new_bytes);

        fs::write(&cur, &old_bytes).unwrap();
        fs::write(&tmp, &new_bytes).unwrap();

        // 正确校验通过
        assert_eq!(verify_downloaded_exe(&tmp, Some(&new_sha)).unwrap(), new_sha);
        // 错误哈希拦截
        assert!(verify_downloaded_exe(&tmp, Some("000000000000")).is_err());

        // 原子替换成功
        let old_bak = apply_downloaded_exe(&cur, &tmp).unwrap();
        assert_eq!(fs::read(&cur).unwrap(), new_bytes);
        assert_eq!(fs::read(&old_bak).unwrap(), old_bytes);
        assert!(!tmp.exists());

        // 若新文件不存在则替换失败并自动回滚
        let missing_tmp = root.join("does_not_exist.tmp");
        assert!(apply_downloaded_exe(&cur, &missing_tmp).is_err());
        assert_eq!(fs::read(&cur).unwrap(), new_bytes);

        // 非 PE 文件（如 404 HTML）必须被拦截
        let html = root.join("bad.tmp");
        fs::write(&html, vec![b'<'; 2048]).unwrap();
        assert!(verify_downloaded_exe(&html, None).is_err());

        let _ = fs::remove_dir_all(&root);
    }
}
