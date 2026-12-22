//! One-click desktop / launcher shortcuts (Linux `.desktop` for Hyprland/Rofi/Wofi, Windows `.lnk`)
//! and Hyprland keybind snippet generation for `reach --connect`.

#![allow(dead_code)]

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

#[derive(Debug, Clone)]
pub struct ShortcutCreated {
    pub primary_path: PathBuf,
    pub extra_paths: Vec<PathBuf>,
    pub hyprland_hint: String,
}

/// Convert an arbitrary display name into a clean lowercase ASCII slug.
pub fn shortcut_slug(s: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in s.chars() {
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
        "host".to_string()
    } else {
        trimmed
    }
}

fn sanitize_shortcut_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if trimmed.is_empty() {
        "Reach Shortcut".to_string()
    } else {
        trimmed.to_string()
    }
}

fn escape_desktop_arg(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Build the CLI argument string for `reach --connect ...`.
pub fn build_connect_args(endpoint_id: &str, app_id: Option<&str>, seamless: bool) -> String {
    let mut out = format!("--connect \"{}\"", escape_desktop_arg(endpoint_id.trim()));
    if let Some(aid) = app_id.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(&format!(" --app \"{}\"", escape_desktop_arg(aid)));
    }
    if seamless {
        out.push_str(" --seamless");
    }
    out
}

/// Build a copy-pasteable Hyprland keybind line for launching this host or seamless app.
pub fn build_hyprland_keybind_hint(
    exec_path: &Path,
    target: &str,
    app_id: Option<&str>,
    seamless: bool,
) -> String {
    let exe = escape_desktop_arg(&exec_path.to_string_lossy());
    let args = build_connect_args(target, app_id, seamless);
    format!("bind = SUPER, R, exec, \"{exe}\" {args}")
}

/// Build an XDG `.desktop` entry for Linux launchers (Rofi, Wofi, KDE/GNOME, Desktop).
pub fn build_linux_connect_desktop_entry(
    exec_path: &Path,
    display_name: &str,
    endpoint_id: &str,
    app_id: Option<&str>,
    seamless: bool,
) -> String {
    let exe = escape_desktop_arg(&exec_path.to_string_lossy());
    let args = build_connect_args(endpoint_id, app_id, seamless);
    let safe_name = display_name.replace(['\r', '\n'], " ");
    let wm_class = if seamless {
        let slug = shortcut_slug(app_id.unwrap_or(display_name));
        format!("dev.reach.app.{slug}")
    } else {
        "dev.reach.client".to_string()
    };
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name={safe_name}\n\
         Comment=Connect via Reach Low-Latency Remote Desktop\n\
         Exec=\"{exe}\" {args}\n\
         Icon=dev.reach.client\n\
         Terminal=false\n\
         Categories=Network;RemoteAccess;Game;\n\
         StartupWMClass={wm_class}\n"
    )
}

#[cfg(windows)]
pub fn write_windows_lnk(
    lnk_path: &Path,
    exe_path: &Path,
    args: &str,
    description: &str,
) -> Result<()> {
    use windows::core::{Interface, PCWSTR};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

    if let Some(parent) = lnk_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create shortcut dir {}", parent.display()))?;
    }

    let to_wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let exe_w = to_wide(&exe_path.to_string_lossy());
    let args_w = to_wide(args);
    let desc_w = to_wide(description);
    let work_w = to_wide(
        &exe_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_string_lossy(),
    );
    let lnk_w = to_wide(&lnk_path.to_string_lossy());

    unsafe {
        let co_hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let need_uninit = co_hr.is_ok();
        let res = (|| -> Result<()> {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .context("CoCreateInstance(ShellLink)")?;
            link.SetPath(PCWSTR(exe_w.as_ptr())).context("SetPath")?;
            link.SetArguments(PCWSTR(args_w.as_ptr()))
                .context("SetArguments")?;
            link.SetWorkingDirectory(PCWSTR(work_w.as_ptr()))
                .context("SetWorkingDirectory")?;
            link.SetDescription(PCWSTR(desc_w.as_ptr()))
                .context("SetDescription")?;
            link.SetIconLocation(PCWSTR(exe_w.as_ptr()), 0)
                .context("SetIconLocation")?;
            let persist: IPersistFile = link.cast().context("QueryInterface(IPersistFile)")?;
            persist
                .Save(PCWSTR(lnk_w.as_ptr()), true)
                .context("IPersistFile::Save")?;
            Ok(())
        })();
        if need_uninit {
            CoUninitialize();
        }
        res
    }
}

