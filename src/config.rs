//! 配置文件读写（零外部依赖的极简 key=value 格式）。
//! 配置文件保存在 Windows 标准应用配置目录（`%APPDATA%\PetitPlanetFPS+\config.ini`），
//! 兼容并自动迁移旧版游戏目录下的 `PetitPlanetFPS+.ini`，不生成任何 .log 文件；默认帧率为 120。

use std::path::{Path, PathBuf};

use crate::engine::{FPS_MAX, FPS_MIN};

const APP_CONFIG_DIR_NAME: &str = "PetitPlanetFPS+";
const CONFIG_FILE_NAME: &str = "config.ini";
#[cfg(target_os = "windows")]
const LEGACY_CONFIG_FILE_NAME: &str = "PetitPlanetFPS+.ini";

/// 在线更新下载加速模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateMirrorMode {
    /// 优先直连 GitHub（遵循系统代理），连接失败或超时后自动回退到内置镜像加速。
    Auto,
    /// 仅直连 GitHub（遵循系统代理），不尝试内置镜像。
    Direct,
    /// 使用用户自定义的加速地址前缀/模板。
    Custom,
}

impl UpdateMirrorMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Direct => "direct",
            Self::Custom => "custom",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "direct" => Some(Self::Direct),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }

    pub fn to_index(self) -> i32 {
        match self {
            Self::Auto => 0,
            Self::Direct => 1,
            Self::Custom => 2,
        }
    }

    pub fn from_index(idx: i32) -> Self {
        match idx {
            1 => Self::Direct,
            2 => Self::Custom,
            _ => Self::Auto,
        }
    }
}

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
    /// 启动时是否自动静默检查软件更新（默认开启）。
    pub auto_check_update: bool,
    /// 用户选择“跳过此版本”的版本号标签（仅屏蔽静默提示，手动检查仍会展示）。
    pub ignored_version: String,
    /// 更新下载加速模式（默认自动：直连优先，失败切内置镜像）。
    pub update_mirror_mode: UpdateMirrorMode,
    /// 自定义加速地址前缀或模板（如 `https://ghfast.top/` 或 `https://mirror.example.com/?url={url}`）。
    pub update_mirror_url: String,
    /// 上次自动检查更新的 Unix 时间戳（秒），用于节流避免触发 GitHub 限流。
    pub last_update_check: u64,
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
            auto_check_update: true,
            ignored_version: String::new(),
            update_mirror_mode: UpdateMirrorMode::Auto,
            update_mirror_url: String::new(),
            last_update_check: 0,
        }
    }
}

fn non_empty_path(p: Option<PathBuf>) -> Option<PathBuf> {
    p.filter(|path| !path.as_os_str().is_empty())
}

fn resolve_config_path_from(
    appdata: Option<PathBuf>,
    local_appdata: Option<PathBuf>,
    userprofile: Option<PathBuf>,
) -> Option<PathBuf> {
    let base = non_empty_path(appdata)
        .or_else(|| non_empty_path(local_appdata))
        .or_else(|| non_empty_path(userprofile).map(|p| p.join("AppData").join("Roaming")))?;
    Some(base.join(APP_CONFIG_DIR_NAME).join(CONFIG_FILE_NAME))
}

/// 配置文件路径：`%APPDATA%\PetitPlanetFPS+\config.ini`（依次回退 `%LOCALAPPDATA%` 与 `%USERPROFILE%\AppData\Roaming`）。
pub fn config_path() -> Option<PathBuf> {
    resolve_config_path_from(
        std::env::var_os("APPDATA").map(PathBuf::from),
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
        std::env::var_os("USERPROFILE").map(PathBuf::from),
    )
}

#[cfg(target_os = "windows")]
fn legacy_game_config_path() -> Option<PathBuf> {
    let exe = crate::engine::process::detect_game_path()?;
    let dir = Path::new(&exe).parent()?;
    Some(dir.join(LEGACY_CONFIG_FILE_NAME))
}

#[cfg(not(target_os = "windows"))]
fn legacy_game_config_path() -> Option<PathBuf> {
    None
}

fn save_to_path(path: &Path, cfg: &Config) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // 先写同目录临时文件再 rename 原子替换，防止写入中途崩溃/断电留下半截损坏的 ini
    let tmp = path.with_extension("ini.tmp");
    if std::fs::write(&tmp, serialize(cfg)).and_then(|_| std::fs::rename(&tmp, path)).is_ok() {
        return Ok(());
    }
    let _ = std::fs::remove_file(&tmp);
    std::fs::write(path, serialize(cfg))
}

fn load_with_legacy(primary: Option<&Path>, legacy: Option<&Path>) -> Config {
    if let Some(path) = primary
        && let Ok(text) = std::fs::read_to_string(path)
    {
        return parse(&text);
    }
    if let Some(legacy_path) = legacy
        && let Ok(text) = std::fs::read_to_string(legacy_path)
    {
        let cfg = parse(&text);
        if let Some(path) = primary {
            let _ = save_to_path(path, &cfg);
        }
        return cfg;
    }
    Config::default()
}

