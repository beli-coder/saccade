//! Self-updater: checks GitHub Releases for a newer build, downloads the Windows
//! executable, and swaps it in for the running copy.
//!
//! Version comparison and release parsing are portable and unit-tested; the
//! process hand-over (single instance, replacing the running .exe) lives in
//! `crate::platform::win` and `src/app.rs`.

use serde_json::Value;

/// The version this executable was built as (`Cargo.toml` version, bumped per
/// release). GitHub tags are `v` + this string.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

pub const RELEASES_LATEST_URL: &str = "https://api.github.com/repos/beli-coder/saccade/releases/latest";
pub const USER_AGENT: &str = "saccade-updater";

/// One downloadable release from the GitHub API.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    /// Version string without the leading `v`.
    pub version: String,
    pub asset_name: String,
    pub asset_url: String,
    pub asset_size: Option<u64>,
}

/// Does this asset name look like the Windows build?
pub fn is_windows_asset(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with("-win64.exe") || lower.ends_with(".exe")
}

/// Parse the GitHub `releases/latest` JSON. Picks the first `.exe` asset.
pub fn parse_release(v: &Value) -> Option<Release> {
    let tag = v.get("tag_name")?.as_str()?.trim().to_string();
    if tag.is_empty() {
        return None;
    }
    let version = tag.trim_start_matches(['v', 'V']).to_string();
    let assets = v.get("assets")?.as_array()?;
    let asset = assets
        .iter()
        .find(|a| a.get("name").and_then(|n| n.as_str()).map(is_windows_asset).unwrap_or(false))
        .or_else(|| assets.iter().find(|a| a.get("name").and_then(|n| n.as_str()).is_some()))?;
    let asset_name = asset.get("name")?.as_str()?.to_string();
    let asset_url = asset.get("browser_download_url")?.as_str()?.to_string();
    let asset_size = asset.get("size").and_then(|s| s.as_u64());
    Some(Release {
        tag,
        version,
        asset_name,
        asset_url,
        asset_size,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum PrePart {
    Numeric(u64),
    Text(String),
}

/// Parse a loose semver version such as `0.1.0` or `0.1.0-prealpha.8`.
/// Returns (major, minor, patch, prerelease parts).
fn parse_version(v: &str) -> Option<(u64, u64, u64, Vec<PrePart>)> {
    let v = v.trim().trim_start_matches(['v', 'V']);
    // Ignore build metadata.
    let core_and_pre = v.split('+').next().unwrap_or(v);
    let (core, pre) = match core_and_pre.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (core_and_pre, None),
    };
    let mut nums = core.split('.');
    let major = nums.next()?.parse().ok()?;
    let minor = nums.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    let patch = nums.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    let parts = pre
        .map(|p| {
            p.split('.')
                .map(|part| match part.parse::<u64>() {
                    Ok(n) => PrePart::Numeric(n),
                    Err(_) => PrePart::Text(part.to_ascii_lowercase()),
                })
                .collect()
        })
        .unwrap_or_default();
    Some((major, minor, patch, parts))
}

/// Semver-style ordering: a pre-release sorts before the same release, numeric
/// pre-release parts compare numerically (`prealpha.10` > `prealpha.9`).
pub fn is_newer(latest: &str, current: &str) -> bool {
    let (Some(a), Some(b)) = (parse_version(latest), parse_version(current)) else {
        return false;
    };
    if (a.0, a.1, a.2) != (b.0, b.1, b.2) {
        return (a.0, a.1, a.2) > (b.0, b.1, b.2);
    }
    match (a.3.is_empty(), b.3.is_empty()) {
        (true, true) => false,
        (true, false) => true,  // release > pre-release
        (false, true) => false, // pre-release < release
        (false, false) => {
            for (x, y) in a.3.iter().zip(b.3.iter()) {
                if x != y {
                    return match (x, y) {
                        (PrePart::Numeric(n), PrePart::Numeric(m)) => n > m,
                        (PrePart::Numeric(_), PrePart::Text(_)) => false,
                        (PrePart::Text(_), PrePart::Numeric(_)) => true,
                        (PrePart::Text(s), PrePart::Text(t)) => s > t,
                    };
                }
            }
            a.3.len() > b.3.len()
        }
    }
}

/// Fetch the latest release metadata.
pub async fn fetch_latest() -> Result<Release, String> {
    let client = reqwest::Client::builder()
        .user_agent(format!("{USER_AGENT}/{}", CURRENT_VERSION))
        .connect_timeout(std::time::Duration::from_secs(8))
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .map_err(|e| format!("update client: {e}"))?;
    let resp = client
        .get(RELEASES_LATEST_URL)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("update check failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("update check failed: GitHub returned HTTP {}", status.as_u16()));
    }
    let v: Value = resp.json().await.map_err(|e| format!("update check: bad response: {e}"))?;
    parse_release(&v).ok_or_else(|| "update check: no Windows asset in the latest release".to_string())
}

/// Download a release asset to `dest`. Returns bytes written; refuses anything
/// that is not a PE executable (`MZ` header).
pub async fn download(asset_url: &str, dest: &std::path::Path) -> Result<u64, String> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("update: create dir: {e}"))?;
    }
    let client = reqwest::Client::builder()
        .user_agent(format!("{USER_AGENT}/{}", CURRENT_VERSION))
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(300))
        .build()
        .map_err(|e| format!("update client: {e}"))?;
    let resp = client
        .get(asset_url)
        .send()
        .await
        .map_err(|e| format!("update download failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("update download failed: HTTP {}", status.as_u16()));
    }
    let bytes = resp.bytes().await.map_err(|e| format!("update download failed: {e}"))?;
    if bytes.len() < 1024 * 1024 || &bytes[..2] != b"MZ" {
        return Err("update download is not a Windows executable".into());
    }
    let tmp = dest.with_extension("part");
    std::fs::write(&tmp, &bytes).map_err(|e| format!("update: write: {e}"))?;
    std::fs::rename(&tmp, dest).map_err(|e| format!("update: finalize: {e}"))?;
    Ok(bytes.len() as u64)
}

