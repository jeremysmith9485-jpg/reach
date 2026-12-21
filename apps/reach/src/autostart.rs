//! Cross-platform login autostart helper (Windows HKCU `Run` key / Linux XDG `.desktop` entry).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Build the Windows `HKCU\...\Run` command line for Reach.
#[allow(dead_code)]
pub fn build_windows_run_command(exe_path: &Path) -> String {
    format!("\"{}\" --minimized --auto-host", exe_path.display())
}

/// Build an XDG autostart `.desktop` entry for Reach.
#[allow(dead_code)]
pub fn build_linux_desktop_entry(exec_path: &Path) -> String {
    let raw = exec_path.to_string_lossy();
    let escaped = raw.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=Reach\n\
         Comment=Reach Low-Latency Remote Desktop\n\
         Exec=\"{escaped}\" --minimized --auto-host\n\
         Icon=reach\n\
         Terminal=false\n\
         Categories=Network;RemoteAccess;\n\
         X-GNOME-Autostart-enabled=true\n"
    )
}

/// Resolve the persistent executable path to invoke at login.
///
/// On Linux AppImage builds, `APPIMAGE` points to the real `.AppImage` file rather than the
/// ephemeral `/tmp/.mount_*` path returned by `current_exe()`.
#[allow(dead_code)]
pub fn resolve_launch_executable() -> Result<PathBuf> {
    #[cfg(target_os = "linux")]
    if let Some(appimage) = std::env::var_os("APPIMAGE") {
        if !appimage.is_empty() {
            return Ok(PathBuf::from(appimage));
        }
    }
    std::env::current_exe().context("resolve current executable path")
}

#[cfg(windows)]
mod platform {
    use super::*;
    use windows::core::w;
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE,
        REG_SZ,
    };

    const RUN_SUBKEY: windows::core::PCWSTR =
        w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
    const VALUE_NAME: windows::core::PCWSTR = w!("Reach");

    pub fn is_enabled() -> bool {
        unsafe {
            let mut key = HKEY::default();
            if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_SUBKEY, Some(0), KEY_READ, &mut key)
                != ERROR_SUCCESS
            {
                return false;
            }
            let status = RegQueryValueExW(key, VALUE_NAME, None, None, None, None);
            let _ = RegCloseKey(key);
            status == ERROR_SUCCESS
        }
    }

    pub fn set_enabled(enabled: bool) -> Result<()> {
        if enabled {
            let exe = resolve_launch_executable()?;
            let cmd = build_windows_run_command(&exe);
            let utf16: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
            let byte_slice = unsafe {
                std::slice::from_raw_parts(utf16.as_ptr().cast::<u8>(), utf16.len() * 2)
            };
            unsafe {
                let mut key = HKEY::default();
                let res = RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    RUN_SUBKEY,
                    Some(0),
                    None,
                    REG_OPTION_NON_VOLATILE,
                    KEY_SET_VALUE,
                    None,
                    &mut key,
                    None,
                );
                if res != ERROR_SUCCESS {
                    anyhow::bail!("RegCreateKeyExW failed: {:?}", res);
                }
                let set_res = RegSetValueExW(key, VALUE_NAME, Some(0), REG_SZ, Some(byte_slice));
                let _ = RegCloseKey(key);
                if set_res != ERROR_SUCCESS {
                    anyhow::bail!("RegSetValueExW failed: {:?}", set_res);
                }
            }
            tracing::info!("enabled Windows login autostart: {cmd}");
        } else {
            unsafe {
                let mut key = HKEY::default();
                let open_res =
                    RegOpenKeyExW(HKEY_CURRENT_USER, RUN_SUBKEY, Some(0), KEY_SET_VALUE, &mut key);
                if open_res == ERROR_FILE_NOT_FOUND {
                    return Ok(());
                }
                if open_res != ERROR_SUCCESS {
                    anyhow::bail!("RegOpenKeyExW failed: {:?}", open_res);
                }
                let del_res = RegDeleteValueW(key, VALUE_NAME);
                let _ = RegCloseKey(key);
                if del_res != ERROR_SUCCESS && del_res != ERROR_FILE_NOT_FOUND {
                    anyhow::bail!("RegDeleteValueW failed: {:?}", del_res);
                }
            }
            tracing::info!("disabled Windows login autostart");
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;

    fn linux_autostart_file_path() -> Result<PathBuf> {
        let base = if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                PathBuf::from(xdg)
            } else {
                PathBuf::from(std::env::var_os("HOME").context("HOME not set")?).join(".config")
            }
        } else {
            PathBuf::from(std::env::var_os("HOME").context("HOME not set")?).join(".config")
        };
        Ok(base.join("autostart").join("reach.desktop"))
    }

    pub fn is_enabled() -> bool {
        linux_autostart_file_path()
            .map(|p| p.exists())
            .unwrap_or(false)
    }

    pub fn set_enabled(enabled: bool) -> Result<()> {
        let path = linux_autostart_file_path()?;
        if enabled {
            let exe = resolve_launch_executable()?;
            let entry = build_linux_desktop_entry(&exe);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("create autostart dir {}", parent.display()))?;
            }
            std::fs::write(&path, entry)
                .with_context(|| format!("write autostart entry {}", path.display()))?;
            tracing::info!("enabled Linux login autostart at {}", path.display());
        } else if let Err(e) = std::fs::remove_file(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(e)
                    .with_context(|| format!("remove autostart entry {}", path.display()));
            }
            tracing::info!("disabled Linux login autostart");
        } else {
            tracing::info!("disabled Linux login autostart (removed {})", path.display());
        }
        Ok(())
    }
}

#[cfg(all(not(windows), not(target_os = "linux")))]
mod platform {
    use super::*;

    pub fn is_enabled() -> bool {
        false
    }

    pub fn set_enabled(_enabled: bool) -> Result<()> {
        anyhow::bail!("login autostart is not supported on this platform")
    }
}

pub fn is_enabled() -> bool {
    platform::is_enabled()
}

pub fn set_enabled(enabled: bool) -> Result<()> {
    platform::set_enabled(enabled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_run_command_quotes_spaces_and_flags() {
        let cmd = build_windows_run_command(Path::new(r"C:\Program Files\Reach\Reach.exe"));
        assert_eq!(cmd, r#""C:\Program Files\Reach\Reach.exe" --minimized --auto-host"#);
    }

    #[test]
    fn linux_desktop_entry_roundtrip_in_temp_dir() {
        let dir = std::env::temp_dir().join(format!("reach-autostart-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("autostart").join("reach.desktop");

        let entry = build_linux_desktop_entry(Path::new("/home/user/My Apps/Reach-x86_64.AppImage"));
        assert!(entry.contains("[Desktop Entry]"));
        assert!(entry.contains("Exec=\"/home/user/My Apps/Reach-x86_64.AppImage\" --minimized --auto-host"));
        assert!(entry.contains("X-GNOME-Autostart-enabled=true"));

        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, &entry).unwrap();
        assert!(file.exists());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), entry);

        std::fs::remove_file(&file).unwrap();
        assert!(!file.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn linux_desktop_entry_escapes_quotes_and_backslashes() {
        let entry = build_linux_desktop_entry(Path::new(r#"/opt/a"b\c/reach"#));
        assert!(entry.contains(r#"Exec="/opt/a\"b\\c/reach" --minimized --auto-host"#));
    }
}
