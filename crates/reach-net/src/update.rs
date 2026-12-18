//! GitHub Releases update checker and SemVer comparison.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const GITHUB_REPO: &str = "jeremysmith9485-jpg/reach";
pub const LATEST_RELEASE_API_URL: &str =
    "https://api.github.com/repos/jeremysmith9485-jpg/reach/releases/latest";
pub const RELEASES_PAGE_URL: &str =
    "https://github.com/jeremysmith9485-jpg/reach/releases/latest";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformKind {
    Windows,
    Linux,
    Android,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub download_url: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub release_url: String,
    pub notes: String,
    pub assets: Vec<ReleaseAsset>,
    pub update_available: bool,
}

/// Parse a `vX.Y.Z` or `X.Y.Z[-pre][+meta]` version string into `(major, minor, patch)`.
pub fn parse_semver(tag: &str) -> Option<(u32, u32, u32)> {
    let trimmed = tag.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split(['-', '+']).next()?.trim();
    if core.is_empty() {
        return None;
    }
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Returns `true` when `latest` represents a strictly higher SemVer than `current`.
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

/// Parse a GitHub `/releases/latest` JSON response and compare against `current_version`.
pub fn parse_github_release_json(current_version: &str, json_body: &str) -> Result<UpdateInfo> {
    let rel: GhRelease = serde_json::from_str(json_body).context("parse GitHub release JSON")?;
    let latest_clean = rel.tag_name.trim().trim_start_matches(['v', 'V']).to_string();
    let current_clean = current_version.trim().trim_start_matches(['v', 'V']).to_string();
    let update_available = is_newer_version(&current_clean, &latest_clean);
    let release_url = if rel.html_url.trim().is_empty() {
        RELEASES_PAGE_URL.to_string()
    } else {
        rel.html_url
    };
    let assets = rel
        .assets
        .into_iter()
        .map(|a| ReleaseAsset {
            name: a.name,
            download_url: a.browser_download_url,
            size_bytes: a.size,
        })
        .collect();

    Ok(UpdateInfo {
        current_version: current_clean,
        latest_version: latest_clean,
        release_url,
        notes: rel.body,
        assets,
        update_available,
    })
}

/// Choose the preferred installer/package asset for `platform`.
pub fn select_asset_for_platform(info: &UpdateInfo, platform: PlatformKind) -> Option<&ReleaseAsset> {
    match platform {
        PlatformKind::Windows => select_windows_asset(info, false),
        PlatformKind::Linux => select_linux_asset(info, true),
        PlatformKind::Android => info
            .assets
            .iter()
            .find(|a| a.name.to_ascii_lowercase().ends_with(".apk")),
    }
}

/// Choose between portable `.zip` and installer `.msi` on Windows.
pub fn select_windows_asset(info: &UpdateInfo, prefer_zip: bool) -> Option<&ReleaseAsset> {
    let primary_ext = if prefer_zip { ".zip" } else { ".msi" };
    let fallback_ext = if prefer_zip { ".msi" } else { ".zip" };
    info.assets
        .iter()
        .find(|a| a.name.to_ascii_lowercase().ends_with(primary_ext))
        .or_else(|| {
            info.assets
                .iter()
                .find(|a| a.name.to_ascii_lowercase().ends_with(fallback_ext))
        })
}

/// Choose between `.AppImage` and standalone `.tar.gz` binary archive on Linux.
pub fn select_linux_asset(info: &UpdateInfo, is_appimage: bool) -> Option<&ReleaseAsset> {
    if is_appimage {
        info.assets
            .iter()
            .find(|a| a.name.ends_with(".AppImage"))
            .or_else(|| {
                info.assets
                    .iter()
                    .find(|a| a.name.to_ascii_lowercase().ends_with(".tar.gz"))
            })
    } else {
        info.assets
            .iter()
            .find(|a| a.name.to_ascii_lowercase().ends_with(".tar.gz"))
            .or_else(|| info.assets.iter().find(|a| a.name.ends_with(".AppImage")))
    }
}

/// Locate the `SHA256SUMS.txt` asset in a release, if published.
pub fn find_checksums_asset(info: &UpdateInfo) -> Option<&ReleaseAsset> {
    info.assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt"))
}

/// Parse a `sha256sum` manifest line for `asset_name` (`<64-hex>  <name>` or `<64-hex> *<name>`).
pub fn parse_sha256sums(sums_text: &str, asset_name: &str) -> Option<String> {
    let target = asset_name.trim().trim_start_matches("./");
    for line in sums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, |c: char| c.is_ascii_whitespace());
        let hash = parts.next()?.trim();
        let rest = parts.next()?.trim();
        let name = rest.trim_start_matches('*').trim_start_matches("./").trim();
        if name == target && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_handles_v_prefix_and_prerelease() {
        assert_eq!(parse_semver("v0.10.3"), Some((0, 10, 3)));
        assert_eq!(parse_semver("0.10.2-rc1+meta"), Some((0, 10, 2)));
        assert_eq!(parse_semver("bad"), None);

        assert!(is_newer_version("0.10.2", "v0.10.3"));
        assert!(is_newer_version("v0.9.2", "v0.10.0"));
        assert!(!is_newer_version("0.10.3", "v0.10.3"));
        assert!(!is_newer_version("0.10.4", "v0.10.3"));
    }

    #[test]
    fn github_release_json_parses_and_selects_platform_assets() {
        let json = r#"{
            "tag_name": "v0.10.3",
            "html_url": "https://github.com/jeremysmith9485-jpg/reach/releases/tag/v0.10.3",
            "body": "Signed installers & auto-update",
            "assets": [
                {
                    "name": "Reach-Windows-x64.zip",
                    "browser_download_url": "https://example.invalid/Reach-Windows-x64.zip",
                    "size": 12000000
                },
                {
                    "name": "Reach-Windows-x64.msi",
                    "browser_download_url": "https://example.invalid/Reach-Windows-x64.msi",
                    "size": 14000000
                },
                {
                    "name": "Reach-Linux-x86_64.tar.gz",
                    "browser_download_url": "https://example.invalid/Reach-Linux-x86_64.tar.gz",
                    "size": 25000000
                },
                {
                    "name": "Reach-x86_64.AppImage",
                    "browser_download_url": "https://example.invalid/Reach-x86_64.AppImage",
                    "size": 58000000
                },
                {
                    "name": "Reach-arm64.apk",
                    "browser_download_url": "https://example.invalid/Reach-arm64.apk",
                    "size": 60000000
                }
            ]
        }"#;

        let info = parse_github_release_json("0.10.2", json).unwrap();
        assert!(info.update_available);
        assert_eq!(info.current_version, "0.10.2");
        assert_eq!(info.latest_version, "0.10.3");
        assert_eq!(
            select_asset_for_platform(&info, PlatformKind::Windows).map(|a| a.name.as_str()),
            Some("Reach-Windows-x64.msi")
        );
        assert_eq!(
            select_asset_for_platform(&info, PlatformKind::Linux).map(|a| a.name.as_str()),
            Some("Reach-x86_64.AppImage")
        );
        assert_eq!(
            select_asset_for_platform(&info, PlatformKind::Android).map(|a| a.name.as_str()),
            Some("Reach-arm64.apk")
        );

        let same = parse_github_release_json("0.10.3", json).unwrap();
        assert!(!same.update_available);
    }

    #[test]
    fn checksum_parser_and_variant_selectors_work() {
        let sums = "\
# Reach v0.10.6 checksums
AABBCCDDEEFF00112233445566778899AABBCCDDEEFF00112233445566778899  ./Reach-x86_64.AppImage
1111222233334444555566667777888899990000aaaabbbbccccddddeeeeffff *Reach-Windows-x64.zip
badhash  Reach-arm64.apk
";
        assert_eq!(
            parse_sha256sums(sums, "Reach-x86_64.AppImage").as_deref(),
            Some("aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899")
        );
        assert_eq!(
            parse_sha256sums(sums, "Reach-Windows-x64.zip").as_deref(),
            Some("1111222233334444555566667777888899990000aaaabbbbccccddddeeeeffff")
        );
        assert_eq!(parse_sha256sums(sums, "Reach-arm64.apk"), None);
        assert_eq!(parse_sha256sums(sums, "Missing.bin"), None);

        let info = UpdateInfo {
            current_version: "0.10.5".into(),
            latest_version: "0.10.6".into(),
            release_url: "https://example.invalid/release".into(),
            notes: String::new(),
            update_available: true,
            assets: vec![
                ReleaseAsset {
                    name: "Reach-Windows-x64.zip".into(),
                    download_url: "https://example.invalid/zip".into(),
                    size_bytes: 1,
                },
                ReleaseAsset {
                    name: "Reach-Windows-x64.msi".into(),
                    download_url: "https://example.invalid/msi".into(),
                    size_bytes: 1,
                },
                ReleaseAsset {
                    name: "Reach-Linux-x86_64.tar.gz".into(),
                    download_url: "https://example.invalid/tar".into(),
                    size_bytes: 1,
                },
                ReleaseAsset {
                    name: "Reach-x86_64.AppImage".into(),
                    download_url: "https://example.invalid/appimage".into(),
                    size_bytes: 1,
                },
                ReleaseAsset {
                    name: "SHA256SUMS.txt".into(),
                    download_url: "https://example.invalid/sums".into(),
                    size_bytes: 1,
                },
            ],
        };
        assert_eq!(
            find_checksums_asset(&info).map(|a| a.name.as_str()),
            Some("SHA256SUMS.txt")
        );
        assert_eq!(
            select_windows_asset(&info, true).map(|a| a.name.as_str()),
            Some("Reach-Windows-x64.zip")
        );
        assert_eq!(
            select_windows_asset(&info, false).map(|a| a.name.as_str()),
            Some("Reach-Windows-x64.msi")
        );
        assert_eq!(
            select_linux_asset(&info, true).map(|a| a.name.as_str()),
            Some("Reach-x86_64.AppImage")
        );
        assert_eq!(
            select_linux_asset(&info, false).map(|a| a.name.as_str()),
            Some("Reach-Linux-x86_64.tar.gz")
        );
    }
}
