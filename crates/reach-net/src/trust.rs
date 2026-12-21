//! Persistent trusted device store, one-time PIN pairing sessions, and QR pairing tickets.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use qrcode::{Color, QrCode};
use serde::{Deserialize, Serialize};

use crate::ticket::ConnectionTicket;

const PAIR_PREFIX: &str = "reachpair1:";
const STORE_VERSION: u32 = 1;

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Compact display form of a 64-char hex EndpointId (`abcd1234…ef56`).
pub fn short_id(endpoint_id: &str) -> String {
    let trimmed = endpoint_id.trim();
    if trimmed.len() <= 14 {
        return trimmed.to_string();
    }
    format!("{}...{}", &trimmed[..8], &trimmed[trimmed.len() - 4..])
}

fn default_true() -> bool {
    true
}

/// Per-device host permission toggles persisted with each trusted peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerPermissions {
    #[serde(default = "default_true")]
    pub allow_input: bool,
    #[serde(default = "default_true")]
    pub allow_files: bool,
    #[serde(default = "default_true")]
    pub allow_clipboard: bool,
    #[serde(default = "default_true")]
    pub allow_mic_gamepads: bool,
}

impl Default for PeerPermissions {
    fn default() -> Self {
        Self::full_access()
    }
}

impl PeerPermissions {
    pub const fn full_access() -> Self {
        Self {
            allow_input: true,
            allow_files: true,
            allow_clipboard: true,
            allow_mic_gamepads: true,
        }
    }

    pub const fn is_view_only(&self) -> bool {
        !self.allow_input
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedPeer {
    pub endpoint_id: String,
    pub name: String,
    pub paired_at_unix: u64,
    pub last_seen_unix: u64,
    #[serde(default)]
    pub permissions: PeerPermissions,
}

#[derive(Debug, Serialize, Deserialize)]
struct TrustStoreFile {
    version: u32,
    peers: Vec<TrustedPeer>,
}

impl Default for TrustStoreFile {
    fn default() -> Self {
        Self { version: STORE_VERSION, peers: Vec::new() }
    }
}

/// JSON-backed store of trusted peer `EndpointId`s.
#[derive(Debug, Clone)]
pub struct TrustedPeerStore {
    path: PathBuf,
    peers: Vec<TrustedPeer>,
}

impl TrustedPeerStore {
    /// Load an existing trust store from `path`, or return an empty store if missing.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        if !path.exists() {
            return Ok(Self { path, peers: Vec::new() });
        }
        let raw = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("could not read trust store {}: {e:#}", path.display());
                return Ok(Self { path, peers: Vec::new() });
            }
        };
        let parsed: TrustStoreFile = match serde_json::from_str(&raw) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("corrupt trust store {}: {e:#}; treating as empty", path.display());
                return Ok(Self { path, peers: Vec::new() });
            }
        };
        Ok(Self { path, peers: parsed.peers })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn peers(&self) -> &[TrustedPeer] {
        &self.peers
    }

    pub fn is_trusted(&self, endpoint_id: &str) -> bool {
        let needle = endpoint_id.trim();
        !needle.is_empty() && self.peers.iter().any(|p| p.endpoint_id == needle)
    }

    pub fn get(&self, endpoint_id: &str) -> Option<&TrustedPeer> {
        let needle = endpoint_id.trim();
        self.peers.iter().find(|p| p.endpoint_id == needle)
    }

    pub fn permissions_for(&self, endpoint_id: &str) -> PeerPermissions {
        self.get(endpoint_id)
            .map(|p| p.permissions)
            .unwrap_or_default()
    }

    pub fn set_permissions(
        &mut self,
        endpoint_id: &str,
        perms: PeerPermissions,
    ) -> Result<Option<TrustedPeer>> {
        let needle = endpoint_id.trim();
        let Some(existing) = self.peers.iter_mut().find(|p| p.endpoint_id == needle) else {
            return Ok(None);
        };
        existing.permissions = perms;
        let updated = existing.clone();
        self.save()?;
        Ok(Some(updated))
    }

    pub fn save(&self) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create trust store dir {}", parent.display()))?;
        }
        let body = serde_json::to_string_pretty(&TrustStoreFile {
            version: STORE_VERSION,
            peers: self.peers.clone(),
        })
        .context("serialize trust store")?;

        let tmp = self.path.with_extension("json.tmp");
        if std::fs::write(&tmp, &body).is_ok() {
            if std::fs::rename(&tmp, &self.path).is_ok() {
                return Ok(());
            }
            let _ = std::fs::remove_file(&tmp);
        }
        std::fs::write(&self.path, &body)
            .with_context(|| format!("write trust store {}", self.path.display()))
    }

    /// Add or update a trusted peer and persist immediately.
    pub fn trust_peer(&mut self, endpoint_id: String, name: String) -> Result<TrustedPeer> {
        let id = endpoint_id.trim().to_string();
        if id.is_empty() {
            bail!("endpoint_id cannot be empty");
        }
        let clean_name = if name.trim().is_empty() {
            short_id(&id)
        } else {
            name.trim().to_string()
        };
        let now = now_unix_secs();
        let entry = if let Some(existing) = self.peers.iter_mut().find(|p| p.endpoint_id == id) {
            existing.name = clean_name;
            existing.last_seen_unix = now;
            existing.clone()
        } else {
            let p = TrustedPeer {
                endpoint_id: id,
                name: clean_name,
                paired_at_unix: now,
                last_seen_unix: now,
                permissions: PeerPermissions::full_access(),
            };
            self.peers.push(p.clone());
            p
        };
        self.save()?;
        Ok(entry)
    }

    pub fn touch_last_seen(&mut self, endpoint_id: &str) {
        let needle = endpoint_id.trim();
        if let Some(existing) = self.peers.iter_mut().find(|p| p.endpoint_id == needle) {
            existing.last_seen_unix = now_unix_secs();
            if let Err(e) = self.save() {
                tracing::warn!("failed saving trust store last_seen: {e:#}");
            }
        }
    }

    pub fn revoke(&mut self, endpoint_id: &str) -> Result<bool> {
        let needle = endpoint_id.trim();
        let before = self.peers.len();
        self.peers.retain(|p| p.endpoint_id != needle);
        let removed = self.peers.len() != before;
        if removed {
            self.save()?;
        }
        Ok(removed)
    }
}

