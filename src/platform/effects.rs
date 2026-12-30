//! 视觉特效模块：配置窗口逐像素 alpha 背景通路与 DWM Mica/Acrylic 模糊联动
//! Visual effects module: configures Slint window background transparency
//! in coordination with DWM Mica/Acrylic materials.

use slint::ComponentHandle;

/// 为 Slint 窗口应用 Mica 视觉特效
/// Apply Mica visual effect to a Slint window.
///
/// - `hook_will_handle = true`：CBT Hook 已安装，已在 `CreateWindowExW` 瞬间注入 DWM 属性，
///   本函数同步设置 UI 侧的透明背景标志（set_is_mica_active 是纯属性赋值，无需事件循环）。
/// - `hook_will_handle = false`：CBT Hook 未安装，打印提示降级为默认背景。
///
/// - `hook_will_handle = true`: CBT Hook is installed and injected DWM attributes at `CreateWindowExW`,
///   so this function synchronously sets the UI transparent background flag.
/// - `hook_will_handle = false`: CBT Hook not installed; falls back to default adaptive solid background.
pub fn apply_mica_effect<T: ComponentHandle + 'static>(
    component: &T,
    on_mica_active: impl FnOnce(&T) + Send + 'static,
    hook_will_handle: bool,
) {
    #[cfg(target_os = "windows")]
    {
        if hook_will_handle {
            // 检查系统是否支持 Mica (Windows 11 build 22000+)
            // Check whether OS supports Mica (Windows 11 build 22000+)
            if !crate::sys_info::is_win11() {
                println!("[Effects] 系统不支持 Mica (Win10或更低版本)，已降级为系统自适应纯色背景 / OS does not support Mica (Win10 or earlier), falling back to solid background");
                return;
            }

            // 同步设置 Slint UI 透明背景标志
            // DWM Mica 属性已在 CBT Hook HCBT_ACTIVATE 中注入，此处只需让 Slint
            // 背景透明以透出底层 Mica 材质。set_is_mica_active 是纯属性赋值，
            // 无需事件循环，直接同步调用，确保首帧即透明。
            // Synchronously activate Slint UI transparent background flag.
            // DWM Mica attributes are already injected in CBT Hook HCBT_ACTIVATE, so we only need
            // to make Slint background transparent to reveal Mica backdrop.
            on_mica_active(component);
            println!("[Effects] Mica UI 透明标志已激活（DWM 材质由 CBT Hook 注入） / Mica UI transparency flag activated");
            return;
        }

        println!("[Effects] CBT Hook 注入未生效，已直接降级为系统自适应纯色背景 / CBT Hook injection inactive, falling back to solid background");
    }
}

/// 设置背景亚克力环境（在启动、窗口重建/恢复显示时调用一次即可）：
/// - 移除旧版 `WS_EX_LAYERED` 整窗分层属性，文字/图标不再随透明度变淡；
/// - 关闭系统 backdrop（`DWMWA_SYSTEMBACKDROP_TYPE = 0`）与默认空 region 模糊，避免双重模糊与灰白雾；
/// - 通过 `SetWindowCompositionAttribute` 启用自定义低 tint 亚克力（`ACCENT_ENABLE_ACRYLICBLURBEHIND`），
///   tint alpha 仅约 9%，透出桌面模糊细节更干净通透，不发灰发白。
pub fn set_window_opacity(hwnd: isize, percent: u32) {
    let _ = (hwnd, percent);
    #[cfg(target_os = "windows")]
    unsafe {
        use std::ffi::c_void;
        use windows_sys::Win32::Graphics::Dwm::{
            DwmEnableBlurBehindWindow, DwmSetWindowAttribute, DWM_BLURBEHIND, DWMWA_SYSTEMBACKDROP_TYPE,
        };
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, SWP_FRAMECHANGED,
            SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WS_EX_LAYERED,
        };
        #[repr(C)]
        struct AccentPolicy {
            accent_state: i32,
            accent_flags: u32,
            gradient_color: u32,
            animation_id: u32,
        }
        #[repr(C)]
        struct WinCompAttrData {
            attribute: i32,
            data: *mut c_void,
            size_of_data: usize,
        }
        type SetWinCompAttrFn = unsafe extern "system" fn(
            windows_sys::Win32::Foundation::HWND,
            *mut WinCompAttrData,
        ) -> i32;

        if hwnd == 0 {
            return;
        }
        let h = hwnd as windows_sys::Win32::Foundation::HWND;
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
        if ex & WS_EX_LAYERED != 0 {
            SetWindowLongPtrW(h, GWL_EXSTYLE, (ex & !WS_EX_LAYERED) as isize);
            SetWindowPos(
                h,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE,
            );
        }

        // 1) 关闭系统 backdrop（0 = DWMSBT_NONE）与旧 blur-behind
        let backdrop_none: i32 = 0;
        let _ = DwmSetWindowAttribute(
            h,
            DWMWA_SYSTEMBACKDROP_TYPE as u32,
            &backdrop_none as *const i32 as *const _,
            std::mem::size_of::<i32>() as u32,
        );
        let bb = DWM_BLURBEHIND {
            dwFlags: 1, // DWM_BB_ENABLE
            fEnable: 0,
            hRgnBlur: std::ptr::null_mut(),
            fTransitionOnMaximized: 0,
        };
        let _ = DwmEnableBlurBehindWindow(h, &bb);

        // 2) 自定义低 tint 亚克力（ABGR：alpha=0x16≈8.6%，RGB 为中性深冷灰）
        let user32_w: [u16; 11] = [117, 115, 101, 114, 51, 50, 46, 100, 108, 108, 0];
        let mod_user32 = GetModuleHandleW(user32_w.as_ptr());
        if !mod_user32.is_null() {
            let proc = GetProcAddress(mod_user32, b"SetWindowCompositionAttribute\0".as_ptr());
            if let Some(fptr) = proc {
                let f: SetWinCompAttrFn = std::mem::transmute(fptr);
                let tint_abgr: u32 = (0x16u32 << 24) | (0x2a << 16) | (0x22 << 8) | 0x1c;
                let mut accent = AccentPolicy {
                    accent_state: 4, // ACCENT_ENABLE_ACRYLICBLURBEHIND
                    accent_flags: 2,
                    gradient_color: tint_abgr,
                    animation_id: 0,
                };
                let mut data = WinCompAttrData {
                    attribute: 19, // WCA_ACCENT_POLICY
                    data: &mut accent as *mut AccentPolicy as *mut c_void,
                    size_of_data: std::mem::size_of::<AccentPolicy>(),
                };
                let _ = f(h, &mut data);
            }
        }
    }
}