/// 读取配置；若新目录暂无配置则尝试从旧版游戏目录配置迁移，失败时返回默认值（默认 120 帧）。
pub fn load() -> Config {
    load_with_legacy(config_path().as_deref(), legacy_game_config_path().as_deref())
}

/// 保存配置到 Windows 标准应用配置目录。
pub fn save(cfg: &Config) -> std::io::Result<()> {
    let Some(path) = config_path() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "无法解析 Windows 应用配置目录",
        ));
    };
    save_to_path(&path, cfg)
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
            "auto_check_update" => {
                if let Some(b) = parse_bool(val) {
                    cfg.auto_check_update = b;
                }
            }
            "ignored_version" => cfg.ignored_version = val.to_string(),
            "update_mirror_mode" => {
                if let Some(mode) = UpdateMirrorMode::from_str(val) {
                    cfg.update_mirror_mode = mode;
                }
            }
            "update_mirror_url" => cfg.update_mirror_url = val.to_string(),
            "last_update_check" => {
                if let Ok(ts) = val.parse::<u64>() {
                    cfg.last_update_check = ts;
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
target_fps={}\r\n\
auto_check_update={}\r\n\
ignored_version={}\r\n\
update_mirror_mode={}\r\n\
update_mirror_url={}\r\n\
last_update_check={}\r\n",
        cfg.game_path.trim(),
        cfg.auto_start,
        cfg.auto_minimize,
        cfg.minimize_on_launch,
        cfg.auto_exit,
        target,
        cfg.auto_check_update,
        cfg.ignored_version.trim(),
        cfg.update_mirror_mode.as_str(),
        cfg.update_mirror_url.trim(),
        cfg.last_update_check,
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
        assert!(cfg.auto_check_update);
        assert_eq!(cfg.ignored_version, "");
        assert_eq!(cfg.update_mirror_mode, UpdateMirrorMode::Auto);
        assert_eq!(cfg.update_mirror_url, "");
        assert_eq!(cfg.last_update_check, 0);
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
            auto_check_update: false,
            ignored_version: "v0.6.0".to_string(),
            update_mirror_mode: UpdateMirrorMode::Custom,
            update_mirror_url: "https://mirror.example.com/".to_string(),
            last_update_check: 1_760_000_000,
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

    #[test]
    fn legacy_window_opacity_is_ignored() {
        // 旧版 config.ini 残留的 window_opacity 必须被忽略，窗口始终完全不透明
        let cfg = parse("window_opacity = 25\n");
        assert!(!serialize(&cfg).contains("window_opacity"));
    }

    #[test]
    fn resolves_windows_config_dir_priority() {
        let p1 = resolve_config_path_from(
            Some(PathBuf::from(r"C:\Users\Demo\AppData\Roaming")),
            Some(PathBuf::from(r"C:\Users\Demo\AppData\Local")),
            Some(PathBuf::from(r"C:\Users\Demo")),
        );
        assert_eq!(
            p1,
            Some(
                PathBuf::from(r"C:\Users\Demo\AppData\Roaming")
                    .join("PetitPlanetFPS+")
                    .join("config.ini")
            )
        );

        let p2 = resolve_config_path_from(
            Some(PathBuf::new()),
            Some(PathBuf::from(r"C:\Users\Demo\AppData\Local")),
            Some(PathBuf::from(r"C:\Users\Demo")),
        );
        assert_eq!(
            p2,
            Some(
                PathBuf::from(r"C:\Users\Demo\AppData\Local")
                    .join("PetitPlanetFPS+")
                    .join("config.ini")
            )
        );

        let p3 = resolve_config_path_from(
            None,
            Some(PathBuf::new()),
            Some(PathBuf::from(r"C:\Users\Demo")),
        );
        assert_eq!(
            p3,
            Some(
                PathBuf::from(r"C:\Users\Demo")
                    .join("AppData")
                    .join("Roaming")
                    .join("PetitPlanetFPS+")
                    .join("config.ini")
            )
        );

        assert_eq!(resolve_config_path_from(None, None, None), None);
    }

    #[test]
    fn save_creates_parent_dirs_and_migrates_legacy_config() {
        let root = std::env::temp_dir().join(format!(
            "petitplanet_fps_cfg_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let primary = root.join("Roaming").join("PetitPlanetFPS+").join("config.ini");
        let legacy = root.join("Game").join("PetitPlanetFPS+.ini");

        let legacy_cfg = Config {
            game_path: r"D:\Games\PetitPlanet\PetitPlanet.exe".to_string(),
            auto_start: true,
            auto_minimize: false,
            minimize_on_launch: true,
            auto_exit: true,
            target_fps: 144,
            ..Config::default()
        };
        save_to_path(&legacy, &legacy_cfg).expect("write legacy config");

        // 新路径不存在时自动读取旧路径并迁移到新路径
        let loaded = load_with_legacy(Some(&primary), Some(&legacy));
        assert_eq!(loaded, legacy_cfg);
        assert!(primary.is_file());

        // 更新新路径后优先读取新路径
        let updated = Config {
            target_fps: 240,
            ..legacy_cfg
        };
        save_to_path(&primary, &updated).expect("update primary config");
        assert_eq!(load_with_legacy(Some(&primary), Some(&legacy)), updated);

        let _ = std::fs::remove_dir_all(&root);
    }
}