/// Shareable pairing bundle (`reachpair1:...`) embedding both host ticket and one-time PIN for QR/copy pairing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingTicket {
    pub ticket: ConnectionTicket,
    pub pin: String,
}

impl PairingTicket {
    pub fn encode(&self) -> Result<String> {
        let raw = postcard::to_allocvec(self).context("serialize PairingTicket")?;
        Ok(format!("{PAIR_PREFIX}{}", URL_SAFE_NO_PAD.encode(raw)))
    }

    pub fn decode(s: &str) -> Result<Self> {
        let trimmed = s.trim();
        let payload = trimmed
            .strip_prefix(PAIR_PREFIX)
            .context("pairing code must start with 'reachpair1:'")?;
        let bytes = URL_SAFE_NO_PAD
            .decode(payload)
            .context("invalid base64 in pairing code")?;
        let parsed: Self = postcard::from_bytes(&bytes).context("corrupt pairing code")?;
        if parsed.ticket.endpoint_id.trim().is_empty() {
            bail!("pairing code has empty endpoint_id");
        }
        if PairingSession::normalize_pin(&parsed.pin).len() != 6 {
            bail!("pairing code must contain a 6-digit PIN");
        }
        Ok(parsed)
    }

    /// Generate a square boolean QR module matrix `(width, modules)` where `true` = dark module.
    pub fn qr_matrix(&self) -> Result<(usize, Vec<bool>)> {
        let encoded = self.encode()?;
        let code = QrCode::new(encoded.as_bytes()).context("build QR code for PairingTicket")?;
        let width = code.width();
        let modules = code
            .into_colors()
            .into_iter()
            .map(|c| matches!(c, Color::Dark))
            .collect();
        Ok((width, modules))
    }
}

/// Time-limited, attempt-limited 6-digit pairing challenge active on a host.
#[derive(Debug, Clone)]
pub struct PairingSession {
    pub pin: String,
    pub expires_at_unix: u64,
    pub failed_attempts: u32,
}

