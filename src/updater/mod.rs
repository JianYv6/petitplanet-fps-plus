//! 版本检查与在线更新总控模块。
//!
//! - 默认更新源指向官方上游仓库 `JianYv6/petitplanet-fps-plus`；
//! - 开发/测试时可通过环境变量临时覆盖（无需改代码或重新编译）：
//!   - `PETITPLANET_UPDATE_REPO=owner/repo`：切换目标 GitHub 仓库；
//!   - `PETITPLANET_UPDATE_API_URL=http://127.0.0.1:8080/latest.json`：指向本地 Mock 接口；
//!   - `PETITPLANET_FAKE_VERSION=0.4.0`：模拟当前版本以触发完整更新闭环（重启新进程时会自动清除）。

pub mod http;
pub mod replace;
pub mod version;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::config::UpdateMirrorMode;

/// 默认正式发布仓库（上游主仓）。
pub const DEFAULT_REPO: &str = "JianYv6/petitplanet-fps-plus";

/// 默认发布资产名（用于 API 限流 302 降级时拼接下载链接）。
const DEFAULT_ASSET_NAME: &str = "PetitPlanetFPS+.exe";

/// 自动静默检查的最小时间间隔（6 小时），避免频繁开关软件触发 GitHub 限流。
pub const AUTO_CHECK_INTERVAL_SECS: u64 = 6 * 3600;

/// 内置 GitHub 下载加速前缀池（仅用于加速 `github.com` 下载链接，下载后结合官方 SHA-256 严格校验）。
const BUILTIN_MIRRORS: &[&str] = &[
    "https://gh-proxy.com/",
    "https://ghfast.top/",
    "https://ghproxy.net/",
];

/// 解析后的可更新版本详情。
#[derive(Clone, Debug)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub body: String,
    pub html_url: String,
    pub download_url: String,
    pub asset_size: Option<u64>,
    pub expected_sha256: Option<String>,
    pub from_fallback: bool,
}

/// UI 线程发往更新工作线程的指令。
pub enum UpdateCommand {
    Check {
        manual: bool,
        mirror_mode: UpdateMirrorMode,
        mirror_url: String,
    },
    Download {
        release: ReleaseInfo,
        mirror_mode: UpdateMirrorMode,
        mirror_url: String,
    },
    Shutdown,
}

/// 更新工作线程回报给 UI 线程的事件。
#[derive(Clone, Debug)]
pub enum UpdateEvent {
    CheckStarted {
        manual: bool,
    },
    UpToDate {
        manual: bool,
        current: String,
        latest: String,
    },
    UpdateAvailable {
        manual: bool,
        current: String,
        release: ReleaseInfo,
    },
    CheckFailed {
        manual: bool,
        error: String,
        releases_url: String,
    },
    DownloadStarted {
        via_label: String,
    },
    DownloadProgress {
        downloaded: u64,
        total: Option<u64>,
        speed_bps: u64,
        via_label: String,
    },
    Verifying,
    ReadyToRestart {
        new_exe_path: PathBuf,
        old_exe_path: PathBuf,
        tag_name: String,
    },
    DownloadCancelled,
    DownloadFailed {
        error: String,
        releases_url: String,
    },
}

/// 更新工作线程句柄。
pub struct UpdaterHandle {
    pub cmd_tx: mpsc::Sender<UpdateCommand>,
    pub event_rx: mpsc::Receiver<UpdateEvent>,
    cancel_flag: Arc<AtomicBool>,
}

impl UpdaterHandle {
    /// 立即请求取消当前正在进行的下载。
    pub fn cancel_download(&self) {
        self.cancel_flag.store(true, Ordering::Relaxed);
    }
}

/// 解析目标更新仓库（优先级：运行期环境变量 > 编译期环境变量 > 默认上游主仓）。
pub fn target_repo() -> String {
    if let Ok(v) = std::env::var("PETITPLANET_UPDATE_REPO") {
        let trimmed = v.trim();
        if !trimmed.is_empty() && trimmed.contains('/') {
            return trimmed.to_string();
        }
    }
    if let Some(v) = option_env!("PETITPLANET_UPDATE_REPO") {
        let trimmed = v.trim();
        if !trimmed.is_empty() && trimmed.contains('/') {
            return trimmed.to_string();
        }
    }
    DEFAULT_REPO.to_string()
}

