//! UI 主逻辑：窗口装配（模板平台层）、高分屏缩放、流动彩光、托盘、引擎桥接。

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, SharedString, Timer, TimerMode};

use crate::config::{self, Config, UpdateMirrorMode};
use crate::engine::process::LaunchOutcome;
use crate::engine::{self, Command, Method, State, Status, FPS_MAX, FPS_MIN};
use crate::glass::{self, Background, Hover};
use crate::lens_glass;
use crate::platform::{self, TitlebarButtons, WindowAttributes, WindowFrame};
use crate::updater::{self, ReleaseInfo, UpdateCommand, UpdateEvent};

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

    fn render_tile(&self, ctx: &glass::SceneField, dark: bool, px_scale: f32) -> slint::Image {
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
            px_scale,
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
    last_px_scale: f32,
    dock: DockMotion,
    dock_prev_moving: bool,
    modal_open_prev: bool,
    modal_anim_phase: u8,
    modal_anim_t: f32,
    was_anim_busy: bool,
    last_scene: Option<Rc<glass::SceneField>>,
    roll_t: f32,
    roll_active: bool,
    shake_t: f32,
    shake_active: bool,
    error_clear_at: Option<Instant>,
    /// 16ms 动效定时器上一帧的时间戳：按实测帧间隔推进弹簧/滚轮/横震，停表后清空避免下一轮首帧大步跳变
    fx_last: Option<Instant>,
    /// 流光动画自身的累计时钟（秒）：只累加实际帧间隔 dt（单次上限 50ms），不用墙钟绝对时间，避免拖拽/最小化后跳变
    aurora_t: f32,
    aurora_last: Instant,
    /// 贴图与派生缓存是否已因最小化/收托盘释放（用于释放幂等与恢复前强制重建）
    gfx_released: bool,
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
            last_px_scale: 0.0,
            dock: DockMotion::new(),
            dock_prev_moving: false,
            modal_open_prev: false,
            modal_anim_phase: 0,
            modal_anim_t: 0.0,
            was_anim_busy: false,
            last_scene: None,
            roll_t: 1.0,
            roll_active: false,
            shake_t: 1.0,
            shake_active: false,
            error_clear_at: None,
            fx_last: None,
            aurora_t: 0.0,
            aurora_last: Instant::now(),
            gfx_released: false,
        }
    }
}

type TilesRestoreHandle = (slint::Weak<AppWindow>, Rc<RefCell<GlassState>>);

thread_local! {
    /// 主线程贴图恢复句柄（供 Win32 消息钩子在显示窗口第一帧前同步调用）
    static TILES_RESTORE_CTX: RefCell<Option<TilesRestoreHandle>> = const { RefCell::new(None) };
}

/// 最小化或收进托盘后释放全部主界面贴图与派生缓存（幂等：已释放时直接返回）。
/// 释放项：12 张 tile 属性持有的像素缓冲（下次绘制时 GPU 纹理引用随之释放）、SceneField 背景网格、
/// 背景噪声表与控件几何缓存，合计约 15–18 MB 内存。保留流光相位 `aurora_t` 不变，恢复后动画原地续播。
fn clear_render_caches(ui: &AppWindow, st: &mut GlassState) {
    if st.gfx_released {
        return;
    }
    let empty = slint::Image::default();
    ui.set_bg_tile(empty.clone());
    ui.set_card_tile(empty.clone());
    ui.set_progress_track_tile(empty.clone());
    ui.set_dock_thumb_tile(empty.clone());
    ui.set_input_tile(empty.clone());
    ui.set_apply_tile(empty.clone());
    ui.set_apply_hover_tile(empty.clone());
    ui.set_launch_tile(empty.clone());
    ui.set_launch_hover_tile(empty.clone());
    ui.set_settings_tile(empty.clone());
    ui.set_settings_hover_tile(empty.clone());
    ui.set_main_shadow_tile(empty);
    st.last_scene = None;
    glass::clear_tile_caches();
    st.static_dark = None;
    st.last_px_scale = 0.0;
    st.gfx_released = true;
}

/// 当前设备像素倍率 = 界面缩放 × 窗口 DPI（背景贴图、卡片、进度条轨道与滑块贴图都按它 1:1 光栅化）。
fn px_scale_of(ui: &AppWindow) -> f32 {
    (ui.get_ui_scale() * ui.window().scale_factor()).clamp(1.0, 3.0)
}

/// 渲染并推送与流光无关的静态贴图（hover 实色填充 / 主按钮阴影），仅在首帧、恢复与深浅色切换时调用。
fn push_static_tiles(ui: &AppWindow, ctx: &glass::SceneField, dark: bool) {
    let s = glass::render_static(ctx);
    ui.set_apply_hover_tile(s.apply_hover);
    ui.set_main_shadow_tile(glass::render_main_shadow(dark));
    ui.set_launch_hover_tile(s.launch_hover);
    ui.set_settings_hover_tile(s.settings_hover);
}

/// 进度条液态玻璃轨道贴图（几何唯一来源 `glass::PROGRESS_TRACK`）。
fn push_progress_track_tile(ui: &AppWindow, ctx: &glass::SceneField, dark: bool, px_scale: f32) {
    ui.set_progress_track_tile(lens_glass::render_progress_track(
        ctx,
        dark,
        glass::PROGRESS_TRACK,
        px_scale,
    ));
}

/// 左侧大卡片液态玻璃贴图（hover / 按压弹簧参数取自 `GlassState`）。
fn push_card_tile(ui: &AppWindow, ctx: &glass::SceneField, st: &GlassState, dark: bool, px_scale: f32) {
    let hover = Hover { amount: st.hover, mx: st.mx, my: st.my, press: st.press };
    ui.set_card_tile(lens_glass::render_card(
        ctx,
        dark,
        glass::CARD,
        lens_glass::LensStyle::panel(34.0),
        glass::CARD_LENS_MARGIN,
        hover,
        st.hover,
        px_scale,
    ));
}

/// 在窗口恢复显示的第一帧绘制之前同步补齐全部贴图（幂等：仅在已释放过时执行）。
fn restore_render_caches(ui: &AppWindow, st: &mut GlassState) {
    if !st.gfx_released {
        return;
    }
    st.gfx_released = false;

    let dark = ui.global::<Theme>().get_dark();
    let px_scale = px_scale_of(ui);
    st.bg.dark = dark;
    apply_aurora(&mut st.bg, st.aurora_t);
    st.aurora_last = Instant::now();

    let w_px = (glass::DESIGN_W * px_scale).round().max(1.0) as usize;
    let h_px = (glass::DESIGN_H * px_scale).round().max(1.0) as usize;
    ui.set_bg_tile(glass::render_background_tile(&st.bg, w_px, h_px));

    let ctx = Rc::new(glass::SceneField::build(&st.bg));
    st.last_scene = Some(Rc::clone(&ctx));

    push_static_tiles(ui, &ctx, dark);
    st.static_dark = Some(dark);
    push_progress_track_tile(ui, &ctx, dark, px_scale);
    push_card_tile(ui, &ctx, st, dark, px_scale);
    let (input, apply, launch, settings) = glass::render_controls(&ctx);
    ui.set_input_tile(input);
    ui.set_apply_tile(apply);
    ui.set_launch_tile(launch);
    ui.set_settings_tile(settings);
    ui.set_dock_thumb_tile(st.dock.render_tile(&ctx, dark, px_scale));

    st.last_px_scale = px_scale;
}

