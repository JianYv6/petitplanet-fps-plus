//! 配置文件读写（零外部依赖的极简 key=value 格式，保存在 exe 同目录）。

use std::path::{Path, PathBuf};

use crate::engine::{FPS_MAX, FPS_MIN};

const CONFIG_FILE_NAME: &str = "petitplanet-fps-plus.ini";
const LOG_FILE_NAME: &str = "petitplanet-fps-plus.log";

/// 软件持久化配置。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// 目标游戏可执行文件路径（例如 `D:\Games\PetitPlanet\PetitPlanet.exe`）。
    pub game_path: String,
    /// 启动软件时是否自动启动游戏并解锁帧率（默认关闭）。
    pub auto_start: bool,
    /// 开启自动启动时，是否自动最小化到系统托盘（默认开启）。
    pub auto_minimize: bool,
    /// 从主界面/托盘手动启动游戏成功后，是否自动最小化到系统托盘（默认关闭）。
    pub minimize_on_launch: bool,
    /// 检测到游戏关闭后，是否自动退出本程序（默认关闭）。
    pub auto_exit: bool,
    /// 目标帧率上限（默认 120）。
    pub target_fps: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            game_path: String::new(),
            auto_start: false,
            auto_minimize: true,
            minimize_on_launch: false,
            auto_exit: false,
            target_fps: 120,
        }
    }
}

/// 配置文件所在目录：优先 exe 同目录，失败则回退到当前工作目录。
pub fn app_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn config_path() -> PathBuf {
    app_dir().join(CONFIG_FILE_NAME)
}

pub fn log_path() -> PathBuf {
    app_dir().join(LOG_FILE_NAME)
}

/// 读取配置；文件不存在或解析失败时返回默认值，绝不阻塞启动。
pub fn load() -> Config {
    let path = config_path();
    match std::fs::read_to_string(&path) {
        Ok(text) => parse(&text),
        Err(_) => Config::default(),
    }
}

/// 保存配置到 exe 同目录。
pub fn save(cfg: &Config) -> std::io::Result<()> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(path, serialize(cfg))
}

/// 追加一条带时间戳的事件日志（用于记录自动启动、失败原因等）。
/// 写入失败时静默忽略，不得影响软件正常运行。
pub fn log_event(msg: impl std::fmt::Display) {
    use std::io::Write;
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path())
    {
        let _ = writeln!(f, "[{secs}] {msg}");
    }
}

pub fn parse(text: &str) -> Config {
    let mut cfg = Config::default();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "game_path" => cfg.game_path = val.to_string(),
            "auto_start" => {
                if let Some(b) = parse_bool(val) {
                    cfg.auto_start = b;
                }
            }
            "auto_minimize" => {
                if let Some(b) = parse_bool(val) {
                    cfg.auto_minimize = b;
                }
            }
            "minimize_on_launch" => {
                if let Some(b) = parse_bool(val) {
                    cfg.minimize_on_launch = b;
                }
            }
            "auto_exit" => {
                if let Some(b) = parse_bool(val) {
                    cfg.auto_exit = b;
                }
            }
            "target_fps" => {
                if let Ok(fps) = val.parse::<u32>() {
                    cfg.target_fps = fps.clamp(FPS_MIN, FPS_MAX);
                }
            }
            _ => {}
        }
    }
    cfg
}

pub fn serialize(cfg: &Config) -> String {
    let target = cfg.target_fps.clamp(FPS_MIN, FPS_MAX);
    format!(
        "# PetitPlanet FPS+ 配置文件\r\n\
game_path={}\r\n\
auto_start={}\r\n\
auto_minimize={}\r\n\
minimize_on_launch={}\r\n\
auto_exit={}\r\n\
target_fps={}\r\n",
        cfg.game_path.trim(),
        cfg.auto_start,
        cfg.auto_minimize,
        cfg.minimize_on_launch,
        cfg.auto_exit,
        target
    )
}

fn parse_bool(s: &str) -> Option<bool> {
    match s.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_disables_auto_start() {
        let cfg = Config::default();
        assert!(!cfg.auto_start);
        assert!(cfg.auto_minimize);
        assert!(!cfg.minimize_on_launch);
        assert!(!cfg.auto_exit);
        assert_eq!(cfg.game_path, "");
        assert_eq!(cfg.target_fps, 120);
    }

    #[test]
    fn roundtrip_with_windows_path_and_spaces() {
        let original = Config {
            game_path: r"D:\Games\星布谷地 Petit Planet\PetitPlanet.exe".to_string(),
            auto_start: true,
            auto_minimize: false,
            minimize_on_launch: true,
            auto_exit: true,
            target_fps: 165,
        };
        let text = serialize(&original);
        let parsed = parse(&text);
        assert_eq!(parsed, original);
    }

    #[test]
    fn parse_ignores_comments_and_clamps_fps() {
        let raw = "\
# comment
; another comment
invalid line without equals
auto_start = 1
auto_minimize = off
minimize_on_launch = yes
auto_exit = true
target_fps = 99999
unknown_key = foo
";
        let cfg = parse(raw);
        assert!(cfg.auto_start);
        assert!(!cfg.auto_minimize);
        assert!(cfg.minimize_on_launch);
        assert!(cfg.auto_exit);
        assert_eq!(cfg.target_fps, FPS_MAX);
        assert_eq!(cfg.game_path, "");
    }
}