/// 目标仓库的 Releases 网页地址。
pub fn releases_page_url() -> String {
    format!("https://github.com/{}/releases", target_repo())
}

/// 当前 Unix 时间戳（秒）。
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 判断是否达到启动自动检查节流条件（测试环境变量存在时跳过节流，方便反复联调）。
pub fn should_auto_check(last_check: u64) -> bool {
    if std::env::var_os("PETITPLANET_UPDATE_API_URL").is_some()
        || std::env::var_os("PETITPLANET_FAKE_VERSION").is_some()
    {
        return true;
    }
    now_unix_secs().saturating_sub(last_check) >= AUTO_CHECK_INTERVAL_SECS
}

/// 启动后台更新工作线程。
pub fn spawn() -> UpdaterHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel::<UpdateCommand>();
    let (event_tx, event_rx) = mpsc::channel::<UpdateEvent>();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let cancel_worker = Arc::clone(&cancel_flag);

    let _ = std::thread::Builder::new()
        .name("updater-worker".into())
        .spawn(move || {
            worker_loop(cmd_rx, event_tx, cancel_worker);
        });

    UpdaterHandle {
        cmd_tx,
        event_rx,
        cancel_flag,
    }
}

fn worker_loop(
    cmd_rx: mpsc::Receiver<UpdateCommand>,
    event_tx: mpsc::Sender<UpdateEvent>,
    cancel_flag: Arc<AtomicBool>,
) {
    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            UpdateCommand::Check {
                manual,
                mirror_mode,
                mirror_url,
            } => {
                let _ = event_tx.send(UpdateEvent::CheckStarted { manual });
                handle_check(manual, mirror_mode, &mirror_url, &event_tx);
            }
            UpdateCommand::Download {
                release,
                mirror_mode,
                mirror_url,
            } => {
                cancel_flag.store(false, Ordering::Relaxed);
                handle_download(&release, mirror_mode, &mirror_url, &cancel_flag, &event_tx);
            }
            UpdateCommand::Shutdown => break,
        }
    }
}

fn handle_check(
    manual: bool,
    mirror_mode: UpdateMirrorMode,
    mirror_url: &str,
    event_tx: &mpsc::Sender<UpdateEvent>,
) {
    let current_raw = version::current_version_raw();
    let current_display = version::format_display(&current_raw);
    let releases_url = releases_page_url();

    match fetch_latest_release(mirror_mode, mirror_url) {
        Ok(release) => {
            if version::is_newer(&release.tag_name, &current_raw) {
                let _ = event_tx.send(UpdateEvent::UpdateAvailable {
                    manual,
                    current: current_display,
                    release,
                });
            } else {
                let _ = event_tx.send(UpdateEvent::UpToDate {
                    manual,
                    current: current_display,
                    latest: version::format_display(&release.tag_name),
                });
            }
        }
        Err(error) => {
            let _ = event_tx.send(UpdateEvent::CheckFailed {
                manual,
                error,
                releases_url,
            });
        }
    }
}

fn fetch_latest_release(
    mirror_mode: UpdateMirrorMode,
    mirror_url: &str,
) -> Result<ReleaseInfo, String> {
    // 1. 本地 Mock / 自定义 API 地址覆盖（仅调试测试用）
    if let Ok(mock_url) = std::env::var("PETITPLANET_UPDATE_API_URL") {
        let trimmed = mock_url.trim();
        if !trimmed.is_empty() {
            return fetch_release_from_api_url(trimmed, 10_000);
        }
    }

    let repo = target_repo();
    let api_url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let first_err = match fetch_release_from_api_url(&api_url, 10_000) {
        Ok(rel) => return Ok(rel),
        Err(err) => err,
    };

    // 2. API 失败或限流时：尝试通过 `github.com/{repo}/releases/latest` 的 302 Location 探测 tag
    let latest_web_url = format!("https://github.com/{repo}/releases/latest");
    if let Ok(rel) = probe_release_via_redirect(&repo, &latest_web_url, 8_000) {
        return Ok(rel);
    }

    // 3. 若用户启用了自动或自定义镜像，尝试通过镜像探测 `/releases/latest` 或 API
    for candidate_mirror in collect_mirror_prefixes(mirror_mode, mirror_url) {
        if let Some(mirrored_web) = http::apply_mirror(&latest_web_url, &candidate_mirror)
            && let Ok(rel) = probe_release_via_redirect(&repo, &mirrored_web, 8_000)
        {
            return Ok(rel);
        }
    }

    Err(first_err)
}

