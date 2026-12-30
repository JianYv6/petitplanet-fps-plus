//! UI 主逻辑：窗口装配（模板平台层）、高分屏缩放、流动彩光、托盘、引擎桥接。

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, SharedString, Timer, TimerMode};

use crate::config::{self, Config};
use crate::engine::process::LaunchOutcome;
use crate::engine::{self, Command, Method, State, Status, FPS_MAX, FPS_MIN};
use crate::glass::{self, Background, Hover};
use crate::lens_glass;
use crate::platform::{
    self, CornerPreference, TitlebarButtons, WindowAttributes, WindowFrame,
};

use crate::{AppWindow, Theme, WindowControls};

/// 设计尺寸（逻辑像素，未缩放）
const BASE_W: f32 = 900.0;
const BASE_H: f32 = 560.0;

/// 界面刷新上限：30fps（每帧 33ms）。
/// 流光动画本身按 dt 推进，降帧只减少采样密度，不改变漂移速度。
const FRAME_MS: u64 = 33;

/// 液态玻璃渲染状态：背景参数镜像 + 卡片 hover 弹簧 + 数字滚动/横震相位。
/// 折射 tile 随 30fps 流光 tick 重算；滚动/横震由 16ms 小定时器驱动（约 60fps），
/// 只在动效活跃时运行，结束即停。
/// 原版 Jelly 弹簧（jelly-physics.js）：h ≤ 1/180s 子步半隐式欧拉积分
#[derive(Clone, Copy, Debug)]
struct LensSpring {
    value: f32,
    velocity: f32,
    target: f32,
}
impl LensSpring {
    fn new(v: f32) -> Self { Self { value: v, velocity: 0.0, target: v } }
    fn step(&mut self, dt: f32, stiffness: f32, damping: f32) {
        let mut remaining = dt.clamp(0.0, 0.08);
        while remaining > 1e-6 {
            let h = remaining.min(1.0 / 180.0);
            self.velocity += ((self.target - self.value) * stiffness - self.velocity * damping) * h;
            self.value += self.velocity * h;
            remaining -= h;
        }
        if self.velocity.abs() < 0.025 && (self.target - self.value).abs() < 0.005 {
            self.value = self.target;
            self.velocity = 0.0;
        }
    }
    fn snap(&mut self, v: f32) { self.value = v; self.target = v; self.velocity = 0.0; }
    fn moving(&self) -> bool { self.velocity.abs() > 0.025 || (self.target - self.value).abs() > 0.005 }
}

/// 浮动导航玻璃滑块的弹簧运动学（移植 Lens jelly.js segment 模式参数：elasticity=0.70）
struct DockMotion {
    x: LensSpring,
    stretch: LensSpring,
    bend: LensSpring,
    press: LensSpring,
    press_target: f32,
    flow_t: f32,
    flow_active: bool,
    last_target: i32,
}

impl DockMotion {
    fn new() -> Self {
        Self {
            x: LensSpring::new(54.2),
            stretch: LensSpring::new(0.0),
            bend: LensSpring::new(0.0),
            press: LensSpring::new(0.0),
            press_target: 0.0,
            flow_t: -1.0,
            flow_active: false,
            last_target: -1,
        }
    }

    /// 最近预设槽位的滑块中心 x（相对 dock 外框左边缘，原版 offsetLeft 对齐）
    fn slot_center(fps: i32) -> f32 {
        const PRESETS: [i32; 5] = [60, 120, 144, 165, 240];
        let mut best = 0usize;
        for (i, &v) in PRESETS.iter().enumerate() {
            if (fps - v).abs() < (fps - PRESETS[best]).abs() { best = i; }
        }
        4.0 + best as f32 * 100.4 + glass::DOCK_THUMB_W * 0.5
    }

    fn step(&mut self, dt: f32) -> bool {
        let held = self.press_target > 0.5;
        self.press.target = self.press_target;
        self.x.step(dt, 260.0, if held { 22.0 } else { 17.0 });
        self.press.step(dt, 310.0, 18.0);
        let speed = self.x.velocity.abs();
        self.stretch.target = (speed / 2400.0).min(0.25) * 0.70;
        self.stretch.step(dt, 230.0, 15.0);
        self.bend.target = ((self.x.target - self.x.value) * 0.12).clamp(-11.0, 11.0) * 0.70;
        self.bend.step(dt, 190.0, 14.0);
        if self.flow_active {
            self.flow_t += dt / 1.1; // tokens.optics.flowDuration = 1100ms
            if self.flow_t >= 1.0 {
                self.flow_t = -1.0;
                self.flow_active = false;
            }
        }
        self.x.moving() || self.press.moving() || self.stretch.moving() || self.bend.moving() || self.flow_active
    }

    fn render_tile(&self, ctx: &glass::SceneField, dark: bool) -> slint::Image {
        // jellyMatrix(stretch, angle=0, lift)：沿运动方向拉伸，垂直方向保面积压缩
        let along = 1.0 + self.stretch.value.clamp(-0.20, 0.34);
        let across = 1.0 / along;
        let lift = 1.0 + self.press.value * 0.70 * 0.035;
        let cur_w = glass::DOCK_THUMB_W * along * lift;
        let cur_h = glass::DOCK_THUMB_H * across * lift;
        let energy = self.stretch.value.abs() + self.bend.value.abs() * 0.015;
        lens_glass::render_dock_thumb(
            ctx,
            dark,
            (glass::DOCK.x, glass::DOCK.y),
            (glass::DOCK.w, glass::DOCK.h),
            (self.x.value, glass::DOCK.h * 0.5),
            cur_w,
            cur_h,
            lens_glass::LensStyle::dock_thumb(23.0),
            glass::DOCK_THUMB_MARGIN,
            self.bend.value,
            self.press.value.clamp(0.0, 1.16),
            energy,
            0.0,
            if self.flow_active { self.flow_t } else { -1.0 },
        )
    }
}

struct GlassState {
    bg: Background,
    static_dark: Option<bool>,
    hover: f32,
    hover_v: f32,
    hover_target: f32,
    press: f32,
    press_v: f32,
    press_target: f32,
    mx: f32,
    my: f32,
    mx_target: f32,
    my_target: f32,
    frame_idx: u64,
    last_bg_alpha: f32,
    prev_modal_open: bool,
    dock: DockMotion,
    dock_prev_moving: bool,
    band_t: f32,
    last_scene: Option<Rc<glass::SceneField>>,
    roll_t: f32,
    roll_active: bool,
    shake_t: f32,
    shake_active: bool,
    error_clear_at: Option<Instant>,
}

impl GlassState {
    fn new(dark: bool) -> Self {
        Self {
            bg: Background::new(dark),
            static_dark: None,
            hover: 0.0,
            hover_v: 0.0,
            hover_target: 0.0,
            press: 0.0,
            press_v: 0.0,
            press_target: 0.0,
            mx: -999.0,
            my: -999.0,
            mx_target: -999.0,
            my_target: -999.0,
            frame_idx: 0,
            last_bg_alpha: -1.0,
            prev_modal_open: false,
            dock: DockMotion::new(),
            dock_prev_moving: false,
            band_t: 0.0,
            last_scene: None,
            roll_t: 1.0,
            roll_active: false,
            shake_t: 1.0,
            shake_active: false,
            error_clear_at: None,
        }
    }
}

/// 阻尼弹簧积分（Qyin 模型：a = ω²(target - x) - 2ζω·v，子步长 ≤ 1/240s 保证任意帧率下稳定收敛）
fn spring_step(x: &mut f32, v: &mut f32, target: f32, omega: f32, zeta: f32, dt: f32) {
    let mut remaining = dt.clamp(0.0, 0.1);
    let h_max = 1.0 / 240.0;
    while remaining > 1e-6 {
        let h = remaining.min(h_max);
        let a = omega * omega * (target - *x) - 2.0 * zeta * omega * *v;
        *v += a * h;
        *x += *v * h;
        remaining -= h;
    }
}

/// 把四团柔光的当前位置/色相写进 Slint（与流光 tick 共用）
fn push_glow_props(ui: &AppWindow, out: &[(f32, f32, f32, f32); 4]) {
    let dark = ui.global::<Theme>().get_dark();
    let ga = if dark { 0.34 } else { 0.92 };
    let ca = (ga * 255.0) as u8;
    ui.set_g1t(aurora_color(out[0].0, ca));
    ui.set_g2t(aurora_color(out[1].0, ca));
    ui.set_g4t(aurora_color(out[3].0, ca));
    ui.set_g1x(out[0].0);
    ui.set_g1y(out[0].1);
    ui.set_g1s(out[0].2);
    ui.set_g1a(out[0].3);
    ui.set_g2x(out[1].0);
    ui.set_g2y(out[1].1);
    ui.set_g2s(out[1].2);
    ui.set_g2a(out[1].3);
    ui.set_g3x(out[2].0);
    ui.set_g3y(out[2].1);
    ui.set_g3s(out[2].2);
    ui.set_g3a(out[2].3);
    ui.set_g4x(out[3].0);
    ui.set_g4y(out[3].1);
    ui.set_g4s(out[3].2);
    ui.set_g4a(out[3].3);
}

