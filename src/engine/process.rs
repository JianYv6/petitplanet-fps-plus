//! 进程与模块发现（Toolhelp 快照）。

use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, Process32FirstW, Process32NextW,
    MODULEENTRY32W, PROCESSENTRY32W, TH32CS_SNAPMODULE, TH32CS_SNAPMODULE32, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ, PROCESS_VM_WRITE,
};

const GAME_EXE: &str = "PetitPlanet.exe";
const ENGINE_DLL: &str = "UnityPlayer.dll";

fn wide_to_string(w: &[u16]) -> String {
    let end = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..end])
}

/// 枚举进程快照，回调收到 `(pid, exe 文件名)`；回调返回 `Some(v)` 时提前结束并原样返回 `v`。
fn with_process_snapshot<R>(mut f: impl FnMut(u32, &str) -> Option<R>) -> Option<R> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut pe: PROCESSENTRY32W = std::mem::zeroed();
        pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = None;
        if Process32FirstW(snap, &mut pe) != 0 {
            loop {
                let name = wide_to_string(&pe.szExeFile);
                if let Some(v) = f(pe.th32ProcessID, &name) {
                    found = Some(v);
                    break;
                }
                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        found
    }
}

/// 找到加载了 UnityPlayer.dll 的游戏进程 PID。
pub fn find_game_pid() -> Option<u32> {
    with_process_snapshot(|pid, name| {
        (name.eq_ignore_ascii_case(GAME_EXE) && module_base(pid, ENGINE_DLL).is_some()).then_some(pid)
    })
}

/// 指定进程中某模块的加载基址。
pub fn module_base(pid: u32, name: &str) -> Option<u64> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid);
        if snap == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut me: MODULEENTRY32W = std::mem::zeroed();
        me.dwSize = std::mem::size_of::<MODULEENTRY32W>() as u32;
        let mut base = None;
        if Module32FirstW(snap, &mut me) != 0 {
            loop {
                if wide_to_string(&me.szModule).eq_ignore_ascii_case(name) {
                    base = Some(me.modBaseAddr as u64);
                    break;
                }
                if Module32NextW(snap, &mut me) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        base
    }
}

/// 以读写权限打开游戏进程。
pub fn open_game(pid: u32) -> Option<isize> {
    unsafe {
        let h = OpenProcess(
            PROCESS_QUERY_INFORMATION | PROCESS_VM_READ | PROCESS_VM_WRITE | PROCESS_VM_OPERATION,
            0,
            pid,
        );
        if h.is_null() {
            None
        } else {
            Some(h as isize)
        }
    }
}

pub fn read_u32(handle: isize, addr: u64) -> Option<u32> {
    unsafe {
        let mut value: u32 = 0;
        let mut got = 0usize;
        let ok = windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory(
            handle as _,
            addr as *const _,
            &mut value as *mut u32 as *mut _,
            4,
            &mut got,
        );
        if ok != 0 && got == 4 {
            Some(value)
        } else {
            None
        }
    }
}

pub fn write_u32(handle: isize, addr: u64, value: u32) -> bool {
    unsafe {
        let mut put = 0usize;
        let ok = windows_sys::Win32::System::Diagnostics::Debug::WriteProcessMemory(
            handle as _,
            addr as *mut _,
            &value as *const u32 as *const _,
            4,
            &mut put,
        );
        ok != 0 && put == 4
    }
}

/// 自动启动游戏的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchOutcome {
    /// 游戏已在运行，跳过启动，直接进入解锁流程。
    AlreadyRunning,
    /// 已成功启动游戏进程（部分通过 ShellExecute 启动的路径可能没有 PID）。
    Launched(Option<u32>),
}

/// 检查是否存在 `PetitPlanet.exe` 进程（无论 `UnityPlayer.dll` 是否已加载）。
pub fn is_game_exe_running() -> bool {
    with_process_snapshot(|_, name| name.eq_ignore_ascii_case(GAME_EXE).then_some(())).is_some()
}

/// 启动目标游戏可执行文件。
/// 若游戏已在运行则直接返回 `AlreadyRunning`，不重复启动。
pub fn launch_game(raw_path: &str) -> Result<LaunchOutcome, String> {
    if find_game_pid().is_some() || is_game_exe_running() {
        return Ok(LaunchOutcome::AlreadyRunning);
    }

    let trimmed = raw_path.trim().trim_matches('"');
    if trimmed.is_empty() {
        return Err("未配置游戏路径，请在设置中选择 PetitPlanet.exe".to_string());
    }

    let path = std::path::Path::new(trimmed);
    if !path.is_file() {
        return Err(format!("找不到游戏文件：{trimmed}"));
    }

    let mut cmd = std::process::Command::new(path);
    if let Some(dir) = path.parent() {
        cmd.current_dir(dir);
    }

    match cmd.spawn() {
        Ok(child) => Ok(LaunchOutcome::Launched(Some(child.id()))),
        Err(err) => {
            // ERROR_ELEVATION_REQUIRED (740)：目标游戏要求管理员权限，尝试通过 ShellExecuteW 提权拉起
            if err.raw_os_error() == Some(740) {
                shell_execute_runas(path)?;
                Ok(LaunchOutcome::Launched(None))
            } else {
                Err(format!("启动游戏失败：{err}"))
            }
        }
    }
}