fn fetch_release_from_api_url(url: &str, timeout_ms: u32) -> Result<ReleaseInfo, String> {
    let headers = [
        ("Accept", "application/vnd.github+json"),
        ("X-GitHub-Api-Version", "2022-11-28"),
    ];
    let resp = http::get_bytes(url, &headers, timeout_ms, 512 * 1024).map_err(|e| e.to_string())?;
    if resp.status == 404 {
        return Err("未找到正式发布版本（HTTP 404）".to_string());
    }
    if resp.status == 403 || resp.status == 429 {
        return Err(format!("GitHub API 请求频率受限（HTTP {}）", resp.status));
    }
    if resp.status != 200 {
        return Err(format!("版本接口返回异常（HTTP {}）", resp.status));
    }

    let text = String::from_utf8(resp.body).map_err(|_| "版本接口返回的文本编码无效".to_string())?;
    let parsed = http::parse_release_json(&text)?;
    if parsed.draft || parsed.prerelease {
        return Err("当前最新条目为预发布/草稿版本，已忽略".to_string());
    }
    let asset = parsed
        .asset
        .ok_or_else(|| "新版本发布页中未找到可下载的 .exe 安装包".to_string())?;

    let html_url = if parsed.html_url.is_empty() {
        format!(
            "https://github.com/{}/releases/tag/{}",
            target_repo(),
            parsed.tag_name
        )
    } else {
        parsed.html_url
    };

    Ok(ReleaseInfo {
        tag_name: parsed.tag_name,
        body: parsed.body,
        html_url,
        download_url: asset.download_url,
        asset_size: asset.size,
        expected_sha256: asset.sha256,
        from_fallback: false,
    })
}

fn probe_release_via_redirect(
    repo: &str,
    probe_url: &str,
    timeout_ms: u32,
) -> Result<ReleaseInfo, String> {
    let loc = http::probe_redirect_location(probe_url, timeout_ms)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "重定向响应缺少 Location".to_string())?;
    let tag = extract_tag_from_redirect_url(&loc)
        .ok_or_else(|| "无法从重定向链接解析版本号".to_string())?;
    let html_url = format!("https://github.com/{repo}/releases/tag/{tag}");
    let download_url =
        format!("https://github.com/{repo}/releases/download/{tag}/{DEFAULT_ASSET_NAME}");
    Ok(ReleaseInfo {
        body: "（当前网络未获取到更新说明，可点击下方链接前往 GitHub 查看完整日志）".to_string(),
        html_url,
        download_url,
        asset_size: None,
        expected_sha256: None,
        tag_name: tag,
        from_fallback: true,
    })
}

/// 从 `.../releases/tag/v0.5fx` 形式的重定向 URL 中提取 tag 名。
pub fn extract_tag_from_redirect_url(location: &str) -> Option<String> {
    let marker = "/releases/tag/";
    let idx = location.find(marker)?;
    let tail = &location[idx + marker.len()..];
    let tag = tail.split(['?', '#', '/']).next()?.trim();
    if tag.is_empty() {
        None
    } else {
        Some(tag.to_string())
    }
}

