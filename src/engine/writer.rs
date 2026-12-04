//! 引擎线程：等待游戏 → 连接定位 → 护栏校验 → 持续写入。

use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use super::process::{self, read_u32, write_u32};
use super::{locate, Command, Method, State, Status, FPS_MAX, FPS_MIN, WRITE_INTERVAL_MS};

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
        let base = process::module_base(pid, "UnityPlayer.dll")?;
        match locate::locate(handle, base) {
            Some((addr, method)) => Some(Self { handle, pid, base, addr, method }),
            None => {
                unsafe { windows_sys::Win32::Foundation::CloseHandle(handle as _) };
                None
            }
        }
    }

    fn close(self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.handle as _) };
    }
}

pub fn spawn(cmd_rx: Receiver<Command>, status_tx: Sender<Status>) {
    std::thread::Builder::new()
        .name("fps-engine".into())
        .spawn(move || run(cmd_rx, status_tx))
        .expect("spawn engine thread");
}

fn run(cmd_rx: Receiver<Command>, status_tx: Sender<Status>) {
    let mut target: u32 = 120;
    let mut running = false;
    let mut session: Option<Session> = None;
    let mut status = Status::default();
    let mut last_emit = Instant::now();
    let mut last_write = Instant::now();
    let mut guard_note = String::new();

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
        loop {
            match cmd_rx.try_recv() {
                Ok(Command::SetTarget(v)) => target = v.clamp(FPS_MIN, FPS_MAX),
                Ok(Command::Start) => running = true,
                Ok(Command::Stop) => running = false,
                Ok(Command::Quit) => {
                    if let Some(s) = session.take() {
                        s.close();
                    }
                    return;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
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
                std::thread::sleep(Duration::from_millis(400));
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
                        s.addr = addr;
                        s.method = method;
                        status.method = method;
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                }
                // 重定位失败：断开，回到等待
                if let Some(s) = session.take() {
                    s.close();
                }
                status = Status::default();
                emit!(true);
                std::thread::sleep(Duration::from_millis(400));
                continue;
            }
        }

        // ---- 写入 ----
        // 只在值被游戏改回去时才写：地图、结算等界面会把 targetFrameRate 重新初始化，
        // 这里每轮都从内存读一次，发现漂了就补回去，没漂就一次都不碰。
        if running && status.mem_value != target && last_write.elapsed() >= Duration::from_millis(WRITE_INTERVAL_MS) {
            if write_u32(s.handle, s.addr, target) {
                status.writes += 1;
                status.mem_value = read_u32(s.handle, s.addr).unwrap_or(target);
                last_write = Instant::now();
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
        std::thread::sleep(Duration::from_millis(50));
    }
}
