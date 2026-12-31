//! 视觉特效模块：无边框窗口视觉标记初始化（窗口固定完全不透明，无 DWM 背景模糊通路）
//! Visual effects module: marks window backdrop state; the window itself is always opaque.

use slint::ComponentHandle;

/// 在 Windows 11 上设置窗口视觉背景标记（`is-backdrop-active`）。
pub fn apply_mica_effect<T: ComponentHandle + 'static>(
    component: &T,
    on_mica_active: impl FnOnce(&T),
) {
    #[cfg(target_os = "windows")]
    {
        if crate::sys_info::is_win11() {
            on_mica_active(component);
        }
    }
}