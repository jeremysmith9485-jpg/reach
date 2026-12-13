#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use reach_proto::control::Codec;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

#[derive(Debug, Clone)]
pub struct HostSettings {
    pub target_device: String,
    pub capture_backend: CaptureBackend,
    pub codec: CodecChoice,
    pub bitrate_mbps: u32,
    pub gpu_priority: bool,
    pub solo_virtual_display: bool,
    pub live_resize_virtual: bool,
    pub freeze_on_fullscreen: bool,
    pub enable_audio: bool,
}

impl Default for HostSettings {
    fn default() -> Self {
        Self {
            target_device: String::new(),
            capture_backend: CaptureBackend::Wgc,
            codec: CodecChoice::Auto,
            bitrate_mbps: 30,
            gpu_priority: true,
            solo_virtual_display: false,
            live_resize_virtual: true,
            freeze_on_fullscreen: true,
            enable_audio: true,
        }
    }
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

    pub streaming_client: bool,
    pub viewer_open: bool,
    pub client_status_line: String,

    pub busy_task: Option<String>,
    pub last_diag_summary: String,

    pub monitors: Vec<MonitorEntry>,
    pub vdd_installed: bool,
    pub vdd_pipe_ok: bool,
    pub is_elevated: bool,

    #[allow(dead_code)]
    pub linux_diag_summary: String,
    pub host_settings: HostSettings,
}

pub type SharedHandle = Arc<Mutex<SharedState>>;

pub fn new_shared() -> SharedHandle {
    Arc::new(Mutex::new(SharedState {
        status_badge: "Idle".to_string(),
        ..Default::default()
    }))
}
