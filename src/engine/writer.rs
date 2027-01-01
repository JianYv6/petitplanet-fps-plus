//! 引擎线程：等待游戏 → 连接定位 → 护栏校验 → 持续写入。

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::time::{Duration, Instant};

use super::process::{self, read_u32, write_u32};
use super::{locate, Command, Method, State, Status, FPS_MAX, FPS_MIN, WRITE_INTERVAL_MS};

/// 停止解锁 / 退出软件时固定还原的帧率上限（游戏原生默认 60 帧，固定写回 60，不跟随临时界面限制值）。
pub const DEFAULT_RESTORE_FPS: u32 = 60;

/// 判断停止解锁时是否应把内存写回默认上限 60。
/// 仅当「本进程确实被我们写入过」且「当前内存可读且数值在帧率护栏内（地址仍有效）」时返回 `Some(60)`。
fn plan_restore_default(current_mem: Option<u32>, wrote_pid: Option<u32>, session_pid: u32) -> Option<u32> {
    if wrote_pid != Some(session_pid) {
        return None;
    }
    match current_mem {
        Some(v) if locate::looks_like_cap(v) => Some(DEFAULT_RESTORE_FPS),
        _ => None,
    }
}

struct Session {
    handle: isize,
    pid: u32,
    base: u64,
    addr: u64,
    method: Method,
}

impl Session {
    fn attach() -> Option<Self> {
        let pid = process::find_game_pid()?;
        let handle = process::open_game(pid)?;
        // module_base 失败（游戏刚启动 DLL 尚未加载等）时必须先关闭已打开的进程句柄，否则每次重试泄漏一个句柄
        let Some(base) = process::module_base(pid, "UnityPlayer.dll") else {
            unsafe { windows_sys::Win32::Foundation::CloseHandle(handle as _) };
            return None;
        };
        match locate::locate(handle, base) {
            Some((addr, method)) => Some(Self { handle, pid, base, addr, method }),
            None => {
                unsafe { windows_sys::Win32::Foundation::CloseHandle(handle as _) };
                None
            }
        }
    }

    /// 停止解锁/退出时把内存写回固定默认上限 60，返回写后实际读回的值。
    fn restore_default_cap(&mut self, wrote_pid: Option<u32>) -> Option<u32> {
        let cur = read_u32(self.handle, self.addr);
        let to_write = plan_restore_default(cur, wrote_pid, self.pid)?;
        if write_u32(self.handle, self.addr, to_write) {
            Some(read_u32(self.handle, self.addr).unwrap_or(to_write))
        } else {
            None
        }
    }

    fn close(self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.handle as _) };
    }
}

pub fn spawn(cmd_rx: Receiver<Command>, status_tx: Sender<Status>) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("fps-engine".into())
        .spawn(move || run(cmd_rx, status_tx))
        .expect("spawn engine thread")
}

fn waiting_attach_hint(game_running: bool) -> &'static str {
    if game_running {
        "已找到游戏进程，正在定位帧率地址…"
    } else {
        ""
    }
}

fn wait_cmd(cmd_rx: &Receiver<Command>, dur: Duration, next_cmd: &mut Option<Command>) {
    match cmd_rx.recv_timeout(dur) {
        Ok(cmd) => *next_cmd = Some(cmd),
        Err(RecvTimeoutError::Timeout) => {}
        Err(RecvTimeoutError::Disconnected) => *next_cmd = Some(Command::Quit),
    }
}