/// 镜像背景参数 → 平滑 hover → CPU 折射渲染 → 推送 tile。
/// 实色 tile（选中块/主按钮）不依赖背景位置，仅主题切换时重算。
fn sync_glass(ui: &AppWindow, st: &mut GlassState, out: &[(f32, f32, f32, f32); 4], dt: f32, fx: &Timer) {
    let dark = ui.global::<Theme>().get_dark();
    st.bg.dark = dark;
    let bg_alpha = ui.get_window_opacity().clamp(0, 100) as f32 / 100.0;
    st.bg.bg_alpha = bg_alpha;
    let ca = if dark { 0.34 } else { 0.92 };
    for i in 0..4 {
        let (x, y, s, a) = out[i];
        let g = &mut st.bg.glows[i];
        g.cx = x;
        g.cy = y;
        g.scale = s;
        g.alpha = a;
        if i == 2 {
            g.rgb = (255.0, 255.0, 255.0);
            g.tint_a = if dark { 0.10 } else { 0.52 };
        } else {
            let c = aurora_color(x, (ca * 255.0) as u8);
            g.rgb = (c.red() as f32, c.green() as f32, c.blue() as f32);
            g.tint_a = ca;
        }
    }

    // hover / press 使用物理弹簧（阻尼比 0.78 接近 Qyin 默认手感，无多余抖动）
    spring_step(&mut st.hover, &mut st.hover_v, st.hover_target, 24.0, 0.78, dt);
    spring_step(&mut st.press, &mut st.press_v, st.press_target, 28.0, 0.78, dt);
    if st.hover_target > 0.5 && st.mx < -100.0 && st.mx_target >= 0.0 {
        st.mx = st.mx_target;
        st.my = st.my_target;
    }
    let k = 1.0 - (-dt / 0.055).exp();
    st.mx += (st.mx_target - st.mx) * k;
    st.my += (st.my_target - st.my) * k;

    // 斜向流光色带缓慢漂移（Slint 绘制与玻璃折射共享 st.bg.bands 同一位置，像素级对齐）
    st.band_t += dt;
    let bt = st.band_t;
    let bands = [
        (135.0 + (bt * 0.42).sin() * 24.0, 185.0 + (bt * 0.33).cos() * 16.0),
        (370.0 + (bt * 0.36 + 1.3).sin() * 28.0, 275.0 + (bt * 0.41 + 0.6).sin() * 20.0),
        (625.0 + (bt * 0.30 + 2.2).sin() * 26.0, 250.0 + (bt * 0.38 + 1.9).cos() * 18.0),
        (815.0 + (bt * 0.34 + 0.8).sin() * 22.0, 160.0 + (bt * 0.37 + 1.2).cos() * 16.0),
    ];
    st.bg.bands = bands;
    ui.set_b1x(bands[0].0); ui.set_b1y(bands[0].1);
    ui.set_b2x(bands[1].0); ui.set_b2y(bands[1].1);
    ui.set_b3x(bands[2].0); ui.set_b3y(bands[2].1);
    ui.set_b4x(bands[3].0); ui.set_b4y(bands[3].1);

    // 浮动滑块目标槽位同步（点击预设 / 自定义滑块 / 外部改 target 均走这里驱动弹簧与流光扫边）
    let target_now = ui.get_target();
    if st.dock.last_target < 0 {
        st.dock.last_target = target_now;
        st.dock.x.snap(DockMotion::slot_center(target_now));
    } else if st.dock.last_target != target_now {
        st.dock.last_target = target_now;
        st.dock.x.target = DockMotion::slot_center(target_now);
        st.dock.flow_t = 0.0;
        st.dock.flow_active = true;
        fx.restart();
    }

    let ctx = Rc::new(glass::SceneField::build(&st.bg));
    st.last_scene = Some(Rc::clone(&ctx));

    // 静态实色 tile 与 hover 预设 tile 只在主题切换时重算（原先每帧重算 5 张 chip_hover 纯属浪费）
    let dark_changed = st.static_dark != Some(dark);
    if dark_changed {
        let s = glass::render_static(&ctx);
        ui.set_apply_hover_tile(s.apply_hover);
        ui.set_launch_hover_tile(s.launch_hover);
        ui.set_main_tile(s.main);
        ui.set_main_hover_tile(s.main_hover);
        ui.set_main_run_tile(s.main_run);
        ui.set_main_run_hover_tile(s.main_run_hover);
        ui.set_settings_hover_tile(s.settings_hover);
        st.static_dark = Some(dark);
    }

    let settings_open = ui.get_settings_open();
    let modal_changed = settings_open != st.prev_modal_open;
    st.prev_modal_open = settings_open;
    let bg_alpha_changed = (st.last_bg_alpha - bg_alpha).abs() > 0.0001;

    // 弹窗打开时背景卡片被遮罩盖住，跳过大卡片/chips 重绘省 CPU，集中算弹窗液态玻璃
    if settings_open {
        // 折射底图为真实主界面静态快照，弹窗玻璃只需在刚打开、调背景透明度或切主题时重算，避免空耗 CPU
        if bg_alpha_changed || dark_changed || modal_changed {
            let modal_ctx = glass::SceneField::build_modal(&st.bg);
            ui.set_modal_glass_tile(lens_glass::render_modal_card(
                &modal_ctx,
                dark,
                glass::MODAL,
                lens_glass::LensStyle::panel(34.0),
                glass::MODAL_LENS_MARGIN,
            ));
            let (_chips, input, apply, launch, settings) = glass::render_chips_and_controls(&ctx);
            ui.set_dock_thumb_tile(st.dock.render_tile(&ctx, dark));
            ui.set_input_tile(input);
            ui.set_apply_tile(apply);
            ui.set_launch_tile(launch);
            ui.set_settings_tile(settings);
            st.last_bg_alpha = bg_alpha;
        }
        st.frame_idx = st.frame_idx.wrapping_add(1);
        return;
    }

    // 大卡片每帧更新（鼠标局部光源/凸透镜/按压厚度实时跟随）
    let card_hover = Hover { amount: st.hover, mx: st.mx, my: st.my, press: st.press };
    ui.set_card_tile(lens_glass::render_card(
        &ctx,
        dark,
        glass::CARD,
        lens_glass::LensStyle::panel(34.0),
        glass::CARD_LENS_MARGIN,
        card_hover,
        st.hover,
    ));

    // 其余玻璃 tile 与静止滑块分频刷新（跟随斜色带流动更新折射底图）；背景透明度或主题变化当帧立即刷新。
    if st.frame_idx % 3 == 0 || bg_alpha_changed || dark_changed || modal_changed {
        let (_chips, input, apply, launch, settings) = glass::render_chips_and_controls(&ctx);
        if !st.dock_prev_moving {
            ui.set_dock_thumb_tile(st.dock.render_tile(&ctx, dark));
        }
        ui.set_input_tile(input);
        ui.set_apply_tile(apply);
        ui.set_launch_tile(launch);
        ui.set_settings_tile(settings);
        st.last_bg_alpha = bg_alpha;
    }
    st.frame_idx = st.frame_idx.wrapping_add(1);
}

