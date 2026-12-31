#![allow(dead_code)]

use i_slint_backend_winit::WinitWindowAccessor;
use slint::ComponentHandle;
use slint::Window;
use std::mem::size_of;
use std::sync::{Arc, Mutex};
use tracing::warn;
use ::windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use ::windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use ::windows::Win32::UI::HiDpi::GetDpiForWindow;
use ::windows::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TRACKMOUSEEVENT_FLAGS, TrackMouseEvent,
};
use ::windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use ::windows::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, HTCLIENT, HTCLOSE, HTMAXBUTTON, HTMINBUTTON, IsZoomed, NCCALCSIZE_PARAMS,
    SIZE_MAXIMIZED, SIZE_MINIMIZED, SIZE_RESTORED, SetWindowPos,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WA_INACTIVE, WM_ACTIVATE,
    WM_CANCELMODE, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCACTIVATE, WM_NCCALCSIZE, WM_NCDESTROY, WM_NCHITTEST,
    WM_NCLBUTTONDOWN, WM_NCLBUTTONUP, WM_NCMOUSELEAVE, WM_NCMOUSEMOVE, WM_SHOWWINDOW, WM_SIZE,
};

static SHOW_RESTORE_HOOK: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// 注册「窗口即将显示或从最小化还原」钩子（在主线程同步执行，先于窗口恢复后的第一帧绘制）。
/// 用于隐藏/最小化期间释放贴图缓存后，在画面真正画出来之前把贴图同步补齐，避免恢复瞬间闪空白。
pub fn set_show_restore_hook(f: fn()) {
    let _ = SHOW_RESTORE_HOOK.set(f);
}

/// 自定义非客户区命中码：标题栏「收进系统托盘」按钮（避开系统保留 HT 常量 0~21）
pub const HTTRAYBUTTON: usize = 100;

/// 标题栏度量尺寸配置（逻辑像素单位，会自动随 DPI 缩放）
#[derive(Debug, Clone)]
pub struct TitlebarMetrics {
    pub titlebar_height: f32,
    pub close_width: f32,
    pub maximize_width: f32,
    pub minimize_width: f32,
    pub tray_width: f32,
    pub show_minimize: bool,
    pub show_maximize: bool,
    pub show_close: bool,
    pub show_tray: bool,
}

impl Default for TitlebarMetrics {
    fn default() -> Self {
        Self {
            titlebar_height: 32.0,
            close_width: 46.0,
            maximize_width: 46.0,
            minimize_width: 46.0,
            tray_width: 44.0,
            show_minimize: true,
            show_maximize: true,
            show_close: true,
            show_tray: false,
        }
    }
}

/// 标题栏适配器接口：连接 Win32 消息与特定 Slint 窗口的 UI 状态
pub trait TitlebarAdapter<T: ComponentHandle>: Send + Sync + 'static {
    /// 获取当前窗口的标题栏几何尺寸与按钮可见性
    fn metrics(&self, component: &T) -> TitlebarMetrics;

    /// 窗口激活状态改变（聚焦/失焦）
    fn set_active(&self, component: &T, is_active: bool) {
        let _ = (component, is_active);
    }

    /// 按钮悬停状态更新 (min, max, close)
    fn set_hover(&self, component: &T, min: bool, max: bool, close: bool) {
        let _ = (component, min, max, close);
    }

    /// 按钮按下状态更新 (min, max, close)
    fn set_pressed(&self, component: &T, min: bool, max: bool, close: bool) {
        let _ = (component, min, max, close);
    }

    /// 托盘按钮悬停状态更新（默认空实现，保持原有接口兼容）
    fn set_tray_hover(&self, component: &T, hover: bool) {
        let _ = (component, hover);
    }

    /// 托盘按钮按下状态更新
    fn set_tray_pressed(&self, component: &T, pressed: bool) {
        let _ = (component, pressed);
    }

    /// 托盘按钮点击回调
    fn on_tray_clicked(&self, component: &T);

    /// 点击最小化按钮
    fn on_minimize_clicked(&self, component: &T);

    /// 点击最大化/还原按钮
    fn on_maximize_clicked(&self, component: &T);

    /// 点击关闭按钮
    fn on_close_clicked(&self, component: &T);
}

