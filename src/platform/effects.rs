//! 视觉特效模块：配置 Slint 窗口背景透明度与 DWM Mica/Acrylic 联动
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

/// 整窗不透明度（40..100%）：Win32 分层窗口 LWA_ALPHA，Win10/Win11 均稳定。
/// 100% 时摘掉 WS_EX_LAYERED，回到普通窗口（零合成开销、避免分层窗口的 DWM 怪癖）。
/// Window-wide opacity via layered window alpha; removes WS_EX_LAYERED at 100%.
pub fn set_window_opacity(hwnd: isize, percent: u32) {
    #[cfg(target_os = "windows")]
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetWindowLongPtrW, SetLayeredWindowAttributes, SetWindowLongPtrW, GWL_EXSTYLE,
            LWA_ALPHA, WS_EX_LAYERED,
        };
        if hwnd == 0 {
            return;
        }
        let h = hwnd as windows_sys::Win32::Foundation::HWND;
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
        let layered = (ex as u32) & WS_EX_LAYERED != 0;
        if percent >= 100 {
            if layered {
                SetWindowLongPtrW(h, GWL_EXSTYLE, ex & !(WS_EX_LAYERED as isize));
            }
            return;
        }
        if !layered {
            SetWindowLongPtrW(h, GWL_EXSTYLE, ex | WS_EX_LAYERED as isize);
        }
        let alpha = (percent.clamp(40, 100) * 255 / 100) as u8;
        SetLayeredWindowAttributes(h, 0, alpha, LWA_ALPHA);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (hwnd, percent);
    }
}