/// Create a one-click desktop/launcher shortcut for a saved host or seamless pinned app.
pub fn create_launcher_shortcut(
    host_name: &str,
    endpoint_id: &str,
    app: Option<(&str, &str)>,
    seamless: bool,
) -> Result<ShortcutCreated> {
    let exe = crate::autostart::resolve_launch_executable()?;
    let (app_id, display_name) = match app {
        Some((aid, aname)) => (Some(aid), format!("{aname} ({host_name})")),
        None => (None, format!("Reach - {host_name}")),
    };
    let hyprland_hint = build_hyprland_keybind_hint(&exe, endpoint_id, app_id, seamless);
    let safe_file = sanitize_shortcut_filename(&display_name);

    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        let entry =
            build_linux_connect_desktop_entry(&exe, &display_name, endpoint_id, app_id, seamless);
        let data_home = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                    .join(".local")
                    .join("share")
            });
        let apps_dir = data_home.join("applications");
        std::fs::create_dir_all(&apps_dir)
            .with_context(|| format!("create {}", apps_dir.display()))?;
        let slug = shortcut_slug(&display_name);
        let primary_path = apps_dir.join(format!("reach-{slug}.desktop"));
        std::fs::write(&primary_path, &entry)
            .with_context(|| format!("write {}", primary_path.display()))?;
        let _ = std::fs::set_permissions(&primary_path, std::fs::Permissions::from_mode(0o755));

        let mut extra_paths = Vec::new();
        if let Some(home) = std::env::var_os("HOME") {
            let desktop = PathBuf::from(home).join("Desktop");
            if desktop.is_dir() {
                let dpath = desktop.join(format!("{safe_file}.desktop"));
                if std::fs::write(&dpath, &entry).is_ok() {
                    let _ = std::fs::set_permissions(&dpath, std::fs::Permissions::from_mode(0o755));
                    extra_paths.push(dpath);
                }
            }
        }
        Ok(ShortcutCreated {
            primary_path,
            extra_paths,
            hyprland_hint,
        })
    }

    #[cfg(windows)]
    {
        let args = build_connect_args(endpoint_id, app_id, seamless);
        let desc = format!("Connect to {host_name} with Reach");
        let start_menu = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .map(|p| {
                p.join("Microsoft")
                    .join("Windows")
                    .join("Start Menu")
                    .join("Programs")
            });
        let desktop = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .map(|p| p.join("Desktop"))
            .filter(|p| p.is_dir());

        let mut primary_path: Option<PathBuf> = None;
        let mut extra_paths = Vec::new();

        if let Some(desk) = desktop {
            let p = desk.join(format!("{safe_file}.lnk"));
            write_windows_lnk(&p, &exe, &args, &desc)?;
            primary_path = Some(p);
        }
        if let Some(sm) = start_menu {
            let p = sm.join(format!("{safe_file}.lnk"));
            if write_windows_lnk(&p, &exe, &args, &desc).is_ok() {
                if primary_path.is_none() {
                    primary_path = Some(p);
                } else {
                    extra_paths.push(p);
                }
            }
        }
        let primary_path = primary_path.context("could not find Desktop or Start Menu folder")?;
        Ok(ShortcutCreated {
            primary_path,
            extra_paths,
            hyprland_hint,
        })
    }

    #[cfg(all(not(windows), not(target_os = "linux")))]
    {
        let _ = (safe_file, display_name, endpoint_id, app_id, seamless);
        anyhow::bail!("launcher shortcuts are not supported on this platform")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_entry_and_hyprland_hint_escape_and_include_flags() {
        let entry = build_linux_connect_desktop_entry(
            Path::new(r#"/opt/My "Apps"\Reach.AppImage"#),
            "Steam Big Picture (GAMING-PC)",
            "abc123def456",
            Some("steam-big-picture"),
            true,
        );
        assert!(entry.contains("[Desktop Entry]"));
        assert!(entry.contains("Name=Steam Big Picture (GAMING-PC)"));
        assert!(entry.contains(
            r#"Exec="/opt/My \"Apps\"\\Reach.AppImage" --connect "abc123def456" --app "steam-big-picture" --seamless"#
        ));
        assert!(entry.contains("StartupWMClass=dev.reach.app.steam-big-picture"));

        let hint = build_hyprland_keybind_hint(
            Path::new("/home/user/Reach.AppImage"),
            "GAMING-PC",
            None,
            false,
        );
        assert_eq!(
            hint,
            r#"bind = SUPER, R, exec, "/home/user/Reach.AppImage" --connect "GAMING-PC""#
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_lnk_writes_valid_shell_link_header() {
        let dir = std::env::temp_dir().join(format!("reach-lnk-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let lnk = dir.join("Reach Test.lnk");
        let exe = std::env::current_exe().unwrap();
        write_windows_lnk(&lnk, &exe, r#"--connect "default""#, "Reach test shortcut").unwrap();
        let bytes = std::fs::read(&lnk).unwrap();
        assert!(bytes.len() > 64, "lnk too small: {}", bytes.len());
        assert_eq!(&bytes[..4], &[0x4C, 0x00, 0x00, 0x00]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