fn shell_execute_runas(path: &std::path::Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    let op = wide(std::ffi::OsStr::new("runas"));
    let file = wide(path.as_os_str());
    let dir = path.parent().map(|d| wide(d.as_os_str()));
    let dir_ptr = dir.as_ref().map(|v| v.as_ptr()).unwrap_or(std::ptr::null());

    let res = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            dir_ptr,
            SW_SHOWNORMAL,
        )
    };
    // ShellExecuteW 返回值 > 32 表示成功
    if (res as isize) > 32 {
        Ok(())
    } else {
        Err(format!("提权启动游戏失败（错误码 {}）", res as isize))
    }
}

/// 自动检测目标游戏可执行文件路径（参考 genshin-fps-unlock 策略）：
/// 1. 优先从正在运行的 `PetitPlanet.exe` 进程读取真实路径；
/// 2. 再从米哈游启动器（HYP）注册表项递归读取 `GameInstallPath` / `InstallPath`；
/// 3. 再从注册表卸载项中查找 `PetitPlanet` / `星布谷地`；
/// 4. 最后扫描常见盘符下的米哈游游戏目录。
pub fn detect_game_path() -> Option<String> {
    if let Some(p) = detect_from_running_process() {
        return Some(p);
    }
    if let Some(p) = detect_from_hyp_registry() {
        return Some(p);
    }
    if let Some(p) = detect_from_registry() {
        return Some(p);
    }
    detect_from_common_dirs()
}

fn process_image_path(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(h);
        (ok != 0 && len > 0).then(|| String::from_utf16_lossy(&buf[..len as usize]))
    }
}

fn detect_from_running_process() -> Option<String> {
    with_process_snapshot(|pid, name| {
        if !name.eq_ignore_ascii_case(GAME_EXE) {
            return None;
        }
        process_image_path(pid).filter(|p| std::path::Path::new(p).is_file())
    })
}

fn reg_to_wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

unsafe fn read_reg_string(
    hkey: windows_sys::Win32::System::Registry::HKEY,
    value_name: &str,
) -> Option<String> {
    use windows_sys::Win32::System::Registry::{RegQueryValueExW, REG_EXPAND_SZ, REG_SZ};

    let name_w = reg_to_wide(value_name);
    let mut kind: u32 = 0;
    let mut size: u32 = 0;
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            name_w.as_ptr(),
            std::ptr::null(),
            &mut kind,
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if status != 0 || size == 0 || (kind != REG_SZ && kind != REG_EXPAND_SZ) {
        return None;
    }
    let mut buf = vec![0u16; (size as usize / 2) + 1];
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            name_w.as_ptr(),
            std::ptr::null(),
            &mut kind,
            buf.as_mut_ptr() as *mut u8,
            &mut size,
        )
    };
    if status != 0 {
        return None;
    }
    let text = wide_to_string(&buf);
    Some(if kind == REG_EXPAND_SZ {
        expand_env_vars(&text)
    } else {
        text
    })
}

/// 展开 `REG_EXPAND_SZ` 里的 `%VAR%`；环境变量名在 Windows 上大小写不敏感，找不到的占位符原样保留。
fn expand_env_vars(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find('%') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after.find('%') {
            Some(close) if close > 0 => {
                let name = &after[..close];
                match std::env::var(name) {
                    Ok(val) => {
                        out.push_str(&val);
                        rest = &after[close + 1..];
                    }
                    Err(_) => {
                        out.push('%');
                        rest = after;
                    }
                }
            }
            Some(close) => {
                out.push_str("%%");
                rest = &after[close + 1..];
            }
            None => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::expand_env_vars;

    #[test]
    fn expand_env_vars_handles_known_unknown_and_unterminated() {
        let root = std::env::var("SystemRoot").expect("SystemRoot 应存在");
        assert_eq!(
            expand_env_vars(r"%SystemRoot%\PetitPlanet.exe"),
            format!(r"{root}\PetitPlanet.exe")
        );
        assert_eq!(expand_env_vars("%PPFPS_NOT_SET%\\x"), "%PPFPS_NOT_SET%\\x");
        assert_eq!(expand_env_vars("100%"), "100%");
        assert_eq!(expand_env_vars("a%%b"), "a%%b");
        assert_eq!(expand_env_vars("plain"), "plain");
    }
}

fn candidate_from_value(raw: &str) -> Option<String> {
    let cleaned = raw.trim().trim_matches('"');
    let cleaned = cleaned.split(',').next().unwrap_or(cleaned).trim().trim_matches('"');
    let path = std::path::Path::new(cleaned);
    if path.is_file()
        && path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(GAME_EXE))
    {
        return Some(cleaned.to_string());
    }
    let direct = path.join(GAME_EXE);
    if direct.is_file() {
        return Some(direct.to_string_lossy().into_owned());
    }
    let nested = path.join("PetitPlanet Game").join(GAME_EXE);
    if nested.is_file() {
        return Some(nested.to_string_lossy().into_owned());
    }
    None
}