/// 目标帧率变更 + 数字滚轮动效（200ms 旧数上滑/新数下滑）
fn set_target_rolled(
    ui: &AppWindow,
    gs: &Rc<RefCell<GlassState>>,
    fx: &Rc<Timer>,
    v: u32,
) {
    let old = ui.get_target();
    if old != v as i32 {
        {
            let mut st = gs.borrow_mut();
            st.roll_t = 0.0;
            st.roll_active = true;
        }
        ui.set_roll_old(SharedString::from(old.to_string()));
        ui.set_roll_p(0.0);
        fx.restart();
    }
    ui.set_target(v as i32);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LaunchSource {
    Auto,
    MainUi,
    Tray,
}

#[derive(Clone)]
struct AppContext {
    cfg_cell: Rc<RefCell<Config>>,
    cmd_tx: mpsc::Sender<Command>,
    launch_tx: mpsc::Sender<(LaunchSource, Result<LaunchOutcome, String>)>,
    launching: Rc<Cell<bool>>,
    launch_note_cell: Rc<RefCell<Option<String>>>,
    tray_ref: Rc<Option<crate::tray::TrayHandle>>,
    hwnd_cell: Arc<AtomicIsize>,
    window_shown: Rc<Cell<bool>>,
    frame: WindowFrame<AppWindow>,
    win11: bool,
    anim_pulse: Rc<Timer>,
    anim_glow: Rc<Timer>,
    instance_guard: Rc<platform::SingleInstanceGuard>,
}

pub fn run() {
    let Some(instance_guard) = platform::SingleInstanceGuard::acquire() else {
        return;
    };
    let instance_guard = Rc::new(instance_guard);

    let dark = platform::is_system_dark_mode();
    let win11 = crate::sys_info::is_win11();
    let ui_scale = compute_ui_scale();
    let initial_cfg = config::load();
    let initial_target = initial_cfg.target_fps.clamp(FPS_MIN, FPS_MAX);
    let start_hidden = initial_cfg.auto_start && initial_cfg.auto_minimize;
    // 无感启动模式下启动阶段完全不调用 ui.show()，配合 run_event_loop_until_quit()
    // 做到真正零窗口、零闪烁后台常驻；仅在用户从托盘打开主界面时才首次创建并显示窗口。
    let window_shown = Rc::new(Cell::new(!start_hidden));
    let cfg_cell = Rc::new(RefCell::new(initial_cfg.clone()));

    // CBT Hook：仅在非静默启动时于启动阶段安装，避免无标题的托盘窗口触发误捕获。
    // 静默启动模式下改在 show_window() 首次打开主窗口前即时安装。
    let frame_holder: Arc<Mutex<Option<WindowFrame<AppWindow>>>> = Arc::new(Mutex::new(None));
    let hwnd_cell: Arc<AtomicIsize> = Arc::new(AtomicIsize::new(0));
    let hook = if !start_hidden {
        platform::CbtHookGuard::install(
            Some("PetitPlanet FPS+".to_string()),
            {
                let frame_holder = Arc::clone(&frame_holder);
                let hwnd_cell = Arc::clone(&hwnd_cell);
                move |hwnd: windows_sys::Win32::Foundation::HWND| {
                    hwnd_cell.store(hwnd as isize, Ordering::SeqCst);
                    restore_native_frame(hwnd);
                    window_attributes(dark, win11).apply(hwnd as _);
                    let h = windows::Win32::Foundation::HWND(hwnd);
                    if let Some(frame) = frame_holder.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                        frame.apply_to_hwnd(h);
                    }
                }
            },
        )
    } else {
        Err("deferred for silent start".to_string())
    };
    let hook_ok = if start_hidden { true } else { hook.is_ok() };
    let hook_err = hook.as_ref().err().cloned();
    let _hook_guard = hook.ok();
    log(format!("win11={win11} dark={dark} ui_scale={ui_scale} hook_ok={hook_ok} hook_err={hook_err:?}"));

    // 窗口实例
    let ui = AppWindow::new().expect("create window");
    ui.global::<Theme>().set_dark(dark);
    ui.set_ui_scale(ui_scale);
    ui.set_target(initial_target as i32);
    ui.set_custom_text(SharedString::from(""));
    ui.set_auto_start(initial_cfg.auto_start);
    ui.set_auto_minimize(initial_cfg.auto_minimize);
    ui.set_minimize_on_launch(initial_cfg.minimize_on_launch);
    ui.set_auto_exit(initial_cfg.auto_exit);
    ui.set_game_path(SharedString::from(initial_cfg.game_path.as_str()));
    ui.set_window_opacity(initial_cfg.window_opacity.clamp(0, 100) as i32);

    // ---- 液态玻璃：渲染状态 + 动效小定时器 + 流光初值（首帧即有 tile）----
    let glass_state = Rc::new(RefCell::new(GlassState::new(dark)));
    let anim_fx = Rc::new(Timer::default());
    let mut rng = Lcg::new(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15),
    );
    // 开局四团分别持 0°/45°/90°/135°，之后每重生一团就顺延 45°
    let mut next_dir: u8 = 4;
    let mut glows = [
        Drift::new(0.10, 0.30, 1100.0, 0, &mut rng),
        Drift::new(0.36, 0.62, 960.0, 1, &mut rng),
        Drift::new(0.62, 0.44, 840.0, 2, &mut rng),
        Drift::new(0.86, 0.72, 1040.0, 3, &mut rng),
    ];
    {
        let mut out0 = [(0.0f32, 0.0f32, 1.0f32, 0.0f32); 4];
        for (i, g) in glows.iter().enumerate() {
            out0[i] = g.sample(0.0);
        }
        push_glow_props(&ui, &out0);
        sync_glass(&ui, &mut glass_state.borrow_mut(), &out0, FRAME_MS as f32 / 1000.0, &anim_fx);
    }

    let controls = ui.global::<WindowControls>();
    controls.set_ui_scale(ui_scale);

    // 固定尺寸：只保留最小化 / 关闭
    let buttons = TitlebarButtons {
        show_minimize: true,
        show_maximize: false,
        show_close: true,
        show_tray: true,
    };
    let frame = WindowFrame::new(
        &ui,
        Arc::new(platform::GlobalWindowControlsAdapter::new(buttons)),
    );
    *frame_holder.lock().unwrap_or_else(|e| e.into_inner()) = Some(frame.clone());

    platform::center_component_on_active_monitor(&ui, BASE_W * ui_scale, BASE_H * ui_scale);
    platform::apply_mica_effect(&ui, |a| a.set_is_backdrop_active(true), hook_ok);
    platform::setup_global_window_controls(&ui, frame.clone(), buttons);

    log(format!("before show: backdrop_active={} start_hidden={start_hidden}", ui.get_is_backdrop_active()));
    if start_hidden {
        // 无感启动模式下完全不创建原生窗口，避免任何首帧/任务栏闪烁
        config::log_event("无感启动模式已启用：未创建主窗口，完全后台静默运行");
    } else {
        ui.show().expect("show window");
        log(format!("after show: backdrop_active={} hwnd={}", ui.get_is_backdrop_active(), hwnd_cell.load(Ordering::SeqCst)));

        // Hook 失败时的兜底：直接找到 HWND 补上效果
        if !hook_ok {
            let hwnd = find_own_hwnd();
            hwnd_cell.store(hwnd, Ordering::SeqCst);
            restore_native_frame(hwnd as _);
            window_attributes(dark, win11).apply(hwnd as _);
            let h = windows::Win32::Foundation::HWND(hwnd as *mut std::ffi::c_void);
            frame.apply_to_hwnd(h);
            ui.set_is_backdrop_active(win11);
        }
        // 整窗透明度（分层窗口）：启动即按配置生效
        platform::set_window_opacity(hwnd_cell.load(Ordering::SeqCst), initial_cfg.window_opacity);
    }

    // ---- 引擎通道 ----
    let (cmd_tx, cmd_rx) = mpsc::channel::<Command>();
    let (status_tx, status_rx) = mpsc::channel::<Status>();
    let engine_handle = engine::writer::spawn(cmd_rx, status_tx);
    cmd_tx.send(Command::SetTarget(initial_target)).ok();

    // ---- 托盘 ----
    let tray = crate::tray::create();
    let tray_ref = Rc::new(tray);

    // ---- 动画定时器（呼吸灯 / 流动彩光）----
    // 窗口被原生 SW_HIDE 藏进托盘时，Slint 并不知道窗口已经不可见，
    // 光团照跑会白白烧掉 30fps 的渲染开销（实测约 5% 单核）。
    // 所以最小化时 stop、从托盘叫回来时 restart —— stop 会保留回调，restart 就能续上。
    // Timer 不是 Clone，但它只有一个指针大小、内部靠槽位标识，放 Rc 里共享即可。
    let anim_pulse = Rc::new(Timer::default());
    let anim_glow = Rc::new(Timer::default());

    // ---- 启动游戏通道与状态 ----
    let (launch_tx, launch_rx) = mpsc::channel::<(LaunchSource, Result<LaunchOutcome, String>)>();
    let launch_note_cell: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let launching = Rc::new(Cell::new(false));
    let ctx = AppContext {
        cfg_cell: Rc::clone(&cfg_cell),
        cmd_tx: cmd_tx.clone(),
        launch_tx: launch_tx.clone(),
        launching: Rc::clone(&launching),
        launch_note_cell: Rc::clone(&launch_note_cell),
        tray_ref: Rc::clone(&tray_ref),
        hwnd_cell: Arc::clone(&hwnd_cell),
        window_shown: Rc::clone(&window_shown),
        frame: frame.clone(),
        win11,
        anim_pulse: Rc::clone(&anim_pulse),
        anim_glow: Rc::clone(&anim_glow),
        instance_guard: Rc::clone(&instance_guard),
    };
    if initial_cfg.auto_start {
        trigger_launch_game(LaunchSource::Auto, &ui, &ctx);
    }

    // ---- 关闭：直接退出并恢复原帧率（收进托盘请点标题栏托盘图标或托盘菜单）----
    {
        let cmd_tx = cmd_tx.clone();
        controls.on_close(move || {
            cmd_tx.send(Command::Quit).ok();
            slint::quit_event_loop().ok();
        });
    }
    // Alt+F4 / 系统关闭请求，同样直接退出
    {
        let cmd_tx = cmd_tx.clone();
        ui.on_close_requested(move || {
            cmd_tx.send(Command::Quit).ok();
            slint::quit_event_loop().ok();
        });
    }
    // run_event_loop_until_quit 下确保系统级关闭请求彻底退出进程
    {
        let cmd_tx = cmd_tx.clone();
        ui.window().on_close_requested(move || {
            cmd_tx.send(Command::Quit).ok();
            slint::quit_event_loop().ok();
            slint::CloseRequestResponse::HideWindow
        });
    }

    // ---- 最小化：标准最小化到任务栏并暂停动画 ----
    {
        let ctx = ctx.clone();
        controls.on_minimize(move || {
            minimize_to_taskbar(&ctx);
        });
    }

    // ---- 标题栏托盘图标按钮：收进系统托盘继续后台运行 ----
    {
        let ctx = ctx.clone();
        controls.on_tray(move || {
            hide_to_tray(&ctx);
        });
    }

    // ---- 业务回调 ----
    {
        let cmd_tx = cmd_tx.clone();
        let weak = ui.as_weak();
        ui.on_toggle_run(move || {
            let Some(u) = weak.upgrade() else { return };
            if u.get_running() {
                cmd_tx.send(Command::Stop).ok();
            } else {
                cmd_tx.send(Command::Start).ok();
            }
        });
    }
    {
        let weak = ui.as_weak();
        let ctx = ctx.clone();
        ui.on_launch_game(move || {
            let Some(u) = weak.upgrade() else { return };
            trigger_launch_game(LaunchSource::MainUi, &u, &ctx);
        });
    }
    {
        let cmd_tx = cmd_tx.clone();
        let weak = ui.as_weak();
        let cfg_cell = Rc::clone(&cfg_cell);
        let gs = Rc::clone(&glass_state);
        let fx = Rc::clone(&anim_fx);
        ui.on_preset(move |v| {
            let v = (v as u32).clamp(FPS_MIN, FPS_MAX);
            cmd_tx.send(Command::SetTarget(v)).ok();
            save_target_fps(&cfg_cell, v);
            if let Some(u) = weak.upgrade() {
                set_target_rolled(&u, &gs, &fx, v);
            }
        });
    }
    {
        let cmd_tx = cmd_tx.clone();
        let weak = ui.as_weak();
        let cfg_cell = Rc::clone(&cfg_cell);
        ui.on_slider_changed(move |v| {
            let v = (v.round() as u32).clamp(FPS_MIN, FPS_MAX);
            cmd_tx.send(Command::SetTarget(v)).ok();
            save_target_fps(&cfg_cell, v);
            if let Some(u) = weak.upgrade() {
                u.set_target(v as i32);
            }
        });
    }
    {
        let cmd_tx = cmd_tx.clone();
        let weak = ui.as_weak();
        let cfg_cell = Rc::clone(&cfg_cell);
        let gs = Rc::clone(&glass_state);
        let fx = Rc::clone(&anim_fx);
        ui.on_apply_custom(move |text| {
            let Some(u) = weak.upgrade() else { return };
            // 空白处点击也会走到这里；空输入就当没发生过，别把框里塞上数字
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return;
            }
            match trimmed.parse::<u32>() {
                Ok(v) if (FPS_MIN..=FPS_MAX).contains(&v) => {
                    cmd_tx.send(Command::SetTarget(v)).ok();
                    save_target_fps(&cfg_cell, v);
                    set_target_rolled(&u, &gs, &fx, v);
                    u.set_custom_text(SharedString::from(""));
                    u.set_input_error(false);
                    gs.borrow_mut().error_clear_at = None;
                }
                _ => {
                    // 非法输入：琥珀描边 + ±4px 衰减横震 3 次（320ms）+ 提示 2s 自动消退
                    {
                        let mut st = gs.borrow_mut();
                        st.shake_t = 0.0;
                        st.shake_active = true;
                        st.error_clear_at = Some(Instant::now() + Duration::from_millis(2000));
                    }
                    u.set_input_error(true);
                    fx.restart();
                }
            }
        });
    }

    // ---- 设置面板回调 ----
    {
        let weak = ui.as_weak();
        let cfg_cell = Rc::clone(&cfg_cell);
        ui.on_open_settings(move || {
            let Some(u) = weak.upgrade() else { return };
            open_settings_panel(&u, &cfg_cell, None);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_detect_game_path(move || {
            let Some(u) = weak.upgrade() else { return };
            if let Some(detected) = engine::process::detect_game_path() {
                u.set_game_path(SharedString::from(detected));
                u.set_settings_tip(SharedString::from("已自动检测到游戏路径"));
                u.set_settings_tip_error(false);
            } else {
                u.set_settings_tip(SharedString::from("未自动检测到游戏路径，请点击「浏览」手动选择"));
                u.set_settings_tip_error(true);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let hwnd_cell = Arc::clone(&hwnd_cell);
        ui.on_browse_game_path(move || {
            let Some(u) = weak.upgrade() else { return };
            let hwnd = hwnd_cell.load(Ordering::SeqCst);
            if let Some(path) = pick_game_exe(hwnd) {
                u.set_game_path(SharedString::from(path));
                u.set_settings_tip(SharedString::from(""));
                u.set_settings_tip_error(false);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let cfg_cell = Rc::clone(&cfg_cell);
        ui.on_save_settings(move |auto_start, auto_minimize, minimize_on_launch, auto_exit, game_path| {
            let Some(u) = weak.upgrade() else { return };
            let cleaned_path = game_path.trim().trim_matches('"').to_string();
            if auto_start && cleaned_path.is_empty() {
                u.set_settings_tip(SharedString::from("开启自动启动前请先设置游戏路径"));
                u.set_settings_tip_error(true);
                return;
            }
            if auto_start && !std::path::Path::new(&cleaned_path).is_file() {
                u.set_settings_tip(SharedString::from("警告：当前路径未找到文件，保存后请确认路径正确"));
                u.set_settings_tip_error(true);
            } else {
                u.set_settings_tip(SharedString::from("设置已保存"));
                u.set_settings_tip_error(false);
            }

            let mut cfg = cfg_cell.borrow_mut();
            cfg.auto_start = auto_start;
            cfg.auto_minimize = auto_minimize;
            cfg.minimize_on_launch = minimize_on_launch;
            cfg.auto_exit = auto_exit;
            cfg.game_path = cleaned_path.clone();
            cfg.target_fps = (u.get_target() as u32).clamp(FPS_MIN, FPS_MAX);
            match config::save(&cfg) {
                Ok(()) => {
                    config::log_event(format!(
                        "保存设置：auto_start={} auto_minimize={} minimize_on_launch={} auto_exit={} game_path={:?} target_fps={}",
                        cfg.auto_start, cfg.auto_minimize, cfg.minimize_on_launch, cfg.auto_exit, cfg.game_path, cfg.target_fps
                    ));
                    u.set_game_path(SharedString::from(cleaned_path));
                    if !u.get_settings_tip_error() {
                        u.set_settings_open(false);
                    }
                }
                Err(err) => {
                    let msg = format!("保存配置失败：{err}");
                    config::log_event(&msg);
                    u.set_settings_tip(SharedString::from(msg));
                    u.set_settings_tip_error(true);
                }
            }
        });
    }

    // ---- 页脚小图标：交给系统默认浏览器打开 ----
    ui.on_open_url(|url| {
        open_in_browser(url.as_str());
    });

    // ---- 状态轮询（UI 线程 Timer） ----
    let poll = Timer::default();
    {
        let weak = ui.as_weak();
        let ctx = ctx.clone();
        let dark_state = Rc::new(RefCell::new((dark, 0u32)));
        let game_seen_running = Rc::new(Cell::new(false));
        let exit_confirm_ticks = Rc::new(Cell::new(0u32));
        let proc_check_tick = Rc::new(Cell::new(0u32));
        poll.start(TimerMode::Repeated, Duration::from_millis(100), move || {
            let Some(u) = weak.upgrade() else { return };

            // 启动游戏结果（自动 / 主界面 / 托盘共用）
            while let Ok((source, res)) = launch_rx.try_recv() {
                ctx.launching.set(false);
                u.set_launching(false);
                match res {
                    Ok(LaunchOutcome::AlreadyRunning) => {
                        config::log_event("检测到游戏已在运行，跳过重复启动，直接应用帧率解锁");
                        *ctx.launch_note_cell.borrow_mut() = None;
                        crate::tray::set_tooltip(
                            ctx.tray_ref.as_ref().as_ref(),
                            "PetitPlanet FPS+ — 正在解锁帧率",
                        );
                        if source != LaunchSource::Auto
                            && ctx.window_shown.get()
                            && ctx.cfg_cell.borrow().minimize_on_launch
                        {
                            hide_to_tray(&ctx);
                            config::log_event("已按设置将主窗口最小化到系统托盘");
                        }
                    }
                    Ok(LaunchOutcome::Launched(pid)) => {
                        config::log_event(format!("游戏已启动（PID={pid:?}），等待加载并应用帧率解锁"));
                        *ctx.launch_note_cell.borrow_mut() = None;
                        crate::tray::set_tooltip(
                            ctx.tray_ref.as_ref().as_ref(),
                            "PetitPlanet FPS+ — 已启动游戏，等待解锁",
                        );
                        if source != LaunchSource::Auto
                            && ctx.window_shown.get()
                            && ctx.cfg_cell.borrow().minimize_on_launch
                        {
                            hide_to_tray(&ctx);
                            config::log_event("已按设置将主窗口最小化到系统托盘");
                        }
                    }
                    Err(err) => {
                        let msg = match source {
                            LaunchSource::Auto => format!("自动启动失败：{err}"),
                            LaunchSource::MainUi | LaunchSource::Tray => err,
                        };
                        config::log_event(&msg);
                        *ctx.launch_note_cell.borrow_mut() = Some(msg.clone());
                        u.set_note(SharedString::from(msg.as_str()));
                        crate::tray::set_tooltip(
                            ctx.tray_ref.as_ref().as_ref(),
                            &format!("PetitPlanet FPS+ — {msg}"),
                        );
                    }
                }
            }

            let mut latest: Option<Status> = None;
            while let Ok(s) = status_rx.try_recv() {
                latest = Some(s);
            }
            if let Some(s) = latest {
                u.set_state(match s.state {
                    State::Waiting => 0,
                    State::Attached => 1,
                    State::Running => 2,
                    State::Guard => 3,
                });
                u.set_running(s.state == State::Running);
                u.set_pid(s.pid as i32);
                u.set_method(SharedString::from(match s.method {
                    Method::None => "",
                    Method::Known => "已知偏移",
                    Method::Signature => "特征码",
                }));
                u.set_mem_value(s.mem_value as i32);
                u.set_writes(s.writes.min(i32::MAX as u64) as i32);
                if s.state == State::Running {
                    *ctx.launch_note_cell.borrow_mut() = None;
                }
                if !s.note.is_empty() {
                    u.set_note(SharedString::from(s.note));
                } else if let Some(ln) = ctx.launch_note_cell.borrow().as_ref() {
                    u.set_note(SharedString::from(ln.as_str()));
                } else {
                    u.set_note(SharedString::from(""));
                }

                // 同步托盘悬停提示（TrayHandle 内部带缓存去重）
                let tip = match s.state {
                    State::Running => {
                        if s.mem_value > 0 {
                            format!("PetitPlanet FPS+ — 解锁中（{} fps）", s.mem_value)
                        } else {
                            "PetitPlanet FPS+ — 解锁中".to_string()
                        }
                    }
                    State::Attached => "PetitPlanet FPS+ — 已连接 · 待启动".to_string(),
                    State::Guard => "PetitPlanet FPS+ — 护栏暂停".to_string(),
                    State::Waiting => {
                        if ctx.launching.get() {
                            "PetitPlanet FPS+ — 正在启动游戏".to_string()
                        } else if let Some(ln) = ctx.launch_note_cell.borrow().as_ref() {
                            format!("PetitPlanet FPS+ — {ln}")
                        } else {
                            "PetitPlanet FPS+ — 等待游戏启动".to_string()
                        }
                    }
                };
                crate::tray::set_tooltip(ctx.tray_ref.as_ref().as_ref(), &tip);
            }

            // 同步托盘菜单“启动游戏”项状态
            if let Some(t) = ctx.tray_ref.as_ref().as_ref() {
                if ctx.launching.get() {
                    t.set_launch_state(false, "正在启动游戏...");
                } else if u.get_state() != 0 {
                    t.set_launch_state(false, "游戏已在运行");
                } else {
                    t.set_launch_state(true, "启动游戏");
                }
            }

            // 关闭游戏后自动退出（含未进登录页即退出的场景：每 500ms 探测进程，连续 2 次确认退出）
            let auto_exit_on = ctx.cfg_cell.borrow().auto_exit;
            let p_tick = proc_check_tick.get().wrapping_add(1);
            proc_check_tick.set(p_tick);
            if u.get_state() != 0 {
                game_seen_running.set(true);
                exit_confirm_ticks.set(0);
            } else if auto_exit_on && !ctx.launching.get() && !u.get_settings_open() {
                if p_tick.is_multiple_of(5) {
                    if engine::process::is_game_exe_running() {
                        game_seen_running.set(true);
                        exit_confirm_ticks.set(0);
                    } else if game_seen_running.get() {
                        let ticks = exit_confirm_ticks.get() + 1;
                        if ticks >= 2 {
                            config::log_event("检测到游戏已关闭，按设置自动退出本程序");
                            ctx.cmd_tx.send(Command::Quit).ok();
                            slint::quit_event_loop().ok();
                            return;
                        }
                        exit_confirm_ticks.set(ticks);
                    }
                }
            } else {
                if !auto_exit_on {
                    game_seen_running.set(false);
                }
                exit_confirm_ticks.set(0);
            }

            // 已有实例被重复启动时，唤醒当前实例主界面
            if ctx.instance_guard.take_activation() {
                show_window(&u, &ctx);
                resume_animation(&ctx.anim_pulse, &ctx.anim_glow);
            }

            // 托盘事件
            while let Ok(ev) = tray_icon::TrayIconEvent::receiver().try_recv() {
                if let tray_icon::TrayIconEvent::Click {
                    button: tray_icon::MouseButton::Left,
                    button_state: tray_icon::MouseButtonState::Up,
                    ..
                } = ev
                {
                    show_window(&u, &ctx);
                    resume_animation(&ctx.anim_pulse, &ctx.anim_glow);
                }
            }
            while let Ok(ev) = muda::MenuEvent::receiver().try_recv() {
                if let Some(t) = ctx.tray_ref.as_ref().as_ref() {
                    if ev.id == t.show_id {
                        show_window(&u, &ctx);
                        resume_animation(&ctx.anim_pulse, &ctx.anim_glow);
                    } else if ev.id == t.launch_id {
                        trigger_launch_game(LaunchSource::Tray, &u, &ctx);
                    } else if ev.id == t.quit_id {
                        ctx.cmd_tx.send(Command::Quit).ok();
                        slint::quit_event_loop().ok();
                    }
                }
            }

            // 动画与真实可见性对账：仅在主窗口已创建且既可见又未最小化时运行，
            // 隐藏进托盘或最小化到任务栏时暂停动画，避免后台空转。
            if ctx.window_shown.get() {
                let hwnd = ctx.hwnd_cell.load(Ordering::SeqCst);
                if hwnd != 0 {
                    let (visible, iconic) = unsafe {
                        use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible};
                        (IsWindowVisible(hwnd as _) != 0, IsIconic(hwnd as _) != 0)
                    };
                    if visible && !iconic {
                        resume_animation(&ctx.anim_pulse, &ctx.anim_glow);
                    } else {
                        ctx.anim_pulse.stop();
                        ctx.anim_glow.stop();
                    }
                }
            } else {
                ctx.anim_pulse.stop();
                ctx.anim_glow.stop();
            }

            // 暗色模式跟随（每 2s 检查一次）
            let mut st = dark_state.borrow_mut();
            st.1 += 1;
            if st.1.is_multiple_of(20) {
                let now_dark = platform::is_system_dark_mode();
                if now_dark != st.0 {
                    st.0 = now_dark;
                    u.global::<Theme>().set_dark(now_dark);
                    let hwnd = ctx.hwnd_cell.load(Ordering::SeqCst);
                    if hwnd != 0 {
                        window_attributes(now_dark, ctx.win11).apply(hwnd as _);
                    }
                }
            }
        });
    }

    // ---- 呼吸灯 ----
    let pulse = Rc::clone(&anim_pulse);
    {
        let weak = ui.as_weak();
        let mut on = false;
        pulse.start(TimerMode::Repeated, Duration::from_millis(1000), move || {
            on = !on;
            if let Some(u) = weak.upgrade() {
                u.set_pulse(on);
            }
        });
    }

    // ---- 流动彩光：四团柔光按 45° 递进的方位依次穿过画面，出画即换下一个方位 ----
    // rng / next_dir / glows 已在窗口创建前初始化（首帧折射需要初值），此处直接续用。
    let glow = Rc::clone(&anim_glow);
    {
        let weak = ui.as_weak();
        let gs = Rc::clone(&glass_state);
        let fx = Rc::clone(&anim_fx);
        let mut last = Instant::now();
        let start = Instant::now();
        glow.start(TimerMode::Repeated, Duration::from_millis(FRAME_MS), move || {
            let now = Instant::now();
            let dt = now.duration_since(last).as_secs_f32().clamp(0.0, 0.1);
            last = now;
            let t = start.elapsed().as_secs_f32();

            let mut out = [(0.0f32, 0.0f32, 1.0f32, 0.0f32); 4];
            for (i, g) in glows.iter_mut().enumerate() {
                g.advance(dt, &mut rng, &mut next_dir);
                out[i] = g.sample(t);
            }
            if let Some(u) = weak.upgrade() {
                // 色相跟着光团的横坐标走：左粉 → 淡紫 → 右蓝。
                // 光团一路向右漂的同时自己也在变色，所以任一时刻画面都是左暖右冷。
                push_glow_props(&u, &out);
                // 折射 tile 与流光同帧更新，玻璃里的背景与窗外背景严格同步
                sync_glass(&u, &mut gs.borrow_mut(), &out, dt, &fx);
            }
        });
    }

    // ---- 动效小定时器：数字滚轮 / 非法输入横震 / 错误提示自动消退（约 60fps，按需运行）----
    {
        let weak = ui.as_weak();
        let gs = Rc::clone(&glass_state);
        let fx = Rc::clone(&anim_fx);
        anim_fx.start(TimerMode::Repeated, Duration::from_millis(16), move || {
            let Some(u) = weak.upgrade() else { return };
            let mut st = gs.borrow_mut();
            let mut busy = false;
            let d_moving = st.dock.step(0.016);
            if d_moving || st.dock_prev_moving {
                if let Some(ref fctx) = st.last_scene {
                    let dark_now = u.global::<Theme>().get_dark();
                    u.set_dock_thumb_tile(st.dock.render_tile(fctx, dark_now));
                }
            }
            st.dock_prev_moving = d_moving;
            if d_moving {
                busy = true;
            }
            if st.roll_active {
                st.roll_t = (st.roll_t + 0.016 / 0.20).min(1.0);
                let p = 1.0 - (1.0 - st.roll_t).powi(3);
                u.set_roll_p(p);
                if st.roll_t >= 1.0 {
                    st.roll_active = false;
                } else {
                    busy = true;
                }
            }
            if st.shake_active {
                st.shake_t = (st.shake_t + 0.016 / 0.32).min(1.0);
                let x = (st.shake_t * 3.0 * std::f32::consts::PI).sin() * 4.0 * (1.0 - st.shake_t);
                u.set_shake_x(x);
                if st.shake_t >= 1.0 {
                    st.shake_active = false;
                    u.set_shake_x(0.0);
                } else {
                    busy = true;
                }
            }
            if let Some(at) = st.error_clear_at {
                if Instant::now() >= at {
                    u.set_input_error(false);
                    st.error_clear_at = None;
                } else {
                    busy = true;
                }
            }
            if !busy {
                fx.stop();
            }
        });
        anim_fx.stop();
    }

    // ---- 大卡片 hover：局部凸透镜 + 光源方向柔光斑跟随 + 按压厚度弹簧 ----
    {
        let gs = Rc::clone(&glass_state);
        ui.on_card_hover_move(move |x, y| {
            let mut st = gs.borrow_mut();
            st.mx_target = x;
            st.my_target = y;
        });
    }
    {
        let gs = Rc::clone(&glass_state);
        ui.on_card_hover_changed(move |inside| {
            gs.borrow_mut().hover_target = if inside { 1.0 } else { 0.0 };
        });
    }
    {
        let gs = Rc::clone(&glass_state);
        ui.on_card_press_changed(move |pressed| {
            gs.borrow_mut().press_target = if pressed { 1.0 } else { 0.0 };
        });
    }

    // ---- 浮动导航滑块按压：press 弹簧驱动厚度增加与轻微抬起 ----
    {
        let gs = Rc::clone(&glass_state);
        let fx = Rc::clone(&anim_fx);
        ui.on_dock_press_changed(move |pressed| {
            gs.borrow_mut().dock.press_target = if pressed { 1.0 } else { 0.0 };
            fx.restart();
        });
    }

    // ---- 整窗透明度：实时生效 + 600ms 防抖自动保存 ----
    {
        let weak = ui.as_weak();
        let cfg_cell = Rc::clone(&cfg_cell);
        let save_timer = Rc::new(Timer::default());
        {
            let cfg_cell = Rc::clone(&cfg_cell);
            save_timer.start(TimerMode::SingleShot, Duration::from_millis(600), move || {
                let cfg = cfg_cell.borrow();
                if let Err(err) = config::save(&cfg) {
                    config::log_event(format!("保存窗口透明度失败：{err}"));
                }
            });
            save_timer.stop();
        }
        ui.on_opacity_changed(move |v| {
            let Some(u) = weak.upgrade() else { return };
            let p = (v as u32).clamp(0, 100);
            // 仅改背景层离屏图层透明度，实时丝滑且无需重设 Win32 材质；文字与玻璃亮边保持清晰
            u.set_window_opacity(p as i32);
            cfg_cell.borrow_mut().window_opacity = p;
            save_timer.restart();
        });
    }

    if start_hidden {
        anim_pulse.stop();
        anim_glow.stop();
    }

    slint::run_event_loop_until_quit().expect("event loop");
    cmd_tx.send(Command::Quit).ok();
    let _ = engine_handle.join();
    drop(tray_ref);
}

fn save_target_fps(cfg_cell: &Rc<RefCell<Config>>, fps: u32) {
    let mut cfg = cfg_cell.borrow_mut();
    if cfg.target_fps != fps {
        cfg.target_fps = fps;
        if let Err(err) = config::save(&cfg) {
            config::log_event(format!("保存目标帧率失败：{err}"));
        }
    }
}

fn open_settings_panel(
    u: &AppWindow,
    cfg_cell: &Rc<RefCell<Config>>,
    tip_override: Option<(&str, bool)>,
) {
    let cfg = cfg_cell.borrow();
    u.set_auto_start(cfg.auto_start);
    u.set_auto_minimize(cfg.auto_minimize);
    u.set_minimize_on_launch(cfg.minimize_on_launch);
    u.set_auto_exit(cfg.auto_exit);
    if let Some((msg, is_err)) = tip_override {
        u.set_game_path(SharedString::from(cfg.game_path.as_str()));
        u.set_settings_tip(SharedString::from(msg));
        u.set_settings_tip_error(is_err);
    } else if cfg.game_path.trim().is_empty() {
        if let Some(detected) = engine::process::detect_game_path() {
            u.set_game_path(SharedString::from(detected));
            u.set_settings_tip(SharedString::from("已自动检测到游戏路径，请确认后保存"));
            u.set_settings_tip_error(false);
        } else {
            u.set_game_path(SharedString::from(""));
            u.set_settings_tip(SharedString::from(""));
            u.set_settings_tip_error(false);
        }
    } else {
        u.set_game_path(SharedString::from(cfg.game_path.as_str()));
        u.set_settings_tip(SharedString::from(""));
        u.set_settings_tip_error(false);
    }
    // 在弹窗渲染到屏幕之前，抓取当前真实主界面作为弹窗透镜的折射底图。
    // 若弹窗已处于打开状态（如保存校验报错重入），不重复抓屏以免抓进玻璃自己。
    if !u.get_settings_open() {
        glass::set_modal_snapshot(capture_settings_snapshot(u));
    }
    u.set_settings_open(true);
}

/// 获取主窗口客户区在屏幕上的真实像素快照（用于液态玻璃折射采样真实按钮与文字）
fn capture_settings_snapshot(ui: &AppWindow) -> Option<glass::ModalSnapshot> {
    use i_slint_backend_winit::WinitWindowAccessor;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let hwnd = ui
        .window()
        .with_winit_window(|w| {
            w.window_handle().ok().and_then(|h| match h.as_raw() {
                RawWindowHandle::Win32(wh) => Some(wh.hwnd.get()),
                _ => None,
            })
        })
        .flatten()
        .unwrap_or(0);
    if hwnd == 0 {
        return None;
    }
    platform::capture_client_rgba(hwnd as isize)
        .map(|(w, h, rgba)| glass::ModalSnapshot { w, h, rgba })
}

fn trigger_launch_game(source: LaunchSource, ui: &AppWindow, ctx: &AppContext) {
    if ctx.launching.get() {
        return;
    }
    if source != LaunchSource::Auto && ui.get_state() != 0 {
        config::log_event("检测到游戏已在运行，忽略重复启动请求");
        return;
    }

    let configured = ctx
        .cfg_cell
        .borrow()
        .game_path
        .trim()
        .trim_matches('"')
        .to_string();
    let configured_empty = configured.is_empty();
    let game_path = if configured_empty || !std::path::Path::new(&configured).is_file() {
        if let Some(detected) = engine::process::detect_game_path() {
            config::log_event(format!("启动时未配置或路径无效，已自动检测到：{detected}"));
            {
                let mut cfg = ctx.cfg_cell.borrow_mut();
                cfg.game_path = detected.clone();
                let _ = config::save(&cfg);
            }
            ui.set_game_path(SharedString::from(detected.as_str()));
            detected
        } else {
            configured
        }
    } else {
        configured
    };

    let valid_file = !game_path.is_empty() && std::path::Path::new(&game_path).is_file();
    if !valid_file && source != LaunchSource::Auto {
        let msg = if configured_empty {
            "未配置游戏路径，请在设置中选择 PetitPlanet.exe"
        } else {
            "找不到游戏文件，请在设置中确认游戏路径"
        };
        config::log_event(format!("手动启动游戏取消（{source:?}）：{msg}"));
        *ctx.launch_note_cell.borrow_mut() = Some(msg.to_string());
        ui.set_note(SharedString::from(msg));
        crate::tray::set_tooltip(
            ctx.tray_ref.as_ref().as_ref(),
            &format!("PetitPlanet FPS+ — {msg}"),
        );
        if source == LaunchSource::Tray {
            show_window(ui, ctx);
            resume_animation(&ctx.anim_pulse, &ctx.anim_glow);
        }
        open_settings_panel(ui, &ctx.cfg_cell, Some((msg, true)));
        return;
    }

    ctx.cmd_tx.send(Command::Start).ok();
    ctx.launching.set(true);
    ui.set_launching(true);
    if let Some(t) = ctx.tray_ref.as_ref().as_ref() {
        t.set_launch_state(false, "正在启动游戏...");
    }

    let target_fps = ui.get_target();
    config::log_event(format!(
        "开始启动游戏（{source:?}）：path={game_path:?} target_fps={target_fps}"
    ));

    let tx = ctx.launch_tx.clone();
    std::thread::Builder::new()
        .name("game-launcher".into())
        .spawn(move || {
            let res = engine::process::launch_game(&game_path);
            let _ = tx.send((source, res));
        })
        .ok();
}

/// 调用 Windows 原生文件对话框选择游戏可执行文件（零额外依赖）。
fn pick_game_exe(owner_hwnd: isize) -> Option<String> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    #[repr(C)]
    #[allow(non_snake_case)]
    struct OpenFileNameW {
        lStructSize: u32,
        hwndOwner: isize,
        hInstance: isize,
        lpstrFilter: *const u16,
        lpstrCustomFilter: *mut u16,
        nMaxCustFilter: u32,
        nFilterIndex: u32,
        lpstrFile: *mut u16,
        nMaxFile: u32,
        lpstrFileTitle: *mut u16,
        nMaxFileTitle: u32,
        lpstrInitialDir: *const u16,
        lpstrTitle: *const u16,
        Flags: u32,
        nFileOffset: u16,
        nFileExtension: u16,
        lpstrDefExt: *const u16,
        lCustData: isize,
        lpfnHook: usize,
        lpTemplateName: *const u16,
        pvReserved: *mut core::ffi::c_void,
        dwReserved: u32,
        FlagsEx: u32,
    }

    #[link(name = "comdlg32")]
    unsafe extern "system" {
        fn GetOpenFileNameW(lpofn: *mut OpenFileNameW) -> i32;
    }

    const OFN_FILEMUSTEXIST: u32 = 0x0000_1000;
    const OFN_PATHMUSTEXIST: u32 = 0x0000_0800;
    const OFN_NOCHANGEDIR: u32 = 0x0000_0008;

    let mut file_buf = vec![0u16; 1024];
    let filter: Vec<u16> = "可执行文件 (*.exe)\0*.exe\0所有文件 (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let title: Vec<u16> = "选择 PetitPlanet.exe\0".encode_utf16().collect();

    let mut ofn = OpenFileNameW {
        lStructSize: std::mem::size_of::<OpenFileNameW>() as u32,
        hwndOwner: owner_hwnd,
        hInstance: 0,
        lpstrFilter: filter.as_ptr(),
        lpstrCustomFilter: std::ptr::null_mut(),
        nMaxCustFilter: 0,
        nFilterIndex: 1,
        lpstrFile: file_buf.as_mut_ptr(),
        nMaxFile: file_buf.len() as u32,
        lpstrFileTitle: std::ptr::null_mut(),
        nMaxFileTitle: 0,
        lpstrInitialDir: std::ptr::null(),
        lpstrTitle: title.as_ptr(),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        nFileOffset: 0,
        nFileExtension: 0,
        lpstrDefExt: std::ptr::null(),
        lCustData: 0,
        lpfnHook: 0,
        lpTemplateName: std::ptr::null(),
        pvReserved: std::ptr::null_mut(),
        dwReserved: 0,
        FlagsEx: 0,
    };

    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok == 0 {
        return None;
    }
    let end = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
    let path = OsString::from_wide(&file_buf[..end]).to_string_lossy().into_owned();
    if path.is_empty() { None } else { Some(path) }
}

/// 调试日志（仅在 PETITPLANET_DEBUG=1 时启用）
fn log(msg: impl std::fmt::Display) {
    if std::env::var_os("PETITPLANET_DEBUG").is_none() {
        return;
    }
    use std::io::Write;
    let path = std::env::temp_dir().join("PetitPlanetFPS+.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{msg}");
    }
}

/// 极简 LCG：只用来给光团随机化初值，不追求统计质量，也避免引入 rand 依赖。
struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }
    fn unit(&mut self) -> f32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 40) as f32) / ((1u32 << 24) as f32)
    }
    fn range(&mut self, a: f32, b: f32) -> f32 {
        a + (b - a) * self.unit()
    }
}

