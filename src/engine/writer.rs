//! 引擎线程：等待游戏 → 连接定位 → 护栏校验 → 持续写入。

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::time::{Duration, Instant};

use super::process::{self, read_u32, write_u32};
use super::{locate, Command, Method, State, Status, FPS_MAX, FPS_MIN, WRITE_INTERVAL_MS};

/// 记录解锁前游戏的原生帧率上限与最近一次写入的值，用于停止/退出时安全还原。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct RestoreTracker {
    original_fps: Option<u32>,
    last_written: Option<u32>,
}

impl RestoreTracker {
    /// 写入前记录原值：若当前内存值不是目标值且不是我们上次写入的值，说明它来自游戏自身。
    fn note_before_write(&mut self, current_mem: u32, target: u32) {
        if current_mem != target && self.last_written != Some(current_mem) {
            self.original_fps = Some(current_mem);
        }
    }

    fn mark_written(&mut self, written: u32) {
        self.last_written = Some(written);
    }

    /// 仅当内存仍保持我们上次写入的值、且与原值不同时，返回需要还原的原值。
    fn restore_target(&self, current_mem: u32) -> Option<u32> {
        let orig = self.original_fps?;
        let last = self.last_written?;
        if current_mem == last && orig != current_mem {
            Some(orig)
        } else {
            None
        }
    }

    fn clear_written(&mut self) {
        self.last_written = None;
    }
}

struct Session {
    handle: isize,
    pid: u32,
    base: u64,
    addr: u64,
    method: Method,
    tracker: RestoreTracker,
}

impl Session {
    fn attach() -> Option<Self> {
        let pid = process::find_game_pid()?;
        let handle = process::open_game(pid)?;
        let base = process::module_base(pid, "UnityPlayer.dll")?;
        match locate::locate(handle, base) {
            Some((addr, method)) => Some(Self {
                handle,
                pid,
                base,
                addr,
                method,
                tracker: RestoreTracker::default(),
            }),
            None => {
                unsafe { windows_sys::Win32::Foundation::CloseHandle(handle as _) };
                None
            }
        }
    }

    fn restore_original(&mut self) -> Option<u32> {
        if self.tracker.last_written.is_none() {
            return None;
        }
        let cur = read_u32(self.handle, self.addr);
        let to_write = cur
            .filter(|&v| locate::looks_like_cap(v))
            .and_then(|v| self.tracker.restore_target(v));
        self.tracker.clear_written();
        if let Some(orig) = to_write {
            if write_u32(self.handle, self.addr, orig) {
                Some(read_u32(self.handle, self.addr).unwrap_or(orig))
            } else {
                None
            }
        } else {
            cur.filter(|&v| locate::looks_like_cap(v))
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
    let mut status = Status::default();
    let mut last_emit = Instant::now();
    let mut last_write = Instant::now();
    let mut guard_note = String::new();
    let mut next_cmd: Option<Command> = None;

    macro_rules! emit {
        ($force:expr) => {
            if $force || last_emit.elapsed() >= Duration::from_millis(200) {
                if status_tx.send(status.clone()).is_err() {
                    return;
                }
                last_emit = Instant::now();
            }
        };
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
                    if let Some(s) = session.as_mut() {
                        if let Some(v) = s.restore_original() {
                            status.mem_value = v;
                        }
                    }
                    if status.state == State::Running {
                        status.state = State::Attached;
                    }
                    emit!(true);
                }
                Command::Quit => {
                    if let Some(mut s) = session.take() {
                        let _ = s.restore_original();
                        s.close();
                    }
                    return;
                }
            }
        }

        // ---- 连接 ----
        if session.is_none() {
            if let Some(s) = Session::attach() {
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

                if let Some(base) = process::module_base(s.pid, "UnityPlayer.dll") {
                    if let Some((addr, method)) = locate::locate(s.handle, base) {
                        let s = session.as_mut().unwrap();
                        s.base = base;
                        if s.addr != addr {
                            s.tracker = RestoreTracker::default();
                        }
                        s.addr = addr;
                        s.method = method;
                        status.method = method;
                        wait_cmd(&cmd_rx, Duration::from_millis(100), &mut next_cmd);
                        continue;
                    }
                }
                // 重定位失败：断开，回到等待
                if let Some(s) = session.take() {
                    s.close();
                }
                status = Status::default();
                emit!(true);
                wait_cmd(&cmd_rx, Duration::from_millis(400), &mut next_cmd);
                continue;
            }
        }

        // ---- 写入 ----
        // 只在值被游戏改回去时才写：地图、结算等界面会把 targetFrameRate 重新初始化，
        // 这里每轮都从内存读一次，发现漂了就补回去，没漂就一次都不碰。
        if running && status.mem_value != target && last_write.elapsed() >= Duration::from_millis(WRITE_INTERVAL_MS) {
            let s = session.as_mut().unwrap();
            s.tracker.note_before_write(status.mem_value, target);
            if write_u32(s.handle, s.addr, target) {
                s.tracker.mark_written(target);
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
    use super::RestoreTracker;

    #[test]
    fn basic_capture_and_restore() {
        let mut tracker = RestoreTracker::default();
        tracker.note_before_write(60, 120);
        tracker.mark_written(120);
        assert_eq!(tracker.restore_target(120), Some(60));
    }

    #[test]
    fn target_change_while_running_preserves_original() {
        let mut tracker = RestoreTracker::default();
        tracker.note_before_write(60, 120);
        tracker.mark_written(120);

        tracker.note_before_write(120, 144);
        tracker.mark_written(144);
        assert_eq!(tracker.restore_target(144), Some(60));
    }

    #[test]
    fn game_updating_native_cap_updates_original() {
        let mut tracker = RestoreTracker::default();
        tracker.note_before_write(30, 120);
        tracker.mark_written(120);

        // 游戏自身把帧率改成了 60，随后工具重新写入 120
        tracker.note_before_write(60, 120);
        tracker.mark_written(120);
        assert_eq!(tracker.restore_target(120), Some(60));
    }

    #[test]
    fn noop_when_never_written_or_overwritten_by_game() {
        let mut tracker = RestoreTracker::default();
        assert_eq!(tracker.restore_target(60), None);

        tracker.note_before_write(60, 120);
        tracker.mark_written(120);
        // 游戏已经把内存改回 90，不应再盲写 60 覆盖游戏的新值
        assert_eq!(tracker.restore_target(90), None);
    }

    #[test]
    fn stop_then_restart_cycle() {
        let mut tracker = RestoreTracker::default();
        tracker.note_before_write(60, 120);
        tracker.mark_written(120);
        assert_eq!(tracker.restore_target(120), Some(60));
        tracker.clear_written();

        tracker.note_before_write(60, 144);
        tracker.mark_written(144);
        assert_eq!(tracker.restore_target(144), Some(60));
    }

    #[test]
    fn noop_when_original_equals_current_mem() {
        let mut tracker = RestoreTracker::default();
        tracker.note_before_write(60, 120);
        tracker.mark_written(120);

        tracker.note_before_write(120, 60);
        tracker.mark_written(60);
        assert_eq!(tracker.restore_target(60), None);
    }
}
