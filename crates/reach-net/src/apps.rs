//! Host-side pinned apps & game launchers (`pinned_apps.json`), auto-detection, and safe detached launch.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use reach_proto::control::PinnedAppInfo;
use serde::{Deserialize, Serialize};

const APPS_STORE_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedApp {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub category: String,
    pub executable: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub auto_detected: bool,
}

impl PinnedApp {
    pub fn to_wire(&self) -> PinnedAppInfo {
        PinnedAppInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            category: self.category.clone(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct PinnedAppFile {
    version: u32,
    #[serde(default)]
    initialized_autodetect: bool,
    #[serde(default)]
    apps: Vec<PinnedApp>,
}

impl Default for PinnedAppFile {
    fn default() -> Self {
        Self {
            version: APPS_STORE_VERSION,
            initialized_autodetect: false,
            apps: Vec::new(),
        }
    }
}

/// JSON-backed store of host-side pinned apps & game launchers.
#[derive(Debug, Clone)]
pub struct PinnedAppStore {
    path: PathBuf,
    initialized_autodetect: bool,
    apps: Vec<PinnedApp>,
}

impl PinnedAppStore {
    /// Load an existing pinned apps store without mutating disk (returns empty if missing/corrupt).
    pub fn load(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        if !path.exists() {
            return Ok(Self {
                path,
                initialized_autodetect: false,
                apps: Vec::new(),
            });
        }
        let raw = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("could not read pinned apps {}: {e:#}", path.display());
                return Ok(Self {
                    path,
                    initialized_autodetect: false,
                    apps: Vec::new(),
                });
            }
        };
        let parsed: PinnedAppFile = match serde_json::from_str(&raw) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(
                    "corrupt pinned apps {}: {e:#}; treating as empty",
                    path.display()
                );
                return Ok(Self {
                    path,
                    initialized_autodetect: false,
                    apps: Vec::new(),
                });
            }
        };
        Ok(Self {
            path,
            initialized_autodetect: parsed.initialized_autodetect,
            apps: parsed.apps,
        })
    }

    /// Load `path`, or on first run auto-detect Steam Big Picture / Playnite and persist once.
    pub fn load_or_detect(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        if !path.exists() {
            let detected = detect_host_apps();
            let store = Self {
                path,
                initialized_autodetect: true,
                apps: detected,
            };
            let _ = store.save();
            return Ok(store);
        }
        let mut store = Self::load(path)?;
        if !store.initialized_autodetect {
            let detected = detect_host_apps();
            for app in detected {
                if !store.apps.iter().any(|existing| existing.id == app.id) {
                    store.apps.push(app);
                }
            }
            store.initialized_autodetect = true;
            let _ = store.save();
        }
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn apps(&self) -> &[PinnedApp] {
        &self.apps
    }

    pub fn wire_apps(&self) -> Vec<PinnedAppInfo> {
        self.apps.iter().map(PinnedApp::to_wire).collect()
    }

    pub fn find(&self, id: &str) -> Option<&PinnedApp> {
        let needle = id.trim();
        self.apps.iter().find(|a| a.id == needle)
    }

    pub fn save(&self) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create pinned apps dir {}", parent.display()))?;
        }
        let body = serde_json::to_string_pretty(&PinnedAppFile {
            version: APPS_STORE_VERSION,
            initialized_autodetect: self.initialized_autodetect,
            apps: self.apps.clone(),
        })
        .context("serialize pinned apps")?;

        let tmp = self.path.with_extension("json.tmp");
        if std::fs::write(&tmp, &body).is_ok() {
            if std::fs::rename(&tmp, &self.path).is_ok() {
                return Ok(());
            }
            let _ = std::fs::remove_file(&tmp);
        }
        std::fs::write(&self.path, &body)
            .with_context(|| format!("write pinned apps {}", self.path.display()))
    }

    pub fn add_custom(
        &mut self,
        name: String,
        executable: String,
        args: Vec<String>,
        category: String,
    ) -> Result<PinnedApp> {
        let clean_name = name.trim().to_string();
        let clean_exe = executable.trim().to_string();
        if clean_name.is_empty() {
            bail!("app name cannot be empty");
        }
        if clean_exe.is_empty() {
            bail!("executable path cannot be empty");
        }
        let base_id = slugify_id(&clean_name);
        let mut id = base_id.clone();
        let mut suffix = 2u32;
        while self.apps.iter().any(|a| a.id == id) {
            id = format!("{base_id}-{suffix}");
            suffix += 1;
        }
        let working_dir = Path::new(&clean_exe)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.to_string_lossy().to_string());
        let cat = if category.trim().is_empty() {
            "app".to_string()
        } else {
            category.trim().to_ascii_lowercase()
        };
        let entry = PinnedApp {
            id,
            name: clean_name,
            category: cat,
            executable: clean_exe,
            args,
            working_dir,
            auto_detected: false,
        };
        self.initialized_autodetect = true;
        self.apps.push(entry.clone());
        self.save()?;
        Ok(entry)
    }

    pub fn remove(&mut self, id: &str) -> Result<bool> {
        let needle = id.trim();
        let before = self.apps.len();
        self.apps.retain(|a| a.id != needle);
        let removed = self.apps.len() != before;
        if removed {
            self.initialized_autodetect = true;
            self.save()?;
        }
        Ok(removed)
    }

    pub fn rescan_detected(&mut self) -> Result<usize> {
        let detected = detect_host_apps();
        self.rescan_with_candidates(detected)
    }

    pub fn rescan_with_candidates(&mut self, detected: Vec<PinnedApp>) -> Result<usize> {
        let mut added = 0usize;
        for app in detected {
            if !self.apps.iter().any(|existing| existing.id == app.id) {
                self.apps.push(app);
                added += 1;
            }
        }
        self.initialized_autodetect = true;
        self.save()?;
        Ok(added)
    }
}