/// 一团缓慢漂过的柔光。
/// dir 是 0..8 的 45° 方位：0=向右、1=左下→右上、2=向上、3=右下→左上、
/// 4=向左、5=右上→左下、6=向下、7=左上→右下，之后回到 0，依次循环。
struct Drift {
    x: f32,
    y: f32,
    size: f32,
    vx: f32,
    vy: f32,
    dir: u8,
    wobble: f32,
    wfreq: f32,
    phase: f32,
    alpha: f32,
    age: f32,
}

impl Drift {
    fn new(x: f32, y: f32, size: f32, dir: u8, rng: &mut Lcg) -> Self {
        let mut d = Self {
            x,
            y,
            size,
            vx: 0.0,
            vy: 0.0,
            dir,
            wobble: rng.range(0.03, 0.10),
            wfreq: rng.range(0.10, 0.30),
            phase: rng.range(0.0, std::f32::consts::TAU),
            alpha: rng.range(0.85, 1.0),
            age: rng.range(2.0, 6.0),
        };
        d.set_velocity(rng);
        d
    }

    /// 按方位角换算速度。归一化坐标的宽高比是 900:560，
    /// 不校正的话 45° 看起来会变成 30°，斜向会明显偏慢。
    fn set_velocity(&mut self, rng: &mut Lcg) {
        let sp = rng.range(72.0, 108.0); // 像素/秒
        let ang = self.dir as f32 * std::f32::consts::FRAC_PI_4;
        self.vx = ang.cos() * sp / 900.0;
        self.vy = -ang.sin() * sp / 560.0;
    }

