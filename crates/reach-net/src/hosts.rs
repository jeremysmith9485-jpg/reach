//! Persistent saved host launcher list and per-host stream settings.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use reach_proto::control::Codec;
use serde::{Deserialize, Serialize};

use crate::ticket::ConnectionTicket;
use crate::trust::{now_unix_secs, short_id};

const HOSTS_STORE_VERSION: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CodecPref {
    #[default]
    Auto,
    Av1,
    Hevc,
    H264,
}

impl CodecPref {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (AV1 > HEVC > H.264)",
            Self::Av1 => "Prefer AV1",
            Self::Hevc => "Prefer HEVC",
            Self::H264 => "Prefer H.264",
        }
    }

    pub fn forced(self) -> Option<Codec> {
        match self {
            Self::Auto => None,
            Self::Av1 => Some(Codec::Av1),
            Self::Hevc => Some(Codec::Hevc),
            Self::H264 => Some(Codec::H264),
        }
    }

    /// Reorder `supported` so any preferred codec comes first, preserving all supported codecs as fallbacks.
    pub fn apply_to_supported(self, supported: &[Codec]) -> Vec<Codec> {
        let Some(pref) = self.forced() else {
            return supported.to_vec();
        };
        if !supported.contains(&pref) {
            return supported.to_vec();
        }
        let mut out = Vec::with_capacity(supported.len());
        out.push(pref);
        for &c in supported {
            if c != pref {
                out.push(c);
            }
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PresentationMode {
    #[default]
    LowestLatency,
    Smooth,
}

impl PresentationMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::LowestLatency => "Lowest Latency (drop late, tearing/async)",
            Self::Smooth => "Smooth (in-order, vsync/mailbox)",
        }
    }

    pub fn short_tag(self) -> &'static str {
        match self {
            Self::LowestLatency => "Low-Lat",
            Self::Smooth => "Smooth",
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerHostSettings {
    pub codec: CodecPref,
    pub max_bitrate_mbps: u32,
    pub presentation: PresentationMode,
    pub audio_enabled: bool,
    pub live_resize: bool,
    #[serde(default = "default_true")]
    pub allow_files: bool,
    #[serde(default = "default_true")]
    pub allow_clipboard: bool,
    /// Target refresh rate in Hz (`0` = match client display up to 144Hz, or `30`/`60`/`120`/`144`).
    #[serde(default)]
    pub target_fps: u32,
    /// Display DPI scaling override percentage (`0` = Auto match client DPI, or `100`/`125`/`150`/`175`/`200`/`225`/`250`).
    #[serde(default)]
    pub display_scale_pct: u16,
    /// Enable 10-bit P010 HDR10 (BT.2020 ST.2084 PQ) streaming when supported.
    #[serde(default)]
    pub hdr_enabled: bool,
}

impl PerHostSettings {
    pub fn normalize_display_scale_pct(pct: u16) -> u16 {
        match pct {
            100 | 125 | 150 | 175 | 200 | 225 | 250 => pct,
            _ => 0,
        }
    }

    /// Resolve the `scale_permille` to send in `DisplayRequest` given the client's detected native scale.
    pub fn resolve_scale_permille(&self, native_scale_permille: u16) -> u16 {
        let ov = Self::normalize_display_scale_pct(self.display_scale_pct);
        if ov > 0 {
            ov * 10
        } else {
            native_scale_permille.clamp(500, 3000)
        }
    }
}

impl Default for PerHostSettings {
    fn default() -> Self {
        Self {
            codec: CodecPref::Auto,
            max_bitrate_mbps: 30,
            presentation: PresentationMode::LowestLatency,
            audio_enabled: true,
            live_resize: true,
            allow_files: true,
            allow_clipboard: true,
            target_fps: 0,
            display_scale_pct: 0,
            hdr_enabled: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedHost {
    pub endpoint_id: String,
    pub name: String,
    pub last_ticket: ConnectionTicket,
    pub paired: bool,
    pub last_connected_unix: u64,
    pub settings: PerHostSettings,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wol_macs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned_apps: Vec<reach_proto::control::PinnedAppInfo>,
}

impl SavedHost {
    /// Resolve a pinned app by exact ID, exact name, or unique substring (case-insensitive).
    pub fn resolve_pinned_app(&self, query: &str) -> Option<&reach_proto::control::PinnedAppInfo> {
        let needle = query.trim();
        if needle.is_empty() {
            return None;
        }
        if let Some(a) = self
            .pinned_apps
            .iter()
            .find(|a| a.id.eq_ignore_ascii_case(needle))
        {
            return Some(a);
        }
        if let Some(a) = self
            .pinned_apps
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(needle))
        {
            return Some(a);
        }
        let lower = needle.to_ascii_lowercase();
        let mut matches = self.pinned_apps.iter().filter(|a| {
            a.name.to_ascii_lowercase().contains(&lower)
                || a.id.to_ascii_lowercase().contains(&lower)
        });
        let first = matches.next()?;
        if matches.next().is_some() {
            None
        } else {
            Some(first)
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct SavedHostFile {
    version: u32,
    hosts: Vec<SavedHost>,
}

impl Default for SavedHostFile {
    fn default() -> Self {
        Self { version: HOSTS_STORE_VERSION, hosts: Vec::new() }
    }
}

/// JSON-backed launcher store of saved remote hosts and per-host stream settings.
#[derive(Debug, Clone)]
pub struct SavedHostStore {
    path: PathBuf,
    hosts: Vec<SavedHost>,
}

impl SavedHostStore {
    pub fn load(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        if !path.exists() {
            return Ok(Self { path, hosts: Vec::new() });
        }
        let raw = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("could not read saved hosts {}: {e:#}", path.display());
                return Ok(Self { path, hosts: Vec::new() });
            }
        };
        let parsed: SavedHostFile = match serde_json::from_str(&raw) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("corrupt saved hosts {}: {e:#}; treating as empty", path.display());
                return Ok(Self { path, hosts: Vec::new() });
            }
        };
        let mut hosts = parsed.hosts;
        if parsed.version < 2 {
            // Heal v1 stores where dropdown clicks near the live_resize checkbox could leave it false.
            for h in &mut hosts {
                h.settings.live_resize = true;
            }
            let store = Self { path, hosts };
            let _ = store.save();
            return Ok(store);
        }
        Ok(Self { path, hosts })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn hosts(&self) -> &[SavedHost] {
        &self.hosts
    }

    pub fn get(&self, endpoint_id: &str) -> Option<&SavedHost> {
        let needle = endpoint_id.trim();
        self.hosts.iter().find(|h| h.endpoint_id == needle)
    }

    pub fn save(&self) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create saved hosts dir {}", parent.display()))?;
        }
        let body = serde_json::to_string_pretty(&SavedHostFile {
            version: HOSTS_STORE_VERSION,
            hosts: self.hosts.clone(),
        })
        .context("serialize saved hosts")?;

        let tmp = self.path.with_extension("json.tmp");
        if std::fs::write(&tmp, &body).is_ok() {
            if std::fs::rename(&tmp, &self.path).is_ok() {
                return Ok(());
            }
            let _ = std::fs::remove_file(&tmp);
        }
        std::fs::write(&self.path, &body)
            .with_context(|| format!("write saved hosts {}", self.path.display()))
    }

    pub fn upsert_from_ticket(
        &mut self,
        ticket: ConnectionTicket,
        mark_paired: bool,
    ) -> Result<SavedHost> {
        let id = ticket.endpoint_id.trim().to_string();
        if id.is_empty() {
            bail!("endpoint_id cannot be empty");
        }
        let clean_name = if ticket.host_name.trim().is_empty() {
            short_id(&id)
        } else {
            ticket.host_name.trim().to_string()
        };
        let entry = if let Some(existing) = self.hosts.iter_mut().find(|h| h.endpoint_id == id) {
            existing.name = clean_name;
            existing.last_ticket = ticket;
            existing.paired = existing.paired || mark_paired;
            existing.clone()
        } else {
            let h = SavedHost {
                endpoint_id: id,
                name: clean_name,
                last_ticket: ticket,
                paired: mark_paired,
                last_connected_unix: 0,
                settings: PerHostSettings::default(),
                wol_macs: Vec::new(),
                pinned_apps: Vec::new(),
            };
            self.hosts.push(h.clone());
            h
        };
        self.save()?;
        Ok(entry)
    }

    pub fn update_settings(
        &mut self,
        endpoint_id: &str,
        settings: PerHostSettings,
    ) -> Result<bool> {
        let needle = endpoint_id.trim();
        let Some(existing) = self.hosts.iter_mut().find(|h| h.endpoint_id == needle) else {
            return Ok(false);
        };
        existing.settings = settings;
        self.save()?;
        Ok(true)
    }

    pub fn update_wol_macs(&mut self, endpoint_id: &str, macs: Vec<String>) -> Result<bool> {
        let needle = endpoint_id.trim();
        let normalized = crate::wol::normalize_mac_list(macs);
        let Some(existing) = self.hosts.iter_mut().find(|h| h.endpoint_id == needle) else {
            return Ok(false);
        };
        if existing.wol_macs == normalized {
            return Ok(false);
        }
        existing.wol_macs = normalized;
        self.save()?;
        Ok(true)
    }

    pub fn update_pinned_apps(
        &mut self,
        endpoint_id: &str,
        apps: Vec<reach_proto::control::PinnedAppInfo>,
    ) -> Result<bool> {
        let needle = endpoint_id.trim();
        let Some(existing) = self.hosts.iter_mut().find(|h| h.endpoint_id == needle) else {
            return Ok(false);
        };
        if existing.pinned_apps == apps {
            return Ok(false);
        }
        existing.pinned_apps = apps;
        self.save()?;
        Ok(true)
    }

    pub fn set_paired(&mut self, endpoint_id: &str, paired: bool) {
        let needle = endpoint_id.trim();
        if let Some(existing) = self.hosts.iter_mut().find(|h| h.endpoint_id == needle) {
            if existing.paired != paired {
                existing.paired = paired;
                let _ = self.save();
            }
        }
    }

    pub fn mark_connected(&mut self, endpoint_id: &str) {
        let needle = endpoint_id.trim();
        if let Some(existing) = self.hosts.iter_mut().find(|h| h.endpoint_id == needle) {
            existing.last_connected_unix = now_unix_secs();
            if let Err(e) = self.save() {
                tracing::warn!("failed saving last_connected: {e:#}");
            }
        }
    }

    /// Resolve a CLI `--connect` query (`""`/`"default"`, exact endpoint ID, exact name,
    /// unique endpoint ID prefix >= 6 chars, or unique case-insensitive name substring).
    pub fn resolve_connect_target(&self, query: &str) -> Option<&SavedHost> {
        let needle = query.trim();
        if needle.is_empty() || needle.eq_ignore_ascii_case("default") {
            return self
                .hosts
                .iter()
                .filter(|h| h.paired)
                .max_by_key(|h| h.last_connected_unix)
                .or_else(|| self.hosts.iter().max_by_key(|h| h.last_connected_unix))
                .or_else(|| self.hosts.first());
        }
        if let Some(h) = self
            .hosts
            .iter()
            .find(|h| h.endpoint_id.eq_ignore_ascii_case(needle))
        {
            return Some(h);
        }
        if let Some(h) = self
            .hosts
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(needle))
        {
            return Some(h);
        }
        let lower = needle.to_ascii_lowercase();
        if lower.len() >= 6 {
            let mut prefix_hits = self
                .hosts
                .iter()
                .filter(|h| h.endpoint_id.to_ascii_lowercase().starts_with(&lower));
            if let Some(first) = prefix_hits.next() {
                if prefix_hits.next().is_none() {
                    return Some(first);
                }
            }
        }
        let mut sub_hits = self
            .hosts
            .iter()
            .filter(|h| h.name.to_ascii_lowercase().contains(&lower));
        let first = sub_hits.next()?;
        if sub_hits.next().is_some() {
            None
        } else {
            Some(first)
        }
    }

    pub fn remove(&mut self, endpoint_id: &str) -> Result<bool> {
        let needle = endpoint_id.trim();
        let before = self.hosts.len();
        self.hosts.retain(|h| h.endpoint_id != needle);
        let removed = self.hosts.len() != before;
        if removed {
            self.save()?;
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_hosts_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "reach-hosts-test-{tag}-{}-{}.json",
            std::process::id(),
            now_unix_secs()
        ))
    }

    fn sample_ticket(id: &str, name: &str) -> ConnectionTicket {
        ConnectionTicket {
            endpoint_id: id.into(),
            addrs: vec!["192.168.1.50:55802".parse().unwrap()],
            relay_url: Some("https://use1-1.relay.n0.iroh.link./".into()),
            host_name: name.into(),
        }
    }

    #[test]
    fn saved_host_store_upsert_preserves_settings_and_reloads() {
        let path = temp_hosts_path("upsert");
        let _ = std::fs::remove_file(&path);

        let mut store = SavedHostStore::load(&path).unwrap();
        let h1 = store
            .upsert_from_ticket(sample_ticket("host_1", "RYZEN-HOST"), false)
            .unwrap();
        assert!(!h1.paired);
        assert_eq!(h1.settings.max_bitrate_mbps, 30);

        let custom = PerHostSettings {
            codec: CodecPref::Hevc,
            max_bitrate_mbps: 80,
            presentation: PresentationMode::Smooth,
            audio_enabled: false,
            live_resize: false,
            allow_files: false,
            allow_clipboard: false,
            target_fps: 144,
            display_scale_pct: 150,
            hdr_enabled: true,
        };
        assert!(store.update_settings("host_1", custom.clone()).unwrap());

        // Subsequent upsert refreshes ticket/name & sets paired without wiping custom settings.
        let mut updated_ticket = sample_ticket("host_1", "RYZEN-HOST-NEW");
        updated_ticket.addrs = vec!["192.168.1.99:55802".parse().unwrap()];
        let h2 = store.upsert_from_ticket(updated_ticket.clone(), true).unwrap();
        assert!(h2.paired);
        assert_eq!(h2.name, "RYZEN-HOST-NEW");
        assert_eq!(h2.last_ticket, updated_ticket);
        assert_eq!(h2.settings, custom);

        let reloaded = SavedHostStore::load(&path).unwrap();
        assert_eq!(reloaded.hosts().len(), 1);
        assert_eq!(reloaded.get("host_1").unwrap().settings, custom);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn saved_host_store_updates_settings_and_removes() {
        let path = temp_hosts_path("remove");
        let _ = std::fs::remove_file(&path);

        let mut store = SavedHostStore::load(&path).unwrap();
        assert!(!store
            .update_settings("missing", PerHostSettings::default())
            .unwrap());
        store
            .upsert_from_ticket(sample_ticket("host_a", "HOST-A"), true)
            .unwrap();
        store.mark_connected("host_a");
        assert!(store.get("host_a").unwrap().last_connected_unix > 0);

        assert!(store.remove("host_a").unwrap());
        assert!(!store.remove("host_a").unwrap());
        assert!(SavedHostStore::load(&path).unwrap().hosts().is_empty());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn codec_pref_reorders_supported_codecs() {
        let sup = [Codec::Av1, Codec::Hevc, Codec::H264];
        assert_eq!(CodecPref::Auto.apply_to_supported(&sup), sup);
        assert_eq!(
            CodecPref::Hevc.apply_to_supported(&sup),
            vec![Codec::Hevc, Codec::Av1, Codec::H264]
        );
        // Falls back cleanly when preferred codec is unsupported on this client.
        assert_eq!(
            CodecPref::Av1.apply_to_supported(&[Codec::Hevc, Codec::H264]),
            vec![Codec::Hevc, Codec::H264]
        );
    }

    #[test]
    fn display_scale_override_resolution_and_legacy_defaults() {
        let auto = PerHostSettings::default();
        assert_eq!(auto.display_scale_pct, 0);
        assert_eq!(auto.resolve_scale_permille(1250), 1250);
        assert_eq!(auto.resolve_scale_permille(2000), 2000);
        assert_eq!(auto.resolve_scale_permille(200), 500);
        assert_eq!(auto.resolve_scale_permille(5000), 3000);

        for pct in [100u16, 125, 150, 175, 200, 225, 250] {
            let s = PerHostSettings {
                display_scale_pct: pct,
                ..Default::default()
            };
            assert_eq!(s.resolve_scale_permille(1500), pct * 10);
        }

        let invalid = PerHostSettings {
            display_scale_pct: 133,
            ..Default::default()
        };
        assert_eq!(PerHostSettings::normalize_display_scale_pct(133), 0);
        assert_eq!(invalid.resolve_scale_permille(1750), 1750);

        let legacy: PerHostSettings = serde_json::from_str(
            r#"{"codec":"Auto","max_bitrate_mbps":30,"presentation":"LowestLatency","audio_enabled":true,"live_resize":true}"#,
        )
        .unwrap();
        assert_eq!(legacy.display_scale_pct, 0);
    }

    #[test]
    fn saved_host_store_persists_and_preserves_wol_macs() {
        let path = temp_hosts_path("wol");
        let _ = std::fs::remove_file(&path);

        let mut store = SavedHostStore::load(&path).unwrap();
        store
            .upsert_from_ticket(sample_ticket("wol_host", "DESK-PC"), true)
            .unwrap();
        assert!(store.get("wol_host").unwrap().wol_macs.is_empty());

        assert!(store
            .update_wol_macs(
                "wol_host",
                vec![
                    "aa-bb-cc-dd-ee-ff".into(),
                    "AA:BB:CC:DD:EE:FF".into(),
                    "00:00:00:00:00:00".into(),
                ],
            )
            .unwrap());
        // Updating with identical normalized MACs skips redundant write.
        assert!(!store
            .update_wol_macs("wol_host", vec!["aa:bb:cc:dd:ee:ff".into()])
            .unwrap());

        // Subsequent ticket upsert preserves WoL MACs.
        store
            .upsert_from_ticket(sample_ticket("wol_host", "DESK-PC-2"), true)
            .unwrap();
        let reloaded = SavedHostStore::load(&path).unwrap();
        assert_eq!(
            reloaded.get("wol_host").unwrap().wol_macs,
            vec!["AA:BB:CC:DD:EE:FF"]
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn saved_host_store_persists_and_preserves_pinned_apps() {
        use reach_proto::control::PinnedAppInfo;
        let path = temp_hosts_path("pinned-apps");
        let _ = std::fs::remove_file(&path);

        let mut store = SavedHostStore::load(&path).unwrap();
        store
            .upsert_from_ticket(sample_ticket("app_host", "GAMING-PC"), true)
            .unwrap();
        assert!(store.get("app_host").unwrap().pinned_apps.is_empty());

        let apps = vec![PinnedAppInfo {
            id: "steam-big-picture".into(),
            name: "Steam Big Picture".into(),
            category: "game".into(),
        }];
        assert!(store.update_pinned_apps("app_host", apps.clone()).unwrap());
        assert!(!store.update_pinned_apps("app_host", apps.clone()).unwrap());

        // Subsequent ticket upsert preserves pinned apps.
        store
            .upsert_from_ticket(sample_ticket("app_host", "GAMING-PC-2"), true)
            .unwrap();
        let reloaded = SavedHostStore::load(&path).unwrap();
        assert_eq!(reloaded.get("app_host").unwrap().pinned_apps, apps);

        // Clearing back to empty persists too.
        assert!(store.update_pinned_apps("app_host", Vec::new()).unwrap());
        assert!(SavedHostStore::load(&path)
            .unwrap()
            .get("app_host")
            .unwrap()
            .pinned_apps
            .is_empty());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn v1_saved_hosts_migrates_live_resize_once_and_v2_preserves_false() {
        let path = temp_hosts_path("migrate-v2");
        let _ = std::fs::remove_file(&path);

        let v1_json = serde_json::json!({
            "version": 1,
            "hosts": [{
                "endpoint_id": "legacy_host",
                "name": "DESKTOP",
                "last_ticket": sample_ticket("legacy_host", "DESKTOP"),
                "paired": true,
                "last_connected_unix": 123,
                "settings": {
                    "codec": "Auto",
                    "max_bitrate_mbps": 30,
                    "presentation": "LowestLatency",
                    "audio_enabled": true,
                    "live_resize": false,
                    "allow_files": true,
                    "allow_clipboard": true,
                    "target_fps": 30,
                    "display_scale_pct": 0,
                    "hdr_enabled": false
                }
            }]
        });
        std::fs::write(&path, serde_json::to_string_pretty(&v1_json).unwrap()).unwrap();

        let mut migrated = SavedHostStore::load(&path).unwrap();
        assert!(migrated.get("legacy_host").unwrap().settings.live_resize);

        // Once saved as v2, explicitly disabling live_resize must persist across reloads.
        let mut s = migrated.get("legacy_host").unwrap().settings.clone();
        s.live_resize = false;
        assert!(migrated.update_settings("legacy_host", s).unwrap());

        let reloaded = SavedHostStore::load(&path).unwrap();
        assert!(!reloaded.get("legacy_host").unwrap().settings.live_resize);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn resolve_connect_target_handles_default_name_and_id_prefix() {
        let path = temp_hosts_path("resolve-target");
        let _ = std::fs::remove_file(&path);
        let mut store = SavedHostStore::load(&path).unwrap();
        store
            .upsert_from_ticket(sample_ticket("abcdef1234567890", "Office PC"), true)
            .unwrap();
        store
            .upsert_from_ticket(sample_ticket("9999990000111122", "Gaming Rig"), true)
            .unwrap();
        store
            .upsert_from_ticket(sample_ticket("bbbbbb2222333344", "Unpaired Box"), false)
            .unwrap();
        store.hosts[0].last_connected_unix = 100;
        store.hosts[1].last_connected_unix = 200;
        store.hosts[2].last_connected_unix = 999;

        assert_eq!(
            store.resolve_connect_target("default").unwrap().endpoint_id,
            "9999990000111122"
        );
        assert_eq!(
            store.resolve_connect_target("").unwrap().endpoint_id,
            "9999990000111122"
        );
        assert_eq!(
            store.resolve_connect_target("office pc").unwrap().endpoint_id,
            "abcdef1234567890"
        );
        assert_eq!(
            store.resolve_connect_target("abcdef12").unwrap().endpoint_id,
            "abcdef1234567890"
        );
        assert_eq!(
            store.resolve_connect_target("gaming").unwrap().endpoint_id,
            "9999990000111122"
        );
        assert!(store.resolve_connect_target("missing").is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn resolve_pinned_app_matches_id_and_name() {
        let host = SavedHost {
            endpoint_id: "h1".into(),
            name: "Gaming".into(),
            last_ticket: sample_ticket("h1", "Gaming"),
            paired: true,
            last_connected_unix: 1,
            settings: PerHostSettings::default(),
            wol_macs: Vec::new(),
            pinned_apps: vec![
                reach_proto::control::PinnedAppInfo {
                    id: "steam-big-picture".into(),
                    name: "Steam Big Picture".into(),
                    category: "game".into(),
                },
                reach_proto::control::PinnedAppInfo {
                    id: "notepad".into(),
                    name: "Notepad".into(),
                    category: "app".into(),
                },
            ],
        };
        assert_eq!(
            host.resolve_pinned_app("steam-big-picture").unwrap().id,
            "steam-big-picture"
        );
        assert_eq!(host.resolve_pinned_app("NOTEPAD").unwrap().id, "notepad");
        assert_eq!(
            host.resolve_pinned_app("big pic").unwrap().id,
            "steam-big-picture"
        );
        assert!(host.resolve_pinned_app("unknown").is_none());
    }
}