/// 通过线程上下文触发恢复重建（不依赖 borrow_mut 冲突，供 Win32 窗口过程与 show_window 共用）
fn trigger_tiles_restore() {
    let _ = TILES_RESTORE_CTX.try_with(|cell| {
        let ctx = cell.borrow().clone();
        if let Some((weak, gs)) = ctx
            && let Some(ui) = weak.upgrade()
            && let Ok(mut st) = gs.try_borrow_mut()
        {
            restore_render_caches(&ui, &mut st);
        }
    });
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

/// 推进一帧流光与玻璃同步。
/// 动画相位 `aurora_t` 只累加本次实际帧间隔 `dt`（上限 50ms），不用 `Instant::elapsed()` 墙钟绝对时间。
/// 原生拖窗期间 Slint 定时器正常暂停；松手或从托盘恢复后的第一帧 `dt` 仍被钳在 50ms 内，只往前走一小步，绝不瞬跳。
fn tick_aurora_frame(ui: &AppWindow, st: &mut GlassState, fx: &Timer) {
    let now = Instant::now();
    let dt = now.duration_since(st.aurora_last).as_secs_f32().clamp(0.0, 0.05);
    st.aurora_last = now;
    st.aurora_t += dt;
    sync_glass(ui, st, dt, fx);
}

/// 推进背景流光 → 平滑 hover → CPU 折射渲染 → 推送 tile。
/// 实色 tile（选中块/主按钮）不依赖背景位置，仅主题切换时重算。
fn sync_glass(ui: &AppWindow, st: &mut GlassState, dt: f32, fx: &Timer) {
    let dark = ui.global::<Theme>().get_dark();
    st.bg.dark = dark;
    apply_aurora(&mut st.bg, st.aurora_t);
    let px_scale = px_scale_of(ui);

    // 整张不透明窗口背景贴图（HyperOS OS3 流光配方 + 亮度抖动抗色带）。随流光每帧（30fps）更新，放在设置弹窗早退之前保证设置页里也实时生效。
    let w_px = (glass::DESIGN_W * px_scale).round().max(1.0) as usize;
    let h_px = (glass::DESIGN_H * px_scale).round().max(1.0) as usize;
    ui.set_bg_tile(glass::render_background_tile(&st.bg, w_px, h_px));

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

    // 浮动滑块目标槽位同步（点击预设 / 自定义滑块 / 外部改 target 均走这里驱动弹簧与流光扫边）
    let target_now = ui.get_target();
    if st.dock.last_target < 0 {
        st.dock.last_target = target_now;
        st.dock.x.snap(DockMotion::slot_center(target_now));
    } else if st.dock.last_target != target_now {
        st.dock.last_target = target_now;
        st.dock.x.target = DockMotion::slot_center(target_now);
        // 用户要求去掉点击目标帧率后滑块边缘转一圈的扫边光效，仅保留果冻弹簧滑动
        st.dock.flow_t = -1.0;
        st.dock.flow_active = false;
        if !fx.running() { fx.restart(); }
    }

    let any_modal_open = ui.get_settings_open() || ui.get_update_open();
    // 打开/关闭状态切换沿：交给 16ms anim_fx 定时器做 60fps 弹性滑入/淡出
    if any_modal_open != st.modal_open_prev {
        st.modal_open_prev = any_modal_open;
        st.modal_anim_phase = if any_modal_open { 1 } else { 2 };
        st.modal_anim_t = 0.0;
        if any_modal_open {
            ui.set_modal_layer_visible(true);
            ui.set_modal_alpha(0.0);
            ui.set_modal_y_offset(28.0);
        }
        if !fx.running() { fx.restart(); }
    }

    // 弹窗打开或出入场动画播放期间：不构建背景场（4px 网格约 4.5 万采样点/帧）、不重算主界面玻璃 tile，
    // 让 16ms 动画帧独占主线程；回到主界面后的第一帧通过 force_after_anim 强制补刷最新贴图。
    // 注意：dock 滑动期间不再冻结主界面折射贴图（冻结会让玻璃内背景落后于外部流光，解冻瞬间光团跳变）。
    let anim_busy = st.modal_anim_phase != 0 || ui.get_modal_layer_visible();
    let force_after_anim = st.was_anim_busy && !anim_busy && !any_modal_open;
    st.was_anim_busy = anim_busy;
    if any_modal_open || anim_busy {
        st.frame_idx = st.frame_idx.wrapping_add(1);
        return;
    }

    let dark_changed = st.static_dark != Some(dark);
    let px_scale_changed = (st.last_px_scale - px_scale).abs() > 0.0001;
    let major_changed = dark_changed || px_scale_changed;

    let need_track = st.frame_idx.is_multiple_of(2) || major_changed || force_after_anim;
    let need_card = st.frame_idx.is_multiple_of(2)
        || st.hover > 0.01
        || st.press > 0.01
        || major_changed
        || force_after_anim;
    let need_controls = st.frame_idx.is_multiple_of(3) || major_changed || force_after_anim;
    // 没有任何贴图到刷新点、滑块也没在动时，复用上一帧场景即可，不白算一遍 4.5 万点的背景场网格
    let need_scene = need_track || need_card || need_controls || st.dock_prev_moving || st.last_scene.is_none();

    if need_scene {
        let ctx = Rc::new(glass::SceneField::build(&st.bg));
        st.last_scene = Some(Rc::clone(&ctx));

        if dark_changed {
            push_static_tiles(ui, &ctx, dark);
            st.static_dark = Some(dark);
        }

        if need_track {
            push_progress_track_tile(ui, &ctx, dark, px_scale);
        }

        // 左大卡片平时每 2 帧（约 15Hz）刷新即可跟上柔和流光，鼠标悬停/按压在卡片上时逐帧刷新以跟手光斑
        if need_card {
            push_card_tile(ui, &ctx, st, dark, px_scale);
        }

        if need_controls {
            let (input, apply, launch, settings) = glass::render_controls(&ctx);
            if !st.dock_prev_moving {
                ui.set_dock_thumb_tile(st.dock.render_tile(&ctx, dark, px_scale));
            }
            ui.set_input_tile(input);
            ui.set_apply_tile(apply);
            ui.set_launch_tile(launch);
            ui.set_settings_tile(settings);
        }
    }

    st.last_px_scale = px_scale;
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
        if !fx.running() { fx.restart(); }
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
    // 后台异步清理上次在线更新遗留的 `.old` / `.update.tmp` 文件
    updater::replace::cleanup_old_files_on_startup();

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

    let hwnd_cell: Arc<AtomicIsize> = Arc::new(AtomicIsize::new(0));
    log(format!("win11={win11} dark={dark} ui_scale={ui_scale} start_hidden={start_hidden}"));

    // 窗口实例
    let ui = AppWindow::new().expect("create window");
    ui.global::<Theme>().set_dark(dark);
    ui.set_ui_scale(ui_scale);
    ui.set_app_version(SharedString::from(updater::version::display_version()));
    ui.set_target(initial_target as i32);
    ui.set_custom_text(SharedString::from(""));
    ui.set_auto_start(initial_cfg.auto_start);
    ui.set_auto_minimize(initial_cfg.auto_minimize);
    ui.set_minimize_on_launch(initial_cfg.minimize_on_launch);
    ui.set_auto_exit(initial_cfg.auto_exit);
    ui.set_game_path(SharedString::from(initial_cfg.game_path.as_str()));
    ui.set_auto_check_update(initial_cfg.auto_check_update);
    ui.set_update_mirror_mode(initial_cfg.update_mirror_mode.to_index());
    ui.set_update_mirror_url(SharedString::from(initial_cfg.update_mirror_url.as_str()));

    // ---- 液态玻璃：渲染状态 + 动效小定时器 + 流光初值（首帧即有 tile）----
    let glass_state = Rc::new(RefCell::new(GlassState::new(dark)));
    let anim_fx = Rc::new(Timer::default());
    {
        // 首帧背景采样（纯函数，无需随机种子/初值积分）
        sync_glass(&ui, &mut glass_state.borrow_mut(), FRAME_MS as f32 / 1000.0, &anim_fx);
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
    platform::center_component_on_active_monitor(&ui, BASE_W * ui_scale, BASE_H * ui_scale);
    platform::apply_mica_effect(&ui, |a| a.set_is_backdrop_active(true));
    platform::setup_global_window_controls(&ui, frame.clone(), buttons);

    if start_hidden {
        // 无感启动模式下完全不创建原生窗口，避免任何首帧/任务栏闪烁
        log("无感启动模式已启用：未创建主窗口，完全后台静默运行");
    } else {
        ui.show().expect("show window");
        setup_native_window(&ui, &hwnd_cell, &frame, dark, win11);
        log(format!(
            "after show: hwnd={}",
            hwnd_cell.load(Ordering::SeqCst)
        ));
    }

    // ---- 引擎通道 ----
    let (cmd_tx, cmd_rx) = mpsc::channel::<Command>();
    let (status_tx, status_rx) = mpsc::channel::<Status>();
    let engine_handle = engine::writer::spawn(cmd_rx, status_tx);
    cmd_tx.send(Command::SetTarget(initial_target)).ok();

    // ---- 托盘 ----
    let tray = crate::tray::create();
    let tray_ref = Rc::new(tray);

    // ---- 版本检查与在线更新后台工作线程 ----
    let updater_handle = Rc::new(updater::spawn());
    let latest_release: Rc<RefCell<Option<ReleaseInfo>>> = Rc::new(RefCell::new(None));
    let updating_busy = Rc::new(Cell::new(false));
    let open_dialog_on_check = Rc::new(Cell::new(false));
    let pending_restart: Rc<RefCell<Option<(std::path::PathBuf, std::path::PathBuf)>>> =
        Rc::new(RefCell::new(None));

    // 启动后延迟 1.5s 执行自动静默检查更新（避开首帧渲染与游戏拉起高峰，且带 6 小时节流）
    let auto_check_timer = Timer::default();
    if initial_cfg.auto_check_update && updater::should_auto_check(initial_cfg.last_update_check) {
        let updater_ref = Rc::clone(&updater_handle);
        let cfg_ref = Rc::clone(&cfg_cell);
        auto_check_timer.start(TimerMode::SingleShot, Duration::from_millis(1500), move || {
            let cfg = cfg_ref.borrow();
            let _ = updater_ref.cmd_tx.send(UpdateCommand::Check {
                manual: false,
                mirror_mode: cfg.update_mirror_mode,
                mirror_url: cfg.update_mirror_url.clone(),
            });
        });
    }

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
    // 进度条拖动期间只更新内存配置并发给引擎，停止拖动 600ms 后再一次性落盘（避免拖动时同步磁盘 IO 卡顿）
    let slider_save_timer = Rc::new(Timer::default());
    let slider_save_dirty = Rc::new(std::cell::Cell::new(false));
    {
        let cfg_cell = Rc::clone(&cfg_cell);
        let dirty = Rc::clone(&slider_save_dirty);
        slider_save_timer.start(TimerMode::SingleShot, Duration::from_millis(600), move || {
            let cfg = cfg_cell.borrow();
            if let Err(err) = config::save(&cfg) {
                log(format!("保存滑条目标帧率失败：{err}"));
            }
            dirty.set(false);
        });
        slider_save_timer.stop();
    }
    {
        let cmd_tx = cmd_tx.clone();
        let weak = ui.as_weak();
        let cfg_cell = Rc::clone(&cfg_cell);
        let st_timer = Rc::clone(&slider_save_timer);
        let dirty = Rc::clone(&slider_save_dirty);
        ui.on_slider_changed(move |v| {
            let v = (v.round() as u32).clamp(FPS_MIN, FPS_MAX);
            cmd_tx.send(Command::SetTarget(v)).ok();
            if let Some(u) = weak.upgrade() {
                u.set_target(v as i32);
            }
            if cfg_cell.borrow().target_fps != v {
                cfg_cell.borrow_mut().target_fps = v;
                dirty.set(true);
                st_timer.restart();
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
                    if !fx.running() { fx.restart(); }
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
        ui.on_save_settings(
            move |auto_start,
                  auto_minimize,
                  minimize_on_launch,
                  auto_exit,
                  game_path,
                  auto_check_update,
                  mirror_mode_idx,
                  mirror_url| {
                let Some(u) = weak.upgrade() else { return };
                let cleaned_path = game_path.trim().trim_matches('"').to_string();
                let mirror_mode = UpdateMirrorMode::from_index(mirror_mode_idx);
                let cleaned_mirror = mirror_url.trim().to_string();

                if auto_start && cleaned_path.is_empty() {
                    u.set_settings_tip(SharedString::from("开启自动启动前请先设置游戏路径"));
                    u.set_settings_tip_error(true);
                    return;
                }
                if mirror_mode == UpdateMirrorMode::Custom
                    && !cleaned_mirror.is_empty()
                    && !(cleaned_mirror.starts_with("https://")
                        || cleaned_mirror.starts_with("http://"))
                {
                    u.set_settings_tip(SharedString::from(
                        "自定义加速地址需以 https:// 或 http:// 开头",
                    ));
                    u.set_settings_tip_error(true);
                    return;
                }

                if auto_start && !std::path::Path::new(&cleaned_path).is_file() {
                    u.set_settings_tip(SharedString::from(
                        "警告：当前路径未找到文件，保存后请确认路径正确",
                    ));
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
                cfg.auto_check_update = auto_check_update;
                cfg.update_mirror_mode = mirror_mode;
                cfg.update_mirror_url = cleaned_mirror.clone();
                match config::save(&cfg) {
                    Ok(()) => {
                        log(format!(
                            "保存设置：auto_start={} auto_minimize={} minimize_on_launch={} auto_exit={} game_path={:?} target_fps={} auto_check_update={} mirror_mode={:?}",
                            cfg.auto_start,
                            cfg.auto_minimize,
                            cfg.minimize_on_launch,
                            cfg.auto_exit,
                            cfg.game_path,
                            cfg.target_fps,
                            cfg.auto_check_update,
                            cfg.update_mirror_mode,
                        ));
                        u.set_game_path(SharedString::from(cleaned_path));
                        u.set_update_mirror_url(SharedString::from(cleaned_mirror));
                        if !u.get_settings_tip_error() {
                            u.set_settings_open(false);
                        }
                    }
                    Err(err) => {
                        let msg = format!("保存配置失败：{err}");
                        log(&msg);
                        u.set_settings_tip(SharedString::from(msg));
                        u.set_settings_tip_error(true);
                    }
                }
            },
        );
    }

    // ---- 版本检查与在线更新回调 ----
    {
        let weak = ui.as_weak();
        let updater_ref = Rc::clone(&updater_handle);
        let open_flag = Rc::clone(&open_dialog_on_check);
        ui.on_check_update(move || {
            let Some(u) = weak.upgrade() else { return };
            if u.get_update_checking() {
                return;
            }
            open_flag.set(false);
            u.set_settings_tip(SharedString::from(""));
            u.set_update_settings_status(SharedString::from("正在检查更新…"));
            u.set_update_settings_error(false);
            let mode = UpdateMirrorMode::from_index(u.get_update_mirror_mode());
            let mirror = u.get_update_mirror_url().to_string();
            let _ = updater_ref.cmd_tx.send(UpdateCommand::Check {
                manual: true,
                mirror_mode: mode,
                mirror_url: mirror,
            });
        });
    }
    {
        let weak = ui.as_weak();
        let updater_ref = Rc::clone(&updater_handle);
        let cfg_ref = Rc::clone(&cfg_cell);
        let rel_cell = Rc::clone(&latest_release);
        let busy_cell = Rc::clone(&updating_busy);
        let open_flag = Rc::clone(&open_dialog_on_check);
        ui.on_open_update_dialog(move || {
            let Some(u) = weak.upgrade() else { return };
            if busy_cell.get() {
                u.set_settings_open(false);
                u.set_update_open(true);
                return;
            }
            if let Some(rel) = rel_cell.borrow().as_ref() {
                populate_update_dialog(&u, rel);
                u.set_settings_open(false);
                u.set_update_open(true);
                return;
            }
            if u.get_update_checking() {
                open_flag.set(true);
                return;
            }
            open_flag.set(true);
            let cfg = cfg_ref.borrow();
            let _ = updater_ref.cmd_tx.send(UpdateCommand::Check {
                manual: true,
                mirror_mode: cfg.update_mirror_mode,
                mirror_url: cfg.update_mirror_url.clone(),
            });
        });
    }
    {
        let weak = ui.as_weak();
        let updater_ref = Rc::clone(&updater_handle);
        let cfg_ref = Rc::clone(&cfg_cell);
        let rel_cell = Rc::clone(&latest_release);
        let busy_cell = Rc::clone(&updating_busy);
        ui.on_start_update_download(move || {
            let Some(u) = weak.upgrade() else { return };
            if busy_cell.get() {
                return;
            }
            let Some(rel) = rel_cell.borrow().clone() else {
                // 检查失败时点击“重试更新”重新触发版本检查
                let cfg = cfg_ref.borrow();
                let _ = updater_ref.cmd_tx.send(UpdateCommand::Check {
                    manual: true,
                    mirror_mode: cfg.update_mirror_mode,
                    mirror_url: cfg.update_mirror_url.clone(),
                });
                return;
            };
            busy_cell.set(true);
            u.set_update_phase(1);
            u.set_update_progress(0.0);
            u.set_update_error(SharedString::from(""));
            u.set_update_progress_text(SharedString::from("正在准备下载…"));
            let cfg = cfg_ref.borrow();
            let _ = updater_ref.cmd_tx.send(UpdateCommand::Download {
                release: rel,
                mirror_mode: cfg.update_mirror_mode,
                mirror_url: cfg.update_mirror_url.clone(),
            });
        });
    }
    {
        let updater_ref = Rc::clone(&updater_handle);
        ui.on_cancel_update_download(move || {
            updater_ref.cancel_download();
        });
    }
    {
        let weak = ui.as_weak();
        let cfg_ref = Rc::clone(&cfg_cell);
        let rel_cell = Rc::clone(&latest_release);
        let tray_for_ign = Rc::clone(&tray_ref);
        ui.on_ignore_current_update(move || {
            let Some(u) = weak.upgrade() else { return };
            if let Some(rel) = rel_cell.borrow().as_ref() {
                let mut cfg = cfg_ref.borrow_mut();
                cfg.ignored_version = rel.tag_name.clone();
                let _ = config::save(&cfg);
                log(format!("已跳过更新版本：{}", rel.tag_name));
            }
            u.set_update_available(false);
            u.set_update_open(false);
            if let Some(t) = tray_for_ign.as_ref().as_ref() {
                t.set_update_state(true, "检查更新");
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
        let updater_poll = Rc::clone(&updater_handle);
        let rel_poll = Rc::clone(&latest_release);
        let busy_poll = Rc::clone(&updating_busy);
        let open_flag_poll = Rc::clone(&open_dialog_on_check);
        let restart_poll = Rc::clone(&pending_restart);
        let dark_state = Rc::new(RefCell::new((dark, 0u32)));
        let game_seen_running = Rc::new(Cell::new(false));
        let exit_confirm_ticks = Rc::new(Cell::new(0u32));
        let proc_check_tick = Rc::new(Cell::new(0u32));
        let gs = Rc::clone(&glass_state);
        poll.start(TimerMode::Repeated, Duration::from_millis(100), move || {
            let Some(u) = weak.upgrade() else { return };

            // 处理后台版本检查 / 在线更新事件
            while let Ok(ev) = updater_poll.event_rx.try_recv() {
                match ev {
                    UpdateEvent::CheckStarted { manual } => {
                        u.set_update_checking(true);
                        if manual {
                            u.set_update_settings_status(SharedString::from("正在检查更新…"));
                            u.set_update_settings_error(false);
                        }
                        if let Some(t) = ctx.tray_ref.as_ref().as_ref() {
                            t.set_update_state(false, "正在检查更新...");
                        }
                    }
                    UpdateEvent::UpToDate {
                        manual,
                        current,
                        latest,
                    } => {
                        u.set_update_checking(false);
                        u.set_update_available(false);
                        *rel_poll.borrow_mut() = None;
                        {
                            let mut cfg = ctx.cfg_cell.borrow_mut();
                            cfg.last_update_check = updater::now_unix_secs();
                            let _ = config::save(&cfg);
                        }
                        if let Some(t) = ctx.tray_ref.as_ref().as_ref() {
                            t.set_update_state(true, "检查更新");
                        }
                        let msg = format!("当前已是最新版本（{current}）");
                        log(format!("版本检查完成：已是最新 current={current} latest={latest}"));
                        if manual {
                            u.set_update_settings_status(SharedString::from(msg.as_str()));
                            u.set_update_settings_error(false);
                            if open_flag_poll.replace(false) {
                                u.set_update_phase(4);
                                u.set_update_title(SharedString::from("当前已是最新版本"));
                                u.set_update_subtitle(SharedString::from(format!(
                                    "当前版本 {current} · 远端最新 {latest}"
                                )));
                                u.set_update_notes(SharedString::from(
                                    "你正在运行最新版本，无需更新。",
                                ));
                                u.set_update_error(SharedString::from(""));
                                u.set_update_release_url(SharedString::from(
                                    updater::releases_page_url(),
                                ));
                                u.set_settings_open(false);
                                u.set_update_open(true);
                            }
                        }
                    }
                    UpdateEvent::UpdateAvailable {
                        manual,
                        current,
                        release,
                    } => {
                        u.set_update_checking(false);
                        let tag_disp = updater::version::format_display(&release.tag_name);
                        let ignored = {
                            let mut cfg = ctx.cfg_cell.borrow_mut();
                            cfg.last_update_check = updater::now_unix_secs();
                            let _ = config::save(&cfg);
                            !manual && cfg.ignored_version == release.tag_name
                        };
                        *rel_poll.borrow_mut() = Some(release.clone());
                        log(format!(
                            "发现新版本：{tag_disp}（当前 {current}，ignored={ignored}）"
                        ));
                        if ignored {
                            u.set_update_available(false);
                            if let Some(t) = ctx.tray_ref.as_ref().as_ref() {
                                t.set_update_state(true, "检查更新");
                            }
                        } else {
                            u.set_update_available(true);
                            u.set_update_latest_tag(SharedString::from(tag_disp.as_str()));
                            u.set_update_settings_status(SharedString::from(format!(
                                "发现新版本 {tag_disp}"
                            )));
                            u.set_update_settings_error(false);
                            if let Some(t) = ctx.tray_ref.as_ref().as_ref() {
                                t.set_update_state(true, &format!("发现新版本 {tag_disp}"));
                            }
                            if manual || open_flag_poll.get() {
                                open_flag_poll.set(false);
                                populate_update_dialog(&u, &release);
                                u.set_settings_open(false);
                                u.set_update_open(true);
                            }
                        }
                    }
                    UpdateEvent::CheckFailed {
                        manual,
                        error,
                        releases_url,
                    } => {
                        u.set_update_checking(false);
                        log(format!("检查更新失败（manual={manual}）：{error}"));
                        if let Some(t) = ctx.tray_ref.as_ref().as_ref() {
                            t.set_update_state(true, "检查更新");
                        }
                        if manual {
                            u.set_update_settings_status(SharedString::from(format!(
                                "检查失败：{error}"
                            )));
                            u.set_update_settings_error(true);
                            if open_flag_poll.replace(false) {
                                u.set_update_phase(3);
                                u.set_update_title(SharedString::from("检查更新失败"));
                                u.set_update_subtitle(SharedString::from(format!(
                                    "当前版本 {}",
                                    updater::version::display_version()
                                )));
                                u.set_update_notes(SharedString::from(
                                    "无法连接到更新服务器，请检查网络连接或在设置中调整「更新加速」后重试。",
                                ));
                                u.set_update_error(SharedString::from(error));
                                u.set_update_release_url(SharedString::from(releases_url));
                                u.set_settings_open(false);
                                u.set_update_open(true);
                            }
                        }
                    }
                    UpdateEvent::DownloadStarted { via_label } => {
                        busy_poll.set(true);
                        u.set_update_phase(1);
                        u.set_update_progress(0.0);
                        u.set_update_progress_text(SharedString::from(format!(
                            "正在连接 {via_label}…"
                        )));
                        if let Some(t) = ctx.tray_ref.as_ref().as_ref() {
                            t.set_update_state(true, "正在下载更新...");
                        }
                    }
                    UpdateEvent::DownloadProgress {
                        downloaded,
                        total,
                        speed_bps,
                        via_label,
                    } => {
                        let frac = total
                            .filter(|&t| t > 0)
                            .map(|t| (downloaded as f64 / t as f64).clamp(0.0, 1.0) as f32)
                            .unwrap_or(0.0);
                        u.set_update_progress(frac);
                        let done_s = updater::format_bytes(downloaded);
                        let speed_s = updater::format_bytes(speed_bps);
                        let text = if let Some(t) = total.filter(|&t| t > 0) {
                            let pct = ((downloaded as f64 / t as f64) * 100.0).min(100.0);
                            format!(
                                "{done_s} / {}（{pct:.0}%）· {speed_s}/s · {via_label}",
                                updater::format_bytes(t)
                            )
                        } else {
                            format!("{done_s} · {speed_s}/s · {via_label}")
                        };
                        u.set_update_progress_text(SharedString::from(text));
                    }
                    UpdateEvent::Verifying => {
                        u.set_update_phase(2);
                        u.set_update_progress(1.0);
                        u.set_update_progress_text(SharedString::from(
                            "下载完成，正在校验文件完整性并替换程序…",
                        ));
                    }
                    UpdateEvent::ReadyToRestart {
                        new_exe_path,
                        old_exe_path,
                        tag_name,
                    } => {
                        log(format!(
                            "更新包替换完成（{tag_name}），即将退出当前进程并拉起新版本：{new_exe_path:?}"
                        ));
                        *restart_poll.borrow_mut() = Some((new_exe_path, old_exe_path));
                        ctx.cmd_tx.send(Command::Quit).ok();
                        slint::quit_event_loop().ok();
                        return;
                    }
                    UpdateEvent::DownloadCancelled => {
                        busy_poll.set(false);
                        u.set_update_phase(0);
                        u.set_update_progress(0.0);
                        u.set_update_progress_text(SharedString::from(""));
                        if let Some(t) = ctx.tray_ref.as_ref().as_ref() {
                            if let Some(rel) = rel_poll.borrow().as_ref() {
                                t.set_update_state(
                                    true,
                                    &format!(
                                        "发现新版本 {}",
                                        updater::version::format_display(&rel.tag_name)
                                    ),
                                );
                            } else {
                                t.set_update_state(true, "检查更新");
                            }
                        }
                    }
                    UpdateEvent::DownloadFailed {
                        error,
                        releases_url,
                    } => {
                        busy_poll.set(false);
                        log(format!("下载/校验更新失败：{error}"));
                        u.set_update_phase(3);
                        u.set_update_error(SharedString::from(error));
                        u.set_update_release_url(SharedString::from(releases_url));
                        if let Some(t) = ctx.tray_ref.as_ref().as_ref() {
                            if let Some(rel) = rel_poll.borrow().as_ref() {
                                t.set_update_state(
                                    true,
                                    &format!(
                                        "发现新版本 {}",
                                        updater::version::format_display(&rel.tag_name)
                                    ),
                                );
                            } else {
                                t.set_update_state(true, "检查更新");
                            }
                        }
                    }
                }
            }

            // 启动游戏结果（自动 / 主界面 / 托盘共用）
            while let Ok((source, res)) = launch_rx.try_recv() {
                ctx.launching.set(false);
                u.set_launching(false);
                match res {
                    Ok(LaunchOutcome::AlreadyRunning) => {
                        log("检测到游戏已在运行，跳过重复启动，直接应用帧率解锁");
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
                            log("已按设置将主窗口最小化到系统托盘");
                        }
                    }
                    Ok(LaunchOutcome::Launched(pid)) => {
                        log(format!("游戏已启动（PID={pid:?}），等待加载并应用帧率解锁"));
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
                            log("已按设置将主窗口最小化到系统托盘");
                        }
                    }
                    Err(err) => {
                        let msg = match source {
                            LaunchSource::Auto => format!("自动启动失败：{err}"),
                            LaunchSource::MainUi | LaunchSource::Tray => err,
                        };
                        log(&msg);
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
                u.set_running(s.running);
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
            } else if auto_exit_on
                && !ctx.launching.get()
                && !u.get_settings_open()
                && !u.get_update_open()
                && !busy_poll.get()
            {
                if p_tick.is_multiple_of(5) {
                    if engine::process::is_game_exe_running() {
                        game_seen_running.set(true);
                        exit_confirm_ticks.set(0);
                    } else if game_seen_running.get() {
                        let ticks = exit_confirm_ticks.get() + 1;
                        if ticks >= 2 {
                            log("检测到游戏已关闭，按设置自动退出本程序");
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
                    } else if ev.id == t.update_id {
                        show_window(&u, &ctx);
                        resume_animation(&ctx.anim_pulse, &ctx.anim_glow);
                        if busy_poll.get() {
                            u.set_settings_open(false);
                            u.set_update_open(true);
                        } else if let Some(rel) = rel_poll.borrow().as_ref() {
                            populate_update_dialog(&u, rel);
                            u.set_settings_open(false);
                            u.set_update_open(true);
                        } else if !u.get_update_checking() {
                            open_flag_poll.set(true);
                            let cfg = ctx.cfg_cell.borrow();
                            let _ = updater_poll.cmd_tx.send(UpdateCommand::Check {
                                manual: true,
                                mirror_mode: cfg.update_mirror_mode,
                                mirror_url: cfg.update_mirror_url.clone(),
                            });
                        }
                    } else if ev.id == t.quit_id {
                        ctx.cmd_tx.send(Command::Quit).ok();
                        slint::quit_event_loop().ok();
                    }
                }
            }

            // Slint 的窗口在事件循环跑起来后才创建原生 HWND：若 ui.show() 同步返回时还没拿到 HWND，
            // 在首个 100ms 对账里补齐子类化（标题栏按钮依赖它）与 DWM 属性，保证普通启动与无感启动完全一致。
            if ctx.window_shown.get() && ctx.hwnd_cell.load(Ordering::SeqCst) == 0 {
                setup_native_window(&u, &ctx.hwnd_cell, &ctx.frame, u.global::<Theme>().get_dark(), ctx.win11);
            }

            // 动画与贴图缓存对账：仅在主窗口已创建且既可见又未最小化时运行动画；
            // 隐藏进托盘或最小化到任务栏时停止动画并释放全部贴图与派生缓存。
            let show_running = if ctx.window_shown.get() {
                let hwnd = ctx.hwnd_cell.load(Ordering::SeqCst);
                if hwnd != 0 {
                    let (visible, iconic) = unsafe {
                        use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible};
                        (IsWindowVisible(hwnd as _) != 0, IsIconic(hwnd as _) != 0)
                    };
                    visible && !iconic
                } else {
                    false
                }
            } else {
                false
            };
            if let Ok(mut st) = gs.try_borrow_mut() {
                if show_running {
                    restore_render_caches(&u, &mut st);
                } else {
                    clear_render_caches(&u, &mut st);
                }
            }
            if show_running {
                resume_animation(&ctx.anim_pulse, &ctx.anim_glow);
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

    // ---- 流动彩光：四团柔光沿闭合流线做恒速弧长流动（纯函数，无重生与画外空窗）----
    TILES_RESTORE_CTX.with(|cell| *cell.borrow_mut() = Some((ui.as_weak(), glass_state.clone())));
    platform::borderless::set_show_restore_hook(trigger_tiles_restore);
    {
        let glow = Rc::clone(&anim_glow);
        let weak = ui.as_weak();
        let gs = Rc::clone(&glass_state);
        let fx = Rc::clone(&anim_fx);
        glow.start(TimerMode::Repeated, Duration::from_millis(FRAME_MS), move || {
            let Some(u) = weak.upgrade() else { return };
            let Ok(mut st) = gs.try_borrow_mut() else { return };
            tick_aurora_frame(&u, &mut st, &fx);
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
            // 按实测帧间隔推进（上限 50ms），不再假定每帧恰好 16ms
            let now = Instant::now();
            let dt = st
                .fx_last
                .map_or(0.016, |t| now.duration_since(t).as_secs_f32().clamp(0.0, 0.05));
            st.fx_last = Some(now);
            let d_moving = st.dock.step(dt);
            if (d_moving || st.dock_prev_moving)
                && let Some(ref fctx) = st.last_scene
            {
                let dark_now = u.global::<Theme>().get_dark();
                let px_scale = px_scale_of(&u);
                u.set_dock_thumb_tile(st.dock.render_tile(fctx, dark_now, px_scale));
            }
            st.dock_prev_moving = d_moving;
            // 设置弹窗出入场动画：入场阻尼弹簧滑入 + 前45%时间快速淡入；出场加速淡出
            if st.modal_anim_phase == 1 {
                st.modal_anim_t = (st.modal_anim_t + dt).min(0.30);
                let prog = st.modal_anim_t / 0.30;
                let spring = 1.0 - (-5.0 * prog).exp() * (7.5 * prog).cos();
                let mut alpha = (prog / 0.45).min(1.0);
                let mut y_off = (1.0 - spring) * 28.0;
                if st.modal_anim_t >= 0.30 {
                    alpha = 1.0;
                    y_off = 0.0;
                    st.modal_anim_phase = 0;
                }
                u.set_modal_alpha(alpha);
                u.set_modal_y_offset(y_off);
                if st.modal_anim_phase != 0 {
                    busy = true;
                }
            } else if st.modal_anim_phase == 2 {
                st.modal_anim_t = (st.modal_anim_t + dt).min(0.15);
                let prog = (st.modal_anim_t / 0.15).min(1.0);
                u.set_modal_alpha(1.0 - prog);
                u.set_modal_y_offset(8.0 * prog * prog);
                if st.modal_anim_t >= 0.15 {
                    st.modal_anim_phase = 0;
                    u.set_modal_layer_visible(false);
                } else {
                    busy = true;
                }
            }
            if d_moving {
                busy = true;
            }
            if st.roll_active {
                st.roll_t = (st.roll_t + dt / 0.20).min(1.0);
                let p = 1.0 - (1.0 - st.roll_t).powi(3);
                u.set_roll_p(p);
                if st.roll_t >= 1.0 {
                    st.roll_active = false;
                } else {
                    busy = true;
                }
            }
            if st.shake_active {
                st.shake_t = (st.shake_t + dt / 0.32).min(1.0);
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
                st.fx_last = None;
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
            if !fx.running() { fx.restart(); }
        });
    }

    if start_hidden {
        anim_pulse.stop();
        anim_glow.stop();
    }

    slint::run_event_loop_until_quit().expect("event loop");
    // 退出前补写仍在 600ms 防抖窗口里的改动，避免「刚拖完/刚切完就退出」丢失最后一次设置
    if slider_save_dirty.get() {
        let _ = config::save(&cfg_cell.borrow());
    }
    updater_handle.cancel_download();
    let _ = updater_handle.cmd_tx.send(UpdateCommand::Shutdown);
    cmd_tx.send(Command::Quit).ok();
    let _ = engine_handle.join();
    drop(tray_ref);

    // 若本次退出由在线更新触发：先释放单实例互斥锁，再无缝拉起新版本（自动继承管理员权限，无二次 UAC）
    if let Some((new_exe, old_exe)) = pending_restart.borrow_mut().take() {
        ctx.instance_guard.release();
        if let Err(err) = updater::replace::spawn_updated_exe(&new_exe, &old_exe) {
            log(format!("自动拉起新版本失败：{err}"));
        }
    }
}

fn populate_update_dialog(u: &AppWindow, rel: &ReleaseInfo) {
    let tag_disp = updater::version::format_display(&rel.tag_name);
    let cur_disp = updater::version::display_version();
    u.set_update_phase(0);
    u.set_update_title(SharedString::from(format!("发现新版本 {tag_disp}")));

    let mut meta = vec![format!("当前 {cur_disp}")];
    if let Some(sz) = rel.asset_size {
        meta.push(format!("安装包 {}", updater::format_bytes(sz)));
    }
    if rel.expected_sha256.is_some() {
        meta.push("含 SHA-256 校验".to_string());
    } else if rel.from_fallback {
        meta.push("降级通道（仅 PE 校验）".to_string());
    }
    u.set_update_subtitle(SharedString::from(meta.join(" · ")));
    u.set_update_notes(SharedString::from(rel.body.trim()));
    u.set_update_progress(0.0);
    u.set_update_progress_text(SharedString::from(""));
    u.set_update_error(SharedString::from(""));
    u.set_update_release_url(SharedString::from(rel.html_url.as_str()));
}

fn save_target_fps(cfg_cell: &Rc<RefCell<Config>>, fps: u32) {
    let mut cfg = cfg_cell.borrow_mut();
    if cfg.target_fps != fps {
        cfg.target_fps = fps;
        if let Err(err) = config::save(&cfg) {
            log(format!("保存目标帧率失败：{err}"));
        }
    }
}

fn open_settings_panel(
    u: &AppWindow,
    cfg_cell: &Rc<RefCell<Config>>,
    tip_override: Option<(&str, bool)>,
) {
    let cfg = cfg_cell.borrow();
    u.set_update_open(false);
    u.set_auto_start(cfg.auto_start);
    u.set_auto_minimize(cfg.auto_minimize);
    u.set_minimize_on_launch(cfg.minimize_on_launch);
    u.set_auto_exit(cfg.auto_exit);
    u.set_auto_check_update(cfg.auto_check_update);
    u.set_update_mirror_mode(cfg.update_mirror_mode.to_index());
    u.set_update_mirror_url(SharedString::from(cfg.update_mirror_url.as_str()));
    u.set_update_settings_status(SharedString::from(""));
    u.set_update_settings_error(false);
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

    u.set_settings_open(true);
}

fn trigger_launch_game(source: LaunchSource, ui: &AppWindow, ctx: &AppContext) {
    if ctx.launching.get() {
        return;
    }
    if source != LaunchSource::Auto && ui.get_state() != 0 {
        log("检测到游戏已在运行，忽略重复启动请求");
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
            log(format!("启动时未配置或路径无效，已自动检测到：{detected}"));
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
        log(format!("手动启动游戏取消（{source:?}）：{msg}"));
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
    log(format!(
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

/// 驱动 HyperOS OS3 风格流光：四团超大光幕位置摆动 + 三阶段配色平滑轮换 + 丝绸雾时间推进，一次性写入 `Background`。
/// 纯函数式由 `t` 计算（`aurora_t` 只累加有上限的帧间隔 dt，最小化/拖动暂停后恢复绝不跳变）。
fn apply_aurora(bg: &mut glass::Background, t: f32) {
    // 官方 OS3 锚点 (0.8,0.2)/(0.8,0.9)/(0.2,0.9)/(0.2,0.2)，摆动幅度 pointOffset≈0.2
    const SRC: [(f32, f32); 4] = [(0.8, 0.2), (0.8, 0.9), (0.2, 0.9), (0.2, 0.2)];
    const POINT_OFFSET: f32 = 0.21;
    // 颜色阶段：对齐录屏实测的三拍循环 [均衡粉蓝紫 → 粉浓 → 蓝浓]，每 3.3s 一阶段（1.1s 五次平滑过渡 + 2.2s 驻留流动）
    const STEP_SEC: f32 = 3.3;
    const TRANS_FRAC: f32 = 1.1 / STEP_SEC;
    const STAGE_DELAY: f32 = 0.7;
    // 每组配色 = 4 个 (r, g, b, alpha)，RGB 0..255；浅色源自官方 OS3_PHONE_LIGHT，深色取官方 OS3_PHONE_DARK 压暗到适配深色 UI 的明度
    type ColorStage = [(f32, f32, f32, f32); 4];
    const LIGHT_STAGES: [ColorStage; 3] = [
        [
            (0.58 * 255.0, 0.74 * 255.0, 1.0 * 255.0, 1.0),
            (1.0 * 255.0, 0.9 * 255.0, 0.93 * 255.0, 1.0),
            (0.74 * 255.0, 0.76 * 255.0, 1.0 * 255.0, 1.0),
            (0.97 * 255.0, 0.77 * 255.0, 0.84 * 255.0, 1.0),
        ],
        [
            (1.0 * 255.0, 0.9 * 255.0, 0.94 * 255.0, 1.0),
            (1.0 * 255.0, 0.84 * 255.0, 0.89 * 255.0, 1.0),
            (0.97 * 255.0, 0.73 * 255.0, 0.82 * 255.0, 1.0),
            (0.78 * 255.0, 0.70 * 255.0, 0.99 * 255.0, 1.0),
        ],
        [
            (0.98 * 255.0, 0.86 * 255.0, 0.9 * 255.0, 1.0),
            (0.6 * 255.0, 0.73 * 255.0, 0.98 * 255.0, 1.0),
            (0.92 * 255.0, 0.93 * 255.0, 1.0 * 255.0, 1.0),
            (0.56 * 255.0, 0.69 * 255.0, 1.0 * 255.0, 1.0),
        ],
    ];
    const DARK_STAGES: [ColorStage; 3] = [
        [
            (12.0, 26.0, 135.0, 0.6),
            (125.0, 45.0, 132.0, 0.6),
            (14.0, 68.0, 158.0, 0.6),
            (58.0, 38.0, 140.0, 0.6),
        ],
        [
            (34.0, 10.0, 150.0, 0.5),
            (51.0, 24.0, 94.0, 0.6),
            (10.0, 92.0, 160.0, 0.55),
            (19.0, 27.0, 141.0, 0.5),
        ],
        [
            (99.0, 51.0, 126.0, 0.5),
            (46.0, 31.0, 102.0, 0.6),
            (112.0, 44.0, 105.0, 0.5),
            (20.0, 27.0, 119.0, 0.6),
        ],
    ];
    let stages = if bg.dark { &DARK_STAGES } else { &LIGHT_STAGES };

    // 位置：嵌套相位摆动（非椭圆排队绕圈），纵向映射到横窗等宽坐标空间
    let y_span = glass::DESIGN_H / glass::DESIGN_W; // ≈0.622（1 单位 = DESIGN_W 像素）
    let theta = t * 1.1;
    for i in 0..4 {
        let (sx, sy) = SRC[i];
        let map_y = 0.02 + sy * (y_span - 0.04);
        let ax = sx + (theta + sy).sin() * POINT_OFFSET;
        let ay = map_y + (theta + ax).cos() * POINT_OFFSET * 0.75;
        bg.glows[i].cx = ax;
        bg.glows[i].cy = ay * (glass::DESIGN_W / glass::DESIGN_H);
        bg.glows[i].scale = 1.0 + 0.05 * (std::f32::consts::TAU * t / (6.7 + i as f32 * 1.3)).sin();
    }

    // 配色阶段插值：pos 的整数部分对应目标阶段 k（显示 stages[k%3]），过渡窗口内从 k-1 平滑插值到 k
    let pos = (t - STAGE_DELAY) / STEP_SEC + 1.0;
    let base = pos.floor();
    let u = pos - base;
    let p = (u / TRANS_FRAC).clamp(0.0, 1.0);
    let f = p * p * p * (p * (p * 6.0 - 15.0) + 10.0);
    let k = base as i32;
    let from = &stages[(k - 1).rem_euclid(3) as usize];
    let to = &stages[k.rem_euclid(3) as usize];
    for i in 0..4 {
        let (fr, fg, fb, fa) = from[i];
        let (tr, tg, tb, ta) = to[i];
        bg.glows[i].rgb = (fr + (tr - fr) * f, fg + (tg - fg) * f, fb + (tb - fb) * f);
        bg.glows[i].alpha = fa + (ta - fa) * f;
    }
    bg.noise_time = t;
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
        attrs.with_acrylic().with_round_corners()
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

    const SM_CYSCREEN: i32 = 1;
    const SM_CXFULLSCREEN: i32 = 16;
    const SM_CYFULLSCREEN: i32 = 17;

    unsafe {
        let dpi = GetDpiForSystem().max(96) as f32 / 96.0;
        let screen_h = GetSystemMetrics(SM_CYSCREEN).max(0) as f32;
        let work_w = GetSystemMetrics(SM_CXFULLSCREEN).max(0) as f32;
        let work_h = GetSystemMetrics(SM_CYFULLSCREEN).max(0) as f32;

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
/// 若处于无感启动后首次打开（`window_shown == false`），则此刻才创建原生窗口并挂好框架与 DWM 属性。
fn show_window(ui: &AppWindow, ctx: &AppContext) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetForegroundWindow, ShowWindow, SW_RESTORE};

    if !ctx.window_shown.get() {
        ctx.window_shown.set(true);
        let dark = ui.global::<Theme>().get_dark();
        platform::center_component_on_active_monitor(ui, BASE_W * ui.get_ui_scale(), BASE_H * ui.get_ui_scale());
        trigger_tiles_restore();
        ui.show().ok();
        let hwnd = setup_native_window(ui, &ctx.hwnd_cell, &ctx.frame, dark, ctx.win11);
        if hwnd != 0 {
            unsafe {
                SetForegroundWindow(hwnd as _);
            }
        }
        return;
    }

    let mut hwnd = ctx.hwnd_cell.load(Ordering::SeqCst);
    if hwnd == 0 {
        hwnd = setup_native_window(
            ui,
            &ctx.hwnd_cell,
            &ctx.frame,
            ui.global::<Theme>().get_dark(),
            ctx.win11,
        );
    }
    if hwnd != 0 {
        use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible, SW_SHOW};
        trigger_tiles_restore();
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
/// 光团时钟 `aurora_t` 只累加有 50ms 上限的帧间隔 dt，所以暂停再久也不会在恢复瞬间跳一大步。
fn resume_animation(pulse: &Timer, glow: &Timer) {
    if !pulse.running() {
        pulse.restart();
    }
    if !glow.running() {
        glow.restart();
    }
}

/// 通过 winit 精确拿本窗口 HWND（窗口已由事件循环创建时立即返回），失败再退回按 PID 枚举。
fn own_window_hwnd(ui: &AppWindow) -> isize {
    use i_slint_backend_winit::WinitWindowAccessor;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let via_winit = ui
        .window()
        .with_winit_window(|w| {
            w.window_handle().ok().and_then(|h| match h.as_raw() {
                RawWindowHandle::Win32(wh) => Some(wh.hwnd.get()),
                _ => None,
            })
        })
        .flatten()
        .unwrap_or(0);
    if via_winit != 0 { via_winit } else { find_own_hwnd() }
}

/// 首次拿到 HWND 时统一安装原生无边框子类（标题栏按钮依赖 `WM_NCHITTEST`/`WM_NCLBUTTONUP`）与 DWM 属性，
/// 保证普通启动、无感启动首次开窗、二次唤醒三条路径完全一致且只初始化一次。返回当前 HWND（0 表示尚未创建）。
fn setup_native_window(
    ui: &AppWindow,
    hwnd_cell: &AtomicIsize,
    frame: &WindowFrame<AppWindow>,
    dark: bool,
    win11: bool,
) -> isize {
    let hwnd = hwnd_cell.load(Ordering::SeqCst);
    if hwnd != 0 {
        return hwnd;
    }
    let found = own_window_hwnd(ui);
    if found == 0 {
        return 0;
    }
    hwnd_cell.store(found, Ordering::SeqCst);
    restore_native_frame(found as _);
    window_attributes(dark, win11).apply(found as _);
    frame.apply_to_hwnd(windows::Win32::Foundation::HWND(found as *mut std::ffi::c_void));
    ui.set_is_backdrop_active(win11);
    log(format!("native window ready: hwnd={found}"));
    found
}

/// 按本进程 PID 单次枚举主窗口 HWND（非阻塞，找不到由上层下轮 100ms 对账重试）。
/// 严格匹配标题含 `"PetitPlanet FPS+"` 且尺寸合理的顶层窗口：进程内还有 Slint/托盘创建的 18×18 可见辅助窗口，
/// 绝不能用“无标题可见窗口”兜底，否则子类化和 DWM 材质会挂错窗口。
fn find_own_hwnd() -> isize {
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsWindow,
    };

    struct Ctx {
        pid: u32,
        matched: isize,
    }
    unsafe extern "system" fn enum_cb(hwnd: *mut core::ffi::c_void, lparam: isize) -> i32 {
        let ctx = unsafe { &mut *(lparam as *mut Ctx) };
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        if pid == ctx.pid && unsafe { IsWindow(hwnd) } != 0 {
            let mut title = [0u16; 128];
            let len = unsafe { GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32) };
            if len > 0 {
                let s = String::from_utf16_lossy(&title[..len as usize]);
                if s.contains("PetitPlanet FPS+") {
                    let mut r: RECT = unsafe { std::mem::zeroed() };
                    if unsafe { GetWindowRect(hwnd, &mut r) } != 0 && (r.right - r.left) >= 400 {
                        ctx.matched = hwnd as isize;
                        return 0;
                    }
                }
            }
        }
        1
    }

    let mut ctx = Ctx {
        pid: unsafe { GetCurrentProcessId() },
        matched: 0,
    };
    unsafe { EnumWindows(Some(enum_cb), &mut ctx as *mut Ctx as isize) };
    ctx.matched
}