    /// 重生：换下一个方位，起点压在对应方向的画外，尺寸在当前量级附近随机
    fn respawn(&mut self, rng: &mut Lcg, next_dir: &mut u8) {
        self.dir = *next_dir % 8;
        *next_dir = (*next_dir + 1) % 8;
        self.size = rng.range(920.0, 1250.0);
        self.wobble = rng.range(0.03, 0.10);
        self.wfreq = rng.range(0.10, 0.30);
        self.phase = rng.range(0.0, std::f32::consts::TAU);
        self.alpha = rng.range(0.85, 1.0);
        self.age = 0.0;

        let ang = self.dir as f32 * std::f32::consts::FRAC_PI_4;
        let dx = ang.cos();
        let dy = -ang.sin();
        // 沿运动方向的上游退到画外；轴向为 0 的角度则在垂直轴上随机取位
        self.x = if dx > 0.05 {
            rng.range(-0.80, -0.62)
        } else if dx < -0.05 {
            rng.range(1.62, 1.80)
        } else {
            rng.range(0.05, 0.95)
        };
        self.y = if dy > 0.05 {
            rng.range(-1.28, -1.10)
        } else if dy < -0.05 {
            rng.range(2.10, 2.28)
        } else {
            rng.range(0.15, 0.85)
        };
        self.set_velocity(rng);
    }

