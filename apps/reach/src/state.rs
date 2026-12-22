#![allow(dead_code)]

use std::path::Path;
use std::sync::{Arc, Mutex};

use reach_proto::control::Codec;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureBackend {
    Wgc,
    Dda,
}

impl CaptureBackend {
    pub fn label(self) -> &'static str {
        match self {
            Self::Wgc => "Windows.Graphics.Capture (WGC)",
            Self::Dda => "DXGI Desktop Duplication (DDA)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CodecChoice {
    Auto,
    Av1,
    Hevc,
    H264,
}

impl CodecChoice {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (prefer AV1 > HEVC > H.264)",
            Self::Av1 => "AV1",
            Self::Hevc => "HEVC (H.265)",
            Self::H264 => "H.264",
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
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct MonitorEntry {
    pub device_name: String,
    pub adapter_name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub left: i32,
    pub top: i32,
    pub is_virtual: bool,
}

impl MonitorEntry {
    pub fn display_label(&self) -> String {
        let tag = if self.is_virtual { " [Reach Virtual Display]" } else { "" };
        format!(
            "{} — {}x{}@{}Hz ({}){tag}",
            self.device_name, self.width, self.height, self.refresh_hz, self.adapter_name
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NetSimPreset {
    #[default]
    Off,
    Loss2Pct,
    StarlinkJitter,
    Tight10Mbps,
}

impl NetSimPreset {
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off (Real Network)",
            Self::Loss2Pct => "Simulated 2% Packet Loss",
            Self::StarlinkJitter => "Simulated Starlink CGNAT (2% loss + 20ms jitter + 15 Mbps)",
            Self::Tight10Mbps => "Simulated 10 Mbps Bottleneck (Tests ABR Backoff)",
        }
    }

    pub fn config(self) -> Option<reach_net::abr::ImpairmentConfig> {
        use reach_net::abr::ImpairmentConfig;
        match self {
            Self::Off => None,
            Self::Loss2Pct => Some(ImpairmentConfig {
                loss_permille: 20,
                extra_latency_ms: 0,
                bandwidth_cap_kbps: 0,
            }),
            Self::StarlinkJitter => Some(ImpairmentConfig {
                loss_permille: 20,
                extra_latency_ms: 20,
                bandwidth_cap_kbps: 15_000,
            }),
            Self::Tight10Mbps => Some(ImpairmentConfig {
                loss_permille: 10,
                extra_latency_ms: 15,
                bandwidth_cap_kbps: 10_000,
            }),
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioRenderDeviceEntry {
    pub id: String,
    pub name: String,
    pub is_virtual_cable: bool,
}

pub const MAX_RECENT_VDD_MODES: usize = 16;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostSettings {
    pub target_device: String,
    pub capture_backend: CaptureBackend,
    pub codec: CodecChoice,
    pub bitrate_mbps: u32,
    pub target_fps: u32,
    pub hdr_p010: bool,
    pub adaptive_bitrate: bool,
    #[serde(skip)]
    pub net_sim: NetSimPreset,
    pub gpu_priority: bool,
    pub solo_virtual_display: bool,
    pub live_resize_virtual: bool,
    pub freeze_on_fullscreen: bool,
    pub enable_audio: bool,
    pub mute_host_speakers: bool,
    pub silent_audio_device_id: String,
    pub auto_lock_on_disconnect: bool,
    #[serde(default = "default_true")]
    pub keep_awake_while_streaming: bool,
    pub allow_clipboard: bool,
    pub enable_gamepads: bool,
    pub allow_client_mic: bool,
    pub virtual_mic_device_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_vdd_modes: Vec<(u32, u32)>,
}

impl HostSettings {
    pub fn load(path: &Path) -> Self {
        let Ok(raw) = std::fs::read(path) else {
            return Self::default();
        };
        let mut parsed: Self = match serde_json::from_slice(&raw) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("corrupt host settings {}: {e}; using defaults", path.display());
                return Self::default();
            }
        };
        parsed.sanitize();
        parsed
    }

    pub fn sanitize(&mut self) {
        self.bitrate_mbps = self.bitrate_mbps.clamp(5, 120);
        if !matches!(self.target_fps, 0 | 30 | 60 | 120 | 144) {
            self.target_fps = 0;
        }
        self.net_sim = NetSimPreset::Off;
        let mut deduped = Vec::with_capacity(self.recent_vdd_modes.len().min(MAX_RECENT_VDD_MODES));
        for &(w, h) in &self.recent_vdd_modes {
            let ew = w & !1;
            let eh = h & !1;
            if (640..=7680).contains(&ew)
                && (480..=4320).contains(&eh)
                && !deduped.contains(&(ew, eh))
            {
                deduped.push((ew, eh));
                if deduped.len() >= MAX_RECENT_VDD_MODES {
                    break;
                }
            }
        }
        self.recent_vdd_modes = deduped;
    }

    /// Record a virtual-display tile resolution in MRU order. Returns `true` if the cache changed.
    pub fn record_recent_vdd_mode(&mut self, w: u32, h: u32) -> bool {
        let ew = w & !1;
        let eh = h & !1;
        if !(640..=7680).contains(&ew) || !(480..=4320).contains(&eh) {
            return false;
        }
        if self.recent_vdd_modes.first().copied() == Some((ew, eh)) {
            return false;
        }
        self.recent_vdd_modes.retain(|m| m != &(ew, eh));
        self.recent_vdd_modes.insert(0, (ew, eh));
        self.recent_vdd_modes.truncate(MAX_RECENT_VDD_MODES);
        true
    }

    pub fn save(&self, path: &Path) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let Ok(bytes) = serde_json::to_vec_pretty(self) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &bytes).is_ok() {
            if std::fs::rename(&tmp, path).is_ok() {
                return;
            }
            let _ = std::fs::remove_file(&tmp);
        }
        let _ = std::fs::write(path, bytes);
    }
}

impl Default for HostSettings {
    fn default() -> Self {
        Self {
            target_device: String::new(),
            capture_backend: CaptureBackend::Wgc,
            codec: CodecChoice::Auto,
            bitrate_mbps: 30,
            target_fps: 0,
            hdr_p010: false,
            adaptive_bitrate: true,
            net_sim: NetSimPreset::Off,
            gpu_priority: true,
            solo_virtual_display: true,
            live_resize_virtual: true,
            freeze_on_fullscreen: true,
            enable_audio: true,
            mute_host_speakers: true,
            silent_audio_device_id: String::new(),
            auto_lock_on_disconnect: false,
            keep_awake_while_streaming: true,
            allow_clipboard: true,
            enable_gamepads: true,
            allow_client_mic: true,
            virtual_mic_device_id: String::new(),
            recent_vdd_modes: Vec::new(),
        }
    }
}

/// Decide whether a finished remote host session should lock the host workstation.
/// Never locks on local loopback tests, session takeovers, or local "Stop Hosting".
pub fn should_auto_lock_on_disconnect(
    enabled: bool,
    is_loopback: bool,
    taken_over: bool,
    host_stopping: bool,
) -> bool {
    enabled && !is_loopback && !taken_over && !host_stopping
}

/// How to handle an initial app/window launch right after the client session connects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InitialAppLaunch {
    /// Launch a pinned app inside the regular desktop stream.
    DesktopApp { app_id: String },
    /// Launch (or attach to) a pinned app inside a dedicated seamless 1:1 window.
    SeamlessApp { app_id: String, app_name: String },
    /// Attach directly to an already-open host window in a dedicated seamless 1:1 window.
    SeamlessWindow { hwnd: u64, title: String },
}

#[derive(Debug, Clone)]
pub struct ActivePairingUi {
    pub pin_display: String,
    pub pairing_code: String,
    pub expires_at_unix: u64,
    pub qr_size: usize,
    pub qr_modules: Vec<bool>,
}

#[derive(Debug, Clone)]
pub struct AuthPromptState {
    pub ticket: reach_net::ticket::ConnectionTicket,
    pub host_name: String,
    pub pairing_open: bool,
    pub message: String,
    pub prefilled_pin: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostOnlineState {
    Unknown,
    Checking,
    OnlineLan { ip: String },
    OnlineRemote { busy: bool },
    Offline,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum UpdateInstallState {
    #[default]
    Idle,
    Downloading {
        downloaded_bytes: u64,
        total_bytes: u64,
        label: String,
    },
    Verifying {
        label: String,
    },
    Applying {
        label: String,
    },
    Failed(String),
}

#[derive(Debug, Default, Clone)]
pub struct SharedState {
    pub status_badge: String,
    pub hosting: bool,
    pub host_ticket: Option<String>,
    pub host_peer: Option<String>,
    pub host_stats_line: String,
    pub host_audio_stats: String,
    pub host_resize_frozen: bool,
    pub host_fullscreen_app: Option<String>,

    pub device_id: String,
    pub device_name: String,
    pub trusted_peers: Vec<reach_net::trust::TrustedPeer>,
    pub trusted_hosts: Vec<reach_net::trust::TrustedPeer>,
    pub saved_hosts: Vec<reach_net::hosts::SavedHost>,
    pub host_online_status: std::collections::HashMap<String, HostOnlineState>,
    pub active_pairing: Option<ActivePairingUi>,
    pub auth_prompt: Option<AuthPromptState>,
    pub pairing_feedback: Option<(bool, String)>,

    pub custom_relay_url: String,
    pub relay_mode_label: String,
    pub host_path: crate::net_cfg::PathSummary,
    pub client_path: crate::net_cfg::PathSummary,

    pub streaming_client: bool,
    pub viewer_open: bool,
    pub client_status_line: String,
    pub remote_monitors: Vec<reach_proto::control::HostMonitorInfo>,
    pub remote_windows: Vec<reach_proto::control::HostWindowInfo>,
    pub remote_active_target: Option<reach_proto::control::CaptureTarget>,
    pub remote_pinned_apps: Vec<reach_proto::control::PinnedAppInfo>,
    pub client_ctrl_tx: Option<tokio::sync::mpsc::UnboundedSender<reach_proto::control::ClientMsg>>,

    pub file_mgr: Option<Arc<reach_files::FileTransferManager>>,
    pub host_file_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::net_cfg::OutboundFileRequest>>,
    pub client_file_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::net_cfg::OutboundFileRequest>>,

    pub busy_task: Option<String>,
    pub last_diag_summary: String,
    pub update_checking: bool,
    pub update_info: Option<reach_net::update::UpdateInfo>,
    pub update_status: String,
    pub update_install: UpdateInstallState,

    pub monitors: Vec<MonitorEntry>,
    pub vdd_installed: bool,
    pub vdd_pipe_ok: bool,
    pub vdd_needs_update: bool,
    pub is_elevated: bool,
    pub d3d11_presenter_status: String,
    #[allow(dead_code)]
    pub win_encoder_status: String,

    pub vigem_available: bool,
    pub vigem_status: String,
    pub host_gamepad_count: u8,

    pub virtual_mic_available: bool,
    pub virtual_mic_status: String,
    pub silent_audio_available: bool,
    pub silent_audio_status: String,
    pub audio_render_devices: Vec<AudioRenderDeviceEntry>,
    pub host_mic_stats: String,

    pub service_running: bool,
    pub service_status: String,
    pub service_ticket: Option<String>,

    #[allow(dead_code)]
    pub linux_diag_summary: String,
    #[allow(dead_code)]
    pub hyprland_status: String,
    #[allow(dead_code)]
    pub hyprland_virtual_output: Option<String>,
    pub host_settings: HostSettings,
    pub host_pinned_apps: Vec<reach_net::apps::PinnedApp>,
    pub ui_prefs: crate::prefs::UiPrefs,
}

impl SharedState {
    pub fn clear_remote_capture_sources(&mut self) {
        self.remote_monitors.clear();
        self.remote_windows.clear();
        self.remote_active_target = None;
        self.remote_pinned_apps.clear();
        self.client_ctrl_tx = None;
    }
}

pub type SharedHandle = Arc<Mutex<SharedState>>;

pub fn new_shared() -> SharedHandle {
    let device_id = crate::identity::device_endpoint_id(false);
    let device_name = crate::identity::device_name();
    let trusted_peers = reach_net::trust::TrustedPeerStore::load(
        crate::identity::trusted_peers_path(false),
    )
    .map(|s| s.peers().to_vec())
    .unwrap_or_default();
    let trusted_hosts =
        reach_net::trust::TrustedPeerStore::load(crate::identity::trusted_hosts_path())
            .map(|s| s.peers().to_vec())
            .unwrap_or_default();
    let mut saved_hosts =
        reach_net::hosts::SavedHostStore::load(crate::identity::saved_hosts_path())
            .map(|s| s.hosts().to_vec())
            .unwrap_or_default();
    for sh in &mut saved_hosts {
        if trusted_hosts.iter().any(|th| th.endpoint_id == sh.endpoint_id) {
            sh.paired = true;
        }
    }
    let (_mode, relay_mode_label, custom_relay_url) = crate::net_cfg::configured_relay_mode(false);
    let ui_prefs = crate::prefs::UiPrefs::load(&crate::identity::ui_prefs_path());
    let host_settings = HostSettings::load(&crate::identity::host_settings_path(false));
    let host_pinned_apps =
        reach_net::apps::PinnedAppStore::load_or_detect(crate::identity::pinned_apps_path(false))
            .map(|s| s.apps().to_vec())
            .unwrap_or_default();
    let inbox_dir = ui_prefs.effective_inbox_dir();

    Arc::new(Mutex::new(SharedState {
        status_badge: "Idle".to_string(),
        device_id,
        device_name,
        trusted_peers,
        trusted_hosts,
        saved_hosts,
        custom_relay_url,
        relay_mode_label,
        file_mgr: Some(Arc::new(reach_files::FileTransferManager::new(inbox_dir))),
        host_settings,
        host_pinned_apps,
        ui_prefs,
        ..Default::default()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_settings_defaults_roundtrip_and_sanitization() {
        let dir = std::env::temp_dir().join(format!("reach-host-settings-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("host_settings.json");

        assert_eq!(HostSettings::load(&path), HostSettings::default());

        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, "{}").unwrap();
        assert_eq!(HostSettings::load(&path), HostSettings::default());

        let mut custom = HostSettings {
            target_device: r"\\.\DISPLAY6".to_string(),
            capture_backend: CaptureBackend::Dda,
            codec: CodecChoice::Av1,
            bitrate_mbps: 85,
            target_fps: 30,
            hdr_p010: true,
            adaptive_bitrate: false,
            net_sim: NetSimPreset::StarlinkJitter,
            gpu_priority: false,
            solo_virtual_display: false,
            live_resize_virtual: false,
            freeze_on_fullscreen: false,
            enable_audio: false,
            mute_host_speakers: false,
            silent_audio_device_id: "steam-speakers-123".to_string(),
            auto_lock_on_disconnect: true,
            keep_awake_while_streaming: false,
            allow_clipboard: false,
            enable_gamepads: false,
            allow_client_mic: false,
            virtual_mic_device_id: "vb-cable-123".to_string(),
            recent_vdd_modes: vec![(1718, 1398), (1280, 720)],
        };
        custom.save(&path);

        let loaded = HostSettings::load(&path);
        assert_eq!(loaded.net_sim, NetSimPreset::Off);
        custom.net_sim = NetSimPreset::Off;
        assert_eq!(loaded, custom);

        std::fs::write(&path, r#"{"bitrate_mbps":45,"enable_audio":true}"#).unwrap();
        let legacy = HostSettings::load(&path);
        assert_eq!(legacy.bitrate_mbps, 45);
        assert!(legacy.mute_host_speakers);
        assert_eq!(legacy.silent_audio_device_id, "");
        assert!(!legacy.auto_lock_on_disconnect);

        std::fs::write(
            &path,
            r#"{"bitrate_mbps":999,"target_fps":75}"#,
        )
        .unwrap();
        let sanitized = HostSettings::load(&path);
        assert_eq!(sanitized.bitrate_mbps, 120);
        assert_eq!(sanitized.target_fps, 0);

        std::fs::write(&path, r#"{"bitrate_mbps":1}"#).unwrap();
        assert_eq!(HostSettings::load(&path).bitrate_mbps, 5);

        std::fs::write(&path, "not valid json").unwrap();
        assert_eq!(HostSettings::load(&path), HostSettings::default());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_lock_guard_blocks_loopback_takeover_and_local_stop() {
        assert!(should_auto_lock_on_disconnect(true, false, false, false));
        assert!(!should_auto_lock_on_disconnect(false, false, false, false));
        assert!(!should_auto_lock_on_disconnect(true, true, false, false));
        assert!(!should_auto_lock_on_disconnect(true, false, true, false));
        assert!(!should_auto_lock_on_disconnect(true, false, false, true));
        assert!(!should_auto_lock_on_disconnect(true, true, true, true));
    }

    #[test]
    fn recent_vdd_modes_mru_dedup_and_bounds() {
        let mut s = HostSettings::default();
        assert!(!s.record_recent_vdd_mode(100, 100)); // too small
        assert!(s.record_recent_vdd_mode(1719, 1399)); // even-aligned -> 1718x1398
        assert_eq!(s.recent_vdd_modes, vec![(1718, 1398)]);
        assert!(!s.record_recent_vdd_mode(1718, 1398)); // already MRU head
        assert!(s.record_recent_vdd_mode(2222, 2104));
        assert!(s.record_recent_vdd_mode(1718, 1398)); // moves back to front
        assert_eq!(s.recent_vdd_modes, vec![(1718, 1398), (2222, 2104)]);
        for i in 0..24u32 {
            s.record_recent_vdd_mode(1000 + i * 2, 800);
        }
        assert_eq!(s.recent_vdd_modes.len(), MAX_RECENT_VDD_MODES);
        s.recent_vdd_modes.push((100, 100));
        s.recent_vdd_modes.push((1000, 800));
        s.sanitize();
        assert!(s.recent_vdd_modes.len() <= MAX_RECENT_VDD_MODES);
        assert!(!s.recent_vdd_modes.contains(&(100, 100)));
    }

    #[test]
    fn keep_awake_defaults_true_for_legacy_json_and_roundtrips() {
        let dir = std::env::temp_dir().join(format!("reach-keepawake-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("host_settings.json");

        std::fs::write(&path, r#"{"bitrate_mbps":40}"#).unwrap();
        let legacy = HostSettings::load(&path);
        assert!(legacy.keep_awake_while_streaming);

        let mut custom = legacy;
        custom.keep_awake_while_streaming = false;
        custom.save(&path);
        assert!(!HostSettings::load(&path).keep_awake_while_streaming);

        custom.keep_awake_while_streaming = true;
        custom.save(&path);
        assert!(HostSettings::load(&path).keep_awake_while_streaming);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