/// 根据加速模式构建本次下载的候选 URL 列表（`(url, via_label)`）。
pub fn build_download_candidates(
    raw_url: &str,
    mirror_mode: UpdateMirrorMode,
    mirror_url: &str,
) -> Vec<(String, String)> {
    // 非 github.com 链接（如本地 Mock `127.0.0.1`）直接直连，不套镜像
    let is_github = http::parse_url(raw_url)
        .map(|u| {
            let h = u.host.to_ascii_lowercase();
            h == "github.com" || h.ends_with(".github.com") || h.ends_with(".githubusercontent.com")
        })
        .unwrap_or(false);

    if !is_github {
        return vec![(raw_url.to_string(), http::host_label(raw_url))];
    }

    let mut out = Vec::new();
    match mirror_mode {
        UpdateMirrorMode::Direct => {
            out.push((raw_url.to_string(), "GitHub 直连".to_string()));
        }
        UpdateMirrorMode::Auto => {
            out.push((raw_url.to_string(), "GitHub 直连".to_string()));
            for m in BUILTIN_MIRRORS {
                if let Some(u) = http::apply_mirror(raw_url, m) {
                    let label = format!("镜像 {}", http::host_label(&u));
                    out.push((u, label));
                }
            }
        }
        UpdateMirrorMode::Custom => {
            if let Some(u) = http::apply_mirror(raw_url, mirror_url) {
                let label = format!("自定义镜像 {}", http::host_label(&u));
                out.push((u, label));
            }
            // 自定义地址为空或格式无效时兜底直连
            if out.is_empty() {
                out.push((raw_url.to_string(), "GitHub 直连".to_string()));
            }
        }
    }
    out
}

fn collect_mirror_prefixes(mirror_mode: UpdateMirrorMode, mirror_url: &str) -> Vec<String> {
    match mirror_mode {
        UpdateMirrorMode::Direct => Vec::new(),
        UpdateMirrorMode::Auto => BUILTIN_MIRRORS.iter().map(|s| (*s).to_string()).collect(),
        UpdateMirrorMode::Custom => {
            let trimmed = mirror_url.trim();
            if trimmed.is_empty() {
                Vec::new()
            } else {
                vec![trimmed.to_string()]
            }
        }
    }
}

fn handle_download(
    release: &ReleaseInfo,
    mirror_mode: UpdateMirrorMode,
    mirror_url: &str,
    cancel_flag: &AtomicBool,
    event_tx: &mpsc::Sender<UpdateEvent>,
) {
    let current_exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            let _ = event_tx.send(UpdateEvent::DownloadFailed {
                error: format!("无法定位当前程序路径：{e}"),
                releases_url: release.html_url.clone(),
            });
            return;
        }
    };

    if let Err(err) = replace::ensure_exe_dir_writable(&current_exe) {
        let _ = event_tx.send(UpdateEvent::DownloadFailed {
            error: err,
            releases_url: release.html_url.clone(),
        });
        return;
    }

    let tmp_path = replace::temp_download_path(&current_exe);
    let candidates = build_download_candidates(&release.download_url, mirror_mode, mirror_url);

    let mut last_error = String::from("未能连接到任何下载节点");
    let mut downloaded_ok = false;

    for (idx, (url, via_label)) in candidates.iter().enumerate() {
        if cancel_flag.load(Ordering::Relaxed) {
            let _ = std::fs::remove_file(&tmp_path);
            let _ = event_tx.send(UpdateEvent::DownloadCancelled);
            return;
        }

        let _ = event_tx.send(UpdateEvent::DownloadStarted {
            via_label: via_label.clone(),
        });

        // 多候选自动回退时，首个节点用较短超时（10s），单节点或最后一个节点给 20s
        let timeout_ms = if candidates.len() > 1 && idx + 1 < candidates.len() {
            10_000
        } else {
            20_000
        };

        let start = Instant::now();
        let mut last_emit = Instant::now() - Duration::from_millis(200);
        let mut last_bytes: u64 = 0;
        let mut speed_bps: u64 = 0;
        let fallback_total = release.asset_size;

        let res = http::download_to_file(url, &tmp_path, timeout_ms, cancel_flag, |done, total| {
            let now = Instant::now();
            let elapsed = now.duration_since(last_emit);
            if elapsed >= Duration::from_millis(120) || (total.is_some() && Some(done) == total) {
                let dt = elapsed.as_secs_f64().max(0.05);
                let delta = done.saturating_sub(last_bytes);
                let inst_speed = (delta as f64 / dt) as u64;
                speed_bps = if speed_bps == 0 {
                    inst_speed
                } else {
                    (speed_bps * 3 + inst_speed) / 4
                };
                if speed_bps == 0 && done > 0 {
                    let total_dt = now.duration_since(start).as_secs_f64().max(0.1);
                    speed_bps = (done as f64 / total_dt) as u64;
                }
                last_bytes = done;
                last_emit = now;
                let _ = event_tx.send(UpdateEvent::DownloadProgress {
                    downloaded: done,
                    total: total.or(fallback_total),
                    speed_bps,
                    via_label: via_label.clone(),
                });
            }
        });

        match res {
            Ok(_) => {
                downloaded_ok = true;
                break;
            }
            Err(http::HttpError::Cancelled) => {
                let _ = std::fs::remove_file(&tmp_path);
                let _ = event_tx.send(UpdateEvent::DownloadCancelled);
                return;
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp_path);
                last_error = format!("{via_label} 失败：{e}");
            }
        }
    }

    if !downloaded_ok {
        let _ = event_tx.send(UpdateEvent::DownloadFailed {
            error: last_error,
            releases_url: release.html_url.clone(),
        });
        return;
    }

    let _ = event_tx.send(UpdateEvent::Verifying);

    if let Err(err) = replace::verify_downloaded_exe(&tmp_path, release.expected_sha256.as_deref()) {
        let _ = std::fs::remove_file(&tmp_path);
        let _ = event_tx.send(UpdateEvent::DownloadFailed {
            error: err,
            releases_url: release.html_url.clone(),
        });
        return;
    }

    match replace::apply_downloaded_exe(&current_exe, &tmp_path) {
        Ok(old_exe_path) => {
            let _ = event_tx.send(UpdateEvent::ReadyToRestart {
                new_exe_path: current_exe,
                old_exe_path,
                tag_name: release.tag_name.clone(),
            });
        }
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            let _ = event_tx.send(UpdateEvent::DownloadFailed {
                error: err,
                releases_url: release.html_url.clone(),
            });
        }
    }
}

