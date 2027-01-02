//! Android shared Rust core exposed to Kotlin/Compose via UniFFI 0.33.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

mod aaudio;
mod host;
mod input;
mod sps_rewrite;

use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey, TransportAddr};
use reach_net::discovery::LanScanner;
use reach_net::fec::Reassembler;
use reach_net::hosts::{CodecPref, PerHostSettings, PresentationMode, SavedHost, SavedHostStore};
use reach_net::reconnect::{DisconnectKind, ReconnectBackoff};
use reach_net::relay::RelaySettingsStore;
use reach_net::ticket::ConnectionTicket;
use reach_net::trust::{short_id, PairingSession, PairingTicket, TrustedPeerStore};
use reach_net::wol;
use reach_proto::control::{
    encode_frame, CaptureTarget, ClientCaps, ClientMsg, Codec, ColorTransfer, DisplayRequest,
    FrameDecoder, HostMsg, MouseButton, MouseMode, MouseModePolicy,
};
use reach_proto::datagram::{self, DatagramKind};
use reach_proto::PROTOCOL_VERSION;

uniffi::setup_scaffolding!();

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum ReachCoreError {
    #[error("{reason}")]
    Failed { reason: String },
}

fn core_err(msg: impl Into<String>) -> ReachCoreError {
    ReachCoreError::Failed { reason: msg.into() }
}