    fn advance(&mut self, dt: f32, rng: &mut Lcg, next_dir: &mut u8) {
        self.x += self.vx * dt;
        self.y += self.vy * dt;
        self.age += dt;
        // 整团彻底离开画面后才重生：只要还露着一点边就不换，避免凭空消失
        let hx = self.size / 1800.0;
        let hy = self.size / 1120.0;
        let gone = self.x - hx > 1.02
            || self.y + hy < -0.02
            || self.y - hy > 1.02
            || self.x + hx < -0.02;
        if gone {
            self.respawn(rng, next_dir);
        }
    }

    /// 采样当前帧的 (cx, cy, scale, alpha)
    fn sample(&self, t: f32) -> (f32, f32, f32, f32) {
        // 摆动加在垂直于运动方向的轴上：横着走就上下荡，竖着走就左右荡
        let w = self.wobble * (t * self.wfreq + self.phase).sin();
        let vertical = self.dir == 2 || self.dir == 6;
        let (x, y) = if vertical {
            (self.x + w, self.y)
        } else {
            (self.x, self.y + w)
        };
        let fade_in = smoothstep(0.0, 1.5, self.age);
        // 呼吸：让光团一直在胀缩，静帧也有生命感
        let breath = 1.0 + 0.07 * (t * 0.55 + self.phase).sin();
        let alpha = self.alpha * fade_in * (0.94 + 0.06 * (t * 0.8 + self.phase).sin());
        (x, y, breath, alpha.max(0.0))
    }
}

fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// 极光配色：按横坐标从粉过渡到蓝，中段经淡紫，避免中间发灰。
fn aurora_color(x: f32, alpha: u8) -> slint::Color {
    const PINK: (f32, f32, f32) = (255.0, 148.0, 198.0);
    const LILAC: (f32, f32, f32) = (204.0, 162.0, 248.0);
    const BLUE: (f32, f32, f32) = (132.0, 182.0, 255.0);
    let x = x.clamp(0.0, 1.0);
    let (c0, c1, t) = if x < 0.5 {
        (PINK, LILAC, x * 2.0)
    } else {
        (LILAC, BLUE, (x - 0.5) * 2.0)
    };
    let r = (c0.0 + (c1.0 - c0.0) * t) as u8;
    let g = (c0.1 + (c1.1 - c0.1) * t) as u8;
    let b = (c0.2 + (c1.2 - c0.2) * t) as u8;
    slint::Color::from_argb_u8(alpha, r, g, b)
}

/// 让 DWM 把窗口当成普通「带框窗口」，才肯应用 Win11 原生圆角、投影与过渡动画。
/// 配合 WM_NCCALCSIZE 返回 0，视觉上依旧是无边框自定义标题栏。
fn restore_native_frame(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, GWL_STYLE, SWP_FRAMECHANGED,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WS_CAPTION, WS_MINIMIZEBOX,
        WS_SYSMENU, WS_THICKFRAME,
    };
    if hwnd.is_null() {
        return;
    }
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let want = style | WS_CAPTION | WS_THICKFRAME | WS_SYSMENU | WS_MINIMIZEBOX;
        if want != style {
            SetWindowLongPtrW(hwnd, GWL_STYLE, want as isize);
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

/// 窗口属性：亚克力 + 原生圆角 + 跟随系统深浅色
fn window_attributes(dark: bool, win11: bool) -> WindowAttributes {
    let attrs = WindowAttributes::new()
        .with_dark_mode(dark)
        .with_app_window(true);
    if win11 {
        attrs.with_acrylic().with_corner(CornerPreference::Round)
    } else {
        attrs
    }
}

/// 高分屏补偿系数。
///
/// Slint 的尺寸是逻辑像素，系统缩放（125%/150%/200%）会自动把窗口放大，
/// 所以这里只在"高分辨率 + 100% 缩放"（系统没帮忙放大）时额外补偿，
/// 并保证窗口始终放得进当前屏幕的工作区。
fn compute_ui_scale() -> f32 {
    use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics;

    const SM_CXSCREEN: i32 = 0;
    const SM_CYSCREEN: i32 = 1;
    const SM_CXFULLSCREEN: i32 = 16;
    const SM_CYFULLSCREEN: i32 = 17;

    unsafe {
        let dpi = GetDpiForSystem().max(96) as f32 / 96.0;
        let screen_h = GetSystemMetrics(SM_CYSCREEN).max(0) as f32;
        let work_w = GetSystemMetrics(SM_CXFULLSCREEN).max(0) as f32;
        let work_h = GetSystemMetrics(SM_CYFULLSCREEN).max(0) as f32;
        let _ = GetSystemMetrics(SM_CXSCREEN);

        let mut k = if dpi <= 1.05 && screen_h > 1200.0 {
            (screen_h / 1350.0).clamp(1.0, 1.5)
        } else {
            1.0
        };

        // 工作区夹取：窗口四边各留 24 物理像素
        if work_w > 0.0 && work_h > 0.0 {
            let fit_w = (work_w - 48.0) / (BASE_W * dpi);
            let fit_h = (work_h - 48.0) / (BASE_H * dpi);
            k = k.min(fit_w.max(0.5)).min(fit_h.max(0.5));
        }
        (k * 100.0).round() / 100.0
    }
}

/// 用系统默认浏览器打开链接。
/// 直接调 ShellExecuteW，不经过 cmd /c start，省掉一层引号转义。
fn open_in_browser(url: &str) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    fn wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    let op = wide("open");
    let target = wide(url);
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
    log(format!("open-url: {url}"));
}