fn slugify_id(name: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "app".to_string()
    } else {
        trimmed
    }
}

/// Produce a readable default label from an executable path (e.g. `My_Game.exe` -> `My Game`).
pub fn clean_display_name_from_path(path: &Path) -> String {
    let raw_full = path.to_string_lossy();
    let raw = raw_full
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or("App")
        .trim();
    let mut stem = raw.to_string();
    for ext in [".exe", ".EXE", ".bat", ".BAT", ".lnk", ".LNK", ".sh", ".AppImage", ".appimage"] {
        if let Some(stripped) = stem.strip_suffix(ext) {
            stem = stripped.to_string();
            break;
        }
    }
    let spaced: String = stem
        .chars()
        .map(|c| if c == '_' || c == '-' { ' ' } else { c })
        .collect();
    let collapsed = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        "App".to_string()
    } else {
        collapsed
    }
}

/// Parse simple command-line arguments supporting whitespace separation and `"double quotes"` without a shell.
pub fn parse_simple_args(raw: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut token_started = false;

    for ch in raw.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                token_started = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if token_started {
                    args.push(std::mem::take(&mut cur));
                    token_started = false;
                }
            }
            c => {
                cur.push(c);
                token_started = true;
            }
        }
    }
    if token_started {
        args.push(cur);
    }
    args
}

/// Pure candidate-based detector for Steam Big Picture and Playnite (easily unit-tested across platforms).
pub fn detect_host_apps_from_candidates(
    steam_paths: &[PathBuf],
    playnite_fullscreen_paths: &[PathBuf],
    playnite_desktop_paths: &[PathBuf],
    flatpak_steam: Option<(PathBuf, Vec<String>)>,
) -> Vec<PinnedApp> {
    let mut out = Vec::new();

    if let Some(steam) = steam_paths.iter().find(|p| p.exists()) {
        out.push(PinnedApp {
            id: "steam-big-picture".into(),
            name: "Steam Big Picture".into(),
            category: "game".into(),
            executable: steam.to_string_lossy().to_string(),
            args: vec!["-tenfoot".into()],
            working_dir: steam
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.to_string_lossy().to_string()),
            auto_detected: true,
        });
    } else if let Some((flatpak_bin, args)) = flatpak_steam {
        if flatpak_bin.exists() {
            out.push(PinnedApp {
                id: "steam-big-picture".into(),
                name: "Steam Big Picture".into(),
                category: "game".into(),
                executable: flatpak_bin.to_string_lossy().to_string(),
                args,
                working_dir: None,
                auto_detected: true,
            });
        }
    }

    if let Some(pn_fs) = playnite_fullscreen_paths.iter().find(|p| p.exists()) {
        out.push(PinnedApp {
            id: "playnite-fullscreen".into(),
            name: "Playnite Fullscreen".into(),
            category: "game".into(),
            executable: pn_fs.to_string_lossy().to_string(),
            args: Vec::new(),
            working_dir: pn_fs
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.to_string_lossy().to_string()),
            auto_detected: true,
        });
    } else if let Some(pn_desk) = playnite_desktop_paths.iter().find(|p| p.exists()) {
        out.push(PinnedApp {
            id: "playnite".into(),
            name: "Playnite".into(),
            category: "game".into(),
            executable: pn_desk.to_string_lossy().to_string(),
            args: Vec::new(),
            working_dir: pn_desk
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.to_string_lossy().to_string()),
            auto_detected: true,
        });
    }

    out
}

