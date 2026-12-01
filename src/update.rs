//! Self-update from GitHub releases.
//!
//! Each release carries one raw executable per platform (see `asset_name`); the running
//! executable is swapped in place and the new version starts on the next launch.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::Deserialize;

pub const REPO: &str = "fentz26/otodori";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Debug)]
pub struct Release {
    pub version: String,
    pub notes: String,
    #[allow(dead_code)]
    pub page: String,
    /// (download url, size in bytes) of this platform's executable.
    pub asset: Option<(String, u64)>,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    size: u64,
}

/// Release asset holding this platform's executable.
pub fn asset_name() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("otodori-macos-arm64")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("otodori-macos-x64")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("otodori-linux-x64")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("otodori-linux-arm64")
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some("otodori-windows-x64.exe")
    } else {
        None
    }
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(120))).build().into()
}

/// "26.2.0" > "26.1.3"; non-numeric parts count as 0.
pub fn is_newer(remote: &str, local: &str) -> bool {
    let parse = |v: &str| -> Vec<u64> {
        v.trim_start_matches('v').split(['.', '-', '+']).map(|p| p.parse().unwrap_or(0)).take(3).collect()
    };
    let (mut r, mut l) = (parse(remote), parse(local));
    r.resize(3, 0);
    l.resize(3, 0);
    r > l
}

/// The latest release if it is newer than this build.
pub fn check() -> Result<Option<Release>, String> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let mut resp = agent()
        .get(&url)
        .header("User-Agent", "otodori-updater")
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| match e {
            ureq::Error::StatusCode(404) => "no releases published yet".to_string(),
            e => format!("could not reach GitHub: {e}"),
        })?;
    let r: GhRelease = resp.body_mut().read_json().map_err(|e| format!("bad reply from GitHub: {e}"))?;
    let version = r.tag_name.trim_start_matches('v').to_string();
    if !is_newer(&version, VERSION) {
        return Ok(None);
    }
    let asset = asset_name()
        .and_then(|n| r.assets.iter().find(|a| a.name == n))
        .map(|a| (a.browser_download_url.clone(), a.size));
    Ok(Some(Release { version, notes: r.body.unwrap_or_default(), page: r.html_url, asset }))
}

/// Downloads the new executable and swaps it in for the running one.
/// progress receives bytes downloaded so far.
pub fn install(release: &Release, progress: &AtomicU64) -> Result<(), String> {
    let (url, size) = release.asset.clone().ok_or("this release has no build for your system")?;
    let mut resp = agent().get(&url).header("User-Agent", "otodori-updater").call().map_err(|e| format!("download failed: {e}"))?;
    let mut reader = resp.body_mut().with_config().limit(1 << 30).reader();

    let tmp = std::env::temp_dir().join(format!("otodori-update-{}{}", release.version, std::env::consts::EXE_SUFFIX));
    let mut out = std::fs::File::create(&tmp).map_err(|e| format!("cannot write update: {e}"))?;
    let mut buf = vec![0u8; 1 << 16];
    let mut done = 0u64;
    loop {
        let n = reader.read(&mut buf).map_err(|e| format!("download interrupted: {e}"))?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n]).map_err(|e| format!("cannot write update: {e}"))?;
        done += n as u64;
        progress.store(done, Ordering::Relaxed);
    }
    drop(out);
    if size > 0 && done != size {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("download incomplete ({done} of {size} bytes)"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
    }
    let result = self_replace::self_replace(&tmp).map_err(|e| format!("could not replace the app: {e}"));
    let _ = std::fs::remove_file(&tmp);
    result
}

/// Starts a fresh copy of the (updated) executable.
pub fn relaunch() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// cargo test -- --ignored live_check  (talks to GitHub)
    #[test]
    #[ignore]
    fn live_check() {
        let r = check().expect("GitHub reachable");
        println!("latest newer than {VERSION}: {:?}", r.map(|r| r.version));
    }

    #[test]
    fn versions_compare_numerically() {
        assert!(is_newer("26.2.0", "26.1.9"));
        assert!(is_newer("v26.10.0", "26.9.0"));
        assert!(is_newer("27.0.0", "26.12.4"));
        assert!(!is_newer("26.1.0", "26.1.0"));
        assert!(!is_newer("26.0.9", "26.1.0"));
    }
}
