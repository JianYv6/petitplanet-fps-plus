//! 进程与模块发现（Toolhelp 快照）。

use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, Process32FirstW, Process32NextW,
    MODULEENTRY32W, PROCESSENTRY32W, TH32CS_SNAPMODULE, TH32CS_SNAPMODULE32, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ, PROCESS_VM_WRITE,
};

const GAME_EXE: &str = "PetitPlanet.exe";
const ENGINE_DLL: &str = "UnityPlayer.dll";

fn wide_to_string(w: &[u16]) -> String {
    let end = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..end])
}

/// 找到加载了 UnityPlayer.dll 的游戏进程 PID。
pub fn find_game_pid() -> Option<u32> {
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
                if wide_to_string(&pe.szExeFile).eq_ignore_ascii_case(GAME_EXE)
                    && module_base(pe.th32ProcessID, ENGINE_DLL).is_some()
                {
                    found = Some(pe.th32ProcessID);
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
