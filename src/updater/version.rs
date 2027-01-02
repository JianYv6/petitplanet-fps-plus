//! 版本号解析、格式化与大小比较。
//! 兼容标准 SemVer（`v0.6.0`、`v0.6.0-beta.1`）以及项目历史 tag 命名
//! （`v0.5`、`v0.5fx`、`v0.3.0-fix.1`、`v0.2.0-launch.2`）。

use std::cmp::Ordering;

/// 当前运行版本的原始字符串（供版本比较与显示）。
/// 优先级：运行期测试变量 `PETITPLANET_FAKE_VERSION` > 编译期 `APP_VERSION_TAG` > `Cargo.toml` 版本。
pub fn current_version_raw() -> String {
    if let Ok(fake) = std::env::var("PETITPLANET_FAKE_VERSION") {
        let trimmed = fake.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Some(tag) = option_env!("APP_VERSION_TAG") {
        let trimmed = tag.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    env!("CARGO_PKG_VERSION").to_string()
}

/// 供界面展示的版本号（统一以 `v` 开头，例如 `v0.5.0` 或 `v0.5fx`）。
pub fn display_version() -> String {
    format_display(&current_version_raw())
}

/// 将任意版本标签标准化为带 `v` 前缀的展示文案。
pub fn format_display(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "v0.0.0".to_string();
    }
    if let Some(rest) = trimmed.strip_prefix('v').or_else(|| trimmed.strip_prefix('V')) {
        format!("v{rest}")
    } else {
        format!("v{trimmed}")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Ident {
    Num(u64),
    Text(String),
}

impl Ord for Ident {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Ident::Num(a), Ident::Num(b)) => a.cmp(b),
            (Ident::Num(_), Ident::Text(_)) => Ordering::Less,
            (Ident::Text(_), Ident::Num(_)) => Ordering::Greater,
            (Ident::Text(a), Ident::Text(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for Ident {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// 同一主版本号 `(major, minor, patch)` 下的修订阶段排序：
/// 预发布（`-alpha`/`-beta`/`-rc`） < 正式版（无后缀） < 热修补丁（`fx`/`-fix.1`/`-hotfix.1`/`-launch.1`）。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    PreRelease(Vec<Ident>),
    Release,
    PostFix(Vec<Ident>),
}

/// 解析后的可比较版本结构。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    stage: Stage,
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| self.stage.cmp(&other.stage))
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Version {
    /// 解析版本号字符串，失败返回 `None`。
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        let s = s.strip_prefix('v').or_else(|| s.strip_prefix('V')).unwrap_or(s);
        // 丢弃 SemVer 构建元数据（`+build`）
        let s = s.split('+').next()?.trim();
        if s.is_empty() {
            return None;
        }

        // 切出前导数字与点号组成的核心段（例如 `0.5fx` -> core="0.5", rest="fx"）
        let mut core_end = 0usize;
        for (idx, ch) in s.char_indices() {
            if ch.is_ascii_digit() || ch == '.' {
                core_end = idx + ch.len_utf8();
            } else {
                break;
            }
        }
        let core = s[..core_end].trim_end_matches('.');
        if core.is_empty() {
            return None;
        }
        let rest = s[core_end..].trim();

        let mut nums = core.split('.');
        let major = nums.next()?.parse::<u64>().ok()?;
        let minor = match nums.next() {
            Some(p) => p.parse::<u64>().ok()?,
            None => 0,
        };
        let patch = match nums.next() {
            Some(p) => p.parse::<u64>().ok()?,
            None => 0,
        };
        // 若出现第四段数字，直接拒收（避免乱码）
        if nums.next().is_some() {
            return None;
        }

        let stage = parse_stage(rest);
        Some(Self {
            major,
            minor,
            patch,
            stage,
        })
    }
}

fn parse_stage(rest: &str) -> Stage {
    let cleaned = rest.trim_start_matches(['-', '_', '.']);
    if cleaned.is_empty() {
        return Stage::Release;
    }

    let lower = cleaned.to_ascii_lowercase();
    let idents = tokenize_idents(&lower);
    let is_prerelease = lower.starts_with("alpha")
        || lower.starts_with("beta")
        || lower.starts_with("rc")
        || lower.starts_with("pre")
        || lower.starts_with("dev")
        || lower.starts_with("nightly")
        || lower.starts_with("preview");

    if is_prerelease {
        Stage::PreRelease(idents)
    } else {
        // `fx`, `fx2`, `fix.1`, `hotfix.2`, `launch.1` 等视作基于该版本的补丁/修订
        Stage::PostFix(idents)
    }
}

fn tokenize_idents(s: &str) -> Vec<Ident> {
    let mut out = Vec::new();
    for part in s.split(['.', '-', '_']).filter(|p| !p.is_empty()) {
        // 拆开粘连的字母与数字，如 `fx2` -> `fx`, `2`
        let mut cur = String::new();
        let mut cur_is_digit: Option<bool> = None;
        for ch in part.chars() {
            let d = ch.is_ascii_digit();
            if let Some(prev) = cur_is_digit
                && prev != d
            {
                push_ident(&mut out, &cur, prev);
                cur.clear();
            }
            cur.push(ch);
            cur_is_digit = Some(d);
        }
        if let Some(d) = cur_is_digit {
            push_ident(&mut out, &cur, d);
        }
    }
    out
}

fn push_ident(out: &mut Vec<Ident>, s: &str, is_digit: bool) {
    if is_digit
        && let Ok(n) = s.parse::<u64>()
    {
        out.push(Ident::Num(n));
        return;
    }
    out.push(Ident::Text(s.to_string()));
}

/// 严格判断远端版本是否高于当前版本（杜绝平级或降级死循环更新）。
pub fn is_newer(remote: &str, current: &str) -> bool {
    match (Version::parse(remote), Version::parse(current)) {
        (Some(r), Some(c)) => r > c,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_and_legacy_tags() {
        assert_eq!(Version::parse("v0.5"), Version::parse("0.5.0"));
        assert!(Version::parse("v0.5fx").is_some());
        assert!(Version::parse("v0.3.0-fix.1").is_some());
        assert!(Version::parse("v0.2.0-launch.2").is_some());
        assert!(Version::parse("not-a-version").is_none());
        assert!(Version::parse("").is_none());
    }

    #[test]
    fn orders_project_history_and_semver_correctly() {
        let ordered = [
            "v0.1",
            "v0.2",
            "v0.2.0-launch.1",
            "v0.2.0-launch.2",
            "v0.3",
            "v0.3.0-fix.1",
            "v0.4",
            "v0.5",
            "v0.5fx",
            "v0.5fx2",
            "v0.5.1-beta.1",
            "v0.5.1-rc.1",
            "v0.5.1",
            "v0.6.0-alpha.1",
            "v0.6.0-beta.2",
            "v0.6.0",
        ];
        for pair in ordered.windows(2) {
            assert!(
                is_newer(pair[1], pair[0]),
                "期望 {} > {}",
                pair[1],
                pair[0]
            );
            assert!(
                !is_newer(pair[0], pair[1]),
                "期望 {} 不大于 {}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn equal_versions_are_not_newer() {
        assert!(!is_newer("v0.5", "0.5.0"));
        assert!(!is_newer("v0.5fx", "0.5.0fx"));
        assert!(!is_newer("v0.6.0+20270102", "0.6.0"));
    }

    #[test]
    fn display_format_adds_v_prefix_once() {
        assert_eq!(format_display("0.5.0"), "v0.5.0");
        assert_eq!(format_display("v0.5fx"), "v0.5fx");
        assert_eq!(format_display("V1.2.3"), "v1.2.3");
    }
}
