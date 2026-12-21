use std::path::{Path, PathBuf};

use iroh::SecretKey;

#[cfg(windows)]
const WIN_SERVICE_DATA_DIR: &str = r"C:\ProgramData\Reach";

pub fn config_dir(is_service: bool) -> PathBuf {
    #[cfg(windows)]
    {
        if is_service {
            return PathBuf::from(WIN_SERVICE_DATA_DIR);
        }
        if let Some(base) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(base).join("Reach");
        }
        return std::env::temp_dir().join("reach");
    }
    #[cfg(not(windows))]
    {
        let _ = is_service;
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join("reach");
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(".config").join("reach");
        }
        std::env::temp_dir().join("reach")
    }
}

pub fn load_or_create_secret_key(path: &Path) -> SecretKey {
    if let Ok(bytes) = std::fs::read(path) {
        if bytes.len() == 32 {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&bytes);
            return SecretKey::from_bytes(&arr);
        }
    }
    let key = SecretKey::generate();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::write(path, key.to_bytes()).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
    }
    key
}

pub fn device_secret_key(is_service: bool) -> SecretKey {
    load_or_create_secret_key(&config_dir(is_service).join("secret.key"))
}

pub fn device_endpoint_id(is_service: bool) -> String {
    device_secret_key(is_service).public().to_string()
}

/// Separate in-process keypair used by the Windows Local Loopback Stream Viewer (#6)
/// so same-PC loopback testing works automatically without opening external access.
#[cfg(windows)]
pub fn loopback_secret_key() -> SecretKey {
    load_or_create_secret_key(&config_dir(false).join("loopback-client.key"))
}

/// Separate keypair used when the **Connect to PC** tab connects to this same PC's own EndpointId,
/// letting a single-PC user test the full PIN pairing, trusted reconnect, and revoke flow!
pub fn test_client_secret_key() -> SecretKey {
    load_or_create_secret_key(&config_dir(false).join("test-client.key"))
}

pub fn client_secret_key_for_target(host_endpoint_id: &str, is_local_loopback: bool) -> SecretKey {
    #[cfg(windows)]
    if is_local_loopback {
        return loopback_secret_key();
    }
    let _ = is_local_loopback;
    if host_endpoint_id == device_endpoint_id(false) {
        test_client_secret_key()
    } else {
        device_secret_key(false)
    }
}

pub fn device_name() -> String {
    #[cfg(windows)]
    if let Ok(n) = std::env::var("COMPUTERNAME") {
        let trimmed = n.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(n) = std::env::var("HOSTNAME") {
            let trimmed = n.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        if let Ok(n) = std::fs::read_to_string("/etc/hostname") {
            let trimmed = n.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "Reach-Device".to_string()
}

pub fn trusted_peers_path(is_service: bool) -> PathBuf {
    config_dir(is_service).join("trusted_peers.json")
}

pub fn trusted_hosts_path() -> PathBuf {
    config_dir(false).join("trusted_hosts.json")
}

pub fn saved_hosts_path() -> PathBuf {
    config_dir(false).join("saved_hosts.json")
}

pub fn relay_config_path(is_service: bool) -> PathBuf {
    config_dir(is_service).join("relay_config.json")
}

pub fn ui_prefs_path() -> PathBuf {
    config_dir(false).join("ui_prefs.json")
}

pub fn host_settings_path(is_service: bool) -> PathBuf {
    config_dir(is_service).join("host_settings.json")
}

pub fn audio_restore_path(is_service: bool) -> PathBuf {
    config_dir(is_service).join("audio_restore.json")
}

pub fn pinned_apps_path(is_service: bool) -> PathBuf {
    config_dir(is_service).join("pinned_apps.json")
}