/// 查找主窗口 HWND、暂停动画并执行原生 ShowWindow 命令（避免 Slint 隐藏最后一个窗口后直接退出事件循环）。
fn apply_window_show_cmd(ctx: &AppContext, cmd: i32, log_label: &str) {
    let mut hwnd = ctx.hwnd_cell.load(Ordering::SeqCst);
    if hwnd == 0 {
        hwnd = find_own_hwnd();
        if hwnd != 0 {
            ctx.hwnd_cell.store(hwnd, Ordering::SeqCst);
        }
    }
    if hwnd != 0 {
        ctx.anim_pulse.stop();
        ctx.anim_glow.stop();
        log(log_label);
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(hwnd as _, cmd);
        }
    } else {
        log("window action: 找不到 hwnd，动画未停");
    }
}

/// 将主窗口原生隐藏进系统托盘并停止动画（不能调 Slint 的 window().hide()）。
fn hide_to_tray(ctx: &AppContext) {
    apply_window_show_cmd(
        ctx,
        windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE,
        "hide_to_tray: 收进托盘（动画已停）",
    );
}

/// 将主窗口最小化到任务栏并停止动画。
fn minimize_to_taskbar(ctx: &AppContext) {
    apply_window_show_cmd(
        ctx,
        windows_sys::Win32::UI::WindowsAndMessaging::SW_MINIMIZE,
        "minimize_to_taskbar: 最小化到任务栏（动画已停）",
    );
}

/// 从托盘打开或恢复主窗口。
/// 若处于静默启动后首次打开（`window_shown == false`），则此刻才即时安装 CBT Hook 并创建显示窗口。
fn show_window(ui: &AppWindow, ctx: &AppContext) {
    use i_slint_backend_winit::WinitWindowAccessor;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SetForegroundWindow, ShowWindow, SW_RESTORE,
    };
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    if !ctx.window_shown.get() {
        ctx.window_shown.set(true);
        let dark = ui.global::<Theme>().get_dark();
        let hook_guard = platform::CbtHookGuard::install(
            Some("PetitPlanet FPS+".to_string()),
            {
                let frame = ctx.frame.clone();
                let hwnd_cell = Arc::clone(&ctx.hwnd_cell);
                let win11 = ctx.win11;
                move |hwnd: windows_sys::Win32::Foundation::HWND| {
                    hwnd_cell.store(hwnd as isize, Ordering::SeqCst);
                    restore_native_frame(hwnd);
                    window_attributes(dark, win11).apply(hwnd as _);
                    let h = windows::Win32::Foundation::HWND(hwnd);
                    frame.apply_to_hwnd(h);
                }
            },
        )
        .ok();

        let ui_scale = ui.get_ui_scale();
        platform::center_component_on_active_monitor(ui, BASE_W * ui_scale, BASE_H * ui_scale);
        ui.show().ok();

        // 若 CBT Hook 未在 ui.show() 同步触发，直接提取 winit 精确 HWND（兜底 find_own_hwnd）补挂子类化与 DWM 属性
        let mut hwnd = ctx.hwnd_cell.load(Ordering::SeqCst);
        if hwnd == 0 {
            hwnd = ui
                .window()
                .with_winit_window(|w| {
                    w.window_handle().ok().and_then(|h| match h.as_raw() {
                        RawWindowHandle::Win32(wh) => Some(wh.hwnd.get()),
                        _ => None,
                    })
                })
                .flatten()
                .unwrap_or(0);
            if hwnd == 0 {
                hwnd = find_own_hwnd();
            }
            if hwnd != 0 {
                ctx.hwnd_cell.store(hwnd, Ordering::SeqCst);
                restore_native_frame(hwnd as _);
                window_attributes(dark, ctx.win11).apply(hwnd as _);
                let h = windows::Win32::Foundation::HWND(hwnd as *mut std::ffi::c_void);
                ctx.frame.apply_to_hwnd(h);
                ui.set_is_backdrop_active(ctx.win11);
            }
        }
        drop(hook_guard);
        if hwnd != 0 {
            // 静默启动后首次开窗：按配置补上整窗透明度
            platform::set_window_opacity(hwnd, ctx.cfg_cell.borrow().window_opacity);
            unsafe {
                SetForegroundWindow(hwnd as _);
            }
        }
        return;
    }

    let mut hwnd = ctx.hwnd_cell.load(Ordering::SeqCst);
    if hwnd == 0 {
        hwnd = find_own_hwnd();
        if hwnd != 0 {
            ctx.hwnd_cell.store(hwnd, Ordering::SeqCst);
        }
    }
    if hwnd != 0 {
        use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible, SW_SHOW};
        unsafe {
            if IsWindowVisible(hwnd as _) == 0 || IsIconic(hwnd as _) != 0 {
                ShowWindow(hwnd as _, SW_RESTORE);
            } else {
                ShowWindow(hwnd as _, SW_SHOW);
            }
            SetForegroundWindow(hwnd as _);
        }
    }
}

/// 从托盘叫回窗口后把动画续上。
/// `stop()` 只是把定时器从触发列表里摘掉、回调还留着，`restart()` 就能原样接着跑；
/// 光团那边 dt 有 0.1s 上限，所以暂停再久也不会在恢复瞬间跳一大步。
fn resume_animation(pulse: &Timer, glow: &Timer) {
    if !pulse.running() {
        pulse.restart();
    }
    if !glow.running() {
        glow.restart();
    }
}

/// 按本进程 PID 枚举顶层窗口取主窗口 HWND（Hook 未触发时的兜底）。
/// 优先匹配无 owner 且标题包含 `"PetitPlanet FPS+"` 的顶层窗口，避免误选 IME/辅助窗口。
fn find_own_hwnd() -> isize {
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindow, GetWindowTextW, GetWindowThreadProcessId, IsWindow, GW_OWNER,
    };

    struct Ctx {
        pid: u32,
        matched: isize,
        fallback: isize,
    }
    unsafe extern "system" fn enum_cb(hwnd: *mut core::ffi::c_void, lparam: isize) -> i32 {
        let ctx = unsafe { &mut *(lparam as *mut Ctx) };
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        if pid == ctx.pid && unsafe { IsWindow(hwnd) } != 0 {
            let has_owner = !unsafe { GetWindow(hwnd, GW_OWNER) }.is_null();
            if !has_owner {
                let mut title = [0u16; 128];
                let len = unsafe { GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32) };
                if len > 0 {
                    let s = String::from_utf16_lossy(&title[..len as usize]);
                    if s.contains("PetitPlanet FPS+") {
                        ctx.matched = hwnd as isize;
                        return 0;
                    }
                }
                if ctx.fallback == 0 {
                    ctx.fallback = hwnd as isize;
                }
            }
        }
        1
    }

    let pid = unsafe { GetCurrentProcessId() };
    for _ in 0..30 {
        let mut ctx = Ctx {
            pid,
            matched: 0,
            fallback: 0,
        };
        unsafe {
            EnumWindows(Some(enum_cb), &mut ctx as *mut Ctx as isize);
        }
        if ctx.matched != 0 {
            return ctx.matched;
        }
        if ctx.fallback != 0 {
            return ctx.fallback;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    0
}