impl PairingSession {
    pub const DEFAULT_TTL_SECS: u64 = 300;
    pub const MAX_FAILED_ATTEMPTS: u32 = 5;

    pub fn new_random(ttl_secs: u64) -> Self {
        Self::new_random_at(ttl_secs, now_unix_secs())
    }

    pub fn new_random_at(ttl_secs: u64, now_unix: u64) -> Self {
        let n = random_under_1m();
        Self {
            pin: format!("{n:06}"),
            expires_at_unix: now_unix.saturating_add(ttl_secs.max(1)),
            failed_attempts: 0,
        }
    }

    pub fn normalize_pin(raw: &str) -> String {
        raw.chars().filter(|c| c.is_ascii_digit()).collect()
    }

    pub fn formatted_pin(&self) -> String {
        if self.pin.len() == 6 {
            format!("{} {}", &self.pin[..3], &self.pin[3..])
        } else {
            self.pin.clone()
        }
    }

    pub fn is_expired(&self, now_unix: u64) -> bool {
        now_unix >= self.expires_at_unix
    }

    pub fn remaining_secs(&self, now_unix: u64) -> u64 {
        self.expires_at_unix.saturating_sub(now_unix)
    }

    /// Verify a submitted PIN against this session. Callers must clear `Option<PairingSession>`
    /// once this returns `Ok(())` or when `self.failed_attempts >= Self::MAX_FAILED_ATTEMPTS`.
    pub fn verify_and_consume(
        &mut self,
        submitted_pin: &str,
        now_unix: u64,
    ) -> std::result::Result<(), &'static str> {
        if self.is_expired(now_unix) {
            return Err("Pairing PIN expired; start a new pairing code on the host.");
        }
        if self.failed_attempts >= Self::MAX_FAILED_ATTEMPTS {
            return Err("Too many failed attempts; pairing cancelled.");
        }
        let clean = Self::normalize_pin(submitted_pin);
        if clean.len() == self.pin.len() && ct_eq(clean.as_bytes(), self.pin.as_bytes()) {
            return Ok(());
        }
        self.failed_attempts += 1;
        if self.failed_attempts >= Self::MAX_FAILED_ATTEMPTS {
            Err("Too many failed attempts; pairing cancelled.")
        } else {
            Err("Invalid PIN.")
        }
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn random_under_1m() -> u32 {
    const BOUND: u32 = 1_000_000;
    let limit = (u32::MAX / BOUND) * BOUND;
    loop {
        let mut buf = [0u8; 4];
        if getrandom::fill(&mut buf).is_err() {
            // Fallback only if OS entropy fails unexpectedly.
            return (now_unix_secs() % BOUND as u64) as u32;
        }
        let val = u32::from_le_bytes(buf);
        if val < limit {
            return val % BOUND;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "reach-trust-test-{name}-{}-{}.json",
            std::process::id(),
            now_unix_secs()
        ))
    }