fn run(cmd_rx: Receiver<Command>, status_tx: Sender<Status>) {
    let mut target: u32 = 120;
    let mut running = false;
    let mut session: Option<Session> = None;
    // 记录当前被写入过的游戏 PID：放在 Session 外面，断线重连更换 Session 后依然记得需要还原
    let mut wrote_pid: Option<u32> = None;
    let mut status = Status::default();
    let mut last_emit = Instant::now();
    let mut last_write = Instant::now();
    let mut guard_note = String::new();
    let mut next_cmd: Option<Command> = None;

    macro_rules! emit {
        ($force:expr) => {{
            status.running = running;
            if $force || last_emit.elapsed() >= Duration::from_millis(200) {
                if status_tx.send(status.clone()).is_err() {
                    return;
                }
                last_emit = Instant::now();
            }
        }};
    }

    loop {
        // ---- 指令 ----
        while let Some(cmd) = next_cmd.take().or_else(|| match cmd_rx.try_recv() {
            Ok(c) => Some(c),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Command::Quit),
        }) {
            match cmd {
                Command::SetTarget(v) => target = v.clamp(FPS_MIN, FPS_MAX),
                Command::Start => running = true,
                Command::Stop => {
                    running = false;
                    if status.state == State::Running {
                        status.state = State::Attached;
                    }
                    emit!(true);
                }
                Command::Quit => {
                    if let Some(mut s) = session.take() {
                        let _ = s.restore_default_cap(wrote_pid);
                        s.close();
                    }
                    return;
                }
            }
        }

        // ---- 连接 ----
        if session.is_none() {
            if let Some(s) = Session::attach() {
                // 若换了新的游戏进程（旧进程已退出），旧进程的写入记录作废
                if wrote_pid.is_some() && wrote_pid != Some(s.pid) {
                    wrote_pid = None;
                }
                status.pid = s.pid;
                status.method = s.method;
                status.mem_value = read_u32(s.handle, s.addr).unwrap_or(0);
                status.state = if running { State::Running } else { State::Attached };
                status.note.clear();
                session = Some(s);
                emit!(true);
            } else {
                if status.state != State::Waiting {
                    status = Status::default();
                    emit!(true);
                } else {
                    // 区分「真没开游戏」与「游戏已开但地址还没定位到」：通过卡片下方提示位告知真实原因
                    let hint = waiting_attach_hint(process::is_game_exe_running());
                    if status.note != hint {
                        status.note = hint.to_string();
                        emit!(true);
                    }
                }
                wait_cmd(&cmd_rx, Duration::from_millis(400), &mut next_cmd);
                continue;
            }
        }

        let s = session.as_ref().unwrap();

        // ---- 护栏：写入前校验 ----
        let cur = read_u32(s.handle, s.addr);
        match cur {
            Some(v) if locate::looks_like_cap(v) => {
                status.mem_value = v;
                if status.state == State::Guard {
                    status.note.clear();
                    guard_note.clear();
                }
                status.state = if running { State::Running } else { State::Attached };
            }
            other => {
                // 值越界或读失败：暂停写入，尝试重新定位
                let reason = match other {
                    Some(v) => format!("当前值 {v} 超出护栏范围，已暂停写入"),
                    None => "读取失败，正在重新定位".to_string(),
                };
                if reason != guard_note {
                    guard_note = reason.clone();
                    status.note = reason;
                }
                status.state = State::Guard;
                emit!(true);

                if let Some(base) = process::module_base(s.pid, "UnityPlayer.dll")
                    && let Some((addr, method)) = locate::locate(s.handle, base)
                {
                    let s = session.as_mut().unwrap();
                    s.base = base;
                    s.addr = addr;
                    s.method = method;
                    status.method = method;
                    wait_cmd(&cmd_rx, Duration::from_millis(100), &mut next_cmd);
                    continue;
                }
                // 重定位失败：断开回到等待（局部 running / wrote_pid 不受影响，重连后据此继续或补还原 60）
                if let Some(s) = session.take() {
                    s.close();
                }
                status = Status::default();
                emit!(true);
                wait_cmd(&cmd_rx, Duration::from_millis(400), &mut next_cmd);
                continue;
            }
        }

        // ---- 停止还原：停止解锁后把内存写回固定默认上限 60 ----
        // 放在主循环而非 Stop 指令分支里：断连期间点停止也能在重连后自动补做这次还原。
        if !running && wrote_pid == Some(s.pid) {
            if let Some(s_mut) = session.as_mut()
                && let Some(v) = s_mut.restore_default_cap(wrote_pid)
            {
                status.mem_value = v;
            }
            wrote_pid = None;
            emit!(true);
        }

        // ---- 写入 ----
        // 只在值被游戏改回去时才写：地图、结算等界面会把 targetFrameRate 重新初始化，
        // 这里每轮都从内存读一次，发现漂了就补回去，没漂就一次都不碰。
        if running && status.mem_value != target && last_write.elapsed() >= Duration::from_millis(WRITE_INTERVAL_MS) {
            let s = session.as_mut().unwrap();
            if write_u32(s.handle, s.addr, target) {
                wrote_pid = Some(s.pid);
                status.writes += 1;
                status.mem_value = read_u32(s.handle, s.addr).unwrap_or(target);
                last_write = Instant::now();
                emit!(true);
            } else {
                // 进程退出 / 句柄失效
                if let Some(s) = session.take() {
                    s.close();
                }
                status = Status::default();
                emit!(true);
                continue;
            }
        }

        emit!(false);
        wait_cmd(&cmd_rx, Duration::from_millis(50), &mut next_cmd);
    }
}

#[cfg(test)]
mod tests {
    use super::{plan_restore_default, DEFAULT_RESTORE_FPS};

    #[test]
    fn restore_is_fixed_60_regardless_of_temp_map_30() {
        // 游戏原生 60 -> 解锁 120 -> 地图临时回落 30 -> 再补写 120：停止时始终固定写回 60
        assert_eq!(plan_restore_default(Some(120), Some(1001), 1001), Some(DEFAULT_RESTORE_FPS));
        assert_eq!(DEFAULT_RESTORE_FPS, 60);
    }

    #[test]
    fn no_restore_when_never_written_or_different_process() {
        assert_eq!(plan_restore_default(Some(120), None, 1001), None);
        assert_eq!(plan_restore_default(Some(120), Some(2002), 1001), None);
    }

    #[test]
    fn no_restore_when_current_mem_out_of_guard_or_unreadable() {
        assert_eq!(plan_restore_default(None, Some(1001), 1001), None);
        assert_eq!(plan_restore_default(Some(0), Some(1001), 1001), None);
        assert_eq!(plan_restore_default(Some(19), Some(1001), 1001), None);
        assert_eq!(plan_restore_default(Some(1001), Some(1001), 1001), None);
    }
}