/// Auto-detect common game launchers installed on this host OS.
pub fn detect_host_apps() -> Vec<PinnedApp> {
    #[cfg(windows)]
    {
        let mut steam = Vec::new();
        let mut pn_fs = Vec::new();
        let mut pn_desk = Vec::new();

        if let Some(pf86) = std::env::var_os("PROGRAMFILES(X86)") {
            let pf86 = PathBuf::from(pf86);
            steam.push(pf86.join("Steam").join("steam.exe"));
            pn_fs.push(pf86.join("Playnite").join("Playnite.FullscreenApp.exe"));
            pn_desk.push(pf86.join("Playnite").join("Playnite.DesktopApp.exe"));
        }
        if let Some(pf) = std::env::var_os("PROGRAMFILES") {
            let pf = PathBuf::from(pf);
            steam.push(pf.join("Steam").join("steam.exe"));
            pn_fs.push(pf.join("Playnite").join("Playnite.FullscreenApp.exe"));
            pn_desk.push(pf.join("Playnite").join("Playnite.DesktopApp.exe"));
        }
        steam.push(PathBuf::from(r"C:\Program Files (x86)\Steam\steam.exe"));
        steam.push(PathBuf::from(r"C:\Program Files\Steam\steam.exe"));
        pn_fs.push(PathBuf::from(r"C:\Program Files\Playnite\Playnite.FullscreenApp.exe"));
        pn_fs.push(PathBuf::from(r"C:\Program Files (x86)\Playnite\Playnite.FullscreenApp.exe"));
        pn_desk.push(PathBuf::from(r"C:\Program Files\Playnite\Playnite.DesktopApp.exe"));
        pn_desk.push(PathBuf::from(r"C:\Program Files (x86)\Playnite\Playnite.DesktopApp.exe"));

        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let local = PathBuf::from(local);
            steam.push(local.join("Steam").join("steam.exe"));
            pn_fs.push(local.join("Playnite").join("Playnite.FullscreenApp.exe"));
            pn_desk.push(local.join("Playnite").join("Playnite.DesktopApp.exe"));
        }

        return detect_host_apps_from_candidates(&steam, &pn_fs, &pn_desk, None);
    }

    #[cfg(target_os = "linux")]
    {
        let mut steam = vec![
            PathBuf::from("/usr/bin/steam"),
            PathBuf::from("/usr/local/bin/steam"),
        ];
        let mut has_flatpak_steam =
            PathBuf::from("/var/lib/flatpak/app/com.valvesoftware.Steam").exists();
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            steam.push(home.join(".local/share/Steam/steam.sh"));
            if home
                .join(".local/share/flatpak/app/com.valvesoftware.Steam")
                .exists()
            {
                has_flatpak_steam = true;
            }
        }
        let flatpak_steam = has_flatpak_steam.then(|| {
            (
                PathBuf::from("/usr/bin/flatpak"),
                vec![
                    "run".to_string(),
                    "com.valvesoftware.Steam".to_string(),
                    "-tenfoot".to_string(),
                ],
            )
        });
        return detect_host_apps_from_candidates(&steam, &[], &[], flatpak_steam);
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Vec::new()
    }
}