fn scan_hyp_key(hkey: windows_sys::Win32::System::Registry::HKEY, depth: u32) -> Option<String> {
    use windows_sys::Win32::System::Registry::{RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, HKEY, KEY_READ};

    if let Some(found) = ["GameInstallPath", "InstallPath"]
        .iter()
        .find_map(|k| unsafe { read_reg_string(hkey, k) }.and_then(|v| candidate_from_value(&v)))
    {
        return Some(found);
    }
    if depth == 0 {
        return None;
    }

    let mut idx = 0u32;
    loop {
        let mut name_buf = [0u16; 256];
        let mut name_len = name_buf.len() as u32;
        let st = unsafe {
            RegEnumKeyExW(
                hkey,
                idx,
                name_buf.as_mut_ptr(),
                &mut name_len,
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        idx += 1;
        if st != 0 {
            break;
        }
        let child_name = wide_to_string(&name_buf[..name_len as usize]);
        let child_w = reg_to_wide(&child_name);
        let mut child: HKEY = std::ptr::null_mut();
        if unsafe { RegOpenKeyExW(hkey, child_w.as_ptr(), 0, KEY_READ, &mut child) } != 0 {
            continue;
        }
        let found = scan_hyp_key(child, depth - 1);
        unsafe { RegCloseKey(child) };
        if found.is_some() {
            return found;
        }
    }
    None
}

/// 从米哈游 / HoYoverse 启动器（HYP）注册表项递归读取游戏安装目录。
fn detect_from_hyp_registry() -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
    };

    const ROOTS: &[&str] = &[r"Software\miHoYo\HYP", r"Software\Cognosphere\HYP"];
    for subkey_path in ROOTS {
        let path_w = reg_to_wide(subkey_path);
        let mut parent: HKEY = std::ptr::null_mut();
        if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, path_w.as_ptr(), 0, KEY_READ, &mut parent) }
            != 0
        {
            continue;
        }
        let found = scan_hyp_key(parent, 6);
        unsafe { RegCloseKey(parent) };
        if found.is_some() {
            return found;
        }
    }
    None
}

fn detect_from_registry() -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
        KEY_READ,
    };

    let roots: &[(HKEY, &str)] = &[
        (
            HKEY_CURRENT_USER,
            r"Software\Microsoft\Windows\CurrentVersion\Uninstall",
        ),
        (
            HKEY_LOCAL_MACHINE,
            r"Software\Microsoft\Windows\CurrentVersion\Uninstall",
        ),
        (
            HKEY_LOCAL_MACHINE,
            r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
        ),
    ];

    for &(root, subkey_path) in roots {
        let path_w = reg_to_wide(subkey_path);
        let mut parent: HKEY = std::ptr::null_mut();
        if unsafe { RegOpenKeyExW(root, path_w.as_ptr(), 0, KEY_READ, &mut parent) } != 0 {
            continue;
        }
        let mut idx = 0u32;
        loop {
            let mut name_buf = [0u16; 256];
            let mut name_len = name_buf.len() as u32;
            let st = unsafe {
                RegEnumKeyExW(
                    parent,
                    idx,
                    name_buf.as_mut_ptr(),
                    &mut name_len,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            idx += 1;
            if st != 0 {
                break;
            }
            let child_name = wide_to_string(&name_buf[..name_len as usize]);
            let child_w = reg_to_wide(&child_name);
            let mut child: HKEY = std::ptr::null_mut();
            if unsafe { RegOpenKeyExW(parent, child_w.as_ptr(), 0, KEY_READ, &mut child) } != 0 {
                continue;
            }
            let display_name = unsafe { read_reg_string(child, "DisplayName") }.unwrap_or_default();
            let hit = child_name.to_ascii_lowercase().contains("petitplanet")
                || display_name.to_ascii_lowercase().contains("petitplanet")
                || display_name.contains("星布谷地");
            let found = if hit {
                ["InstallPath", "InstallLocation", "DisplayIcon"]
                    .iter()
                    .find_map(|k| unsafe { read_reg_string(child, k) }.and_then(|v| candidate_from_value(&v)))
            } else {
                None
            };
            unsafe { RegCloseKey(child) };
            if found.is_some() {
                unsafe { RegCloseKey(parent) };
                return found;
            }
        }
        unsafe { RegCloseKey(parent) };
    }
    None
}

fn detect_from_common_dirs() -> Option<String> {
    const RELATIVES: &[&str] = &[
        r"Games\PetitPlanet Game\PetitPlanet.exe",
        r"miHoYo Launcher\games\PetitPlanet Game\PetitPlanet.exe",
        r"Program Files\miHoYo Launcher\games\PetitPlanet Game\PetitPlanet.exe",
        r"Program Files\PetitPlanet Game\PetitPlanet.exe",
        r"PetitPlanet Game\PetitPlanet.exe",
    ];
    for drive in b'C'..=b'H' {
        let root = format!("{}:\\", drive as char);
        for rel in RELATIVES {
            let candidate = std::path::Path::new(&root).join(rel);
            if candidate.is_file() {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }
    None
}
