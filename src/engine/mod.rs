pub mod locate;
#[cfg(target_os = "windows")]
pub mod process;
#[cfg(target_os = "windows")]
pub mod writer;

/// 引擎对外状态快照（UI 只读）。
#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    pub state: State,
    /// 用户开启解锁的意图状态（护栏暂停/断线重连期间仍为 true，区别于 State::Running）
    pub running: bool,
    pub pid: u32,
    pub method: Method,
    pub mem_value: u32,
    pub writes: u64,
    pub note: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum State {
    Waiting,
    Attached,
    Running,
    Guard,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Method {
    None,
    Known,
    Signature,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            state: State::Waiting,
            running: false,
            pid: 0,
            method: Method::None,
            mem_value: 0,
            writes: 0,
            note: String::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum Command {
    SetTarget(u32),
    Start,
    Stop,
    Quit,
}

pub const FPS_MIN: u32 = 5;
pub const FPS_MAX: u32 = 1000;
pub const WRITE_INTERVAL_MS: u64 = 500;
