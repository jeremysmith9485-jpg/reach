//! Persistent custom `iroh-relay` settings and URL validation.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

const RELAY_SETTINGS_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RelaySettings {
    /// Custom relay URL (e.g. `https://relay.example.com/`). `None` uses n0's public relays.
    pub custom_relay_url: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct RelaySettingsFile {
    version: u32,
    settings: RelaySettings,
}

impl Default for RelaySettingsFile {
    fn default() -> Self {
        Self {
            version: RELAY_SETTINGS_VERSION,
            settings: RelaySettings::default(),
        }
    }
}

/// Validate and normalize a user-entered custom `iroh-relay` URL.
///
/// Requires `https://` (or `http://` strictly for localhost/127.0.0.1 dev relays) and ensures a
/// trailing `/` when there is no path or query string.
pub fn validate_relay_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("relay URL cannot be empty");
    }
    if trimmed.chars().any(char::is_whitespace) {
        bail!("relay URL cannot contain whitespace");
    }
    let (scheme, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        ("https://", r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        ("http://", r)
    } else {
        bail!("relay URL must start with https:// (or http:// for localhost)");
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        bail!("relay URL is missing a hostname");
    }
    let host_only = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed
            .split(']')
            .next()
            .filter(|h| !h.is_empty())
            .context("invalid IPv6 host in relay URL")?
    } else {
        authority.split(':').next().unwrap_or("")
    };
    if host_only.is_empty() || !host_only.chars().all(|c| c.is_ascii_alphanumeric() || ".-_:".contains(c)) {
        bail!("relay URL has invalid hostname '{host_only}'");
    }
    if scheme == "http://" && host_only != "localhost" && host_only != "127.0.0.1" && host_only != "::1" {
        bail!("plain http:// is only allowed for localhost; use https:// for VPS relays");
    }

    let suffix = &rest[authority.len()..];
    if suffix.is_empty() {
        Ok(format!("{scheme}{authority}/"))
    } else {
        Ok(format!("{scheme}{authority}{suffix}"))
    }
}

/// JSON-backed custom relay settings store.
#[derive(Debug, Clone)]
pub struct RelaySettingsStore {
    path: PathBuf,
    settings: RelaySettings,
}

impl RelaySettingsStore {
    pub fn load(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        if !path.exists() {
            return Ok(Self { path, settings: RelaySettings::default() });
        }
        let raw = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("could not read relay settings {}: {e:#}", path.display());
                return Ok(Self { path, settings: RelaySettings::default() });
            }
        };
        let parsed: RelaySettingsFile = match serde_json::from_str(&raw) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("corrupt relay settings {}: {e:#}; using default", path.display());
                return Ok(Self { path, settings: RelaySettings::default() });
            }
        };
        Ok(Self { path, settings: parsed.settings })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn settings(&self) -> &RelaySettings {
        &self.settings
    }

    pub fn save(&self) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create relay config dir {}", parent.display()))?;
        }
        let body = serde_json::to_string_pretty(&RelaySettingsFile {
            version: RELAY_SETTINGS_VERSION,
            settings: self.settings.clone(),
        })
        .context("serialize relay settings")?;

        let tmp = self.path.with_extension("json.tmp");
        if std::fs::write(&tmp, &body).is_ok() {
            if std::fs::rename(&tmp, &self.path).is_ok() {
                return Ok(());
            }
            let _ = std::fs::remove_file(&tmp);
        }
        std::fs::write(&self.path, &body)
            .with_context(|| format!("write relay settings {}", self.path.display()))
    }

    pub fn set_custom_url(&mut self, raw_url: Option<&str>) -> Result<Option<String>> {
        let normalized = match raw_url.map(str::trim).filter(|s| !s.is_empty()) {
            Some(u) => Some(validate_relay_url(u)?),
            None => None,
        };
        self.settings.custom_relay_url = normalized.clone();
        self.save()?;
        Ok(normalized)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trust::now_unix_secs;

    #[test]
    fn relay_url_validation_normalizes_and_rejects_bad_inputs() {
        assert_eq!(
            validate_relay_url("  https://relay.example.com  ").unwrap(),
            "https://relay.example.com/"
        );
        assert_eq!(
            validate_relay_url("https://relay.example.com:8443/").unwrap(),
            "https://relay.example.com:8443/"
        );
        assert_eq!(
            validate_relay_url("http://127.0.0.1:3340").unwrap(),
            "http://127.0.0.1:3340/"
        );
        assert!(validate_relay_url("").is_err());
        assert!(validate_relay_url("relay.example.com").is_err());
        assert!(validate_relay_url("http://relay.example.com").is_err());
        assert!(validate_relay_url("https://").is_err());
        assert!(validate_relay_url("https://bad host.com").is_err());
    }

    #[test]
    fn relay_settings_store_roundtrip_and_reset() {
        let path = std::env::temp_dir().join(format!(
            "reach-relay-test-{}-{}.json",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_file(&path);

        let mut store = RelaySettingsStore::load(&path).unwrap();
        assert_eq!(store.settings().custom_relay_url, None);

        let saved = store.set_custom_url(Some("https://vps.example.org")).unwrap();
        assert_eq!(saved.as_deref(), Some("https://vps.example.org/"));

        let reloaded = RelaySettingsStore::load(&path).unwrap();
        assert_eq!(
            reloaded.settings().custom_relay_url.as_deref(),
            Some("https://vps.example.org/")
        );

        let mut cleared = reloaded;
        assert_eq!(cleared.set_custom_url(None).unwrap(), None);
        let reloaded2 = RelaySettingsStore::load(&path).unwrap();
        assert_eq!(reloaded2.settings().custom_relay_url, None);

        let _ = std::fs::remove_file(&path);
    }
}