/// 将字节数格式化为人类可读的大小文本（如 `3.42 MB`）。
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= MB {
        format!("{:.2} MB", bytes as f64 / MB)
    } else if bytes as f64 >= KB {
        format!("{:.1} KB", bytes as f64 / KB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_tag_from_github_redirect() {
        assert_eq!(
            extract_tag_from_redirect_url("https://github.com/JianYv6/petitplanet-fps-plus/releases/tag/v0.5fx"),
            Some("v0.5fx".to_string())
        );
        assert_eq!(
            extract_tag_from_redirect_url("https://gh-proxy.com/https://github.com/JianYv6/petitplanet-fps-plus/releases/tag/v0.6.0?ref=1"),
            Some("v0.6.0".to_string())
        );
        assert_eq!(extract_tag_from_redirect_url("https://github.com/JianYv6/petitplanet-fps-plus/releases"), None);
    }

    #[test]
    fn builds_candidates_by_mirror_mode() {
        let gh = "https://github.com/JianYv6/petitplanet-fps-plus/releases/download/v0.5fx/PetitPlanetFPS+.exe";
        let direct = build_download_candidates(gh, UpdateMirrorMode::Direct, "");
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].0, gh);

        let auto = build_download_candidates(gh, UpdateMirrorMode::Auto, "");
        assert_eq!(auto.len(), 1 + BUILTIN_MIRRORS.len());
        assert_eq!(auto[0].0, gh);
        assert!(auto[1].0.starts_with(BUILTIN_MIRRORS[0]));

        let custom = build_download_candidates(gh, UpdateMirrorMode::Custom, "https://my.mirror/");
        assert_eq!(custom.len(), 1);
        assert_eq!(custom[0].0, format!("https://my.mirror/{gh}"));

        // 本地 Mock URL 不应套用镜像
        let local = build_download_candidates("http://127.0.0.1:8080/app.exe", UpdateMirrorMode::Auto, "");
        assert_eq!(local.len(), 1);
        assert_eq!(local[0].0, "http://127.0.0.1:8080/app.exe");
    }

    #[test]
    fn formats_bytes_human_readable() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KB");
        assert_eq!(format_bytes(7_990_123), "7.62 MB");
    }
}