/// 抓取窗口客户区在屏幕上的真实渲染像素（DWM 合成后的最终画面，含真实按钮/文字/圆角）。
/// 必须在弹窗等浮层尚未绘制到屏幕上时调用，返回 (宽, 高, RGBA8 非预乘像素)。
#[cfg(target_os = "windows")]
pub fn capture_client_rgba(hwnd: isize) -> Option<(usize, usize, Vec<u8>)> {
    use std::ptr;
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, ClientToScreen, CreateCompatibleBitmap,
        CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits,
        ReleaseDC, SRCCOPY, SelectObject,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClientRect, IsWindowVisible,
    };

    unsafe {
        let h = hwnd as *mut core::ffi::c_void;
        if h.is_null() || IsWindowVisible(h) == 0 {
            return None;
        }
        let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        if GetClientRect(h, &mut rc) == 0 {
            return None;
        }
        let mut pt = POINT { x: 0, y: 0 };
        if ClientToScreen(h, &mut pt) == 0 {
            return None;
        }
        let w = rc.right - rc.left;
        let hh = rc.bottom - rc.top;
        if w <= 0 || hh <= 0 {
            return None;
        }

        let hdc_screen = GetDC(ptr::null_mut());
        if hdc_screen.is_null() {
            return None;
        }
        let hdc_mem = CreateCompatibleDC(hdc_screen);
        let hbm = CreateCompatibleBitmap(hdc_screen, w, hh);
        if hdc_mem.is_null() || hbm.is_null() {
            if !hbm.is_null() {
                DeleteObject(hbm as *mut core::ffi::c_void);
            }
            if !hdc_mem.is_null() {
                DeleteDC(hdc_mem);
            }
            ReleaseDC(ptr::null_mut(), hdc_screen);
            return None;
        }

        let old_obj = SelectObject(hdc_mem, hbm as *mut core::ffi::c_void);
        let blt_ok = BitBlt(hdc_mem, 0, 0, w, hh, hdc_screen, pt.x, pt.y, SRCCOPY);
        SelectObject(hdc_mem, old_obj);

        let mut rgba: Vec<u8> = Vec::new();
        if blt_ok != 0 {
            let mut bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: core::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -hh,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [windows_sys::Win32::Graphics::Gdi::RGBQUAD { rgbBlue: 0, rgbGreen: 0, rgbRed: 0, rgbReserved: 0 }],
            };
            let mut bgra = vec![0u8; (w * hh * 4) as usize];
            let got = GetDIBits(
                hdc_mem,
                hbm,
                0,
                hh as u32,
                bgra.as_mut_ptr() as *mut core::ffi::c_void,
                &mut bi,
                DIB_RGB_COLORS,
            );
            if got != 0 {
                rgba.reserve((w * hh * 4) as usize);
                for px in bgra.chunks_exact(4) {
                    rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
                }
            }
        }

        DeleteObject(hbm as *mut core::ffi::c_void);
        DeleteDC(hdc_mem);
        ReleaseDC(ptr::null_mut(), hdc_screen);

        if rgba.is_empty() {
            None
        } else {
            Some((w as usize, hh as usize, rgba))
        }
    }
}