/// Lowercase executable filename (e.g. `"steam.exe"`) for matching newly spawned app windows.
pub fn executable_basename(app: &PinnedApp) -> String {
    app.executable
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Launch a pinned app completely detached (no shell, never waited on or killed on disconnect),
/// returning the spawned process ID when available.
pub fn launch_pinned_app_with_pid(app: &PinnedApp) -> Result<u32> {
    let exe_path = Path::new(&app.executable);
    if !exe_path.exists() {
        bail!("executable not found: {}", exe_path.display());
    }
    let mut cmd = Command::new(exe_path);
    cmd.args(&app.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    if let Some(dir) = app.working_dir.as_deref().map(Path::new) {
        if dir.is_dir() {
            cmd.current_dir(dir);
        }
    } else if let Some(parent) = exe_path.parent().filter(|p| p.is_dir()) {
        cmd.current_dir(parent);
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }

    let child = cmd
        .spawn()
        .with_context(|| format!("spawn {}", exe_path.display()))?;
    let pid = child.id();
    tracing::info!("launched pinned app '{}' ({}, pid={pid})", app.name, app.executable);
    Ok(pid)
}

/// Launch a pinned app completely detached (no shell, never waited on or killed on disconnect).
pub fn launch_pinned_app(app: &PinnedApp) -> Result<()> {
    launch_pinned_app_with_pid(app).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trust::now_unix_secs;

    fn temp_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "reach-apps-test-{name}-{}-{}",
            std::process::id(),
            now_unix_secs()
        ))
    }

    #[test]
    fn detects_steam_big_picture_and_playnite_from_candidates() {
        let dir = temp_dir("detect");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let steam_exe = dir.join("steam.exe");
        let pn_fs = dir.join("Playnite.FullscreenApp.exe");
        let pn_desk = dir.join("Playnite.DesktopApp.exe");
        std::fs::write(&steam_exe, b"steam").unwrap();
        std::fs::write(&pn_fs, b"pnfs").unwrap();
        std::fs::write(&pn_desk, b"pndesk").unwrap();

        let detected = detect_host_apps_from_candidates(
            &[dir.join("missing.exe"), steam_exe.clone()],
            std::slice::from_ref(&pn_fs),
            std::slice::from_ref(&pn_desk),
            None,
        );
        assert_eq!(detected.len(), 2);
        assert_eq!(detected[0].id, "steam-big-picture");
        assert_eq!(detected[0].args, vec!["-tenfoot"]);
        assert_eq!(detected[0].category, "game");
        assert_eq!(detected[1].id, "playnite-fullscreen");
        assert!(detected[0].auto_detected && detected[1].auto_detected);

        // Falls back to Playnite Desktop when Fullscreen is missing.
        let fallback = detect_host_apps_from_candidates(
            &[],
            &[dir.join("no-fs.exe")],
            std::slice::from_ref(&pn_desk),
            None,
        );
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].id, "playnite");
        assert_eq!(fallback[0].name, "Playnite");

        // Falls back to Flatpak Steam when native steam binary is missing.
        let fp_bin = dir.join("flatpak");
        std::fs::write(&fp_bin, b"fp").unwrap();
        let fp = detect_host_apps_from_candidates(
            &[],
            &[],
            &[],
            Some((
                fp_bin,
                vec!["run".into(), "com.valvesoftware.Steam".into(), "-tenfoot".into()],
            )),
        );
        assert_eq!(fp.len(), 1);
        assert_eq!(fp[0].id, "steam-big-picture");
        assert_eq!(fp[0].args[0], "run");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pinned_app_store_add_reload_remove_and_respects_user_removal() {
        let dir = temp_dir("crud");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("pinned_apps.json");

        let mut store = PinnedAppStore::load(&path).unwrap();
        let fake_steam = PinnedApp {
            id: "steam-big-picture".into(),
            name: "Steam Big Picture".into(),
            category: "game".into(),
            executable: "steam.exe".into(),
            args: vec!["-tenfoot".into()],
            working_dir: None,
            auto_detected: true,
        };
        assert_eq!(store.rescan_with_candidates(vec![fake_steam.clone()]).unwrap(), 1);
        assert_eq!(store.rescan_with_candidates(vec![fake_steam.clone()]).unwrap(), 0);

        let custom1 = store
            .add_custom(
                "My App".into(),
                r"C:\Apps\MyApp.exe".into(),
                vec!["--flag".into()],
                "app".into(),
            )
            .unwrap();
        let custom2 = store
            .add_custom("My App".into(), r"C:\Apps\MyApp2.exe".into(), vec![], "app".into())
            .unwrap();
        assert_eq!(custom1.id, "my-app");
        assert_eq!(custom2.id, "my-app-2");

        // Removing the auto-detected entry stays removed across reloads until rescan.
        assert!(store.remove("steam-big-picture").unwrap());
        let mut reloaded = PinnedAppStore::load_or_detect(&path).unwrap();
        assert!(reloaded.find("steam-big-picture").is_none());
        assert!(reloaded.find("my-app").is_some());
        assert_eq!(reloaded.wire_apps().len(), 2);

        // Explicit rescan brings it back.
        assert_eq!(reloaded.rescan_with_candidates(vec![fake_steam]).unwrap(), 1);
        assert!(reloaded.find("steam-big-picture").is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_simple_args_handles_quotes_and_spaces() {
        assert!(parse_simple_args("   ").is_empty());
        assert_eq!(
            parse_simple_args(r#"-tenfoot --profile "My Profile" "C:\My Games\game.exe""#),
            vec!["-tenfoot", "--profile", "My Profile", r"C:\My Games\game.exe"]
        );
    }

    #[test]
    fn clean_display_name_from_path_formats_cleanly() {
        assert_eq!(
            clean_display_name_from_path(Path::new(r"C:\Games\My_Cool-Game.exe")),
            "My Cool Game"
        );
        assert_eq!(
            clean_display_name_from_path(Path::new("/home/user/Reach-Tool.AppImage")),
            "Reach Tool"
        );
    }
}