/// Swap `new_exe` in for `target`, which may be the executable that is running
/// right now. Windows lets a running .exe be renamed, so the old copy becomes
/// `saccade.old.exe` (deleted on next start) and the new one takes its path.
/// If the swap fails halfway the old copy is restored. Returns the error text.
#[cfg(windows)]
pub fn install_update(new_exe: &std::path::Path, target: &std::path::Path) -> Result<(), String> {
    let dir = target.parent().ok_or("update: target has no folder")?;
    let staged = dir.join("saccade.update.exe");
    let old = dir.join("saccade.old.exe");
    let _ = std::fs::remove_file(&staged);
    let _ = std::fs::remove_file(&old);

    std::fs::copy(new_exe, &staged).map_err(|e| format!("update: copy failed: {e}"))?;
    let len = std::fs::metadata(&staged).map(|m| m.len()).unwrap_or(0);
    if len < 1024 * 1024 {
        let _ = std::fs::remove_file(&staged);
        return Err("update: downloaded file is too small".into());
    }
    if target.exists() {
        std::fs::rename(target, &old).map_err(|e| format!("update: could not move the old exe: {e}"))?;
    }
    match std::fs::rename(&staged, target) {
        Ok(()) => Ok(()),
        Err(e) => {
            // Put the old exe back so an existing installation still works.
            let _ = std::fs::rename(&old, target);
            let _ = std::fs::remove_file(&staged);
            Err(format!("update: could not install the new exe: {e}"))
        }
    }
}

/// Local file name for a downloaded release under `updates_dir`.
pub fn staged_path(updates_dir: &std::path::Path, version: &str) -> std::path::PathBuf {
    updates_dir.join(format!("saccade-{version}.exe"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn current_version_parses() {
        assert!(parse_version(CURRENT_VERSION).is_some());
        assert!(!is_newer(CURRENT_VERSION, CURRENT_VERSION));
    }

    #[test]
    fn prealpha_versions_compare_numerically() {
        assert!(is_newer("0.1.0-prealpha.10", "0.1.0-prealpha.9"));
        assert!(is_newer("0.1.0-prealpha.8", "0.1.0-prealpha.7"));
        assert!(!is_newer("0.1.0-prealpha.7", "0.1.0-prealpha.8"));
        assert!(!is_newer("0.1.0-prealpha.8", "0.1.0-prealpha.8"));
        assert!(!is_newer("0.1.0-prealpha.6", "0.1.0-prealpha.7"));
        // A plain release beats its pre-releases.
        assert!(is_newer("0.1.0", "0.1.0-prealpha.99"));
        assert!(!is_newer("0.1.0-prealpha.99", "0.1.0"));
        // Different cores.
        assert!(is_newer("0.2.0", "0.1.9"));
        assert!(!is_newer("0.0.9", "0.1.0"));
    }

    #[test]
    fn parses_latest_release_json() {
        let v = json!({
            "tag_name": "v0.1.0-prealpha.9",
            "assets": [
                {"name": "notes.txt", "browser_download_url": "https://example.invalid/notes.txt", "size": 10},
                {"name": "saccade-v0.1.0-prealpha.9-win64.exe", "browser_download_url": "https://example.invalid/saccade.exe", "size": 6912512}
            ]
        });
        let r = parse_release(&v).unwrap();
        assert_eq!(r.tag, "v0.1.0-prealpha.9");
        assert_eq!(r.version, "0.1.0-prealpha.9");
        assert_eq!(r.asset_name, "saccade-v0.1.0-prealpha.9-win64.exe");
        assert_eq!(r.asset_url, "https://example.invalid/saccade.exe");
        assert_eq!(r.asset_size, Some(6912512));
        assert!(is_newer(&r.version, "0.1.0-prealpha.8"));
    }

    #[test]
    fn rejects_garbage_release_json() {
        assert!(parse_release(&json!({})).is_none());
        assert!(parse_release(&json!({"tag_name": ""})).is_none());
        assert!(parse_release(&json!({"tag_name": "v1", "assets": []})).is_none());
    }
}