    #[test]
    fn trusted_store_add_reload_and_revoke() {
        let path = temp_store_path("crud");
        let _ = std::fs::remove_file(&path);

        let mut store = TrustedPeerStore::load(&path).unwrap();
        assert!(store.peers().is_empty());

        let peer = store
            .trust_peer("peer_abc_123456".into(), "cachyos-desktop".into())
            .unwrap();
        assert_eq!(peer.name, "cachyos-desktop");
        assert!(store.is_trusted("peer_abc_123456"));

        // Reload from disk and verify persistence + upsert behavior.
        let mut reloaded = TrustedPeerStore::load(&path).unwrap();
        assert!(reloaded.is_trusted("peer_abc_123456"));
        assert!(!reloaded.is_trusted("other_peer"));
        reloaded
            .trust_peer("peer_abc_123456".into(), "hypy".into())
            .unwrap();
        assert_eq!(reloaded.peers().len(), 1);
        assert_eq!(reloaded.peers()[0].name, "hypy");

        assert!(reloaded.revoke("peer_abc_123456").unwrap());
        assert!(!reloaded.revoke("peer_abc_123456").unwrap());
        let reloaded2 = TrustedPeerStore::load(&path).unwrap();
        assert!(!reloaded2.is_trusted("peer_abc_123456"));
        assert!(reloaded2.peers().is_empty());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn pairing_session_validates_expires_and_locks_out() {
        let mut sess = PairingSession {
            pin: "042719".into(),
            expires_at_unix: 1_000,
            failed_attempts: 0,
        };
        assert_eq!(sess.formatted_pin(), "042 719");
        assert!(!sess.is_expired(999));
        assert!(sess.is_expired(1_000));

        // Spaces/dashes are ignored when normalizing digits.
        let mut ok_sess = sess.clone();
        assert!(ok_sess.verify_and_consume("042 719", 900).is_ok());

        // Expired check
        assert!(sess.verify_and_consume("042719", 1_000).is_err());

        // Failed attempt lockout after 5 tries
        for i in 0..4 {
            let res = sess.verify_and_consume("999999", 950);
            assert_eq!(res, Err("Invalid PIN."), "attempt {i}");
        }
        let locked = sess.verify_and_consume("999999", 950);
        assert_eq!(locked, Err("Too many failed attempts; pairing cancelled."));
        // Even the correct PIN is rejected once locked out.
        assert_eq!(
            sess.verify_and_consume("042719", 950),
            Err("Too many failed attempts; pairing cancelled.")
        );
    }

    #[test]
    fn pairing_ticket_roundtrip_and_qr_matrix() {
        let pt = PairingTicket {
            ticket: ConnectionTicket {
                endpoint_id: "13be7d2246365dd5aded50df6fa574d1d53f7179c6dfe42f29de2e65d27ae04b"
                    .into(),
                addrs: vec!["192.168.1.129:55802".parse().unwrap()],
                relay_url: Some("https://use1-1.relay.n0.iroh.link./".into()),
                host_name: "DESKTOP-RYZEN".into(),
            },
            pin: "482917".into(),
        };
        let encoded = pt.encode().unwrap();
        assert!(encoded.starts_with("reachpair1:"));
        let decoded = PairingTicket::decode(&encoded).unwrap();
        assert_eq!(pt, decoded);

        let (size, modules) = pt.qr_matrix().unwrap();
        assert!(size >= 21);
        assert_eq!(modules.len(), size * size);
        assert!(modules.iter().any(|&m| m));
    }

    #[test]
    fn legacy_trusted_peers_json_defaults_to_full_access() {
        let path = temp_store_path("legacy-perms");
        let _ = std::fs::remove_file(&path);
        let legacy = r#"{
  "version": 1,
  "peers": [
    {
      "endpoint_id": "legacy_peer_01",
      "name": "Old Tablet",
      "paired_at_unix": 1700000000,
      "last_seen_unix": 1700000100
    }
  ]
}"#;
        std::fs::write(&path, legacy).unwrap();
        let store = TrustedPeerStore::load(&path).unwrap();
        let perms = store.permissions_for("legacy_peer_01");
        assert_eq!(perms, PeerPermissions::full_access());
        assert!(!perms.is_view_only());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn peer_permissions_persist_and_survive_retrust() {
        let path = temp_store_path("perms-persist");
        let _ = std::fs::remove_file(&path);

        let mut store = TrustedPeerStore::load(&path).unwrap();
        store
            .trust_peer("peer_perm_01".into(), "Viewer".into())
            .unwrap();
        let restricted = PeerPermissions {
            allow_input: false,
            allow_files: true,
            allow_clipboard: false,
            allow_mic_gamepads: false,
        };
        assert!(store
            .set_permissions("peer_perm_01", restricted)
            .unwrap()
            .is_some());
        assert!(store
            .set_permissions("missing_peer", restricted)
            .unwrap()
            .is_none());

        let mut reloaded = TrustedPeerStore::load(&path).unwrap();
        assert_eq!(reloaded.permissions_for("peer_perm_01"), restricted);
        assert!(reloaded.permissions_for("peer_perm_01").is_view_only());

        // Re-trusting updates name/last_seen without silently wiping restrictions.
        reloaded
            .trust_peer("peer_perm_01".into(), "Living Room".into())
            .unwrap();
        assert_eq!(reloaded.get("peer_perm_01").unwrap().name, "Living Room");
        assert_eq!(reloaded.permissions_for("peer_perm_01"), restricted);

        let _ = std::fs::remove_file(&path);
    }
}
