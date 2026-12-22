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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LaunchSource {
    Auto,
    MainUi,
    Tray,
}

pub fn run() {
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
                    let h = windows::Win32::Foundation::HWND(hwnd as *mut std::ffi::c_void);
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

    let controls = ui.global::<WindowControls>();
    controls.set_ui_scale(ui_scale);

    // 固定尺寸：只保留最小化 / 关闭
    let buttons = TitlebarButtons {
        show_minimize: true,
        show_maximize: false,
        show_close: true,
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
    }

    // ---- 引擎通道 ----
    let (cmd_tx, cmd_rx) = mpsc::channel::<Command>();
    let (status_tx, status_rx) = mpsc::channel::<Status>();
    engine::writer::spawn(cmd_rx, status_tx);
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
    if initial_cfg.auto_start {
        trigger_launch_game(
            LaunchSource::Auto,
            &ui,
            &cfg_cell,
            &cmd_tx,
            &launch_tx,
            &launching,
            &launch_note_cell,
            &tray_ref,
            &hwnd_cell,
            &window_shown,
            &frame,
            hook_ok,
            win11,
            &anim_pulse,
            &anim_glow,
        );
    }

    // ---- 关闭：直接退出（只有最小化才收进托盘）----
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
    // run_event_loop_until_quit 下确保系统级关闭请求也能彻底退出进程
    {
        let cmd_tx = cmd_tx.clone();
        ui.window().on_close_requested(move || {
            cmd_tx.send(Command::Quit).ok();
            slint::quit_event_loop().ok();
            slint::CloseRequestResponse::HideWindow
        });
    }

    // ---- 最小化：不进任务栏，直接收进托盘 ----
    // 注意：这里只能做原生 SW_HIDE，不能调 Slint 的 window().hide()。
    // Slint 在最后一个窗口不可见时会结束事件循环，进程会跟着退出（实测确实如此）。
    // 原生隐藏对 Slint 是透明的，事件循环照常跑，托盘还能把窗口叫回来。
    {
        let hwnd_cell = Arc::clone(&hwnd_cell);
        let anim_pulse = Rc::clone(&anim_pulse);
        let anim_glow = Rc::clone(&anim_glow);
        controls.on_minimize(move || {
            hide_to_tray(&hwnd_cell, &anim_pulse, &anim_glow);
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
        let cfg_cell = Rc::clone(&cfg_cell);
        let cmd_tx = cmd_tx.clone();
        let launch_tx = launch_tx.clone();
        let launching = Rc::clone(&launching);
        let launch_note_cell = Rc::clone(&launch_note_cell);
        let tray_ref = Rc::clone(&tray_ref);
        let hwnd_cell = Arc::clone(&hwnd_cell);
        let window_shown = Rc::clone(&window_shown);
        let frame_for_launch = frame.clone();
        let anim_pulse = Rc::clone(&anim_pulse);
        let anim_glow = Rc::clone(&anim_glow);
        ui.on_launch_game(move || {
            let Some(u) = weak.upgrade() else { return };
            trigger_launch_game(
                LaunchSource::MainUi,
                &u,
                &cfg_cell,
                &cmd_tx,
                &launch_tx,
                &launching,
                &launch_note_cell,
                &tray_ref,
                &hwnd_cell,
                &window_shown,
                &frame_for_launch,
                hook_ok,
                win11,
                &anim_pulse,
                &anim_glow,
            );
        });
    }
    {
        let cmd_tx = cmd_tx.clone();
        let weak = ui.as_weak();
        let cfg_cell = Rc::clone(&cfg_cell);
        ui.on_preset(move |v| {
            let v = (v as u32).clamp(FPS_MIN, FPS_MAX);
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
                    u.set_target(v as i32);
                    u.set_custom_text(SharedString::from(""));
                }
                _ => {
                    u.set_custom_text(SharedString::from(format!("{}", u.get_target())));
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
        let cmd_tx = cmd_tx.clone();
        let launch_tx = launch_tx.clone();
        let launching_for_poll = Rc::clone(&launching);
        let cfg_for_poll = Rc::clone(&cfg_cell);
        let hwnd_cell = Arc::clone(&hwnd_cell);
        let anim_pulse = Rc::clone(&anim_pulse);
        let anim_glow = Rc::clone(&anim_glow);
        let dark_state = Rc::new(RefCell::new((dark, 0u32)));
        let tray_for_poll = Rc::clone(&tray_ref);
        let launch_note_for_poll = Rc::clone(&launch_note_cell);
        let window_shown_for_poll = Rc::clone(&window_shown);
        let frame_for_poll = frame.clone();
        let game_seen_running = Rc::new(Cell::new(false));
        let exit_confirm_ticks = Rc::new(Cell::new(0u32));
        let proc_check_tick = Rc::new(Cell::new(0u32));
        poll.start(TimerMode::Repeated, Duration::from_millis(100), move || {
            let Some(u) = weak.upgrade() else { return };

            // 启动游戏结果（自动 / 主界面 / 托盘共用）
            while let Ok((source, res)) = launch_rx.try_recv() {
                launching_for_poll.set(false);
                u.set_launching(false);
                match res {
                    Ok(LaunchOutcome::AlreadyRunning) => {
                        config::log_event("检测到游戏已在运行，跳过重复启动，直接应用帧率解锁");
                        *launch_note_for_poll.borrow_mut() = None;
                        crate::tray::set_tooltip(
                            tray_for_poll.as_ref().as_ref(),
                            "PetitPlanet FPS+ — 正在解锁帧率",
                        );
                        if source != LaunchSource::Auto
                            && window_shown_for_poll.get()
                            && cfg_for_poll.borrow().minimize_on_launch
                        {
                            hide_to_tray(&hwnd_cell, &anim_pulse, &anim_glow);
                            config::log_event("已按设置将主窗口最小化到系统托盘");
                        }
                    }
                    Ok(LaunchOutcome::Launched(pid)) => {
                        config::log_event(format!("游戏已启动（PID={pid:?}），等待加载并应用帧率解锁"));
                        *launch_note_for_poll.borrow_mut() = None;
                        crate::tray::set_tooltip(
                            tray_for_poll.as_ref().as_ref(),
                            "PetitPlanet FPS+ — 已启动游戏，等待解锁",
                        );
                        if source != LaunchSource::Auto
                            && window_shown_for_poll.get()
                            && cfg_for_poll.borrow().minimize_on_launch
                        {
                            hide_to_tray(&hwnd_cell, &anim_pulse, &anim_glow);
                            config::log_event("已按设置将主窗口最小化到系统托盘");
                        }
                    }
                    Err(err) => {
                        let msg = match source {
                            LaunchSource::Auto => format!("自动启动失败：{err}"),
                            LaunchSource::MainUi | LaunchSource::Tray => err,
                        };
                        config::log_event(&msg);
                        *launch_note_for_poll.borrow_mut() = Some(msg.clone());
                        u.set_note(SharedString::from(msg.as_str()));
                        crate::tray::set_tooltip(
                            tray_for_poll.as_ref().as_ref(),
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
                    *launch_note_for_poll.borrow_mut() = None;
                }
                if !s.note.is_empty() {
                    u.set_note(SharedString::from(s.note));
                } else if let Some(ln) = launch_note_for_poll.borrow().as_ref() {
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
                        if launching_for_poll.get() {
                            "PetitPlanet FPS+ — 正在启动游戏".to_string()
                        } else if let Some(ln) = launch_note_for_poll.borrow().as_ref() {
                            format!("PetitPlanet FPS+ — {ln}")
                        } else {
                            "PetitPlanet FPS+ — 等待游戏启动".to_string()
                        }
                    }
                };
                crate::tray::set_tooltip(tray_for_poll.as_ref().as_ref(), &tip);
            }

            // 同步托盘菜单“启动游戏”项状态
            if let Some(t) = tray_for_poll.as_ref().as_ref() {
                if launching_for_poll.get() {
                    t.set_launch_state(false, "正在启动游戏...");
                } else if u.get_state() != 0 {
                    t.set_launch_state(false, "游戏已在运行");
                } else {
                    t.set_launch_state(true, "启动游戏");
                }
            }

            // 关闭游戏后自动退出（含未进登录页即退出的场景：每 500ms 探测进程，连续 2 次确认退出）
            let auto_exit_on = cfg_for_poll.borrow().auto_exit;
            let p_tick = proc_check_tick.get().wrapping_add(1);
            proc_check_tick.set(p_tick);
            if u.get_state() != 0 {
                game_seen_running.set(true);
                exit_confirm_ticks.set(0);
            } else if auto_exit_on && !launching_for_poll.get() && !u.get_settings_open() {
                if p_tick % 5 == 0 {
                    if engine::process::is_game_exe_running() {
                        game_seen_running.set(true);
                        exit_confirm_ticks.set(0);
                    } else if game_seen_running.get() {
                        let ticks = exit_confirm_ticks.get() + 1;
                        if ticks >= 2 {
                            config::log_event("检测到游戏已关闭，按设置自动退出本程序");
                            cmd_tx.send(Command::Quit).ok();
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

            // 托盘事件
            while let Ok(ev) = tray_icon::TrayIconEvent::receiver().try_recv() {
                if let tray_icon::TrayIconEvent::Click {
                    button: tray_icon::MouseButton::Left,
                    button_state: tray_icon::MouseButtonState::Up,
                    ..
                } = ev
                {
                    show_window(
                        &u,
                        &hwnd_cell,
                        &window_shown_for_poll,
                        &frame_for_poll,
                        hook_ok,
                        win11,
                    );
                    resume_animation(&anim_pulse, &anim_glow);
                }
            }
            while let Ok(ev) = muda::MenuEvent::receiver().try_recv() {
                if let Some(t) = tray_for_poll.as_ref().as_ref() {
                    if ev.id == t.show_id {
                        show_window(
                            &u,
                            &hwnd_cell,
                            &window_shown_for_poll,
                            &frame_for_poll,
                            hook_ok,
                            win11,
                        );
                        resume_animation(&anim_pulse, &anim_glow);
                    } else if ev.id == t.launch_id {
                        trigger_launch_game(
                            LaunchSource::Tray,
                            &u,
                            &cfg_for_poll,
                            &cmd_tx,
                            &launch_tx,
                            &launching_for_poll,
                            &launch_note_for_poll,
                            &tray_for_poll,
                            &hwnd_cell,
                            &window_shown_for_poll,
                            &frame_for_poll,
                            hook_ok,
                            win11,
                            &anim_pulse,
                            &anim_glow,
                        );
                    } else if ev.id == t.quit_id {
                        cmd_tx.send(Command::Quit).ok();
                        slint::quit_event_loop().ok();
                    }
                }
            }

            // 动画与真实可见性对账：仅在主窗口已创建后按 IsWindowVisible 启停，
            // 未创建前始终保持停止，避免后台空转。
            if window_shown_for_poll.get() {
                let hwnd = hwnd_cell.load(Ordering::SeqCst);
                if hwnd != 0 {
                    let visible = unsafe {
                        windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible(hwnd as _)
                    } != 0;
                    if visible {
                        resume_animation(&anim_pulse, &anim_glow);
                    } else {
                        anim_pulse.stop();
                        anim_glow.stop();
                    }
                }
            } else {
                anim_pulse.stop();
                anim_glow.stop();
            }

            // 暗色模式跟随（每 2s 检查一次）
            let mut st = dark_state.borrow_mut();
            st.1 += 1;
            if st.1 % 20 == 0 {
                let now_dark = platform::is_system_dark_mode();
                if now_dark != st.0 {
                    st.0 = now_dark;
                    u.global::<Theme>().set_dark(now_dark);
                    let hwnd = hwnd_cell.load(Ordering::SeqCst);
                    if hwnd != 0 {
                        window_attributes(now_dark, win11).apply(hwnd as _);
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
    let glow = Rc::clone(&anim_glow);
    {
        let weak = ui.as_weak();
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
                let ga = if u.global::<Theme>().get_dark() { 0.34 } else { 0.92 };
                let ca = (ga * 255.0) as u8;
                u.set_g1t(aurora_color(out[0].0, ca));
                u.set_g2t(aurora_color(out[1].0, ca));
                u.set_g4t(aurora_color(out[3].0, ca));
                u.set_g1x(out[0].0);
                u.set_g1y(out[0].1);
                u.set_g1s(out[0].2);
                u.set_g1a(out[0].3);
                u.set_g2x(out[1].0);
                u.set_g2y(out[1].1);
                u.set_g2s(out[1].2);
                u.set_g2a(out[1].3);
                u.set_g3x(out[2].0);
                u.set_g3y(out[2].1);
                u.set_g3s(out[2].2);
                u.set_g3a(out[2].3);
                u.set_g4x(out[3].0);
                u.set_g4y(out[3].1);
                u.set_g4s(out[3].2);
                u.set_g4a(out[3].3);
            }
        });
    }

    if start_hidden {
        anim_pulse.stop();
        anim_glow.stop();
    }

    slint::run_event_loop_until_quit().expect("event loop");
    cmd_tx.send(Command::Quit).ok();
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
    u.set_settings_open(true);
}

#[allow(clippy::too_many_arguments)]
fn trigger_launch_game(
    source: LaunchSource,
    ui: &AppWindow,
    cfg_cell: &Rc<RefCell<Config>>,
    cmd_tx: &mpsc::Sender<Command>,
    launch_tx: &mpsc::Sender<(LaunchSource, Result<LaunchOutcome, String>)>,
    launching: &Rc<Cell<bool>>,
    launch_note_cell: &Rc<RefCell<Option<String>>>,
    tray_ref: &Rc<Option<crate::tray::TrayHandle>>,
    hwnd_cell: &Arc<AtomicIsize>,
    window_shown: &Rc<Cell<bool>>,
    frame: &WindowFrame<AppWindow>,
    hook_ok: bool,
    win11: bool,
    anim_pulse: &Rc<Timer>,
    anim_glow: &Rc<Timer>,
) {
    if launching.get() {
        return;
    }
    if source != LaunchSource::Auto && ui.get_state() != 0 {
        config::log_event("检测到游戏已在运行，忽略重复启动请求");
        return;
    }

    let configured = cfg_cell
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
                let mut cfg = cfg_cell.borrow_mut();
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
        *launch_note_cell.borrow_mut() = Some(msg.to_string());
        ui.set_note(SharedString::from(msg));
        crate::tray::set_tooltip(
            tray_ref.as_ref().as_ref(),
            &format!("PetitPlanet FPS+ — {msg}"),
        );
        if source == LaunchSource::Tray {
            show_window(ui, hwnd_cell, window_shown, frame, hook_ok, win11);
            resume_animation(anim_pulse, anim_glow);
        }
        open_settings_panel(ui, cfg_cell, Some((msg, true)));
        return;
    }

    cmd_tx.send(Command::Start).ok();
    launching.set(true);
    ui.set_launching(true);
    if let Some(t) = tray_ref.as_ref().as_ref() {
        t.set_launch_state(false, "正在启动游戏...");
    }

    let target_fps = ui.get_target();
    config::log_event(format!(
        "开始启动游戏（{source:?}）：path={game_path:?} target_fps={target_fps}"
    ));

    let tx = launch_tx.clone();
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

/// 将主窗口原生隐藏进系统托盘并停止动画（不能调 Slint 的 window().hide()）。
fn hide_to_tray(hwnd_cell: &Arc<AtomicIsize>, anim_pulse: &Timer, anim_glow: &Timer) {
    let mut hwnd = hwnd_cell.load(Ordering::SeqCst);
    if hwnd == 0 {
        hwnd = find_own_hwnd();
        if hwnd != 0 {
            hwnd_cell.store(hwnd, Ordering::SeqCst);
        }
    }
    if hwnd != 0 {
        anim_pulse.stop();
        anim_glow.stop();
        log("minimize: 收进托盘（动画已停）");
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(
                hwnd as _,
                windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE,
            );
        }
    } else {
        log("minimize: 找不到 hwnd，动画未停");
    }
}

/// 从托盘打开或恢复主窗口。
/// 若处于静默启动后首次打开（`window_shown == false`），则此刻才即时安装 CBT Hook 并创建显示窗口。
fn show_window(
    ui: &AppWindow,
    hwnd_cell: &Arc<AtomicIsize>,
    window_shown: &Rc<Cell<bool>>,
    frame: &WindowFrame<AppWindow>,
    _hook_ok: bool,
    win11: bool,
) {
    use i_slint_backend_winit::WinitWindowAccessor;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SetForegroundWindow, ShowWindow, SW_RESTORE,
    };
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    if !window_shown.get() {
        window_shown.set(true);
        let dark = ui.global::<Theme>().get_dark();
        let hook_guard = platform::CbtHookGuard::install(
            Some("PetitPlanet FPS+".to_string()),
            {
                let frame = frame.clone();
                let hwnd_cell = Arc::clone(hwnd_cell);
                move |hwnd: windows_sys::Win32::Foundation::HWND| {
                    hwnd_cell.store(hwnd as isize, Ordering::SeqCst);
                    restore_native_frame(hwnd);
                    window_attributes(dark, win11).apply(hwnd as _);
                    let h = windows::Win32::Foundation::HWND(hwnd as *mut std::ffi::c_void);
                    frame.apply_to_hwnd(h);
                }
            },
        )
        .ok();

        let ui_scale = ui.get_ui_scale();
        platform::center_component_on_active_monitor(ui, BASE_W * ui_scale, BASE_H * ui_scale);
        ui.show().ok();

        // 若 CBT Hook 未在 ui.show() 同步触发，直接提取 winit 精确 HWND（兜底 find_own_hwnd）补挂子类化与 DWM 属性
        let mut hwnd = hwnd_cell.load(Ordering::SeqCst);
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
                hwnd_cell.store(hwnd, Ordering::SeqCst);
                restore_native_frame(hwnd as _);
                window_attributes(dark, win11).apply(hwnd as _);
                let h = windows::Win32::Foundation::HWND(hwnd as *mut std::ffi::c_void);
                frame.apply_to_hwnd(h);
                ui.set_is_backdrop_active(win11);
            }
        }
        drop(hook_guard);
        if hwnd != 0 {
            unsafe {
                SetForegroundWindow(hwnd as _);
            }
        }
        return;
    }

    let mut hwnd = hwnd_cell.load(Ordering::SeqCst);
    if hwnd == 0 {
        hwnd = find_own_hwnd();
        if hwnd != 0 {
            hwnd_cell.store(hwnd, Ordering::SeqCst);
        }
    }
    if hwnd != 0 {
        unsafe {
            ShowWindow(hwnd as _, SW_RESTORE);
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