/// 最大化状态变更回调类型
type MaximizeCallback<T> = Arc<dyn Fn(&T, bool) + Send + Sync + 'static>;

/// 窗口框架内部状态
struct FrameState<T: ComponentHandle + 'static> {
    weak: slint::Weak<T>,
    adapter: Arc<dyn TitlebarAdapter<T>>,
    on_maximized: Mutex<Option<MaximizeCallback<T>>>,
    pressed_hit: Mutex<Option<usize>>,
}

/// 无边框窗口框架，提供窗口控制方法
pub struct WindowFrame<T: ComponentHandle + 'static> {
    state: Arc<FrameState<T>>,
}

impl<T: ComponentHandle + 'static> Clone for WindowFrame<T> {
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
        }
    }
}

impl<T: ComponentHandle + 'static> WindowFrame<T> {
    const SUBCLASS_ID: usize = 1001;

    /// 创建窗口框架实例
    pub fn new(component: &T, adapter: Arc<dyn TitlebarAdapter<T>>) -> Self {
        Self {
            state: Arc::new(FrameState {
                weak: component.as_weak(),
                adapter,
                on_maximized: Mutex::new(None),
                pressed_hit: Mutex::new(None),
            }),
        }
    }

    /// 设置最大化状态变更的回调函数
    pub fn on_maximized_changed<F>(&self, callback: F)
    where
        F: Fn(&T, bool) + Send + Sync + 'static,
    {
        let mut guard = self.state.on_maximized.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(Arc::new(callback));
    }

    /// 在持有窗口实例的情况下执行闭包
    fn with_window<R>(&self, f: impl FnOnce(&Window) -> R) -> Option<R> {
        self.state.weak.upgrade().map(|c| f(c.window()))
    }

    /// 设置窗口最大化状态
    pub fn maximize(&self, is_maximized: bool) {
        self.with_window(|w| w.set_maximized(is_maximized));
    }

    /// 切换窗口最大化状态
    pub fn toggle_maximized(&self) {
        self.with_window(|w| w.set_maximized(!w.is_maximized()));
    }

    /// 开始拖拽窗口（调用 winit 的原生拖拽）
    pub fn drag(&self) {
        self.with_winit_window(|window| {
            let _ = window.drag_window();
        });
    }

    /// 在持有 winit 原生窗口的情况下执行闭包
    fn with_winit_window<R>(&self, f: impl FnOnce(&winit::window::Window) -> R) -> Option<R> {
        self.state
            .weak
            .upgrade()
            .and_then(|c| c.window().with_winit_window(|w| f(w)))
    }

    /// 使用主窗口 HWND 安装无边框子类化与阴影扩展（由 `app.rs::setup_native_window` 在拿到真实主窗口句柄后调用）
    /// Install borderless subclassing and shadow extension on the main window HWND.
    pub fn apply_to_hwnd(&self, hwnd: HWND) {
        // 无边框窗口阴影修复（所有 Windows 版本均需，否则 DWM 不渲染阴影）
        // Undecorated window shadow fix (required on all Windows versions, otherwise DWM won't render shadow)
        // 必须使用此技巧，否则 Win11 上垂直最大化（贴靠顶部）会导致阴影效果消失
        // Required: without this trick, vertical maximization (snap to top) on Win11 causes shadow to disappear
        {
            use windows::Win32::Graphics::Dwm::DwmExtendFrameIntoClientArea;
            use windows::Win32::UI::Controls::MARGINS;

            let margins = MARGINS {
                cxLeftWidth: 0,
                cxRightWidth: 0,
                cyTopHeight: 0,
                cyBottomHeight: 1,
            };
            unsafe {
                if let Err(e) = DwmExtendFrameIntoClientArea(hwnd, &margins) {
                    warn!("DwmExtendFrameIntoClientArea failed: {e}");
                }
            }
        }

        // 安装自定义窗口过程（子类化）
        Self::install_custom_frame(hwnd, self.state.clone());

        // 触发 SWP_FRAMECHANGED 通知 DWM
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE,
            );
        }
    }

    /// 安装自定义窗口过程
    fn install_custom_frame(hwnd: HWND, state: Arc<FrameState<T>>) {
        let ref_data = Arc::into_raw(state) as usize;
        unsafe {
            if !SetWindowSubclass(
                hwnd,
                Some(Self::custom_frame_proc),
                Self::SUBCLASS_ID,
                ref_data,
            )
            .as_bool()
            {
                warn!("SetWindowSubclass (custom frame) failed");
                let _ = Arc::from_raw(ref_data as *const FrameState<T>);
            }
        }
    }

    /// 核心 Win32 子类化消息过程
    unsafe extern "system" fn custom_frame_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        uid_subclass: usize,
        ref_data: usize,
    ) -> LRESULT {
        let state_ptr = ref_data as *const FrameState<T>;

        match msg {
            // 窗口激活/失焦
            WM_ACTIVATE => {
                let is_active = (wparam.0 & 0xFFFF) as u16 != WA_INACTIVE as u16;
                if !state_ptr.is_null() {
                    let state = unsafe { &*state_ptr };
                    let weak = state.weak.clone();
                    let adapter = state.adapter.clone();
                    let _ = weak.upgrade_in_event_loop(move |component| {
                        adapter.set_active(&component, is_active);
                        if !is_active {
                            adapter.set_hover(&component, false, false, false);
                            adapter.set_pressed(&component, false, false, false);
                        }
                    });
                }
                unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
            }

            // 非客户区激活
            WM_NCACTIVATE => {
                let composition_enabled = unsafe {
                    windows::Win32::Graphics::Dwm::DwmIsCompositionEnabled()
                };
                if composition_enabled.map(|b| b.as_bool()).unwrap_or(false) {
                    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
                } else {
                    LRESULT(1)
                }
            }

            // 窗口大小变更检测（最大化/还原）
            WM_SIZE => {
                let size_type = wparam.0 as u32;
                let is_maximized = match size_type {
                    SIZE_MAXIMIZED => Some(true),
                    SIZE_RESTORED => Some(false),
                    _ => None,
                };

                if let Some(is_max) = is_maximized
                    && !state_ptr.is_null()
                {
                    let state = unsafe { &*state_ptr };
                    let callback = state.on_maximized.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    let weak = state.weak.clone();
                    let _ = weak.upgrade_in_event_loop(move |component| {
                        if let Some(cb) = callback {
                            cb(&component, is_max);
                        }
                    });
                }
                if size_type != SIZE_MINIMIZED
                    && let Some(hook) = SHOW_RESTORE_HOOK.get()
                {
                    hook();
                }
                unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
            }

            WM_SHOWWINDOW => {
                if wparam.0 != 0
                    && let Some(hook) = SHOW_RESTORE_HOOK.get()
                {
                    hook();
                }
                unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
            }

            // 窗口销毁时注销并释放 Arc
            WM_NCDESTROY => {
                unsafe {
                    let result = DefSubclassProc(hwnd, msg, wparam, lparam);
                    let _ = RemoveWindowSubclass(hwnd, Some(Self::custom_frame_proc), uid_subclass);
                    if !state_ptr.is_null() {
                        let _ = Arc::from_raw(state_ptr);
                    }
                    result
                }
            }

            // 非客户区大小计算（最大化时排除任务栏）
            WM_NCCALCSIZE if wparam.0 != 0 => {
                if unsafe { IsZoomed(hwnd) }.as_bool() {
                    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
                    let mut monitor_info = MONITORINFO {
                        cbSize: size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    if unsafe { GetMonitorInfoW(monitor, &mut monitor_info) }.as_bool() {
                        let params = unsafe { &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS) };
                        params.rgrc[0] = monitor_info.rcWork;
                    }
                }
                LRESULT(0)
            }

            // 非客户区命中测试（标题栏按钮与边缘拉伸）
            WM_NCHITTEST => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;

                let mut rect = RECT::default();
                if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
                    return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
                }

                let is_zoomed = unsafe { IsZoomed(hwnd) }.as_bool();
                if is_zoomed {
                    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
                    let mut monitor_info = MONITORINFO {
                        cbSize: size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    if unsafe { GetMonitorInfoW(monitor, &mut monitor_info) }.as_bool() {
                        rect = monitor_info.rcWork;
                    }
                }

                // 1. 优先判定标题栏控制按钮（使 Win11 Snap Layouts 贴靠布局生效）
                if !state_ptr.is_null() {
                    let state = unsafe { &*state_ptr };
                    if let Some(component) = state.weak.upgrade() {
                        let metrics = state.adapter.metrics(&component);
                        let dpi = unsafe { GetDpiForWindow(hwnd) };
                        let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };

                        let title_h = (metrics.titlebar_height * scale) as i32;
                        let close_w = (metrics.close_width * scale) as i32;
                        let max_w = (metrics.maximize_width * scale) as i32;
                        let min_w = (metrics.minimize_width * scale) as i32;

                        let btn_top = rect.top;
                        let btn_bottom = rect.top + title_h;

                        if y >= btn_top && y < btn_bottom {
                            // 关闭按钮
                            if metrics.show_close {
                                let close_left = rect.right - close_w;
                                if x >= close_left && x < rect.right {
                                    return LRESULT(HTCLOSE as isize);
                                }
                            }

                            let effective_close_w = if metrics.show_close { close_w } else { 0 };

                            // 最大化按钮
                            if metrics.show_maximize {
                                let max_right = rect.right - effective_close_w;
                                let max_left = max_right - max_w;
                                if x >= max_left && x < max_right {
                                    return LRESULT(HTMAXBUTTON as isize);
                                }
                            }

                            let effective_max_w = if metrics.show_maximize { max_w } else { 0 };

                            // 最小化按钮
                            if metrics.show_minimize {
                                let min_right = rect.right - effective_close_w - effective_max_w;
                                let min_left = min_right - min_w;
                                if x >= min_left && x < min_right {
                                    return LRESULT(HTMINBUTTON as isize);
                                }
                            }

                            // 收进系统托盘按钮（位于最小化按钮左侧）
                            if metrics.show_tray {
                                let tray_w = (metrics.tray_width * scale) as i32;
                                let effective_min_w = if metrics.show_minimize { min_w } else { 0 };
                                let tray_right = rect.right - effective_close_w - effective_max_w - effective_min_w;
                                let tray_left = tray_right - tray_w;
                                if x >= tray_left && x < tray_right {
                                    return LRESULT(HTTRAYBUTTON as isize);
                                }
                            }
                        }
                    }
                }

                // 2. 固定尺寸窗口（min-width == max-width）：不返回边缘拉伸命中码，
                //    避免鼠标贴到窗口边缘显示拉伸光标却拖不动窗口。

                // 3. 客户区
                LRESULT(HTCLIENT as isize)
            }

            // 非客户区鼠标移动
            WM_NCMOUSEMOVE => {
                if !state_ptr.is_null() {
                    let state = unsafe { &*state_ptr };
                    let hit = wparam.0;
                    let pressed = *state
                        .pressed_hit
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());

                    let weak = state.weak.clone();
                    let adapter = state.adapter.clone();
                    let _ = weak.upgrade_in_event_loop(move |component| {
                        if let Some(pressed_code) = pressed {
                            adapter.set_tray_pressed(&component, false);
                            adapter.set_tray_hover(&component, false);
                            if hit == pressed_code {
                                let is_min = pressed_code == HTMINBUTTON as usize;
                                let is_max = pressed_code == HTMAXBUTTON as usize;
                                let is_close = pressed_code == HTCLOSE as usize;
                                adapter.set_pressed(&component, is_min, is_max, is_close);
                                adapter.set_hover(&component, false, false, false);
                                adapter.set_tray_pressed(&component, pressed_code == HTTRAYBUTTON);
                            } else {
                                adapter.set_pressed(&component, false, false, false);
                                adapter.set_hover(&component, false, false, false);
                            }
                        } else {
                            let is_min = hit == HTMINBUTTON as usize;
                            let is_max = hit == HTMAXBUTTON as usize;
                            let is_close = hit == HTCLOSE as usize;
                            let is_tray = hit == HTTRAYBUTTON;
                            adapter.set_hover(&component, is_min, is_max, is_close);
                            adapter.set_pressed(&component, false, false, false);
                            adapter.set_tray_hover(&component, is_tray);
                            adapter.set_tray_pressed(&component, false);
                        }
                    });
                }

                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TRACKMOUSEEVENT_FLAGS(TME_NONCLIENT.0 | TME_LEAVE.0),
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                unsafe { let _ = TrackMouseEvent(&mut tme); }

                unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
            }

            // 鼠标离开非客户区
            WM_NCMOUSELEAVE | WM_MOUSEMOVE => {
                if !state_ptr.is_null() {
                    let state = unsafe { &*state_ptr };
                    let weak = state.weak.clone();
                    let adapter = state.adapter.clone();
                    let _ = weak.upgrade_in_event_loop(move |component| {
                        adapter.set_hover(&component, false, false, false);
                        adapter.set_pressed(&component, false, false, false);
                        adapter.set_tray_hover(&component, false);
                        adapter.set_tray_pressed(&component, false);
                    });
                }
                unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
            }

            // 标题栏按钮按下
            WM_NCLBUTTONDOWN
                if wparam.0 == HTMINBUTTON as usize
                    || wparam.0 == HTMAXBUTTON as usize
                    || wparam.0 == HTCLOSE as usize
                    || wparam.0 == HTTRAYBUTTON =>
            {
                if !state_ptr.is_null() {
                    let state = unsafe { &*state_ptr };
                    let hit = wparam.0;
                    *state.pressed_hit.lock().unwrap_or_else(|e| e.into_inner()) = Some(hit);

                    let weak = state.weak.clone();
                    let adapter = state.adapter.clone();
                    let _ = weak.upgrade_in_event_loop(move |component| {
                        adapter.set_pressed(
                            &component,
                            hit == HTMINBUTTON as usize,
                            hit == HTMAXBUTTON as usize,
                            hit == HTCLOSE as usize,
                        );
                        adapter.set_hover(&component, false, false, false);
                        adapter.set_tray_pressed(&component, hit == HTTRAYBUTTON);
                        adapter.set_tray_hover(&component, false);
                    });
                }
                LRESULT(0)
            }

            // 标题栏按钮释放（仅非客户区抬起携带 HT 命中码，才可判定为按钮点击）
            WM_NCLBUTTONUP => {
                let hit = wparam.0;
                if !state_ptr.is_null() {
                    let state = unsafe { &*state_ptr };
                    let pressed = state.pressed_hit.lock().unwrap_or_else(|e| e.into_inner()).take();

                    let weak = state.weak.clone();
                    let adapter = state.adapter.clone();

                    let _ = weak.upgrade_in_event_loop(move |component| {
                        adapter.set_pressed(&component, false, false, false);
                        adapter.set_tray_pressed(&component, false);
                        adapter.set_hover(
                            &component,
                            hit == HTMINBUTTON as usize,
                            hit == HTMAXBUTTON as usize,
                            hit == HTCLOSE as usize,
                        );
                        adapter.set_tray_hover(&component, hit == HTTRAYBUTTON);

                        if let Some(pressed_hit) = pressed
                            && pressed_hit == hit
                        {
                            match hit {
                                x if x == HTMINBUTTON as usize => adapter.on_minimize_clicked(&component),
                                x if x == HTMAXBUTTON as usize => adapter.on_maximize_clicked(&component),
                                x if x == HTCLOSE as usize => adapter.on_close_clicked(&component),
                                x if x == HTTRAYBUTTON => adapter.on_tray_clicked(&component),
                                _ => {}
                            }
                        }
                    });
                }

                let is_ctrl_button = hit == HTMINBUTTON as usize
                    || hit == HTMAXBUTTON as usize
                    || hit == HTCLOSE as usize
                    || hit == HTTRAYBUTTON;
                if is_ctrl_button {
                    LRESULT(0)
                } else {
                    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
                }
            }

            // 客户区按键（WPARAM 是 MK_* 键状态位而非命中码）：只清掉标题栏按钮的按下记录，不触发点击
            WM_LBUTTONDOWN | WM_LBUTTONUP => {
                if !state_ptr.is_null() {
                    let state = unsafe { &*state_ptr };
                    *state.pressed_hit.lock().unwrap_or_else(|e| e.into_inner()) = None;
                }
                unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
            }

            // 取消模式
            WM_CANCELMODE => {
                if !state_ptr.is_null() {
                    let state = unsafe { &*state_ptr };
                    *state.pressed_hit.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    let weak = state.weak.clone();
                    let adapter = state.adapter.clone();
                    let _ = weak.upgrade_in_event_loop(move |component| {
                        adapter.set_hover(&component, false, false, false);
                        adapter.set_pressed(&component, false, false, false);
                        adapter.set_tray_hover(&component, false);
                        adapter.set_tray_pressed(&component, false);
                    });
                }
                unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
            }

            _ => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
        }
    }
}