impl From<anyhow::Error> for ReachCoreError {
    fn from(err: anyhow::Error) -> Self {
        core_err(format!("{err:#}"))
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct CoreInfo {
    pub endpoint_id: String,
    pub short_id: String,
    pub device_name: String,
    pub git_sha: String,
    pub version: String,
    pub relay_mode_label: String,
    pub custom_relay_url: String,
    pub saved_host_count: u32,
    pub trusted_host_count: u32,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct DiscoveredHostInfo {
    pub host_name: String,
    pub endpoint_id: String,
    pub short_id: String,
    pub source_ip: String,
    pub ticket_code: String,
    pub addr_count: u32,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct ParsedTicketInfo {
    pub kind: String,
    pub host_name: String,
    pub endpoint_id: String,
    pub short_id: String,
    pub has_relay: bool,
    pub pin: String,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct HostProbeInfo {
    pub host_name: String,
    pub endpoint_id: String,
    pub online: bool,
    pub path_badge: String,
    pub path_label: String,
    pub rtt_ms: f64,
    pub busy_with_peer: bool,
    pub paired: bool,
    pub relay_mode_label: String,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct PinnedAppRecord {
    pub id: String,
    pub name: String,
    pub category: String,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct SavedHostInfo {
    pub endpoint_id: String,
    pub short_id: String,
    pub name: String,
    pub ticket_code: String,
    pub paired: bool,
    pub last_connected_unix: u64,
    pub codec_pref: String,
    pub max_bitrate_mbps: u32,
    pub presentation_mode: String,
    pub audio_enabled: bool,
    pub live_resize: bool,
    pub target_fps: u32,
    pub display_scale_pct: u32,
    pub hdr_enabled: bool,
    pub wol_macs: Vec<String>,
    pub pinned_apps: Vec<PinnedAppRecord>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct PairOutcomeInfo {
    pub accepted: bool,
    pub host_name: String,
    pub endpoint_id: String,
    pub message: String,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct AndroidDisplayTarget {
    pub width: u32,
    pub height: u32,
    pub scale_permille: u32,
    pub refresh_mhz: u32,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct AndroidHostSnapshot {
    pub hosting: bool,
    pub status_message: String,
    pub ticket_code: String,
    pub active_peer_id: String,
    pub active_peer_name: String,
    pub pairing_open: bool,
    pub pairing_pin: String,
    pub pairing_code: String,
    pub pairing_expires_at_unix: u64,
    pub qr_size: u32,
    pub qr_modules: Vec<bool>,
    pub path_badge: String,
    pub path_label: String,
    pub rtt_ms: f64,
    pub stream_codec: String,
    pub stream_width: u32,
    pub stream_height: u32,
    pub fps: u32,
    pub mbps: f64,
    pub target_bitrate_mbps: f64,
    pub stats_line: String,
    pub last_error: String,
    pub input_backend: String,
    pub input_events_injected: u64,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct HostInputEvent {
    pub kind: String,
    pub x: f32,
    pub y: f32,
    pub button: String,
    pub hid_usage: u32,
    pub android_keycode: u32,
    pub down: bool,
    pub text: String,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct AndroidTrustedPeerInfo {
    pub endpoint_id: String,
    pub short_id: String,
    pub name: String,
    pub paired_at_unix: u64,
    pub last_seen_unix: u64,
    pub allow_input: bool,
    pub allow_files: bool,
    pub allow_clipboard: bool,
    pub allow_mic_gamepads: bool,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct HostEncoderControl {
    pub has_client: bool,
    pub negotiated_codec: String,
    pub target_bitrate_bps: u64,
    pub force_keyframe: bool,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct EncodedVideoFrame {
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub stream_gen: u32,
    pub frame_id: u32,
    pub capture_ts_us: u64,
    pub is_keyframe: bool,
    pub is_hdr_10bit: bool,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct HostMonitorRecord {
    pub id: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub is_primary: bool,
    pub is_virtual: bool,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct HostWindowRecord {
    pub hwnd: u64,
    pub title: String,
    pub app_name: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Default, uniffi::Record)]
pub struct CaptureSourcesSnapshot {
    pub monitors: Vec<HostMonitorRecord>,
    pub windows: Vec<HostWindowRecord>,
    pub active_kind: String,
    pub active_monitor_id: String,
    pub active_window_hwnd: u64,
    pub active_label: String,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct SessionSnapshot {
    pub state: String,
    pub host_name: String,
    pub endpoint_id: String,
    pub status_message: String,
    pub pairing_open: bool,
    pub path_badge: String,
    pub path_label: String,
    pub rtt_ms: f64,
    pub stream_codec: String,
    pub stream_width: u32,
    pub stream_height: u32,
    pub stream_refresh_hz: u32,
    pub target_fps: u32,
    pub display_scale_pct: u32,
    pub stream_bit_depth: u32,
    pub stream_hdr: bool,
    pub active_target_label: String,
    pub requested_width: u32,
    pub requested_height: u32,
    pub requested_scale_permille: u32,
    pub live_resize: bool,
    pub resize_frozen: bool,
    pub rx_fps: u32,
    pub fec_recovered: u64,
    pub fec_lost: u64,
    pub decoder_name: String,
    pub decode_fps: u32,
    pub decode_p50_ms: f64,
    pub decode_p99_ms: f64,
    pub audio_active: bool,
    pub audio_muted: bool,
    pub audio_mode: String,
    pub audio_buffer_ms: f64,
    pub audio_underruns: u64,
    pub host_mouse_mode: String,
    pub mouse_mode_policy: String,
    pub text_input_active: bool,
    pub text_input_focus_seq: u32,
    pub active_gamepads: u32,
    pub gamepad_backend: String,
    pub mic_enabled: bool,
    pub mic_active: bool,
    pub mic_status: String,
    pub mic_ptt_mode: bool,
    pub mic_ptt_held: bool,
    pub mic_level: f32,
    pub reconnect_attempt: u32,
    pub reconnect_remaining_secs: u32,
    pub host_allow_input: bool,
    pub host_allow_files: bool,
    pub host_allow_clipboard: bool,
    pub host_allow_mic_gamepads: bool,
    pub pinned_apps: Vec<PinnedAppRecord>,
    pub last_app_launch_msg: String,
    pub last_app_launch_seq: u32,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct GamepadRumbleEvent {
    pub pad_id: u32,
    pub large_motor: u32,
    pub small_motor: u32,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct CursorUpdateEvent {
    pub kind: String,
    pub cursor_id: u64,
    pub visible: bool,
    pub width: u32,
    pub height: u32,
    pub hotspot_x: u32,
    pub hotspot_y: u32,
    pub rgba: Vec<u8>,
}

impl Default for SessionSnapshot {
    fn default() -> Self {
        Self {
            state: "idle".into(),
            host_name: String::new(),
            endpoint_id: String::new(),
            status_message: "Idle".into(),
            pairing_open: false,
            path_badge: "OFFLINE".into(),
            path_label: String::new(),
            rtt_ms: 0.0,
            stream_codec: "--".into(),
            stream_width: 0,
            stream_height: 0,
            stream_refresh_hz: 0,
            target_fps: 0,
            display_scale_pct: 0,
            stream_bit_depth: 8,
            stream_hdr: false,
            active_target_label: String::new(),
            requested_width: 0,
            requested_height: 0,
            requested_scale_permille: 1000,
            live_resize: true,
            resize_frozen: false,
            rx_fps: 0,
            fec_recovered: 0,
            fec_lost: 0,
            decoder_name: String::new(),
            decode_fps: 0,
            decode_p50_ms: 0.0,
            decode_p99_ms: 0.0,
            audio_active: false,
            audio_muted: false,
            audio_mode: "Off".into(),
            audio_buffer_ms: 0.0,
            audio_underruns: 0,
            host_mouse_mode: "absolute".into(),
            mouse_mode_policy: "auto".into(),
            text_input_active: false,
            text_input_focus_seq: 0,
            active_gamepads: 0,
            gamepad_backend: String::new(),
            mic_enabled: false,
            mic_active: false,
            mic_status: String::new(),
            mic_ptt_mode: false,
            mic_ptt_held: false,
            mic_level: 0.0,
            reconnect_attempt: 0,
            reconnect_remaining_secs: 0,
            host_allow_input: true,
            host_allow_files: true,
            host_allow_clipboard: true,
            host_allow_mic_gamepads: true,
            pinned_apps: Vec::new(),
            last_app_launch_msg: String::new(),
            last_app_launch_seq: 0,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct ClipboardEventInfo {
    pub seq: u64,
    pub kind: String,
    pub text: String,
    pub width: u32,
    pub height: u32,
    pub png_bytes: Vec<u8>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct ClipboardStatusInfo {
    pub enabled: bool,
    pub last_direction: String,
    pub last_summary: String,
    pub synced_count: u64,
    pub remote_file_count: u32,
    pub remote_file_names: Vec<String>,
    pub lazy_pulls_completed: u64,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FileTransferInfo {
    pub transfer_id: u64,
    pub direction: String,
    pub file_name: String,
    pub total_bytes: u64,
    pub transferred_bytes: u64,
    pub resumed_bytes: u64,
    pub speed_bps: u64,
    pub status: String,
    pub error: String,
    pub saved_path: String,
    pub blake3_short: String,
}

impl From<reach_files::TransferSnapshot> for FileTransferInfo {
    fn from(s: reach_files::TransferSnapshot) -> Self {
        Self {
            transfer_id: s.transfer_id,
            direction: match s.direction {
                reach_files::TransferDirection::Send => "send".into(),
                reach_files::TransferDirection::Receive => "receive".into(),
            },
            file_name: s.file_name,
            total_bytes: s.total_bytes,
            transferred_bytes: s.transferred_bytes,
            resumed_bytes: s.resumed_bytes,
            speed_bps: s.speed_bps,
            status: match s.status {
                reach_files::TransferStatus::Hashing => "hashing".into(),
                reach_files::TransferStatus::InProgress => "in_progress".into(),
                reach_files::TransferStatus::Verifying => "verifying".into(),
                reach_files::TransferStatus::Completed => "completed".into(),
                reach_files::TransferStatus::Cancelled => "cancelled".into(),
                reach_files::TransferStatus::Failed => "failed".into(),
            },
            error: s.error.unwrap_or_default(),
            saved_path: s
                .saved_path
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            blake3_short: s.blake3_short,
        }
    }
}

struct CoreState {
    data_dir: PathBuf,
    device_name: String,
    secret_key: SecretKey,
    file_mgr: Arc<reach_files::FileTransferManager>,
}

struct VideoQueueInner {
    frames: VecDeque<EncodedVideoFrame>,
    last_gen: Option<u32>,
    stream_gen_offset: u32,
    last_enqueued_frame_id: Option<u32>,
    need_keyframe: bool,
    surface_active: bool,
    closed: bool,
}

struct VideoFrameQueue {
    inner: Mutex<VideoQueueInner>,
    cv: Condvar,
}

impl VideoFrameQueue {
    fn new() -> Self {
        Self {
            inner: Mutex::new(VideoQueueInner {
                frames: VecDeque::with_capacity(16),
                last_gen: None,
                stream_gen_offset: 0,
                last_enqueued_frame_id: None,
                need_keyframe: true,
                surface_active: true,
                closed: false,
            }),
            cv: Condvar::new(),
        }
    }

    fn set_surface_active(&self, active: bool) {
        if let Ok(mut g) = self.inner.lock() {
            g.surface_active = active;
            g.need_keyframe = true;
            if !active {
                g.frames.clear();
                g.last_enqueued_frame_id = None;
            }
            self.cv.notify_all();
        }
    }

    fn reset_for_reconnect(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.frames.clear();
            g.last_gen = None;
            g.last_enqueued_frame_id = None;
            g.need_keyframe = true;
            g.stream_gen_offset = g.stream_gen_offset.wrapping_add(1000);
        }
    }

    fn mark_need_keyframe(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.need_keyframe = true;
            g.last_enqueued_frame_id = None;
            g.frames.clear();
        }
    }

    fn needs_keyframe(&self) -> bool {
        self.inner
            .lock()
            .map(|g| g.need_keyframe && g.surface_active && !g.closed)
            .unwrap_or(false)
    }

    /// Push a reassembled frame onto the decode queue without ever corrupting the P-frame chain.
    /// Returns `true` when the caller should ask the host for a fresh keyframe.
    fn push(&self, mut frame: EncodedVideoFrame) -> bool {
        let Ok(mut g) = self.inner.lock() else {
            return false;
        };
        if g.closed || !g.surface_active {
            return false;
        }
        frame.stream_gen = frame.stream_gen.wrapping_add(g.stream_gen_offset);
        let gen_changed = g.last_gen.is_some_and(|prev| prev != frame.stream_gen);
        g.last_gen = Some(frame.stream_gen);
        if gen_changed {
            g.frames.clear();
            g.last_enqueued_frame_id = None;
            g.need_keyframe = !frame.is_keyframe;
        }
        if frame.is_keyframe {
            g.frames.clear();
            g.need_keyframe = false;
            g.last_enqueued_frame_id = Some(frame.frame_id);
            g.frames.push_back(frame);
            self.cv.notify_one();
            return false;
        }
        let contiguous = g
            .last_enqueued_frame_id
            .is_some_and(|prev| frame.frame_id == prev.wrapping_add(1));
        if g.need_keyframe || !contiguous || g.frames.len() >= 6 {
            g.need_keyframe = true;
            g.last_enqueued_frame_id = None;
            g.frames.clear();
            return true;
        }
        g.last_enqueued_frame_id = Some(frame.frame_id);
        g.frames.push_back(frame);
        self.cv.notify_one();
        false
    }

    fn poll(&self, timeout_ms: u32) -> Option<EncodedVideoFrame> {
        let mut g = self.inner.lock().ok()?;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(1, 2000) as u64);
        loop {
            if let Some(frame) = g.frames.pop_front() {
                return Some(frame);
            }
            if g.closed {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (guard, wait_res) = self.cv.wait_timeout(g, deadline - now).ok()?;
            g = guard;
            if let Some(frame) = g.frames.pop_front() {
                return Some(frame);
            }
            if g.closed || wait_res.timed_out() {
                return None;
            }
        }
    }

    fn close(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.closed = true;
            g.frames.clear();
            self.cv.notify_all();
        }
    }
}

struct ActiveSession {
    ctrl_tx: tokio::sync::mpsc::UnboundedSender<ClientMsg>,
    mic_tx: tokio::sync::mpsc::UnboundedSender<bool>,
    file_tx: tokio::sync::mpsc::UnboundedSender<(PathBuf, reach_files::FileTransferPurpose)>,
    clip_tx: tokio::sync::mpsc::UnboundedSender<(
        [u8; 32],
        Option<[u8; 32]>,
        reach_files::ClipboardPayload,
    )>,
    stop: Arc<AtomicBool>,
    snapshot: Arc<Mutex<SessionSnapshot>>,
    capture_sources: Arc<Mutex<CaptureSourcesSnapshot>>,
    endpoint_id: String,
    max_bitrate_mbps: u32,
    live_resize: Arc<AtomicBool>,
    target_fps: Arc<AtomicU32>,
    display_scale_pct: Arc<AtomicU32>,
    cursor_forwarding: Arc<AtomicBool>,
    hdr_enabled: bool,
    last_resize: Arc<Mutex<Option<DisplayRequest>>>,
    video_queue: Arc<VideoFrameQueue>,
    audio_muted: Arc<AtomicBool>,
    mic_enabled: Arc<AtomicBool>,
    mic_ptt_mode: Arc<AtomicBool>,
    mic_ptt_held: Arc<AtomicBool>,
    mic_transmitting: Arc<AtomicBool>,
    mic_level_permille: Arc<AtomicU32>,
    conn: Arc<Mutex<Option<iroh::endpoint::Connection>>>,
    input: Arc<Mutex<input::AndroidInputState>>,
    rumble_queue: Arc<Mutex<VecDeque<GamepadRumbleEvent>>>,
    cursor_updates: Arc<Mutex<VecDeque<CursorUpdateEvent>>>,
    connected_pads: Arc<Mutex<[Option<String>; 4]>>,
}

static CORE_STATE: OnceLock<Mutex<CoreState>> = OnceLock::new();
static TOKIO_RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
static ACTIVE_SESSION: OnceLock<Mutex<Option<ActiveSession>>> = OnceLock::new();

fn session_slot() -> &'static Mutex<Option<ActiveSession>> {
    ACTIVE_SESSION.get_or_init(|| Mutex::new(None))
}

fn runtime() -> Result<&'static tokio::runtime::Runtime, ReachCoreError> {
    if let Some(rt) = TOKIO_RT.get() {
        return Ok(rt);
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("reach-android-rt")
        .build()
        .map_err(|e| core_err(format!("failed to build tokio runtime: {e}")))?;
    let _ = TOKIO_RT.set(rt);
    TOKIO_RT
        .get()
        .ok_or_else(|| core_err("tokio runtime unavailable"))
}

fn with_core_state<T>(f: impl FnOnce(&CoreState) -> Result<T, ReachCoreError>) -> Result<T, ReachCoreError> {
    let lock = CORE_STATE
        .get()
        .ok_or_else(|| core_err("init_android_core must be called first"))?;
    let guard = lock.lock().map_err(|_| core_err("core state lock poisoned"))?;
    f(&guard)
}

fn load_or_create_secret_key(path: &Path) -> SecretKey {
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

fn relay_mode_from_dir(data_dir: &Path) -> (RelayMode, String, String) {
    let custom = RelaySettingsStore::load(data_dir.join("relay.json"))
        .ok()
        .and_then(|s| s.settings().custom_relay_url.clone())
        .unwrap_or_default();
    if !custom.is_empty() {
        if let Ok(url) = custom.parse::<RelayUrl>() {
            let s = url.to_string();
            return (RelayMode::custom([url]), format!("Custom ({s})"), s);
        }
    }
    (RelayMode::Default, "n0 Public Relays (Auto)".into(), String::new())
}

fn decode_ticket_inner(raw: &str) -> Result<(ConnectionTicket, String, bool), ReachCoreError> {
    let trimmed = raw.trim();
    if trimmed.starts_with("reachpair1:") {
        let pt = PairingTicket::decode(trimmed)?;
        return Ok((pt.ticket, pt.pin, true));
    }
    let t = ConnectionTicket::decode(trimmed)?;
    Ok((t, String::new(), false))
}

fn endpoint_addr_from_ticket(ticket: &ConnectionTicket) -> anyhow::Result<EndpointAddr> {
    let id: EndpointId = ticket.endpoint_id.parse()?;
    let mut t_addrs: Vec<TransportAddr> =
        ticket.addrs.iter().copied().map(TransportAddr::Ip).collect();
    if let Some(r) = ticket.relay_url.as_deref().and_then(|s| s.parse::<RelayUrl>().ok()) {
        t_addrs.push(TransportAddr::Relay(r));
    }
    Ok(if t_addrs.is_empty() {
        EndpointAddr::from(id)
    } else {
        EndpointAddr::from_parts(id, t_addrs)
    })
}

fn codec_pref_to_str(c: CodecPref) -> &'static str {
    match c {
        CodecPref::Auto => "auto",
        CodecPref::Av1 => "av1",
        CodecPref::Hevc => "hevc",
        CodecPref::H264 => "h264",
    }
}

fn str_to_codec_pref(s: &str) -> CodecPref {
    match s.trim().to_ascii_lowercase().as_str() {
        "av1" => CodecPref::Av1,
        "hevc" | "h265" => CodecPref::Hevc,
        "h264" => CodecPref::H264,
        _ => CodecPref::Auto,
    }
}

fn presentation_to_str(p: PresentationMode) -> &'static str {
    match p {
        PresentationMode::LowestLatency => "low_lat",
        PresentationMode::Smooth => "smooth",
    }
}

fn str_to_presentation(s: &str) -> PresentationMode {
    match s.trim().to_ascii_lowercase().as_str() {
        "smooth" => PresentationMode::Smooth,
        _ => PresentationMode::LowestLatency,
    }
}

fn saved_host_to_info(h: &SavedHost) -> SavedHostInfo {
    let ticket_code = h.last_ticket.encode().unwrap_or_default();
    SavedHostInfo {
        short_id: short_id(&h.endpoint_id),
        endpoint_id: h.endpoint_id.clone(),
        name: h.name.clone(),
        ticket_code,
        paired: h.paired,
        last_connected_unix: h.last_connected_unix,
        codec_pref: codec_pref_to_str(h.settings.codec).into(),
        max_bitrate_mbps: h.settings.max_bitrate_mbps,
        presentation_mode: presentation_to_str(h.settings.presentation).into(),
        audio_enabled: h.settings.audio_enabled,
        live_resize: h.settings.live_resize,
        target_fps: h.settings.target_fps,
        display_scale_pct: h.settings.display_scale_pct as u32,
        hdr_enabled: h.settings.hdr_enabled,
        wol_macs: h.wol_macs.clone(),
        pinned_apps: h
            .pinned_apps
            .iter()
            .map(|a| PinnedAppRecord {
                id: a.id.clone(),
                name: a.name.clone(),
                category: a.category.clone(),
            })
            .collect(),
    }
}

fn build_core_info(state: &CoreState) -> CoreInfo {
    let endpoint_id = state.secret_key.public().to_string();
    let short = short_id(&endpoint_id);
    let (_mode, relay_mode_label, custom_relay_url) = relay_mode_from_dir(&state.data_dir);
    let saved_host_count = SavedHostStore::load(state.data_dir.join("saved_hosts.json"))
        .map(|s| s.hosts().len() as u32)
        .unwrap_or(0);
    let trusted_host_count = TrustedPeerStore::load(state.data_dir.join("trusted_hosts.json"))
        .map(|s| s.peers().len() as u32)
        .unwrap_or(0);

    reach_log::set_section(
        "Device Identity & Trust",
        format!(
            "Device: {} ({short}) | Paired Hosts: {trusted_host_count} | Saved Hosts: {saved_host_count} | Relay: {relay_mode_label}",
            state.device_name
        ),
    );

    CoreInfo {
        endpoint_id,
        short_id: short,
        device_name: state.device_name.clone(),
        git_sha: reach_log::git_sha().to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        relay_mode_label,
        custom_relay_url,
        saved_host_count,
        trusted_host_count,
    }
}

#[uniffi::export]
pub fn init_android_core(
    data_dir: String,
    device_name: String,
) -> Result<CoreInfo, ReachCoreError> {
    let trimmed_dir = data_dir.trim();
    if trimmed_dir.is_empty() {
        return Err(core_err("data_dir cannot be empty"));
    }
    let dir = PathBuf::from(trimmed_dir);
    let _ = std::fs::create_dir_all(&dir);
    reach_log::init_in_dir("reach-android", dir.join("logs"));

    let clean_name = if device_name.trim().is_empty() {
        "Android-Device".to_string()
    } else {
        device_name.trim().to_string()
    };

    if let Some(existing) = CORE_STATE.get() {
        let mut guard = existing.lock().map_err(|_| core_err("core state lock poisoned"))?;
        if guard.data_dir != dir {
            guard.data_dir = dir.clone();
            guard.secret_key = load_or_create_secret_key(&dir.join("secret.key"));
            guard.file_mgr = Arc::new(reach_files::FileTransferManager::new(dir.join("inbox")));
        }
        guard.device_name = clean_name;
        return Ok(build_core_info(&guard));
    }

    let secret_key = load_or_create_secret_key(&dir.join("secret.key"));
    let file_mgr = Arc::new(reach_files::FileTransferManager::new(dir.join("inbox")));
    let state = CoreState {
        data_dir: dir,
        device_name: clean_name,
        secret_key,
        file_mgr,
    };
    let info = build_core_info(&state);
    let _ = CORE_STATE.set(Mutex::new(state));
    tracing::info!(
        "initialized Android Rust core for {} ({})",
        info.device_name,
        info.short_id
    );
    Ok(info)
}

#[uniffi::export]
pub fn set_diagnostic_section(title: String, body: String) {
    reach_log::set_section(title, body);
}

#[uniffi::export]
pub fn log_info(message: String) {
    tracing::info!("{message}");
}

#[uniffi::export]
pub fn build_diagnostic_report() -> String {
    reach_log::build_full_report()
}

#[uniffi::export]
pub fn recent_log_lines(max_lines: u32) -> Vec<String> {
    reach_log::recent_lines(max_lines as usize)
}

#[uniffi::export]
pub fn get_relay_url() -> String {
    with_core_state(|s| Ok(relay_mode_from_dir(&s.data_dir).2)).unwrap_or_default()
}

#[uniffi::export]
pub fn set_relay_url(raw_url: String) -> Result<String, ReachCoreError> {
    with_core_state(|guard| {
        let mut store = RelaySettingsStore::load(guard.data_dir.join("relay.json"))?;
        let arg = (!raw_url.trim().is_empty()).then_some(raw_url.as_str());
        let saved = store.set_custom_url(arg)?;
        let _ = build_core_info(guard);
        Ok(saved.unwrap_or_default())
    })
}

#[uniffi::export]
pub fn parse_ticket_code(raw: String) -> Result<ParsedTicketInfo, ReachCoreError> {
    let (t, pin, is_pair) = decode_ticket_inner(&raw)?;
    Ok(ParsedTicketInfo {
        kind: if is_pair { "pair".into() } else { "connect".into() },
        host_name: t.host_name,
        short_id: short_id(&t.endpoint_id),
        endpoint_id: t.endpoint_id,
        has_relay: t.relay_url.is_some(),
        pin,
    })
}

#[uniffi::export]
pub fn compute_android_display_target(
    width_px: u32,
    height_px: u32,
    density_dpi: u32,
    refresh_hz: f32,
) -> AndroidDisplayTarget {
    let width = (width_px & !1).clamp(640, 7680);
    let height = (height_px & !1).clamp(480, 4320);
    let raw_permille = (density_dpi.max(120) as f32 / 160.0) * 1000.0;
    let snapped_steps = ((raw_permille / 250.0).round() as u32).clamp(4, 12);
    let scale_permille = snapped_steps * 250;
    let refresh_mhz = (refresh_hz.clamp(30.0, 144.0) * 1000.0).round() as u32;
    AndroidDisplayTarget { width, height, scale_permille, refresh_mhz }
}

#[uniffi::export]
pub fn list_saved_hosts() -> Vec<SavedHostInfo> {
    with_core_state(|state| {
        let store = SavedHostStore::load(state.data_dir.join("saved_hosts.json"))?;
        let mut list: Vec<SavedHost> = store.hosts().to_vec();
        list.sort_by(|a, b| {
            b.last_connected_unix
                .cmp(&a.last_connected_unix)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(list.iter().map(saved_host_to_info).collect())
    })
    .unwrap_or_default()
}

#[uniffi::export]
pub fn save_host_from_ticket(ticket_code: String) -> Result<SavedHostInfo, ReachCoreError> {
    let (ticket, _pin, _is_pair) = decode_ticket_inner(&ticket_code)?;
    with_core_state(|state| {
        let mut store = SavedHostStore::load(state.data_dir.join("saved_hosts.json"))?;
        let trusted = TrustedPeerStore::load(state.data_dir.join("trusted_hosts.json"))
            .map(|t| t.is_trusted(&ticket.endpoint_id))
            .unwrap_or(false);
        let entry = store.upsert_from_ticket(ticket, trusted)?;
        let _ = build_core_info(state);
        Ok(saved_host_to_info(&entry))
    })
}

#[uniffi::export]
pub fn update_host_settings(
    endpoint_id: String,
    codec_pref: String,
    max_bitrate_mbps: u32,
    presentation_mode: String,
    audio_enabled: bool,
    live_resize: bool,
    target_fps: u32,
    display_scale_pct: u32,
    hdr_enabled: bool,
) -> Result<SavedHostInfo, ReachCoreError> {
    with_core_state(|state| {
        let mut store = SavedHostStore::load(state.data_dir.join("saved_hosts.json"))?;
        let existing_settings = store.get(&endpoint_id).map(|h| h.settings.clone());
        let allow_files = existing_settings.as_ref().map(|s| s.allow_files).unwrap_or(true);
        let allow_clipboard = existing_settings
            .as_ref()
            .map(|s| s.allow_clipboard)
            .unwrap_or(true);
        let settings = PerHostSettings {
            codec: str_to_codec_pref(&codec_pref),
            max_bitrate_mbps: max_bitrate_mbps.clamp(5, 120),
            presentation: str_to_presentation(&presentation_mode),
            audio_enabled,
            live_resize,
            target_fps: target_fps.min(144),
            display_scale_pct: PerHostSettings::normalize_display_scale_pct(
                display_scale_pct.min(u16::MAX as u32) as u16,
            ),
            hdr_enabled,
            allow_files,
            allow_clipboard,
        };
        if !store.update_settings(&endpoint_id, settings)? {
            return Err(core_err(format!("saved host {} not found", short_id(&endpoint_id))));
        }
        let updated = store
            .get(&endpoint_id)
            .ok_or_else(|| core_err("saved host vanished after update"))?;
        Ok(saved_host_to_info(updated))
    })
}

#[uniffi::export]
pub fn remove_saved_host(endpoint_id: String) -> Result<bool, ReachCoreError> {
    with_core_state(|state| {
        let mut saved = SavedHostStore::load(state.data_dir.join("saved_hosts.json"))?;
        let removed_saved = saved.remove(&endpoint_id)?;
        if let Ok(mut trusted) = TrustedPeerStore::load(state.data_dir.join("trusted_hosts.json")) {
            let _ = trusted.revoke(&endpoint_id);
        }
        let _ = build_core_info(state);
        Ok(removed_saved)
    })
}

#[uniffi::export]
pub fn wake_saved_host(endpoint_id: String) -> Result<u32, ReachCoreError> {
    let (macs, addrs, host_name) = with_core_state(|state| {
        let store = SavedHostStore::load(state.data_dir.join("saved_hosts.json"))?;
        let host = store
            .get(&endpoint_id)
            .ok_or_else(|| core_err(format!("saved host {} not found", short_id(&endpoint_id))))?;
        Ok((
            host.wol_macs.clone(),
            host.last_ticket.addrs.clone(),
            host.name.clone(),
        ))
    })?;
    let sent = wol::send_wol_magic_packets(&macs, &addrs)?;
    tracing::info!("Sent {sent} Wake-on-LAN magic packet(s) to {host_name}");
    Ok(sent as u32)
}

#[uniffi::export]
pub fn set_host_wol_macs(
    endpoint_id: String,
    mac_csv: String,
) -> Result<SavedHostInfo, ReachCoreError> {
    with_core_state(|state| {
        let mut store = SavedHostStore::load(state.data_dir.join("saved_hosts.json"))?;
        let trimmed = mac_csv.trim();
        let parsed = wol::parse_mac_csv(trimmed);
        if !trimmed.is_empty() && parsed.is_empty() {
            return Err(core_err("Invalid MAC address (use AA:BB:CC:DD:EE:FF)"));
        }
        if store.get(&endpoint_id).is_none() {
            return Err(core_err(format!(
                "saved host {} not found",
                short_id(&endpoint_id)
            )));
        }
        let _ = store.update_wol_macs(&endpoint_id, parsed)?;
        let updated = store
            .get(&endpoint_id)
            .ok_or_else(|| core_err("saved host vanished after update"))?;
        Ok(saved_host_to_info(updated))
    })
}

#[uniffi::export]
pub fn pair_with_host(
    ticket_code: String,
    pin: String,
) -> Result<PairOutcomeInfo, ReachCoreError> {
    let (ticket, embedded_pin, _is_pair) = decode_ticket_inner(&ticket_code)?;
    let chosen_pin = if pin.trim().is_empty() {
        PairingSession::normalize_pin(&embedded_pin)
    } else {
        PairingSession::normalize_pin(&pin)
    };
    if chosen_pin.is_empty() {
        return Err(core_err("enter the 6-digit pairing PIN from the host (or scan QR)"));
    }

    let (data_dir, device_name, secret_key, relay_mode) = with_core_state(|state| {
        let (rm, _, _) = relay_mode_from_dir(&state.data_dir);
        Ok((
            state.data_dir.clone(),
            state.device_name.clone(),
            state.secret_key.clone(),
            rm,
        ))
    })?;

    let host_id = ticket.endpoint_id.clone();
    let fallback_name = ticket.host_name.clone();
    let ticket_for_connect = ticket.clone();
    let dev_name_for_msg = device_name.clone();
    let pin_for_msg = chosen_pin.clone();

    let rt = runtime()?;
    let (accepted, reply_host, message) = rt.block_on(async move {
        tokio::time::timeout(Duration::from_secs(16), async move {
            let ep = Endpoint::builder(presets::N0)
                .relay_mode(relay_mode)
                .secret_key(secret_key)
                .alpns(vec![reach_proto::ALPN.to_vec()])
                .bind()
                .await?;
            let _ = tokio::time::timeout(Duration::from_secs(3), ep.online()).await;

            let target = endpoint_addr_from_ticket(&ticket_for_connect)?;
            let conn = ep.connect(target, reach_proto::ALPN).await?;
            let (mut send_stream, mut recv_stream) = conn.open_bi().await?;
            let mut wire = Vec::new();
            encode_frame(
                &ClientMsg::PairRequest {
                    pin: pin_for_msg,
                    device_name: dev_name_for_msg,
                },
                &mut wire,
            )?;
            send_stream.write_all(&wire).await?;
            let _ = send_stream.finish();

            let mut dec = FrameDecoder::new();
            let mut buf = [0u8; 4096];
            loop {
                let Some(n) = recv_stream.read(&mut buf).await? else {
                    anyhow::bail!("host closed stream before PairResult");
                };
                dec.push(&buf[..n]);
                if let Some(msg) = dec.next::<HostMsg>()? {
                    ep.close().await;
                    match msg {
                        HostMsg::PairResult { accepted, host_name, message } => {
                            return Ok::<(bool, String, String), anyhow::Error>((
                                accepted, host_name, message,
                            ));
                        }
                        HostMsg::Error { message } => {
                            return Ok((false, fallback_name, message));
                        }
                        other => anyhow::bail!("unexpected response to PairRequest: {other:?}"),
                    }
                }
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("pairing timed out"))?
    })?;

    if accepted {
        if let Ok(mut trust) = TrustedPeerStore::load(data_dir.join("trusted_hosts.json")) {
            let _ = trust.trust_peer(host_id.clone(), reply_host.clone());
        }
        if let Ok(mut saved) = SavedHostStore::load(data_dir.join("saved_hosts.json")) {
            let _ = saved.upsert_from_ticket(ticket, true);
        }
        let _ = with_core_state(|s| Ok(build_core_info(s)));
        tracing::info!("Android paired successfully with {} ({})", reply_host, short_id(&host_id));
    } else {
        tracing::warn!("Android pairing rejected by {}: {}", reply_host, message);
    }

    Ok(PairOutcomeInfo {
        accepted,
        host_name: reply_host,
        endpoint_id: host_id,
        message,
    })
}

#[uniffi::export]
pub fn discover_lan_hosts(timeout_ms: u32) -> Vec<DiscoveredHostInfo> {
    let wait = Duration::from_millis((timeout_ms as u64).clamp(300, 6000));
    let scanner = LanScanner::start();
    if let Some(err) = scanner.bind_error() {
        tracing::warn!("LAN discovery bind error: {err}");
    }
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut list: Vec<DiscoveredHostInfo> = scanner
        .discovered_hosts()
        .into_iter()
        .filter_map(|d| {
            let code = d.ticket.encode().ok()?;
            Some(DiscoveredHostInfo {
                host_name: d.ticket.host_name,
                short_id: short_id(&d.ticket.endpoint_id),
                endpoint_id: d.ticket.endpoint_id,
                source_ip: d.source_ip.ip().to_string(),
                ticket_code: code,
                addr_count: d.ticket.addrs.len() as u32,
            })
        })
        .collect();
    list.sort_by(|a, b| a.host_name.cmp(&b.host_name));
    tracing::info!("Android LAN scan found {} host(s) in {}ms", list.len(), wait.as_millis());
    reach_log::set_section(
        "Android LAN Discovery",
        if list.is_empty() {
            format!("Scanned {} ms: 0 Reach hosts found on local subnet", wait.as_millis())
        } else {
            list.iter()
                .map(|h| format!("{} ({}) via {}", h.host_name, h.short_id, h.source_ip))
                .collect::<Vec<_>>()
                .join("\n")
        },
    );
    list
}

#[uniffi::export]
pub fn probe_host_status(
    ticket_code: String,
    timeout_ms: u32,
) -> Result<HostProbeInfo, ReachCoreError> {
    let (ticket, _pin, _is_pair) = decode_ticket_inner(&ticket_code)?;

    let (secret_key, relay_mode, relay_mode_label) = if let Some(lock) = CORE_STATE.get() {
        let guard = lock.lock().map_err(|_| core_err("core state lock poisoned"))?;
        let (rm, rl, _) = relay_mode_from_dir(&guard.data_dir);
        (guard.secret_key.clone(), rm, rl)
    } else {
        (SecretKey::generate(), RelayMode::Default, "n0 Public Relays (Auto)".into())
    };

    let rt = runtime()?;
    let wait = Duration::from_millis((timeout_ms as u64).clamp(1500, 12000));
    let res = rt.block_on(async move {
        tokio::time::timeout(wait, async move {
            let ep = Endpoint::builder(presets::N0)
                .relay_mode(relay_mode)
                .secret_key(secret_key)
                .alpns(vec![reach_proto::ALPN.to_vec()])
                .bind()
                .await?;
            let _ = tokio::time::timeout(Duration::from_secs(3), ep.online()).await;

            let target = endpoint_addr_from_ticket(&ticket)?;
            let conn = ep.connect(target, reach_proto::ALPN).await?;
            let (mut send_stream, mut recv_stream) = conn.open_bi().await?;
            let mut wire = Vec::new();
            encode_frame(&ClientMsg::StatusProbe, &mut wire)?;
            encode_frame(&ClientMsg::Goodbye, &mut wire)?;
            send_stream.write_all(&wire).await?;

            let (path_badge, path_label, rtt_ms) = summarize_conn_path(&conn);
            let mut dec = FrameDecoder::new();
            let mut buf = [0u8; 2048];
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                match tokio::time::timeout(Duration::from_millis(500), recv_stream.read(&mut buf))
                    .await
                {
                    Ok(Ok(Some(n))) => {
                        dec.push(&buf[..n]);
                        while let Ok(Some(msg)) = dec.next::<HostMsg>() {
                            if let HostMsg::StatusReply {
                                host_name,
                                busy_with_peer,
                                paired,
                            } = msg
                            {
                                ep.close().await;
                                return Ok::<HostProbeInfo, anyhow::Error>(HostProbeInfo {
                                    host_name,
                                    endpoint_id: ticket.endpoint_id,
                                    online: true,
                                    path_badge,
                                    path_label,
                                    rtt_ms,
                                    busy_with_peer,
                                    paired,
                                    relay_mode_label,
                                });
                            }
                        }
                    }
                    _ => break,
                }
            }
            ep.close().await;
            anyhow::bail!(
                "connected to {} ({}) but did not receive StatusReply (proto v{PROTOCOL_VERSION})",
                ticket.host_name,
                short_id(&ticket.endpoint_id)
            )
        })
        .await
        .map_err(|_| anyhow::anyhow!("probe timed out after {} ms", wait.as_millis()))?
    })?;

    reach_log::set_section(
        "Android Host Probe",
        format!(
            "Host: {} ({}) | Path: {} ({}) | Paired: {} | Busy: {} | Relay: {}",
            res.host_name,
            short_id(&res.endpoint_id),
            res.path_badge,
            res.path_label,
            res.paired,
            res.busy_with_peer,
            res.relay_mode_label
        ),
    );
    Ok(res)
}

fn build_initial_display_request(
    live_resize: bool,
    target: &AndroidDisplayTarget,
    display_scale_pct: u16,
    init_scale_permille: u16,
    init_refresh_mhz: u32,
) -> DisplayRequest {
    if live_resize {
        DisplayRequest {
            width: target.width,
            height: target.height,
            scale_permille: init_scale_permille,
            refresh_mhz: init_refresh_mhz,
        }
    } else {
        let scale_permille = if display_scale_pct > 0 {
            PerHostSettings::normalize_display_scale_pct(display_scale_pct) * 10
        } else {
            0
        };
        DisplayRequest {
            width: 0,
            height: 0,
            scale_permille,
            refresh_mhz: init_refresh_mhz,
        }
    }
}

#[uniffi::export]
pub fn start_session(
    ticket_code: String,
    width_px: u32,
    height_px: u32,
    density_dpi: u32,
    refresh_hz: f32,
    supported_codecs: Vec<String>,
    cursor_forwarding: bool,
    initial_launch_app: String,
) -> Result<SessionSnapshot, ReachCoreError> {
    stop_session();

    let (ticket, _pin, _is_pair) = decode_ticket_inner(&ticket_code)?;
    let (data_dir, secret_key, relay_mode, file_mgr) = with_core_state(|state| {
        let (rm, _, _) = relay_mode_from_dir(&state.data_dir);
        Ok((
            state.data_dir.clone(),
            state.secret_key.clone(),
            rm,
            state.file_mgr.clone(),
        ))
    })?;

    let settings = SavedHostStore::load(data_dir.join("saved_hosts.json"))
        .ok()
        .and_then(|s| s.get(&ticket.endpoint_id).map(|h| h.settings.clone()))
        .unwrap_or_default();

    let mut parsed_codecs = Vec::new();
    for c in supported_codecs {
        match c.trim().to_ascii_lowercase().as_str() {
            "av1" if !parsed_codecs.contains(&Codec::Av1) => parsed_codecs.push(Codec::Av1),
            "hevc" | "h265" if !parsed_codecs.contains(&Codec::Hevc) => {
                parsed_codecs.push(Codec::Hevc)
            }
            "h264" if !parsed_codecs.contains(&Codec::H264) => parsed_codecs.push(Codec::H264),
            _ => {}
        }
    }
    if !parsed_codecs.contains(&Codec::H264) {
        parsed_codecs.push(Codec::H264);
    }
    let advertised_codecs = settings.codec.apply_to_supported(&parsed_codecs);

    let target = compute_android_display_target(width_px, height_px, density_dpi, refresh_hz);
    let init_scale_permille = settings.resolve_scale_permille(target.scale_permille as u16);
    let init_refresh_mhz = if settings.target_fps > 0 {
        (settings.target_fps * 1000).clamp(15_000, 144_000)
    } else {
        target.refresh_mhz
    };
    let init_display = build_initial_display_request(
        settings.live_resize,
        &target,
        settings.display_scale_pct,
        init_scale_permille,
        init_refresh_mhz,
    );

    let initial_snap = SessionSnapshot {
        state: "connecting".into(),
        host_name: ticket.host_name.clone(),
        endpoint_id: ticket.endpoint_id.clone(),
        status_message: format!("Connecting to {}...", ticket.host_name),
        requested_width: if settings.live_resize { target.width } else { 0 },
        requested_height: if settings.live_resize { target.height } else { 0 },
        requested_scale_permille: init_display.scale_permille as u32,
        live_resize: settings.live_resize,
        target_fps: settings.target_fps,
        display_scale_pct: settings.display_scale_pct as u32,
        ..SessionSnapshot::default()
    };

    let snapshot = Arc::new(Mutex::new(initial_snap.clone()));
    let capture_sources = Arc::new(Mutex::new(CaptureSourcesSnapshot::default()));
    let stop = Arc::new(AtomicBool::new(false));
    let last_resize = Arc::new(Mutex::new(settings.live_resize.then_some(init_display)));
    let live_resize_atomic = Arc::new(AtomicBool::new(settings.live_resize));
    let target_fps_atomic = Arc::new(AtomicU32::new(settings.target_fps));
    let display_scale_atomic = Arc::new(AtomicU32::new(settings.display_scale_pct as u32));
    let cursor_forwarding_atomic = Arc::new(AtomicBool::new(cursor_forwarding));
    let video_queue = Arc::new(VideoFrameQueue::new());
    let audio_muted = Arc::new(AtomicBool::new(false));
    let mic_enabled_atomic = Arc::new(AtomicBool::new(false));
    let mic_ptt_mode_atomic = Arc::new(AtomicBool::new(false));
    let mic_ptt_held_atomic = Arc::new(AtomicBool::new(false));
    let mic_transmitting_atomic = Arc::new(AtomicBool::new(false));
    let mic_level_permille = Arc::new(AtomicU32::new(0));
    let conn_slot = Arc::new(Mutex::new(None));
    let input_state = Arc::new(Mutex::new(input::AndroidInputState::new()));
    let rumble_queue = Arc::new(Mutex::new(VecDeque::with_capacity(32)));
    let cursor_updates = Arc::new(Mutex::new(VecDeque::with_capacity(32)));
    let connected_pads = Arc::new(Mutex::new([const { None }; 4]));
    let (ctrl_tx, mut ctrl_rx) = tokio::sync::mpsc::unbounded_channel::<ClientMsg>();
    let (mic_tx, mut mic_rx) = tokio::sync::mpsc::unbounded_channel::<bool>();
    let (file_tx, mut file_rx) =
        tokio::sync::mpsc::unbounded_channel::<(PathBuf, reach_files::FileTransferPurpose)>();
    let (clip_tx, mut clip_rx) = tokio::sync::mpsc::unbounded_channel::<(
        [u8; 32],
        Option<[u8; 32]>,
        reach_files::ClipboardPayload,
    )>();

    {
        let mut slot = session_slot()
            .lock()
            .map_err(|_| core_err("session slot lock poisoned"))?;
        *slot = Some(ActiveSession {
            ctrl_tx: ctrl_tx.clone(),
            mic_tx,
            file_tx,
            clip_tx,
            stop: stop.clone(),
            snapshot: snapshot.clone(),
            capture_sources: capture_sources.clone(),
            endpoint_id: ticket.endpoint_id.clone(),
            max_bitrate_mbps: settings.max_bitrate_mbps,
            live_resize: live_resize_atomic.clone(),
            target_fps: target_fps_atomic.clone(),
            display_scale_pct: display_scale_atomic.clone(),
            cursor_forwarding: cursor_forwarding_atomic.clone(),
            hdr_enabled: settings.hdr_enabled,
            last_resize: last_resize.clone(),
            video_queue: video_queue.clone(),
            audio_muted: audio_muted.clone(),
            mic_enabled: mic_enabled_atomic.clone(),
            mic_ptt_mode: mic_ptt_mode_atomic.clone(),
            mic_ptt_held: mic_ptt_held_atomic.clone(),
            mic_transmitting: mic_transmitting_atomic.clone(),
            mic_level_permille: mic_level_permille.clone(),
            conn: conn_slot.clone(),
            input: input_state,
            rumble_queue: rumble_queue.clone(),
            cursor_updates: cursor_updates.clone(),
            connected_pads: connected_pads.clone(),
        });
    }

    let rt = runtime()?;
    let snap_bg = snapshot.clone();
    let cs_bg = capture_sources.clone();
    let stop_bg = stop.clone();
    let ctrl_bg = ctrl_tx.clone();
    let vq_bg = video_queue.clone();
    let am_bg = audio_muted.clone();
    let mic_tx_bg = mic_transmitting_atomic;
    let mic_lvl_bg = mic_level_permille;
    let rq_bg = rumble_queue;
    let cu_bg = cursor_updates;
    let pads_bg = connected_pads;
    let conn_bg = conn_slot;
    let initial_launch_opt = (!initial_launch_app.trim().is_empty())
        .then(|| initial_launch_app.trim().to_string());
    rt.spawn(async move {
        if let Err(e) = run_android_session(
            data_dir,
            secret_key,
            relay_mode,
            ticket,
            advertised_codecs,
            settings,
            cursor_forwarding_atomic,
            initial_launch_opt,
            init_display,
            last_resize,
            live_resize_atomic,
            target_fps_atomic,
            display_scale_atomic,
            snap_bg.clone(),
            cs_bg,
            stop_bg.clone(),
            ctrl_bg,
            &mut ctrl_rx,
            &mut mic_rx,
            &mut file_rx,
            &mut clip_rx,
            file_mgr,
            vq_bg,
            am_bg,
            mic_tx_bg,
            mic_lvl_bg,
            rq_bg,
            cu_bg,
            pads_bg,
            conn_bg,
        )
        .await
        {
            tracing::warn!("Android session error: {e:#}");
            if let Ok(mut g) = snap_bg.lock() {
                if g.state != "auth_required" && g.state != "taken_over" && g.state != "closed" {
                    g.state = "error".into();
                    g.status_message = format!("{e:#}");
                }
            }
        }
    });

    Ok(initial_snap)
}

struct AndroidAttemptOutcome {
    kind: DisconnectKind,
    connected_this_attempt: bool,
    reason: String,
    reboot_window_secs: Option<u16>,
}

#[allow(clippy::too_many_arguments)]
async fn run_android_session(
    data_dir: PathBuf,
    secret_key: SecretKey,
    relay_mode: RelayMode,
    ticket: ConnectionTicket,
    codecs: Vec<Codec>,
    settings: PerHostSettings,
    cursor_forwarding: Arc<AtomicBool>,
    mut pending_launch_app: Option<String>,
    init_display: DisplayRequest,
    last_resize: Arc<Mutex<Option<DisplayRequest>>>,
    live_resize_atomic: Arc<AtomicBool>,
    target_fps_atomic: Arc<AtomicU32>,
    display_scale_atomic: Arc<AtomicU32>,
    snapshot: Arc<Mutex<SessionSnapshot>>,
    capture_sources: Arc<Mutex<CaptureSourcesSnapshot>>,
    stop: Arc<AtomicBool>,
    ctrl_tx: tokio::sync::mpsc::UnboundedSender<ClientMsg>,
    ctrl_rx: &mut tokio::sync::mpsc::UnboundedReceiver<ClientMsg>,
    mic_rx: &mut tokio::sync::mpsc::UnboundedReceiver<bool>,
    file_rx: &mut tokio::sync::mpsc::UnboundedReceiver<(PathBuf, reach_files::FileTransferPurpose)>,
    clip_rx: &mut tokio::sync::mpsc::UnboundedReceiver<(
        [u8; 32],
        Option<[u8; 32]>,
        reach_files::ClipboardPayload,
    )>,
    file_mgr: Arc<reach_files::FileTransferManager>,
    video_queue: Arc<VideoFrameQueue>,
    audio_muted: Arc<AtomicBool>,
    mic_transmitting: Arc<AtomicBool>,
    mic_level_permille: Arc<AtomicU32>,
    rumble_queue: Arc<Mutex<VecDeque<GamepadRumbleEvent>>>,
    cursor_updates: Arc<Mutex<VecDeque<CursorUpdateEvent>>>,
    connected_pads: Arc<Mutex<[Option<String>; 4]>>,
    conn_slot: Arc<Mutex<Option<iroh::endpoint::Connection>>>,
) -> anyhow::Result<()> {
    let mut backoff = ReconnectBackoff::default();
    let mut had_connected = false;
    let mut last_err: Option<String> = None;

    while !stop.load(Ordering::Relaxed) {
        let is_reconnect = had_connected;
        let max_attempt_timeout = if backoff.window_secs() > 30 { 6 } else { 12 };
        let connect_timeout = if is_reconnect {
            backoff
                .remaining_at(Instant::now())
                .clamp(Duration::from_secs(2), Duration::from_secs(max_attempt_timeout))
        } else {
            Duration::from_secs(12)
        };
        let current_display = last_resize
            .lock()
            .ok()
            .and_then(|g| *g)
            .unwrap_or(init_display);
        let eff_fps = target_fps_atomic.load(Ordering::Relaxed);
        let eff_scale_pct =
            PerHostSettings::normalize_display_scale_pct(display_scale_atomic.load(Ordering::Relaxed) as u16);
        let eff_live_resize = live_resize_atomic.load(Ordering::Relaxed);
        let eff_refresh_mhz = if eff_fps > 0 {
            (eff_fps * 1000).clamp(15_000, 144_000)
        } else {
            current_display.refresh_mhz
        };
        let display_req = if eff_live_resize {
            DisplayRequest {
                width: current_display.width,
                height: current_display.height,
                scale_permille: if eff_scale_pct > 0 {
                    eff_scale_pct * 10
                } else {
                    current_display.scale_permille
                },
                refresh_mhz: eff_refresh_mhz,
            }
        } else {
            DisplayRequest {
                width: 0,
                height: 0,
                scale_permille: if eff_scale_pct > 0 {
                    eff_scale_pct * 10
                } else {
                    0
                },
                refresh_mhz: eff_refresh_mhz,
            }
        };

        let eff_cursor_forwarding = cursor_forwarding.load(Ordering::Relaxed);
        let outcome = run_android_session_attempt(
            &data_dir,
            secret_key.clone(),
            relay_mode.clone(),
            &ticket,
            &codecs,
            &settings,
            eff_live_resize,
            eff_cursor_forwarding,
            &mut pending_launch_app,
            display_req,
            connect_timeout,
            is_reconnect,
            &snapshot,
            &capture_sources,
            &stop,
            &ctrl_tx,
            ctrl_rx,
            mic_rx,
            file_rx,
            clip_rx,
            &file_mgr,
            &video_queue,
            &audio_muted,
            &mic_transmitting,
            &mic_level_permille,
            &rumble_queue,
            &cursor_updates,
            &connected_pads,
            &conn_slot,
        )
        .await;

        if let Ok(mut g) = conn_slot.lock() {
            *g = None;
        }
        if outcome.connected_this_attempt {
            had_connected = true;
            backoff.reset();
        }
        if let Some(secs) = outcome.reboot_window_secs {
            had_connected = true;
            backoff.arm_reboot_window(secs);
        }
        if stop.load(Ordering::Relaxed) || outcome.kind == DisconnectKind::Terminal {
            if !outcome.reason.is_empty() && !stop.load(Ordering::Relaxed) {
                last_err = Some(outcome.reason);
            }
            break;
        }
        if !had_connected {
            last_err = Some(outcome.reason);
            break;
        }

        let Some(step) = backoff.next_step(Instant::now()) else {
            if let Ok(mut g) = snapshot.lock() {
                g.state = "closed".into();
                g.reconnect_attempt = 0;
                g.reconnect_remaining_secs = 0;
                g.status_message = format!(
                    "Reconnect timed out after {}s ({})",
                    backoff.window_secs(),
                    outcome.reason
                );
            }
            break;
        };

        tracing::info!(
            "Android unexpected drop ({}); reconnecting attempt #{} in {:?} ({}s left)",
            outcome.reason,
            step.attempt,
            step.delay,
            step.remaining_secs
        );
        video_queue.reset_for_reconnect();
        if let Ok(mut g) = snapshot.lock() {
            g.state = "reconnecting".into();
            g.reconnect_attempt = step.attempt;
            g.reconnect_remaining_secs = step.remaining_secs as u32;
            g.status_message = outcome.reason.clone();
        }

        let sleep_start = Instant::now();
        let mut last_shown_rem = step.remaining_secs;
        while sleep_start.elapsed() < step.delay && !stop.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let rem_now = backoff.remaining_at(Instant::now()).as_secs().max(1);
            if rem_now != last_shown_rem {
                last_shown_rem = rem_now;
                if let Ok(mut g) = snapshot.lock() {
                    if g.state == "reconnecting" {
                        g.reconnect_remaining_secs = rem_now as u32;
                    }
                }
            }
        }
    }

    video_queue.close();
    if let Some(err) = last_err {
        Err(anyhow::anyhow!("{err}"))
    } else {
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_android_session_attempt(
    data_dir: &Path,
    secret_key: SecretKey,
    relay_mode: RelayMode,
    ticket: &ConnectionTicket,
    codecs: &[Codec],
    settings: &PerHostSettings,
    live_resize: bool,
    cursor_forwarding: bool,
    pending_launch_app: &mut Option<String>,
    init_display: DisplayRequest,
    connect_timeout: Duration,
    is_reconnect: bool,
    snapshot: &Arc<Mutex<SessionSnapshot>>,
    capture_sources: &Arc<Mutex<CaptureSourcesSnapshot>>,
    user_stop: &Arc<AtomicBool>,
    ctrl_tx: &tokio::sync::mpsc::UnboundedSender<ClientMsg>,
    ctrl_rx: &mut tokio::sync::mpsc::UnboundedReceiver<ClientMsg>,
    mic_rx: &mut tokio::sync::mpsc::UnboundedReceiver<bool>,
    file_rx: &mut tokio::sync::mpsc::UnboundedReceiver<(PathBuf, reach_files::FileTransferPurpose)>,
    clip_rx: &mut tokio::sync::mpsc::UnboundedReceiver<(
        [u8; 32],
        Option<[u8; 32]>,
        reach_files::ClipboardPayload,
    )>,
    file_mgr: &Arc<reach_files::FileTransferManager>,
    video_queue: &Arc<VideoFrameQueue>,
    audio_muted: &Arc<AtomicBool>,
    mic_transmitting: &Arc<AtomicBool>,
    mic_level_permille: &Arc<AtomicU32>,
    rumble_queue: &Arc<Mutex<VecDeque<GamepadRumbleEvent>>>,
    cursor_updates: &Arc<Mutex<VecDeque<CursorUpdateEvent>>>,
    connected_pads: &Arc<Mutex<[Option<String>; 4]>>,
    conn_slot: &Arc<Mutex<Option<iroh::endpoint::Connection>>>,
) -> AndroidAttemptOutcome {
    let attempt_stop = Arc::new(AtomicBool::new(false));
    let ep = match Endpoint::builder(presets::N0)
        .relay_mode(relay_mode)
        .secret_key(secret_key)
        .alpns(vec![reach_proto::ALPN.to_vec()])
        .transport_config({
            let mut b = iroh::endpoint::QuicTransportConfig::builder()
                .datagram_receive_buffer_size(Some(4 << 20))
                .datagram_send_buffer_size(2 << 20)
                .keep_alive_interval(Duration::from_secs(2));
            if let Ok(idle) = Duration::from_secs(10).try_into() {
                b = b.max_idle_timeout(Some(idle));
            }
            b.build()
        })
        .bind()
        .await
    {
        Ok(e) => e,
        Err(e) => {
            return AndroidAttemptOutcome {
                kind: DisconnectKind::UnexpectedDrop,
                connected_this_attempt: false,
                reason: format!("bind endpoint: {e:#}"),
                reboot_window_secs: None,
            };
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(3), ep.online()).await;

    let target = match endpoint_addr_from_ticket(ticket) {
        Ok(t) => t,
        Err(e) => {
            ep.close().await;
            return AndroidAttemptOutcome {
                kind: DisconnectKind::Terminal,
                connected_this_attempt: false,
                reason: format!("{e:#}"),
                reboot_window_secs: None,
            };
        }
    };
    let conn = match tokio::time::timeout(connect_timeout, ep.connect(target, reach_proto::ALPN))
        .await
    {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            ep.close().await;
            return AndroidAttemptOutcome {
                kind: DisconnectKind::UnexpectedDrop,
                connected_this_attempt: false,
                reason: format!("connect failed: {e}"),
                reboot_window_secs: None,
            };
        }
        Err(_) => {
            ep.close().await;
            return AndroidAttemptOutcome {
                kind: DisconnectKind::UnexpectedDrop,
                connected_this_attempt: false,
                reason: "connect timed out".into(),
                reboot_window_secs: None,
            };
        }
    };
    if user_stop.load(Ordering::Relaxed) {
        conn.close(0u32.into(), b"user-cancel");
        ep.close().await;
        return AndroidAttemptOutcome {
            kind: DisconnectKind::Terminal,
            connected_this_attempt: false,
            reason: String::new(),
            reboot_window_secs: None,
        };
    }

    if let Ok(mut g) = conn_slot.lock() {
        *g = Some(conn.clone());
    }
    file_mgr.set_allow_incoming(settings.allow_files);
    file_mgr.clipboard().set_enabled(settings.allow_clipboard);
    let file_accept_task = file_mgr.spawn_accept_loop(conn.clone(), attempt_stop.clone());
    let (mut send_stream, mut recv_stream) = match conn.open_bi().await {
        Ok(s) => s,
        Err(e) => {
            attempt_stop.store(true, Ordering::Relaxed);
            file_accept_task.abort();
            ep.close().await;
            return AndroidAttemptOutcome {
                kind: DisconnectKind::UnexpectedDrop,
                connected_this_attempt: false,
                reason: format!("open_bi control: {e}"),
                reboot_window_secs: None,
            };
        }
    };

    let mut current_codec = codecs.first().copied().unwrap_or(Codec::H264);
    let mut wire = Vec::new();
    let enc_res = encode_frame(
        &ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            caps: ClientCaps {
                codecs: codecs.to_vec(),
                max_width: 7680,
                max_height: 4320,
                cursor_forwarding,
                relative_mouse: true,
            },
            display: init_display,
        },
        &mut wire,
    )
    .and_then(|_| {
        encode_frame(
            &ClientMsg::SetStreamPrefs {
                max_bitrate_mbps: settings.max_bitrate_mbps,
                live_resize,
            },
            &mut wire,
        )
    })
    .and_then(|_| {
        encode_frame(
            &ClientMsg::SetVideoColorPrefs {
                target_refresh_mhz: init_display.refresh_mhz,
                hdr_p010_supported: true,
                hdr_enabled: settings.hdr_enabled,
            },
            &mut wire,
        )
    });
    if let Err(e) = enc_res {
        attempt_stop.store(true, Ordering::Relaxed);
        file_accept_task.abort();
        ep.close().await;
        return AndroidAttemptOutcome {
            kind: DisconnectKind::Terminal,
            connected_this_attempt: false,
            reason: format!("encode hello: {e:#}"),
            reboot_window_secs: None,
        };
    }
    if let Err(e) = send_stream.write_all(&wire).await {
        attempt_stop.store(true, Ordering::Relaxed);
        file_accept_task.abort();
        ep.close().await;
        return AndroidAttemptOutcome {
            kind: DisconnectKind::UnexpectedDrop,
            connected_this_attempt: false,
            reason: format!("send hello: {e}"),
            reboot_window_secs: None,
        };
    }

    let epoch = Instant::now();
    let mut rtt_us: u64 = 0;
    let mut dec_ctrl = FrameDecoder::new();
    let mut ctrl_buf = [0u8; 8192];
    let mut reasm = Reassembler::new();
    let mut last_lost = 0u64;
    let mut rx_frames_window = 0u32;
    let mut current_width = 0u32;
    let mut current_height = 0u32;
    let mut current_hdr_10bit = false;
    let mut stream_started = false;
    let mut session_established = false;
    let mut saw_prestart_video = false;
    let mut last_kf_request = Instant::now() - Duration::from_secs(5);
    let mut last_host_activity = Instant::now();
    let mut audio_out = aaudio::AAudioOutput::new(settings.audio_enabled, audio_muted.clone());
    let mut mic_in: Option<aaudio::AAudioMicInput> = None;
    let mut outcome_kind = DisconnectKind::UnexpectedDrop;
    let mut outcome_reason = "Connection lost".to_string();
    let mut outcome_reboot_window: Option<u16> = None;

    let mut ping_tick = tokio::time::interval(Duration::from_secs(1));
    let mut stats_tick = tokio::time::interval(Duration::from_secs(1));
    let mut stop_poll = tokio::time::interval(Duration::from_millis(100));

    while !attempt_stop.load(Ordering::Relaxed) && !user_stop.load(Ordering::Relaxed) {
        tokio::select! {
            _ = stop_poll.tick() => {
                if user_stop.load(Ordering::Relaxed) {
                    outcome_kind = DisconnectKind::Terminal;
                    outcome_reason.clear();
                    break;
                }
                let expired = reasm.expire_stale(Instant::now(), Duration::from_millis(160));
                if expired > 0 {
                    last_lost = reasm.stats().frames_lost;
                    video_queue.mark_need_keyframe();
                    if session_established && last_kf_request.elapsed() >= Duration::from_millis(350) {
                        last_kf_request = Instant::now();
                        let _ = ctrl_tx.send(ClientMsg::RequestKeyframe);
                    }
                } else if session_established
                    && stream_started
                    && video_queue.needs_keyframe()
                    && last_kf_request.elapsed() >= Duration::from_millis(450)
                {
                    last_kf_request = Instant::now();
                    let _ = ctrl_tx.send(ClientMsg::RequestKeyframe);
                }
                if session_established && last_host_activity.elapsed() >= Duration::from_secs(9) {
                    tracing::warn!("Android host unresponsive for 9s; reconnecting");
                    outcome_reason = "Host stopped responding".into();
                    break;
                }
            }
            _ = ping_tick.tick() => {
                let _ = ctrl_tx.send(ClientMsg::Ping {
                    client_ts_us: epoch.elapsed().as_micros() as u64,
                });
            }
            _ = stats_tick.tick() => {
                audio_out.check_restart();
                let a_stats = audio_out.stats();
                let (path_badge, path_label, path_rtt) = summarize_conn_path(&conn);
                let stats = reasm.stats();
                let measured_rtt = if rtt_us > 0 { rtt_us as f64 / 1e3 } else { path_rtt };
                if let Ok(mut g) = snapshot.lock() {
                    g.path_badge = path_badge.clone();
                    g.path_label = path_label.clone();
                    g.rtt_ms = measured_rtt;
                    g.rx_fps = rx_frames_window;
                    g.fec_recovered = stats.frames_recovered;
                    g.fec_lost = stats.frames_lost;
                    g.audio_active = a_stats.active;
                    g.audio_muted = a_stats.muted;
                    g.audio_mode = a_stats.mode.clone();
                    g.audio_buffer_ms = a_stats.buffer_ms;
                    g.audio_underruns = a_stats.underruns;
                    reach_log::set_section(
                        "Android Active Session",
                        format!(
                            "Host: {} | State: {} | Path: {} ({}) | Stream: {} {}x{}@{}Hz | Req: {}x{}@{}% | RxFPS: {} DecFPS: {} ({:.2}/{:.2}ms {}) | Audio: {} buf={:.1}ms xrun={} muted={} | Mouse: {} ({}) | RTT: {:.1}ms | FEC rec={} lost={}",
                            g.host_name,
                            g.state,
                            path_badge,
                            path_label,
                            g.stream_codec,
                            g.stream_width,
                            g.stream_height,
                            g.stream_refresh_hz,
                            g.requested_width,
                            g.requested_height,
                            g.requested_scale_permille / 10,
                            rx_frames_window,
                            g.decode_fps,
                            g.decode_p50_ms,
                            g.decode_p99_ms,
                            if g.decoder_name.is_empty() { "--" } else { &g.decoder_name },
                            a_stats.mode,
                            a_stats.buffer_ms,
                            a_stats.underruns,
                            a_stats.muted,
                            g.host_mouse_mode,
                            g.mouse_mode_policy,
                            measured_rtt,
                            stats.frames_recovered,
                            stats.frames_lost,
                        ),
                    );
                }
                rx_frames_window = 0;
            }
            msg = ctrl_rx.recv() => {
                if let Some(m) = msg {
                    wire.clear();
                    if encode_frame(&m, &mut wire).is_ok() {
                        if send_stream.write_all(&wire).await.is_err() {
                            outcome_reason = "Control stream write failed".into();
                            break;
                        }
                    }
                }
            }
            Some(enable_mic) = mic_rx.recv() => {
                if enable_mic {
                    if mic_in.is_none() {
                        match aaudio::AAudioMicInput::start(
                            conn.clone(),
                            epoch,
                            mic_transmitting.clone(),
                            mic_level_permille.clone(),
                            attempt_stop.clone(),
                        ) {
                            Ok(started) => {
                                let lbl = started.mode_label.clone();
                                mic_in = Some(started);
                                if let Ok(mut g) = snapshot.lock() {
                                    g.mic_enabled = true;
                                    g.mic_status = lbl;
                                }
                                let _ = ctrl_tx.send(ClientMsg::MicEnable {
                                    enabled: true,
                                    sample_rate: aaudio::MIC_SAMPLE_RATE,
                                    channels: 1,
                                });
                            }
                            Err(e) => {
                                tracing::warn!("AAudio mic capture start failed: {e}");
                                mic_in = None;
                                if let Ok(mut g) = snapshot.lock() {
                                    g.mic_enabled = false;
                                    g.mic_active = false;
                                    g.mic_status = format!("Mic err: {e}");
                                }
                            }
                        }
                    }
                } else {
                    drop(mic_in.take());
                    let _ = ctrl_tx.send(ClientMsg::MicEnable {
                        enabled: false,
                        sample_rate: aaudio::MIC_SAMPLE_RATE,
                        channels: 1,
                    });
                    if let Ok(mut g) = snapshot.lock() {
                        g.mic_enabled = false;
                        g.mic_active = false;
                        g.mic_status = "Mic off".into();
                    }
                }
            }
            Some((path, purpose)) = file_rx.recv() => {
                let mgr_f = Arc::clone(file_mgr);
                let conn_f = conn.clone();
                tokio::spawn(async move {
                    if let Err(e) = mgr_f.send_file_with_purpose(&conn_f, path, purpose).await {
                        tracing::warn!("Android file send failed: {e:#}");
                    }
                });
            }
            Some((canon_h, sec_h, payload)) = clip_rx.recv() => {
                let mgr_c = Arc::clone(file_mgr);
                let conn_c = conn.clone();
                tokio::spawn(async move {
                    if let Err(e) = mgr_c.clipboard().send_payload(&conn_c, canon_h, sec_h, payload).await {
                        tracing::debug!("Android clipboard send failed: {e:#}");
                    }
                });
            }
            r = recv_stream.read(&mut ctrl_buf) => {
                match r {
                    Ok(Some(n)) => {
                        last_host_activity = Instant::now();
                        dec_ctrl.push(&ctrl_buf[..n]);
                        while let Ok(Some(msg)) = dec_ctrl.next::<HostMsg>() {
                            match msg {
                                HostMsg::Welcome { host_name, .. } => {
                                    session_established = true;
                                    if let Ok(mut saved) = SavedHostStore::load(data_dir.join("saved_hosts.json")) {
                                        let _ = saved.upsert_from_ticket(ticket.clone(), true);
                                        saved.mark_connected(&ticket.endpoint_id);
                                    }
                                    if let Ok(mut g) = snapshot.lock() {
                                        g.state = "streaming".into();
                                        g.reconnect_attempt = 0;
                                        g.reconnect_remaining_secs = 0;
                                        g.host_name = host_name;
                                        g.status_message = if is_reconnect {
                                            "Reconnected (dynamic resize active)".into()
                                        } else {
                                            "Connected (dynamic resize active)".into()
                                        };
                                    }
                                    if let Ok(pads) = connected_pads.lock() {
                                        for (idx, maybe_name) in pads.iter().enumerate() {
                                            if let Some(name) = maybe_name {
                                                let _ = ctrl_tx.send(ClientMsg::GamepadConnect {
                                                    pad_id: idx as u8,
                                                    name: name.clone(),
                                                });
                                            }
                                        }
                                    }
                                    if let Some(app_id) = pending_launch_app.take() {
                                        let _ = ctrl_tx.send(ClientMsg::LaunchApp { app_id });
                                    }
                                }
                                HostMsg::HostNetworkInfo { wol_macs } => {
                                    if !wol_macs.is_empty() {
                                        if let Ok(mut saved) = SavedHostStore::load(data_dir.join("saved_hosts.json")) {
                                            let _ = saved.update_wol_macs(&ticket.endpoint_id, wol_macs);
                                        }
                                    }
                                }
                                HostMsg::PinnedApps { apps } => {
                                    if let Ok(mut saved) = SavedHostStore::load(data_dir.join("saved_hosts.json")) {
                                        let _ = saved.update_pinned_apps(&ticket.endpoint_id, apps.clone());
                                    }
                                    if let Ok(mut g) = snapshot.lock() {
                                        g.pinned_apps = apps
                                            .into_iter()
                                            .map(|a| PinnedAppRecord {
                                                id: a.id,
                                                name: a.name,
                                                category: a.category,
                                            })
                                            .collect();
                                    }
                                }
                                HostMsg::AppLaunchResult { message, .. } => {
                                    if let Ok(mut g) = snapshot.lock() {
                                        g.last_app_launch_msg = message;
                                        g.last_app_launch_seq = g.last_app_launch_seq.wrapping_add(1).max(1);
                                    }
                                }
                                HostMsg::SessionPermissions {
                                    allow_input,
                                    allow_files,
                                    allow_clipboard,
                                    allow_mic_gamepads,
                                } => {
                                    file_mgr.set_allow_incoming(settings.allow_files && allow_files);
                                    file_mgr
                                        .clipboard()
                                        .set_enabled(settings.allow_clipboard && allow_clipboard);
                                    if !allow_mic_gamepads {
                                        drop(mic_in.take());
                                        mic_transmitting.store(false, Ordering::Release);
                                        mic_level_permille.store(0, Ordering::Relaxed);
                                    }
                                    if let Ok(mut g) = snapshot.lock() {
                                        g.host_allow_input = allow_input;
                                        g.host_allow_files = allow_files;
                                        g.host_allow_clipboard = allow_clipboard;
                                        g.host_allow_mic_gamepads = allow_mic_gamepads;
                                        if !allow_mic_gamepads {
                                            g.mic_enabled = false;
                                            g.mic_active = false;
                                            g.mic_status = "Mic disabled by host".into();
                                        }
                                    }
                                }
                                HostMsg::StreamStart { codec, width, height, refresh_mhz, .. } => {
                                    session_established = true;
                                    current_codec = codec;
                                    current_width = width;
                                    current_height = height;
                                    stream_started = true;
                                    video_queue.mark_need_keyframe();
                                    if saw_prestart_video {
                                        saw_prestart_video = false;
                                        last_kf_request = Instant::now();
                                        let _ = ctrl_tx.send(ClientMsg::RequestKeyframe);
                                    }
                                    let c_label = match codec {
                                        Codec::Av1 => "AV1",
                                        Codec::Hevc => "HEVC",
                                        Codec::H264 => "H.264",
                                    };
                                    if let Ok(mut g) = snapshot.lock() {
                                        g.state = "streaming".into();
                                        g.reconnect_attempt = 0;
                                        g.reconnect_remaining_secs = 0;
                                        g.stream_codec = c_label.into();
                                        g.stream_width = width;
                                        g.stream_height = height;
                                        g.stream_refresh_hz = refresh_mhz / 1000;
                                    }
                                }
                                HostMsg::StreamColorInfo { bit_depth, transfer, .. } => {
                                    current_hdr_10bit =
                                        bit_depth >= 10 && transfer == ColorTransfer::Hdr10PqBt2020;
                                    if let Ok(mut g) = snapshot.lock() {
                                        g.stream_bit_depth = bit_depth as u32;
                                        g.stream_hdr = current_hdr_10bit;
                                    }
                                }
                                HostMsg::CaptureSources { monitors, windows, active } => {
                                    let (kind, mon_id, win_hwnd, label) = match &active {
                                        CaptureTarget::Monitor(id) => {
                                            let lbl = monitors
                                                .iter()
                                                .find(|m| m.id == *id)
                                                .map(|m| {
                                                    if m.is_virtual {
                                                        format!("Virtual {}x{}", m.width, m.height)
                                                    } else {
                                                        format!("{} ({}x{})", m.id, m.width, m.height)
                                                    }
                                                })
                                                .unwrap_or_else(|| id.clone());
                                            ("monitor".to_string(), id.clone(), 0u64, lbl)
                                        }
                                        CaptureTarget::Window(hwnd) => {
                                            let lbl = windows
                                                .iter()
                                                .find(|w| w.hwnd == *hwnd)
                                                .map(|w| format!("App: {}", w.title))
                                                .unwrap_or_else(|| format!("App: 0x{hwnd:x}"));
                                            ("window".to_string(), String::new(), *hwnd, lbl)
                                        }
                                    };
                                    if let Ok(mut g) = snapshot.lock() {
                                        g.active_target_label = label.clone();
                                    }
                                    if let Ok(mut cs) = capture_sources.lock() {
                                        cs.monitors = monitors
                                            .into_iter()
                                            .map(|m| HostMonitorRecord {
                                                id: m.id,
                                                name: m.name,
                                                width: m.width,
                                                height: m.height,
                                                refresh_hz: m.refresh_hz,
                                                is_primary: m.is_primary,
                                                is_virtual: m.is_virtual,
                                            })
                                            .collect();
                                        cs.windows = windows
                                            .into_iter()
                                            .map(|w| HostWindowRecord {
                                                hwnd: w.hwnd,
                                                title: w.title,
                                                app_name: w.app_name,
                                                width: w.width,
                                                height: w.height,
                                            })
                                            .collect();
                                        cs.active_kind = kind;
                                        cs.active_monitor_id = mon_id;
                                        cs.active_window_hwnd = win_hwnd;
                                        cs.active_label = label;
                                    }
                                }
                                HostMsg::ResizeFrozen(frozen) => {
                                    if let Ok(mut g) = snapshot.lock() {
                                        g.resize_frozen = frozen;
                                    }
                                }
                                HostMsg::MouseMode(mode) => {
                                    let label = match mode {
                                        MouseMode::Absolute => "absolute",
                                        MouseMode::Relative => "relative",
                                    };
                                    if let Ok(mut g) = snapshot.lock() {
                                        g.host_mouse_mode = label.into();
                                    }
                                }
                                HostMsg::TextInputFocus { active, seq } => {
                                    if let Ok(mut g) = snapshot.lock() {
                                        g.text_input_active = active;
                                        g.text_input_focus_seq = seq;
                                    }
                                }
                                HostMsg::Pong { client_ts_us, .. } => {
                                    rtt_us = (epoch.elapsed().as_micros() as u64).saturating_sub(client_ts_us);
                                }
                                HostMsg::AuthRequired { host_name, pairing_open, message } => {
                                    if let Ok(mut g) = snapshot.lock() {
                                        g.state = "auth_required".into();
                                        g.host_name = host_name;
                                        g.pairing_open = pairing_open;
                                        g.status_message = message.clone();
                                    }
                                    outcome_kind = DisconnectKind::Terminal;
                                    outcome_reason = message;
                                    user_stop.store(true, Ordering::Relaxed);
                                    attempt_stop.store(true, Ordering::Relaxed);
                                    break;
                                }
                                HostMsg::TakenOver => {
                                    if let Ok(mut g) = snapshot.lock() {
                                        g.state = "taken_over".into();
                                        g.status_message = "Session taken over by another device".into();
                                    }
                                    outcome_kind = DisconnectKind::Terminal;
                                    outcome_reason = "Session taken over by another device".into();
                                    user_stop.store(true, Ordering::Relaxed);
                                    attempt_stop.store(true, Ordering::Relaxed);
                                    break;
                                }
                                HostMsg::HostRebooting {
                                    reconnect_window_secs,
                                    message,
                                } => {
                                    tracing::info!(
                                        "Android host rebooting (arming {reconnect_window_secs}s reconnect): {message}"
                                    );
                                    outcome_kind = DisconnectKind::UnexpectedDrop;
                                    outcome_reason = message;
                                    outcome_reboot_window = Some(reconnect_window_secs);
                                    attempt_stop.store(true, Ordering::Relaxed);
                                    break;
                                }
                                HostMsg::Error { message } => {
                                    if let Ok(mut g) = snapshot.lock() {
                                        g.state = "error".into();
                                        g.status_message = message.clone();
                                    }
                                    outcome_kind = DisconnectKind::Terminal;
                                    outcome_reason = message;
                                    user_stop.store(true, Ordering::Relaxed);
                                    attempt_stop.store(true, Ordering::Relaxed);
                                    break;
                                }
                                HostMsg::GamepadRumble {
                                    pad_id,
                                    large_motor,
                                    small_motor,
                                } => {
                                    if let Ok(mut rq) = rumble_queue.lock() {
                                        if rq.len() >= 32 {
                                            rq.pop_front();
                                        }
                                        rq.push_back(GamepadRumbleEvent {
                                            pad_id: pad_id as u32,
                                            large_motor: large_motor as u32,
                                            small_motor: small_motor as u32,
                                        });
                                    }
                                }
                                HostMsg::GamepadStatus {
                                    pad_id: _,
                                    connected: _,
                                    backend,
                                } => {
                                    if let Ok(mut g) = snapshot.lock() {
                                        g.gamepad_backend = backend;
                                    }
                                }
                                HostMsg::MicStatus {
                                    active,
                                    device_name,
                                    message,
                                } => {
                                    if let Ok(mut g) = snapshot.lock() {
                                        g.mic_active = active;
                                        g.mic_status = if active { device_name } else { message };
                                    }
                                }
                                HostMsg::CursorShape {
                                    id,
                                    width,
                                    height,
                                    hotspot_x,
                                    hotspot_y,
                                    rgba,
                                } => {
                                    if let Ok(mut cu) = cursor_updates.lock() {
                                        if cu.len() >= 64 {
                                            cu.pop_front();
                                        }
                                        cu.push_back(CursorUpdateEvent {
                                            kind: "shape".into(),
                                            cursor_id: id,
                                            visible: true,
                                            width: width as u32,
                                            height: height as u32,
                                            hotspot_x: hotspot_x as u32,
                                            hotspot_y: hotspot_y as u32,
                                            rgba,
                                        });
                                    }
                                }
                                HostMsg::CursorSet { id } => {
                                    if let Ok(mut cu) = cursor_updates.lock() {
                                        if cu.len() >= 64 {
                                            cu.pop_front();
                                        }
                                        cu.push_back(CursorUpdateEvent {
                                            kind: "set".into(),
                                            cursor_id: id.unwrap_or(0),
                                            visible: id.is_some(),
                                            width: 0,
                                            height: 0,
                                            hotspot_x: 0,
                                            hotspot_y: 0,
                                            rgba: Vec::new(),
                                        });
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Ok(None) => {
                        outcome_reason = "Control stream closed".into();
                        break;
                    }
                    Err(e) => {
                        outcome_reason = format!("Control stream lost: {e}");
                        break;
                    }
                }
            }
            d = conn.read_datagram() => {
                match d {
                    Ok(bytes) => {
                        last_host_activity = Instant::now();
                        match datagram::kind_of(&bytes) {
                            Ok(DatagramKind::Video) => {
                                if let Some(frame) = reasm.push(&bytes) {
                                    if !stream_started || current_width == 0 || current_height == 0 {
                                        saw_prestart_video = true;
                                    } else {
                                        rx_frames_window = rx_frames_window.saturating_add(1);
                                        let is_keyframe = frame.flags.keyframe();
                                        let payload = if is_keyframe {
                                            sps_rewrite::rewrite_annex_b_low_latency(
                                                current_codec,
                                                &frame.data,
                                            )
                                        } else {
                                            frame.data
                                        };
                                        let codec_key = match current_codec {
                                            Codec::Av1 => "av1",
                                            Codec::Hevc => "hevc",
                                            Codec::H264 => "h264",
                                        };
                                        let frame_id = frame.frame_id;
                                        let is_hdr_10bit =
                                            frame.flags.hdr_10bit() || current_hdr_10bit;
                                        let needs_kf = video_queue.push(EncodedVideoFrame {
                                            codec: codec_key.into(),
                                            width: current_width,
                                            height: current_height,
                                            stream_gen: frame.stream_gen as u32,
                                            frame_id,
                                            capture_ts_us: frame.capture_ts_us,
                                            is_keyframe,
                                            is_hdr_10bit,
                                            data: payload,
                                        });
                                        if needs_kf
                                            && last_kf_request.elapsed() >= Duration::from_millis(450)
                                        {
                                            last_kf_request = Instant::now();
                                            tracing::warn!(
                                                "Android video queue waiting for keyframe (dropped/gapped at frame_id={frame_id})"
                                            );
                                            let _ = ctrl_tx.send(ClientMsg::RequestKeyframe);
                                        }
                                    }
                                }
                                let stats = reasm.stats();
                                if stats.frames_lost > last_lost {
                                    last_lost = stats.frames_lost;
                                    video_queue.mark_need_keyframe();
                                    if last_kf_request.elapsed() >= Duration::from_millis(450) {
                                        last_kf_request = Instant::now();
                                        let _ = ctrl_tx.send(ClientMsg::RequestKeyframe);
                                    }
                                }
                            }
                            Ok(DatagramKind::Audio) if settings.audio_enabled => {
                                if let Ok((hdr, opus_payload)) = datagram::AudioHeader::decode(&bytes) {
                                    audio_out.push_opus(hdr.seq, opus_payload);
                                }
                            }
                            _ => {}
                        }
                    }
                    Err(e) => {
                        outcome_reason = format!("Connection dropped: {e}");
                        break;
                    }
                }
            }
        }
    }

    attempt_stop.store(true, Ordering::Relaxed);
    file_accept_task.abort();
    drop(mic_in);
    drop(audio_out);
    ep.close().await;

    if user_stop.load(Ordering::Relaxed) {
        outcome_kind = DisconnectKind::Terminal;
    }
    AndroidAttemptOutcome {
        kind: outcome_kind,
        connected_this_attempt: session_established,
        reason: outcome_reason,
        reboot_window_secs: outcome_reboot_window,
    }
}

#[uniffi::export]
pub fn send_mouse_abs(x_norm: f32, y_norm: f32) {
    let pair = {
        let Ok(slot) = session_slot().lock() else {
            return;
        };
        let Some(active) = slot.as_ref() else {
            return;
        };
        active
            .conn
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .map(|c| (c, active.input.clone()))
    };
    if let Some((conn, input)) = pair {
        if let Ok(mut inp) = input.lock() {
            let pkt = inp.encode_abs(x_norm, y_norm);
            let _ = conn.send_datagram(pkt.into());
        }
    }
}

#[uniffi::export]
pub fn send_mouse_rel(dx: i32, dy: i32) {
    let pair = {
        let Ok(slot) = session_slot().lock() else {
            return;
        };
        let Some(active) = slot.as_ref() else {
            return;
        };
        active
            .conn
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .map(|c| (c, active.input.clone()))
    };
    if let Some((conn, input)) = pair {
        if let Ok(mut inp) = input.lock() {
            if let Some(pkt) = inp.encode_rel(dx, dy) {
                let _ = conn.send_datagram(pkt.into());
            }
        }
    }
}

#[uniffi::export]
pub fn send_mouse_button(button: u32, down: bool) {
    let btn = match button {
        0 => MouseButton::Left,
        1 => MouseButton::Right,
        2 => MouseButton::Middle,
        3 => MouseButton::Back,
        4 => MouseButton::Forward,
        _ => return,
    };
    if let Ok(slot) = session_slot().lock() {
        if let Some(active) = slot.as_ref() {
            let _ = active.ctrl_tx.send(ClientMsg::Button { button: btn, down });
        }
    }
}

#[uniffi::export]
pub fn send_mouse_scroll(dx: i32, dy: i32) {
    if dx == 0 && dy == 0 {
        return;
    }
    if let Ok(slot) = session_slot().lock() {
        if let Some(active) = slot.as_ref() {
            let _ = active.ctrl_tx.send(ClientMsg::Scroll { dx, dy });
        }
    }
}

#[uniffi::export]
pub fn send_key_hid(hid_usage: u32, down: bool) {
    if let Ok(usage) = u16::try_from(hid_usage) {
        if let Ok(slot) = session_slot().lock() {
            if let Some(active) = slot.as_ref() {
                let _ = active.ctrl_tx.send(ClientMsg::Key { usage, down });
            }
        }
    }
}

#[uniffi::export]
pub fn send_android_key(android_keycode: u32, down: bool) -> bool {
    let Some(usage) = input::android_keycode_to_hid(android_keycode) else {
        return false;
    };
    if let Ok(slot) = session_slot().lock() {
        if let Some(active) = slot.as_ref() {
            return active.ctrl_tx.send(ClientMsg::Key { usage, down }).is_ok();
        }
    }
    false
}

#[uniffi::export]
pub fn send_ascii_key_tap(ch: String) -> bool {
    let mut chars = ch.chars();
    let Some(c) = chars.next() else {
        return false;
    };
    if chars.next().is_some() {
        return false;
    }
    let Some(usage) = input::ascii_char_to_hid(c) else {
        return false;
    };
    if let Ok(slot) = session_slot().lock() {
        if let Some(active) = slot.as_ref() {
            let ok1 = active.ctrl_tx.send(ClientMsg::Key { usage, down: true }).is_ok();
            let ok2 = active.ctrl_tx.send(ClientMsg::Key { usage, down: false }).is_ok();
            return ok1 && ok2;
        }
    }
    false
}

#[uniffi::export]
pub fn send_text_input(text: String) {
    if text.is_empty() {
        return;
    }
    if let Ok(slot) = session_slot().lock() {
        if let Some(active) = slot.as_ref() {
            let _ = active.ctrl_tx.send(ClientMsg::Text(text));
        }
    }
}

#[uniffi::export]
pub fn send_release_all() {
    if let Ok(slot) = session_slot().lock() {
        if let Some(active) = slot.as_ref() {
            let _ = active.ctrl_tx.send(ClientMsg::ReleaseAll);
        }
    }
}

#[uniffi::export]
pub fn connect_gamepad(pad_id: u32, name: String) {
    if pad_id >= 4 {
        return;
    }
    if let Ok(slot) = session_slot().lock() {
        if let Some(active) = slot.as_ref() {
            if let Ok(mut inp) = active.input.lock() {
                inp.reset_gamepad_seq(pad_id as u8);
            }
            if let Ok(mut pads) = active.connected_pads.lock() {
                pads[pad_id as usize] = Some(name.clone());
                let count = pads.iter().filter(|p| p.is_some()).count() as u32;
                if let Ok(mut snap) = active.snapshot.lock() {
                    snap.active_gamepads = count;
                }
            }
            let _ = active.ctrl_tx.send(ClientMsg::GamepadConnect {
                pad_id: pad_id as u8,
                name,
            });
        }
    }
}

#[uniffi::export]
pub fn disconnect_gamepad(pad_id: u32) {
    if pad_id >= 4 {
        return;
    }
    if let Ok(slot) = session_slot().lock() {
        if let Some(active) = slot.as_ref() {
            if let Ok(mut pads) = active.connected_pads.lock() {
                pads[pad_id as usize] = None;
                let count = pads.iter().filter(|p| p.is_some()).count() as u32;
                if let Ok(mut snap) = active.snapshot.lock() {
                    snap.active_gamepads = count;
                }
            }
            let _ = active.ctrl_tx.send(ClientMsg::GamepadDisconnect {
                pad_id: pad_id as u8,
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[uniffi::export]
pub fn send_gamepad_state(
    pad_id: u32,
    buttons: u32,
    left_trigger: u32,
    right_trigger: u32,
    thumb_lx: i32,
    thumb_ly: i32,
    thumb_rx: i32,
    thumb_ry: i32,
) {
    if pad_id >= 4 {
        return;
    }
    let pair = {
        let Ok(slot) = session_slot().lock() else {
            return;
        };
        let Some(active) = slot.as_ref() else {
            return;
        };
        active
            .conn
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .map(|c| (c, active.input.clone()))
    };
    if let Some((conn, input)) = pair {
        if let Ok(mut inp) = input.lock() {
            if let Some(pkt) = inp.encode_gamepad(
                pad_id as u8,
                buttons as u16,
                left_trigger.min(255) as u8,
                right_trigger.min(255) as u8,
                thumb_lx.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                thumb_ly.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                thumb_rx.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                thumb_ry.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            ) {
                let _ = conn.send_datagram(pkt.into());
            }
        }
    }
}

#[uniffi::export]
pub fn take_gamepad_rumble() -> Option<GamepadRumbleEvent> {
    let rq = {
        let Ok(slot) = session_slot().lock() else {
            return None;
        };
        slot.as_ref().map(|a| Arc::clone(&a.rumble_queue))
    }?;
    let mut g = rq.lock().ok()?;
    g.pop_front()
}

#[uniffi::export]
pub fn poll_cursor_updates() -> Vec<CursorUpdateEvent> {
    let cu = {
        let Ok(slot) = session_slot().lock() else {
            return Vec::new();
        };
        slot.as_ref().map(|a| Arc::clone(&a.cursor_updates))
    };
    let Some(cu) = cu else {
        return Vec::new();
    };
    let Ok(mut g) = cu.lock() else {
        return Vec::new();
    };
    g.drain(..).collect()
}

#[uniffi::export]
pub fn set_mouse_mode_policy(policy: String) {
    let (pol, label) = match policy.trim().to_ascii_lowercase().as_str() {
        "force_absolute" | "abs" => (MouseModePolicy::ForceAbsolute, "force_absolute"),
        "force_relative" | "rel" => (MouseModePolicy::ForceRelative, "force_relative"),
        _ => (MouseModePolicy::Auto, "auto"),
    };
    if let Ok(slot) = session_slot().lock() {
        if let Some(active) = slot.as_ref() {
            let _ = active.ctrl_tx.send(ClientMsg::SetMouseModePolicy(pol));
            if let Ok(mut snap) = active.snapshot.lock() {
                snap.mouse_mode_policy = label.into();
            }
        }
    }
}

#[uniffi::export]
pub fn poll_next_video_frame(timeout_ms: u32) -> Option<EncodedVideoFrame> {
    let queue = {
        let Ok(slot) = session_slot().lock() else {
            return None;
        };
        let Some(active) = slot.as_ref() else {
            return None;
        };
        active.video_queue.clone()
    };
    queue.poll(timeout_ms)
}

#[uniffi::export]
pub fn request_keyframe() {
    if let Ok(slot) = session_slot().lock() {
        if let Some(active) = slot.as_ref() {
            active.video_queue.mark_need_keyframe();
            let _ = active.ctrl_tx.send(ClientMsg::RequestKeyframe);
        }
    }
}

#[uniffi::export]
pub fn set_video_surface_active(active: bool) {
    if let Ok(slot) = session_slot().lock() {
        if let Some(session) = slot.as_ref() {
            session.video_queue.set_surface_active(active);
            if active {
                let _ = session.ctrl_tx.send(ClientMsg::RequestKeyframe);
            }
        }
    }
}

#[uniffi::export]
pub fn set_audio_muted(muted: bool) -> bool {
    if let Ok(slot) = session_slot().lock() {
        if let Some(active) = slot.as_ref() {
            active.audio_muted.store(muted, Ordering::Release);
            if let Ok(mut snap) = active.snapshot.lock() {
                snap.audio_muted = muted;
            }
            return muted;
        }
    }
    false
}

fn sync_android_mic_tx(active: &ActiveSession) {
    let enabled = active.mic_enabled.load(Ordering::Relaxed);
    let ptt = active.mic_ptt_mode.load(Ordering::Relaxed);
    let held = active.mic_ptt_held.load(Ordering::Relaxed);
    active
        .mic_transmitting
        .store(enabled && (!ptt || held), Ordering::Release);
}

#[uniffi::export]
pub fn set_mic_enabled(enabled: bool) -> bool {
    if let Ok(slot) = session_slot().lock() {
        if let Some(active) = slot.as_ref() {
            active.mic_enabled.store(enabled, Ordering::Release);
            if !enabled {
                active.mic_ptt_held.store(false, Ordering::Release);
                active.mic_level_permille.store(0, Ordering::Relaxed);
            }
            sync_android_mic_tx(active);
            if active.mic_tx.send(enabled).is_ok() {
                if let Ok(mut snap) = active.snapshot.lock() {
                    snap.mic_enabled = enabled;
                }
                return enabled;
            }
        }
    }
    false
}

#[uniffi::export]
pub fn set_mic_ptt_mode(ptt_mode: bool) {
    if let Ok(slot) = session_slot().lock() {
        if let Some(active) = slot.as_ref() {
            active.mic_ptt_mode.store(ptt_mode, Ordering::Release);
            if !ptt_mode {
                active.mic_ptt_held.store(false, Ordering::Release);
            }
            sync_android_mic_tx(active);
        }
    }
}

#[uniffi::export]
pub fn set_mic_ptt_held(held: bool) {
    if let Ok(slot) = session_slot().lock() {
        if let Some(active) = slot.as_ref() {
            active.mic_ptt_held.store(held, Ordering::Release);
            sync_android_mic_tx(active);
        }
    }
}

#[uniffi::export]
pub fn restart_host_pc() -> bool {
    if let Ok(slot) = session_slot().lock() {
        if let Some(active) = slot.as_ref() {
            return active.ctrl_tx.send(ClientMsg::RestartHostPc).is_ok();
        }
    }
    false
}

#[uniffi::export]
pub fn report_decode_stats(
    decode_fps: u32,
    decode_p50_ms: f64,
    decode_p99_ms: f64,
    decoder_name: String,
) {
    if let Ok(slot) = session_slot().lock() {
        if let Some(active) = slot.as_ref() {
            if let Ok(mut snap) = active.snapshot.lock() {
                snap.decode_fps = decode_fps;
                snap.decode_p50_ms = decode_p50_ms;
                snap.decode_p99_ms = decode_p99_ms;
                if !decoder_name.is_empty() {
                    snap.decoder_name = decoder_name;
                }
            }
        }
    }
}

#[uniffi::export]
pub fn set_session_live_resize(enabled: bool) -> bool {
    let endpoint_id = {
        let Ok(slot) = session_slot().lock() else {
            return false;
        };
        let Some(active) = slot.as_ref() else {
            return false;
        };
        if active.stop.load(Ordering::Relaxed) {
            return false;
        }
        active.live_resize.store(enabled, Ordering::Relaxed);
        if !enabled {
            if let Ok(mut last) = active.last_resize.lock() {
                *last = None;
            }
        }
        if let Ok(mut snap) = active.snapshot.lock() {
            snap.live_resize = enabled;
        }
        let _ = active.ctrl_tx.send(ClientMsg::SetStreamPrefs {
            max_bitrate_mbps: active.max_bitrate_mbps,
            live_resize: enabled,
        });
        active.endpoint_id.clone()
    };
    let _ = with_core_state(|state| {
        let mut store = SavedHostStore::load(state.data_dir.join("saved_hosts.json"))?;
        if let Some(mut s) = store.get(&endpoint_id).map(|h| h.settings.clone()) {
            s.live_resize = enabled;
            let _ = store.update_settings(&endpoint_id, s);
        }
        Ok(())
    });
    tracing::info!("Android live auto-resize -> {enabled}");
    true
}

#[uniffi::export]
pub fn request_display_resize(
    width_px: u32,
    height_px: u32,
    density_dpi: u32,
    refresh_hz: f32,
) -> bool {
    let target = compute_android_display_target(width_px, height_px, density_dpi, refresh_hz);
    let Ok(slot) = session_slot().lock() else {
        return false;
    };
    let Some(active) = slot.as_ref() else {
        return false;
    };
    if !active.live_resize.load(Ordering::Relaxed) || active.stop.load(Ordering::Relaxed) {
        return false;
    }
    let active_target_fps = active.target_fps.load(Ordering::Relaxed);
    let req_refresh_mhz = if active_target_fps > 0 {
        (active_target_fps * 1000).clamp(15_000, 144_000)
    } else {
        target.refresh_mhz
    };
    let active_scale_ov = PerHostSettings::normalize_display_scale_pct(
        active.display_scale_pct.load(Ordering::Relaxed).min(u16::MAX as u32) as u16,
    );
    let req_scale_permille = if active_scale_ov > 0 {
        active_scale_ov * 10
    } else {
        target.scale_permille as u16
    };
    let req = DisplayRequest {
        width: target.width,
        height: target.height,
        scale_permille: req_scale_permille,
        refresh_mhz: req_refresh_mhz,
    };
    if let Ok(mut last) = active.last_resize.lock() {
        if *last == Some(req) {
            return false;
        }
        *last = Some(req);
    }
    if active.ctrl_tx.send(ClientMsg::Resize(req)).is_ok() {
        if let Ok(mut snap) = active.snapshot.lock() {
            snap.requested_width = req.width;
            snap.requested_height = req.height;
            snap.requested_scale_permille = req.scale_permille as u32;
        }
        tracing::info!(
            "Android viewport resize -> {}x{} @ {}% ({}Hz)",
            req.width,
            req.height,
            req.scale_permille / 10,
            req.refresh_mhz / 1000
        );
        return true;
    }
    false
}

#[uniffi::export]
pub fn set_session_display_scale(
    scale_pct: u32,
    width_px: u32,
    height_px: u32,
    density_dpi: u32,
    refresh_hz: f32,
) -> bool {
    let norm = PerHostSettings::normalize_display_scale_pct(scale_pct.min(u16::MAX as u32) as u16);
    let Ok(slot) = session_slot().lock() else {
        return false;
    };
    let Some(active) = slot.as_ref() else {
        return false;
    };
    if active.stop.load(Ordering::Relaxed) {
        return false;
    }
    active.display_scale_pct.store(norm as u32, Ordering::Relaxed);
    let target = compute_android_display_target(width_px, height_px, density_dpi, refresh_hz);
    let req_scale_permille = if norm > 0 {
        norm * 10
    } else {
        target.scale_permille as u16
    };
    let active_target_fps = active.target_fps.load(Ordering::Relaxed);
    let req_refresh_mhz = if active_target_fps > 0 {
        (active_target_fps * 1000).clamp(15_000, 144_000)
    } else {
        target.refresh_mhz
    };
    let live_resize_on = active.live_resize.load(Ordering::Relaxed);
    let (req_w, req_h) = if live_resize_on {
        (target.width, target.height)
    } else {
        active
            .snapshot
            .lock()
            .ok()
            .map(|s| (s.stream_width, s.stream_height))
            .unwrap_or((0, 0))
    };
    let req = DisplayRequest {
        width: req_w,
        height: req_h,
        scale_permille: req_scale_permille,
        refresh_mhz: req_refresh_mhz,
    };
    if let Ok(mut last) = active.last_resize.lock() {
        *last = Some(req);
    }
    if let Ok(mut snap) = active.snapshot.lock() {
        snap.requested_width = req.width;
        snap.requested_height = req.height;
        snap.display_scale_pct = norm as u32;
        snap.requested_scale_permille = req_scale_permille as u32;
    }
    tracing::info!(
        "Android live display scale -> {} (requesting {}%)",
        if norm == 0 {
            "Auto".to_string()
        } else {
            format!("{norm}%")
        },
        req_scale_permille / 10
    );
    active.ctrl_tx.send(ClientMsg::Resize(req)).is_ok()
}

#[uniffi::export]
pub fn set_session_target_fps(target_fps: u32, display_refresh_hz: f32) -> bool {
    let clamped = target_fps.min(144);
    let Ok(slot) = session_slot().lock() else {
        return false;
    };
    let Some(active) = slot.as_ref() else {
        return false;
    };
    if active.stop.load(Ordering::Relaxed) {
        return false;
    }
    active.target_fps.store(clamped, Ordering::Relaxed);
    if let Ok(mut snap) = active.snapshot.lock() {
        snap.target_fps = clamped;
    }
    let req_refresh_mhz = if clamped > 0 {
        (clamped * 1000).clamp(15_000, 144_000)
    } else {
        (display_refresh_hz.clamp(30.0, 144.0) * 1000.0).round() as u32
    };
    tracing::info!(
        "Android live target FPS -> {} (requesting {} Hz)",
        if clamped == 0 {
            "Auto".to_string()
        } else {
            format!("{clamped}")
        },
        req_refresh_mhz / 1000
    );
    active
        .ctrl_tx
        .send(ClientMsg::SetVideoColorPrefs {
            target_refresh_mhz: req_refresh_mhz,
            hdr_p010_supported: true,
            hdr_enabled: active.hdr_enabled,
        })
        .is_ok()
}

#[uniffi::export]
pub fn set_cursor_forwarding(enabled: bool) -> bool {
    let Ok(slot) = session_slot().lock() else {
        return false;
    };
    let Some(active) = slot.as_ref() else {
        return false;
    };
    if active.stop.load(Ordering::Relaxed) {
        return false;
    }
    active.cursor_forwarding.store(enabled, Ordering::Relaxed);
    if !enabled {
        if let Ok(mut q) = active.cursor_updates.lock() {
            q.clear();
        }
    }
    tracing::info!("Android live cursor forwarding -> {enabled}");
    active
        .ctrl_tx
        .send(ClientMsg::SetCursorForwarding(enabled))
        .is_ok()
}

#[uniffi::export]
pub fn get_capture_sources() -> CaptureSourcesSnapshot {
    let Ok(slot) = session_slot().lock() else {
        return CaptureSourcesSnapshot::default();
    };
    let Some(active) = slot.as_ref() else {
        return CaptureSourcesSnapshot::default();
    };
    active
        .capture_sources
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

#[uniffi::export]
pub fn refresh_capture_sources() -> bool {
    let Ok(slot) = session_slot().lock() else {
        return false;
    };
    let Some(active) = slot.as_ref() else {
        return false;
    };
    active.ctrl_tx.send(ClientMsg::ListCaptureSources).is_ok()
}

#[uniffi::export]
pub fn select_capture_monitor(monitor_id: String) -> bool {
    let Ok(slot) = session_slot().lock() else {
        return false;
    };
    let Some(active) = slot.as_ref() else {
        return false;
    };
    active
        .ctrl_tx
        .send(ClientMsg::SelectCaptureTarget(CaptureTarget::Monitor(monitor_id)))
        .is_ok()
}

#[uniffi::export]
pub fn select_capture_window(hwnd: u64) -> bool {
    let Ok(slot) = session_slot().lock() else {
        return false;
    };
    let Some(active) = slot.as_ref() else {
        return false;
    };
    active
        .ctrl_tx
        .send(ClientMsg::SelectCaptureTarget(CaptureTarget::Window(hwnd)))
        .is_ok()
}

#[uniffi::export]
pub fn launch_host_app(app_id: String) -> bool {
    let id = app_id.trim().to_string();
    if id.is_empty() {
        return false;
    }
    let Ok(slot) = session_slot().lock() else {
        return false;
    };
    let Some(active) = slot.as_ref() else {
        return false;
    };
    active
        .ctrl_tx
        .send(ClientMsg::LaunchApp { app_id: id })
        .is_ok()
}

#[uniffi::export]
pub fn get_file_transfers() -> Vec<FileTransferInfo> {
    with_core_state(|s| Ok(s.file_mgr.snapshots().into_iter().map(Into::into).collect()))
        .unwrap_or_default()
}

#[uniffi::export]
pub fn get_inbox_dir() -> String {
    with_core_state(|s| Ok(s.file_mgr.inbox_dir().to_string_lossy().into_owned()))
        .unwrap_or_default()
}

#[uniffi::export]
pub fn get_allow_incoming_files() -> bool {
    with_core_state(|s| Ok(s.file_mgr.allow_incoming())).unwrap_or(true)
}

#[uniffi::export]
pub fn set_allow_incoming_files(allow: bool) {
    let _ = with_core_state(|s| {
        s.file_mgr.set_allow_incoming(allow);
        Ok(())
    });
}

fn send_file_with_purpose_inner(
    local_path: String,
    purpose: reach_files::FileTransferPurpose,
) -> Result<(), ReachCoreError> {
    let path = PathBuf::from(local_path.trim());
    if !path.is_file() {
        return Err(core_err("selected file does not exist"));
    }
    if let Ok(slot) = session_slot().lock() {
        if let Some(active) = slot.as_ref() {
            return active
                .file_tx
                .send((path, purpose))
                .map_err(|_| core_err("session file channel closed"));
        }
    }
    host::send_file(path, purpose)
}

#[uniffi::export]
pub fn send_file_from_path(local_path: String) -> Result<(), ReachCoreError> {
    send_file_with_purpose_inner(local_path, reach_files::FileTransferPurpose::Standard)
}

#[uniffi::export]
pub fn send_shared_file_from_path(local_path: String) -> Result<(), ReachCoreError> {
    send_file_with_purpose_inner(local_path, reach_files::FileTransferPurpose::WindowDrop)
}

#[uniffi::export]
pub fn cancel_file_transfer(transfer_id: u64) {
    let _ = with_core_state(|s| {
        s.file_mgr.cancel(transfer_id);
        Ok(())
    });
}

#[uniffi::export]
pub fn clear_finished_file_transfers() {
    let _ = with_core_state(|s| {
        s.file_mgr.clear_finished();
        Ok(())
    });
}

#[uniffi::export]
pub fn get_allow_clipboard_sync() -> bool {
    with_core_state(|s| Ok(s.file_mgr.clipboard().is_enabled())).unwrap_or(true)
}

#[uniffi::export]
pub fn set_allow_clipboard_sync(allow: bool) {
    let _ = with_core_state(|s| {
        s.file_mgr.clipboard().set_enabled(allow);
        Ok(())
    });
}

#[uniffi::export]
pub fn get_clipboard_status() -> ClipboardStatusInfo {
    with_core_state(|s| {
        let st = s.file_mgr.clipboard().status();
        Ok(ClipboardStatusInfo {
            enabled: st.enabled,
            last_direction: match st.last_direction {
                Some(reach_files::TransferDirection::Send) => "send".into(),
                Some(reach_files::TransferDirection::Receive) => "receive".into(),
                None => String::new(),
            },
            last_summary: st.last_summary,
            synced_count: st.synced_count,
            remote_file_count: st.remote_file_count as u32,
            remote_file_names: st.remote_file_names,
            lazy_pulls_completed: st.lazy_pulls_completed,
        })
    })
    .unwrap_or(ClipboardStatusInfo {
        enabled: true,
        last_direction: String::new(),
        last_summary: String::new(),
        synced_count: 0,
        remote_file_count: 0,
        remote_file_names: Vec::new(),
        lazy_pulls_completed: 0,
    })
}

#[uniffi::export]
pub fn take_incoming_clipboard() -> Option<ClipboardEventInfo> {
    let ev = with_core_state(|s| Ok(s.file_mgr.clipboard().take_incoming())).ok()??;
    Some(match ev.payload {
        reach_files::ClipboardPayload::Text(text) => ClipboardEventInfo {
            seq: ev.seq,
            kind: "text".into(),
            text,
            width: 0,
            height: 0,
            png_bytes: Vec::new(),
        },
        reach_files::ClipboardPayload::ImagePng { width, height, png } => ClipboardEventInfo {
            seq: ev.seq,
            kind: "image_png".into(),
            text: String::new(),
            width,
            height,
            png_bytes: png,
        },
        reach_files::ClipboardPayload::FileList { files, .. } => ClipboardEventInfo {
            seq: ev.seq,
            kind: "file_list".into(),
            text: format!("{} file(s) ready to pull", files.len()),
            width: files.len() as u32,
            height: 0,
            png_bytes: Vec::new(),
        },
    })
}

#[uniffi::export]
pub fn pull_remote_clipboard_files() -> Result<Vec<String>, ReachCoreError> {
    let file_mgr = with_core_state(|s| Ok(Arc::clone(&s.file_mgr)))?;
    let offer = file_mgr
        .clipboard()
        .remote_file_offer()
        .ok_or_else(|| core_err("No remote clipboard file offer available"))?;
    let conn = {
        let from_viewer = session_slot().lock().ok().and_then(|slot| {
            slot.as_ref().and_then(|active| active.conn.lock().ok().and_then(|c| c.clone()))
        });
        from_viewer
            .or_else(host::active_connection)
            .ok_or_else(|| core_err("no active remote connection"))?
    };

    let rt = runtime()?;
    rt.block_on(async move {
        let mut names = Vec::with_capacity(offer.files.len());
        let inbox_dir = file_mgr.inbox_dir();
        for entry in offer.files {
            let dest = file_mgr
                .clipboard()
                .fetch_remote_file_to_dir(
                    &conn,
                    offer.offer_id,
                    entry.id,
                    &entry.name,
                    &inbox_dir,
                )
                .await
                .map_err(|e| core_err(format!("{e:#}")))?;
            if let Some(name) = dest.file_name().and_then(|n| n.to_str()) {
                names.push(name.to_string());
            }
        }
        Ok(names)
    })
}

#[uniffi::export]
pub fn send_clipboard_text(text: String) -> Result<bool, ReachCoreError> {
    if text.is_empty() || text.len() > reach_files::MAX_CLIPBOARD_BYTES {
        return Ok(false);
    }
    let mgr = with_core_state(|s| Ok(Arc::clone(&s.file_mgr)))?;
    let h = reach_files::hash_clipboard_text(&text);
    if !mgr.clipboard().mark_local_and_check_send(h, None) {
        return Ok(false);
    }
    if let Ok(slot) = session_slot().lock() {
        if let Some(active) = slot.as_ref() {
            active
                .clip_tx
                .send((h, None, reach_files::ClipboardPayload::Text(text)))
                .map_err(|_| core_err("session clipboard channel closed"))?;
            return Ok(true);
        }
    }
    host::send_clipboard(h, None, reach_files::ClipboardPayload::Text(text))
}

#[uniffi::export]
pub fn send_clipboard_image_png(png_bytes: Vec<u8>) -> Result<bool, ReachCoreError> {
    if png_bytes.is_empty() || png_bytes.len() > reach_files::MAX_CLIPBOARD_BYTES {
        return Ok(false);
    }
    let (width, height, rgba) = reach_files::decode_png_to_rgba(&png_bytes)?;
    let canon_hash = reach_files::hash_clipboard_rgba(width, height, &rgba);
    let png_hash = reach_files::hash_clipboard_png(&png_bytes);
    let mgr = with_core_state(|s| Ok(Arc::clone(&s.file_mgr)))?;
    if !mgr.clipboard().mark_local_and_check_send(canon_hash, Some(png_hash)) {
        return Ok(false);
    }
    let payload = reach_files::ClipboardPayload::ImagePng {
        width,
        height,
        png: png_bytes,
    };
    if let Ok(slot) = session_slot().lock() {
        if let Some(active) = slot.as_ref() {
            active
                .clip_tx
                .send((canon_hash, Some(png_hash), payload))
                .map_err(|_| core_err("session clipboard channel closed"))?;
            return Ok(true);
        }
    }
    host::send_clipboard(canon_hash, Some(png_hash), payload)
}

#[uniffi::export]
pub fn force_display_resize() {
    if let Ok(slot) = session_slot().lock() {
        if let Some(active) = slot.as_ref() {
            let _ = active.ctrl_tx.send(ClientMsg::ForceResize);
            tracing::info!("Android sent ClientMsg::ForceResize");
        }
    }
}

#[uniffi::export]
pub fn get_session_snapshot() -> SessionSnapshot {
    if let Ok(slot) = session_slot().lock() {
        if let Some(active) = slot.as_ref() {
            if let Ok(snap) = active.snapshot.lock() {
                let mut out = snap.clone();
                out.live_resize = active.live_resize.load(Ordering::Relaxed);
                out.mic_ptt_mode = active.mic_ptt_mode.load(Ordering::Relaxed);
                out.mic_ptt_held = active.mic_ptt_held.load(Ordering::Relaxed);
                out.mic_level = active.mic_level_permille.load(Ordering::Relaxed) as f32 / 1000.0;
                return out;
            }
        }
    }
    SessionSnapshot::default()
}

#[uniffi::export]
pub fn stop_session() {
    if let Ok(mut slot) = session_slot().lock() {
        if let Some(active) = slot.take() {
            let _ = active.ctrl_tx.send(ClientMsg::ReleaseAll);
            let _ = active.ctrl_tx.send(ClientMsg::Goodbye);
            active.stop.store(true, Ordering::Relaxed);
            active.mic_ptt_held.store(false, Ordering::Release);
            active.mic_transmitting.store(false, Ordering::Release);
            active.mic_level_permille.store(0, Ordering::Relaxed);
            active.video_queue.close();
            if let Ok(mut cg) = active.conn.lock() {
                if let Some(conn) = cg.take() {
                    conn.close(0u32.into(), b"user-disconnect");
                }
            }
            if let Ok(mut snap) = active.snapshot.lock() {
                snap.state = "closed".into();
                snap.status_message = "Disconnected".into();
            }
        }
    }
}

fn summarize_conn_path(conn: &iroh::endpoint::Connection) -> (String, String, f64) {
    let paths = conn.paths();
    let chosen = paths.iter().find(|p| p.is_selected()).or_else(|| paths.iter().next());
    let Some(p) = chosen else {
        return ("CONNECTING".into(), "Negotiating path".into(), 0.0);
    };
    let rtt_ms = p.rtt().as_secs_f64() * 1e3;
    match p.remote_addr() {
        TransportAddr::Ip(sa) => ("DIRECT".into(), format!("Direct ({sa}, {rtt_ms:.1}ms)"), rtt_ms),
        TransportAddr::Relay(url) => {
            ("RELAY".into(), format!("Relayed ({url}, {rtt_ms:.1}ms)"), rtt_ms)
        }
        _ => ("UNKNOWN".into(), format!("Unknown ({rtt_ms:.1}ms)"), rtt_ms),
    }
}

#[uniffi::export]
pub fn compute_android_host_encode_size(
    phys_w: u32,
    phys_h: u32,
    max_long_edge: u32,
) -> AndroidDisplayTarget {
    let (width, height) = host::compute_host_encode_size(phys_w, phys_h, max_long_edge);
    AndroidDisplayTarget {
        width,
        height,
        scale_permille: 1000,
        refresh_mhz: 60_000,
    }
}

#[uniffi::export]
pub fn start_android_host(
    supported_codecs: Vec<String>,
    initial_width: u32,
    initial_height: u32,
    max_bitrate_mbps: u32,
) -> Result<AndroidHostSnapshot, ReachCoreError> {
    host::start_host(supported_codecs, initial_width, initial_height, max_bitrate_mbps)
}

#[uniffi::export]
pub fn stop_android_host() {
    host::stop_host();
}

#[uniffi::export]
pub fn get_android_host_snapshot() -> AndroidHostSnapshot {
    host::get_snapshot()
}

#[uniffi::export]
pub fn start_android_host_pairing() -> Result<AndroidHostSnapshot, ReachCoreError> {
    host::start_pairing()
}

#[uniffi::export]
pub fn cancel_android_host_pairing() {
    host::cancel_pairing();
}

#[uniffi::export]
pub fn list_android_trusted_peers() -> Vec<AndroidTrustedPeerInfo> {
    host::list_trusted_peers()
}

#[uniffi::export]
pub fn revoke_android_trusted_peer(
    endpoint_id: String,
) -> Result<Vec<AndroidTrustedPeerInfo>, ReachCoreError> {
    host::revoke_trusted_peer(endpoint_id)
}

#[uniffi::export]
pub fn set_android_trusted_peer_permissions(
    endpoint_id: String,
    allow_input: bool,
    allow_files: bool,
    allow_clipboard: bool,
    allow_mic_gamepads: bool,
) -> Result<Vec<AndroidTrustedPeerInfo>, ReachCoreError> {
    host::set_trusted_peer_permissions(
        endpoint_id,
        allow_input,
        allow_files,
        allow_clipboard,
        allow_mic_gamepads,
    )
}

#[uniffi::export]
pub fn update_android_host_stream_geometry(
    codec: String,
    width: u32,
    height: u32,
    refresh_mhz: u32,
) {
    host::update_stream_geometry(codec, width, height, refresh_mhz);
}

#[uniffi::export]
pub fn poll_android_host_encoder_control() -> HostEncoderControl {
    host::poll_encoder_control()
}

#[uniffi::export]
pub fn submit_android_host_video_frame(
    data: Vec<u8>,
    capture_ts_us: u64,
    is_keyframe: bool,
) -> bool {
    host::submit_video_frame(data, capture_ts_us, is_keyframe)
}

#[uniffi::export]
pub fn wait_android_host_input_events(timeout_ms: u32) -> Vec<HostInputEvent> {
    host::wait_input_events(timeout_ms)
}

#[uniffi::export]
pub fn set_android_host_input_status(backend: String, detail: String) {
    host::set_input_status(backend, detail);
}

#[uniffi::export]
pub fn notify_android_host_text_focus(active: bool) {
    host::notify_text_focus(active);
}

#[uniffi::export]
pub fn list_inbox_files() -> Vec<String> {
    with_core_state(|s| {
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(s.file_mgr.inbox_dir()) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.is_file() {
                    out.push(p.to_string_lossy().into_owned());
                }
            }
        }
        out.sort();
        Ok(out)
    })
    .unwrap_or_default()
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct UpdateCheckInfo {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub release_url: String,
    pub apk_download_url: String,
    pub apk_name: String,
    pub apk_size_bytes: u64,
    pub checksums_url: String,
    pub notes: String,
}

#[uniffi::export]
pub fn get_update_api_url() -> String {
    reach_net::update::LATEST_RELEASE_API_URL.to_string()
}

#[uniffi::export]
pub fn parse_github_update_json(json_body: String) -> Result<UpdateCheckInfo, ReachCoreError> {
    let info =
        reach_net::update::parse_github_release_json(env!("CARGO_PKG_VERSION"), &json_body)?;
    let apk_asset =
        reach_net::update::select_asset_for_platform(&info, reach_net::update::PlatformKind::Android);
    let apk_download_url = apk_asset
        .map(|a| a.download_url.clone())
        .unwrap_or_default();
    let apk_name = apk_asset.map(|a| a.name.clone()).unwrap_or_default();
    let apk_size_bytes = apk_asset.map(|a| a.size_bytes).unwrap_or(0);
    let checksums_url = reach_net::update::find_checksums_asset(&info)
        .map(|a| a.download_url.clone())
        .unwrap_or_default();
    Ok(UpdateCheckInfo {
        current_version: info.current_version,
        latest_version: info.latest_version,
        update_available: info.update_available,
        release_url: info.release_url,
        apk_download_url,
        apk_name,
        apk_size_bytes,
        checksums_url,
        notes: info.notes,
    })
}

#[uniffi::export]
pub fn parse_sha256_for_asset(sums_text: String, asset_name: String) -> String {
    reach_net::update::parse_sha256sums(&sums_text, &asset_name).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("reach-android-test-{tag}-{nanos}"))
    }

    #[test]
    fn android_core_init_persists_identity_and_builds_report() {
        let _g = TEST_LOCK.lock().unwrap();
        let dir = unique_temp_dir("init");
        let first = init_android_core(dir.display().to_string(), "Galaxy Tab S9".into()).unwrap();
        let second = init_android_core(dir.display().to_string(), "Galaxy Tab S9".into()).unwrap();
        assert_eq!(first.endpoint_id, second.endpoint_id);
        assert_eq!(first.device_name, "Galaxy Tab S9");

        set_diagnostic_section("Android Unit Test".into(), "hw_av1=true".into());
        log_info("android unit test log line".into());
        let report = build_diagnostic_report();
        assert!(report.contains("--- Android Unit Test ---"));
        assert!(report.contains("hw_av1=true"));
        assert!(report.contains(&first.short_id));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_ticket_code_handles_connect_and_pair_tickets() {
        let key = SecretKey::generate();
        let ticket = ConnectionTicket {
            endpoint_id: key.public().to_string(),
            host_name: "DESKTOP-GAMING".into(),
            addrs: vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)), 4433)],
            relay_url: Some("https://relay.example.com/".into()),
        };
        let encoded = ticket.encode().unwrap();
        let parsed = parse_ticket_code(encoded).unwrap();
        assert_eq!(parsed.kind, "connect");
        assert_eq!(parsed.host_name, "DESKTOP-GAMING");
        assert!(parsed.has_relay);
        assert!(parsed.pin.is_empty());

        let pair = PairingTicket { ticket, pin: "482910".into() };
        let parsed_pair = parse_ticket_code(pair.encode().unwrap()).unwrap();
        assert_eq!(parsed_pair.kind, "pair");
        assert_eq!(parsed_pair.pin, "482910");
    }

    #[test]
    fn relay_url_roundtrip_and_reset() {
        let _g = TEST_LOCK.lock().unwrap();
        let dir = unique_temp_dir("relay");
        let _ = init_android_core(dir.display().to_string(), "Pixel Tablet".into()).unwrap();
        let saved = set_relay_url("https://relay.reach.example".into()).unwrap();
        assert_eq!(saved, "https://relay.reach.example/");
        assert_eq!(get_relay_url(), "https://relay.reach.example/");

        let cleared = set_relay_url("".into()).unwrap();
        assert_eq!(cleared, "");
        assert_eq!(get_relay_url(), "");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saved_hosts_crud_and_settings_persist() {
        let _g = TEST_LOCK.lock().unwrap();
        let dir = unique_temp_dir("saved");
        let _ = init_android_core(dir.display().to_string(), "Galaxy Tab S9".into()).unwrap();

        let key = SecretKey::generate();
        let ticket = ConnectionTicket {
            endpoint_id: key.public().to_string(),
            host_name: "RYZEN-MINI".into(),
            addrs: vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 88)), 55000)],
            relay_url: None,
        };
        let saved = save_host_from_ticket(ticket.encode().unwrap()).unwrap();
        assert_eq!(saved.name, "RYZEN-MINI");
        assert_eq!(list_saved_hosts().len(), 1);

        let updated = update_host_settings(
            saved.endpoint_id.clone(),
            "av1".into(),
            100,
            "smooth".into(),
            false,
            false,
            144,
            150,
            true,
        )
        .unwrap();
        assert_eq!(updated.codec_pref, "av1");
        assert_eq!(updated.max_bitrate_mbps, 100);
        assert_eq!(updated.target_fps, 144);
        assert_eq!(updated.display_scale_pct, 150);
        assert!(updated.hdr_enabled);
        assert_eq!(updated.presentation_mode, "smooth");
        assert!(!updated.audio_enabled);
        assert!(!updated.live_resize);

        let stable = update_host_settings(
            saved.endpoint_id.clone(),
            "auto".into(),
            30,
            "low_lat".into(),
            true,
            true,
            30,
            0,
            false,
        )
        .unwrap();
        assert_eq!(stable.target_fps, 30);
        assert_eq!(stable.display_scale_pct, 0);

        let with_macs =
            set_host_wol_macs(saved.endpoint_id.clone(), "aa-bb-cc-dd-ee-ff, 02:22:33:44:55:66".into())
                .unwrap();
        assert_eq!(
            with_macs.wol_macs,
            vec![
                "AA:BB:CC:DD:EE:FF".to_string(),
                "02:22:33:44:55:66".to_string()
            ]
        );
        assert!(set_host_wol_macs(saved.endpoint_id.clone(), "not-a-mac".into()).is_err());
        let cleared = set_host_wol_macs(saved.endpoint_id.clone(), "".into()).unwrap();
        assert!(cleared.wol_macs.is_empty());

        assert!(remove_saved_host(saved.endpoint_id).unwrap());
        assert!(list_saved_hosts().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compute_android_display_target_handles_rotation_split_and_dpi() {
        let land = compute_android_display_target(2560, 1600, 320, 120.0);
        assert_eq!(
            (land.width, land.height, land.scale_permille, land.refresh_mhz),
            (2560, 1600, 2000, 120_000)
        );

        let port = compute_android_display_target(1600, 2560, 240, 60.0);
        assert_eq!(
            (port.width, port.height, port.scale_permille, port.refresh_mhz),
            (1600, 2560, 1500, 60_000)
        );

        // Odd split-screen dimensions round down to even; tiny freeform windows clamp to 640x480.
        let split = compute_android_display_target(1279, 1599, 280, 60.0);
        assert_eq!((split.width, split.height, split.scale_permille), (1278, 1598, 1750));

        let hi = compute_android_display_target(2560, 1600, 320, 144.0);
        assert_eq!(hi.refresh_mhz, 144_000);

        let tiny = compute_android_display_target(400, 300, 160, 10.0);
        assert_eq!(
            (tiny.width, tiny.height, tiny.scale_permille, tiny.refresh_mhz),
            (640, 480, 1000, 30_000)
        );

        let override_150 = PerHostSettings {
            display_scale_pct: 150,
            ..Default::default()
        };
        assert_eq!(
            override_150.resolve_scale_permille(land.scale_permille as u16),
            1500
        );
        let auto = PerHostSettings::default();
        assert_eq!(
            auto.resolve_scale_permille(land.scale_permille as u16),
            2000
        );
    }

    #[test]
    fn video_frame_queue_never_delivers_broken_pframe_chain() {
        let mk = |frame_id: u32, is_keyframe: bool| EncodedVideoFrame {
            codec: "av1".into(),
            width: 1920,
            height: 1080,
            stream_gen: 1,
            frame_id,
            capture_ts_us: frame_id as u64 * 16_666,
            is_keyframe,
            is_hdr_10bit: false,
            data: vec![1, 2, 3],
        };

        let q = VideoFrameQueue::new();
        // P-frame before initial keyframe is rejected and asks for keyframe.
        assert!(q.push(mk(1, false)));
        assert!(q.poll(5).is_none());

        // Keyframe followed by contiguous P-frames are accepted.
        assert!(!q.push(mk(10, true)));
        assert!(!q.push(mk(11, false)));
        assert!(!q.push(mk(12, false)));
        assert_eq!(q.poll(5).unwrap().frame_id, 10);
        assert_eq!(q.poll(5).unwrap().frame_id, 11);
        assert_eq!(q.poll(5).unwrap().frame_id, 12);

        // Gap in frame_id (missing 13) triggers keyframe gate and blocks 15 until IDR 16.
        assert!(q.push(mk(14, false)));
        assert!(q.push(mk(15, false)));
        assert!(q.poll(5).is_none());
        assert!(!q.push(mk(16, true)));
        assert_eq!(q.poll(5).unwrap().frame_id, 16);

        // Overflow past capacity (6) drops queue & demands keyframe instead of silent P-drop.
        assert!(!q.push(mk(20, true)));
        for id in 21..=25 {
            assert!(!q.push(mk(id, false)));
        }
        assert!(q.push(mk(26, false)));
        assert!(q.poll(5).is_none());
        assert!(q.needs_keyframe());
        assert!(!q.push(mk(30, true)));
        assert!(!q.needs_keyframe());
        q.mark_need_keyframe();
        assert!(q.needs_keyframe());
        q.set_surface_active(false);
        assert!(!q.needs_keyframe());
    }

    #[test]
    fn video_frame_queue_reset_for_reconnect_keeps_open_and_bumps_gen() {
        let mk = |stream_gen: u32, frame_id: u32, is_keyframe: bool| EncodedVideoFrame {
            codec: "hevc".into(),
            width: 1280,
            height: 720,
            stream_gen,
            frame_id,
            capture_ts_us: frame_id as u64 * 16_666,
            is_keyframe,
            is_hdr_10bit: false,
            data: vec![1, 2, 3],
        };

        let q = VideoFrameQueue::new();
        assert!(!q.push(mk(1, 0, true)));
        let before = q.poll(5).unwrap();
        assert_eq!(before.stream_gen, 1);

        q.reset_for_reconnect();
        // P-frame after reconnect must be rejected until a fresh keyframe arrives.
        assert!(q.push(mk(1, 1, false)));
        assert!(q.poll(5).is_none());

        // Fresh IDR arrives with stream_gen bumped so MediaCodec cleanly reconfigures.
        assert!(!q.push(mk(1, 0, true)));
        assert!(!q.push(mk(1, 1, false)));
        let after_idr = q.poll(5).unwrap();
        let after_p = q.poll(5).unwrap();
        assert_eq!(after_idr.stream_gen, 1001);
        assert_eq!(after_idr.frame_id, 0);
        assert_eq!(after_p.stream_gen, 1001);
        assert_eq!(after_p.frame_id, 1);
    }

    #[test]
    fn connected_pads_slot_tracking_stores_names_and_counts() {
        let mut pads: [Option<String>; 4] = [const { None }; 4];
        assert_eq!(pads.iter().filter(|p| p.is_some()).count(), 0);

        pads[0] = Some("Reach Virtual Xbox 360 Controller".into());
        assert_eq!(pads.iter().filter(|p| p.is_some()).count(), 1);
        assert_eq!(pads[0].as_deref(), Some("Reach Virtual Xbox 360 Controller"));

        pads[1] = Some("Xbox Wireless Controller".into());
        assert_eq!(pads.iter().filter(|p| p.is_some()).count(), 2);

        pads[0] = None;
        assert_eq!(pads.iter().filter(|p| p.is_some()).count(), 1);
        assert!(pads[0].is_none());
        assert_eq!(pads[1].as_deref(), Some("Xbox Wireless Controller"));
    }

    #[test]
    fn set_cursor_forwarding_returns_false_without_active_session() {
        assert!(!set_cursor_forwarding(true));
        assert!(!set_cursor_forwarding(false));
    }

    #[test]
    fn set_session_live_resize_returns_false_without_active_session() {
        assert!(!set_session_live_resize(true));
        assert!(!set_session_live_resize(false));
    }

    #[test]
    fn build_initial_display_request_respects_live_resize() {
        let target = compute_android_display_target(1080, 2340, 420, 60.0);
        let off = build_initial_display_request(false, &target, 0, 2500, 60_000);
        assert_eq!((off.width, off.height, off.scale_permille, off.refresh_mhz), (0, 0, 0, 60_000));

        let off_dpi = build_initial_display_request(false, &target, 125, 2500, 60_000);
        assert_eq!(
            (off_dpi.width, off_dpi.height, off_dpi.scale_permille, off_dpi.refresh_mhz),
            (0, 0, 1250, 60_000)
        );

        let on = build_initial_display_request(true, &target, 0, 2500, 60_000);
        assert_eq!(
            (on.width, on.height, on.scale_permille, on.refresh_mhz),
            (1080, 2340, 2500, 60_000)
        );
    }

    #[test]
    fn inactive_surface_drops_frames_without_keyframe_spam_and_recovers_on_resume() {
        let mk = |frame_id: u32, is_keyframe: bool| EncodedVideoFrame {
            codec: "hevc".into(),
            width: 1280,
            height: 720,
            stream_gen: 1,
            frame_id,
            capture_ts_us: frame_id as u64 * 16_666,
            is_keyframe,
            is_hdr_10bit: false,
            data: vec![1, 2, 3],
        };

        let q = VideoFrameQueue::new();
        assert!(!q.push(mk(0, true)));
        assert!(q.poll(5).is_some());

        // Background / audio-only keep-alive: drop frames silently without requesting keyframes.
        q.set_surface_active(false);
        assert!(!q.push(mk(1, false)));
        assert!(!q.push(mk(2, true)));
        assert!(q.poll(5).is_none());

        // Resume surface: wait for a fresh keyframe, then decode P-frames normally.
        q.set_surface_active(true);
        assert!(q.push(mk(3, false)));
        assert!(q.poll(5).is_none());
        assert!(!q.push(mk(4, true)));
        assert!(!q.push(mk(5, false)));
        assert_eq!(q.poll(5).unwrap().frame_id, 4);
        assert_eq!(q.poll(5).unwrap().frame_id, 5);
    }
}
