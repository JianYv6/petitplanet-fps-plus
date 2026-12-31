//! 窗口属性模块：声明式配置 DWM 视觉属性（亚克力 / 暗色模式 / 原生圆角）与任务栏显示样式。
//!
//! Window attributes module: declaratively configure DWM visual attributes
//! (acrylic / dark mode / rounded corners) and taskbar visibility style.

use std::mem::size_of;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, KEY_READ, REG_DWORD, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GetWindowLongPtrW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
};

/// DWMSBT_TRANSIENTWINDOW：Acrylic（Win11 22H2+ 生效，更早版本静默失败）
const DWMSBT_TRANSIENTWINDOW: u32 = 3;

/// 检测当前系统是否处于深色模式
///
/// 读取 `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize\AppsUseLightTheme`：
/// 0 → 深色 (true)，1 → 浅色 (false)，读取失败默认深色。
pub fn is_system_dark_mode() -> bool {
    let subkey: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\0"
        .encode_utf16()
        .collect();
    let value_name: Vec<u16> = "AppsUseLightTheme\0".encode_utf16().collect();

    let mut hkey: windows_sys::Win32::System::Registry::HKEY = std::ptr::null_mut();
    let status = unsafe {
        RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey)
    };
    if status != 0 {
        return true;
    }

    let mut data: u32 = 1;
    let mut data_size: u32 = size_of::<u32>() as u32;
    let mut data_type: u32 = 0;
    let query_status = unsafe {
        RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            std::ptr::null(),
            &mut data_type,
            &mut data as *mut u32 as *mut u8,
            &mut data_size,
        )
    };
    unsafe { RegCloseKey(hkey) };

    if query_status != 0 || data_type != REG_DWORD {
        return true;
    }
    data == 0
}

/// 声明式窗口属性配置器（按需链式设置，`apply(hwnd)` 一次写入）
#[derive(Default)]
pub struct WindowAttributes {
    acrylic: bool,
    dark_mode: Option<bool>,
    round_corners: bool,
    app_window: Option<bool>,
}

impl WindowAttributes {
    pub fn new() -> Self {
        Self::default()
    }

    /// 启用 Acrylic 亚克力材质
    pub fn with_acrylic(mut self) -> Self {
        self.acrylic = true;
        self
    }

    /// 设置深浅色模式（true: 深色, false: 浅色）
    pub fn with_dark_mode(mut self, enabled: bool) -> Self {
        self.dark_mode = Some(enabled);
        self
    }

    /// 启用 Win11 原生圆角（DWMWCP_ROUND）
    pub fn with_round_corners(mut self) -> Self {
        self.round_corners = true;
        self
    }

    /// 控制是否在任务栏显示（WS_EX_APPWINDOW / WS_EX_TOOLWINDOW）
    pub fn with_app_window(mut self, enabled: bool) -> Self {
        self.app_window = Some(enabled);
        self
    }

    /// 将配置好的属性应用到目标 HWND
    pub fn apply(self, hwnd: HWND) {
        // 1. 任务栏显示样式
        if let Some(enabled) = self.app_window {
            let current = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
            let new_ex = if enabled {
                (current | WS_EX_APPWINDOW) & !WS_EX_TOOLWINDOW
            } else {
                current & !WS_EX_APPWINDOW
            };
            if new_ex != current {
                unsafe {
                    SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex as isize);
                    SetWindowPos(
                        hwnd,
                        std::ptr::null_mut(),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE,
                    );
                }
            }
        }

        // 2. Acrylic 背景材质
        if self.acrylic {
            let backdrop: u32 = DWMSBT_TRANSIENTWINDOW;
            unsafe {
                DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_SYSTEMBACKDROP_TYPE as u32,
                    &backdrop as *const u32 as *const _,
                    size_of::<u32>() as u32,
                );
            }
        }

        // 3. 暗色模式
        if let Some(dark) = self.dark_mode {
            let value: u32 = u32::from(dark);
            unsafe {
                DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
                    &value as *const u32 as *const _,
                    size_of::<u32>() as u32,
                );
            }
        }

        // 4. 原生圆角
        if self.round_corners {
            let pref: u32 = DWMWCP_ROUND as u32;
            unsafe {
                DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                    &pref as *const u32 as *const _,
                    size_of::<u32>() as u32,
                );
            }
        }
    }
}
