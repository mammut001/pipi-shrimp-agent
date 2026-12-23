//! "A newer pipishrimp is out": at most one check a day against the public GitHub releases, in
//! the background when the chat starts; the result is shown at the next start. Nothing about the
//! user is sent (an anonymous GET with a `pipishrimp/<version>` user agent).
//! Off with `PIPISHRIMP_NO_UPDATE_CHECK=1`, when `CI` is set, and with `--offline`.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const RELEASES_URL: &str =
    "https://api.github.com/repos/mammut001/pipi-shrimp-agent/releases?per_page=30";
const RELEASES_PAGE: &str = "https://github.com/mammut001/pipi-shrimp-agent/releases";
const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
pub const DISABLE_ENV: &str = "PIPISHRIMP_NO_UPDATE_CHECK";

#[derive(serde::Serialize, serde::Deserialize, Default, Debug, PartialEq)]
struct Cache {
    checked_at: u64,
    latest: Option<String>,
}

pub fn disabled() -> bool {
    let set = |k: &str| std::env::var(k).is_ok_and(|v| !v.is_empty() && v != "0");
    set(DISABLE_ENV) || set("CI") || set("PIPISHRIMP_OFFLINE")
}

fn cache_path() -> Option<PathBuf> {
    let dir = match std::env::var("PIPI_SHRIMP_DATA_DIR") {
        Ok(d) if !d.is_empty() => PathBuf::from(d),
        _ => dirs::cache_dir()?.join("pipishrimp"),
    };
    Some(dir.join("update-check.json"))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn read_cache() -> Cache {
    cache_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

/// The newest `cli-vX.Y.Z` release (not a draft or pre-release) in a GitHub releases list.
fn latest_from_releases(json: &str) -> Option<semver::Version> {
    let list: Vec<serde_json::Value> = serde_json::from_str(json).ok()?;
    list.iter()
        .filter(|r| !r["draft"].as_bool().unwrap_or(false))
        .filter(|r| !r["prerelease"].as_bool().unwrap_or(false))
        .filter_map(|r| r["tag_name"].as_str()?.strip_prefix("cli-v"))
        .filter_map(|v| semver::Version::parse(v).ok())
        .max()
}

/// How to upgrade this binary: Homebrew when it was installed by Homebrew.
fn upgrade_hint() -> String {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.canonicalize().ok())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    if exe.contains("/Cellar/") || exe.contains("/homebrew/") || exe.contains("/linuxbrew/") {
        "brew upgrade pipishrimp".into()
    } else {
        format!("download it from {RELEASES_PAGE}")
    }
}

fn notice_for(cache: &Cache, current: &str) -> Option<String> {
    let latest = semver::Version::parse(cache.latest.as_deref()?).ok()?;
    let current = semver::Version::parse(current).ok()?;
    (latest > current).then(|| {
        format!(
            "pipishrimp {latest} is out (you have {current}): {}",
            upgrade_hint()
        )
    })
}

/// The "newer version" line from the last check, if there is one.
pub fn notice(current: &str) -> Option<String> {
    if disabled() {
        return None;
    }
    notice_for(&read_cache(), current)
}

/// What `doctor` says about updates.
pub fn status(current: &str) -> String {
    if disabled() {
        return "update check off".into();
    }
    status_for(&read_cache(), current)
}

fn status_for(cache: &Cache, current: &str) -> String {
    let read_a_list = cache
        .latest
        .as_deref()
        .is_some_and(|v| semver::Version::parse(v).is_ok());
    match (notice_for(cache, current), cache.checked_at) {
        (Some(n), _) => n,
        (None, 0) => "not checked yet (checked once a day when the chat starts)".into(),
        (None, _) if !read_a_list => "the last check could not read the release list".into(),
        (None, _) => format!("{current} is the newest release"),
    }
}

/// Start the daily check in the background (no-op when it ran in the last day or is off).
pub fn refresh_in_background(current: &str) {
    if disabled() || now().saturating_sub(read_cache().checked_at) < CHECK_EVERY.as_secs() {
        return;
    }
    let ua = format!("pipishrimp/{current}");
    tokio::spawn(async move {
        let Ok(client) = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .user_agent(ua)
            .build()
        else {
            return;
        };
        let latest = match client.get(RELEASES_URL).send().await {
            Ok(r) if r.status().is_success() => r
                .text()
                .await
                .ok()
                .and_then(|t| latest_from_releases(&t))
                .map(|v| v.to_string()),
            _ => None,
        };
        // Also recorded on failure: no retry storm while offline, try again tomorrow.
        let cache = Cache {
            checked_at: now(),
            latest: latest.or(read_cache().latest),
        };
        if let (Some(p), Ok(text)) = (cache_path(), serde_json::to_string(&cache)) {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(p, text);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_stable_cli_release_wins() {
        let json = r#"[
            {"tag_name":"cli-v0.1.5","draft":false,"prerelease":false},
            {"tag_name":"cli-v0.2.0","draft":true,"prerelease":false},
            {"tag_name":"cli-v0.1.7-beta.1","draft":false,"prerelease":true},
            {"tag_name":"cli-v0.1.6","draft":false,"prerelease":false},
            {"tag_name":"desktop-v9.0.0","draft":false,"prerelease":false}
        ]"#;
        assert_eq!(latest_from_releases(json).unwrap().to_string(), "0.1.6");
        assert_eq!(latest_from_releases("not json"), None);
    }

    #[test]
    fn a_failed_check_does_not_claim_to_be_up_to_date() {
        let c = |latest: Option<&str>| Cache {
            checked_at: 1,
            latest: latest.map(String::from),
        };
        assert_eq!(
            status_for(&c(None), "0.1.5"),
            "the last check could not read the release list"
        );
        assert_eq!(
            status_for(&c(Some("0.1.5")), "0.1.5"),
            "0.1.5 is the newest release"
        );
        assert!(status_for(&Cache::default(), "0.1.5").starts_with("not checked yet"));
    }

    #[test]
    fn a_notice_only_for_a_newer_version() {
        let c = |v: &str| Cache {
            checked_at: 1,
            latest: Some(v.into()),
        };
        let n = notice_for(&c("0.1.6"), "0.1.5").unwrap();
        assert!(
            n.starts_with("pipishrimp 0.1.6 is out (you have 0.1.5): "),
            "{n}"
        );
        assert_eq!(notice_for(&c("0.1.5"), "0.1.5"), None);
        assert_eq!(notice_for(&c("0.1.4"), "0.1.5"), None);
        assert_eq!(notice_for(&Cache::default(), "0.1.5"), None);
    }
}
