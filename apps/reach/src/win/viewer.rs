#![allow(dead_code, unsafe_op_in_unsafe_fn)]

use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use eframe::egui;
use hdrhistogram::Histogram;
use iroh::{EndpointAddr, EndpointId, RelayUrl, TransportAddr};
use reach_input::win_scancode_to_hid;
use reach_media::audio::{peak_dbfs, AudioOpusDecoder};
use reach_media::presenter_assets::{
    compute_aspect_fit_rect, compute_content_crop_and_dims, map_window_point_to_overlay,
    render_action_toast_overlay, render_clickable_quick_menu, render_corner_pill_overlay,
    render_drop_zone_overlay, render_reconnecting_overlay, render_stats_overlay,
    render_toast_overlay, render_transfer_progress_overlay, render_view_only_badge_overlay,
    ActionToastLayout, OverlayPlacement, QuickMenuAction, QuickMenuLayout, QuickMenuOverlayData,
    StatsOverlayData, ToastAction, TransferProgressOverlayData, CORNER_PILL_HEIGHT,
    CORNER_PILL_WIDTH,
};
use reach_media::{create_decoder_with_d3d11_hdr, supported_client_codecs, DecodedFrame};
use reach_net::abr::ClockSyncEstimator;
use reach_net::fec::{QueuedVideoFrame, Reassembler, VideoFrameQueue};
use reach_net::hosts::{CodecPref, PerHostSettings, PresentationMode, SavedHostStore};
use reach_net::reconnect::{DisconnectKind, ReconnectBackoff};
use reach_net::ticket::ConnectionTicket;
use reach_proto::control::{
    encode_frame, CaptureTarget, ClientCaps, ClientMsg, Codec, ColorTransfer, DisplayRequest,
    DragFileMeta, FrameDecoder, HdrStaticMetadata, HostMonitorInfo, HostMsg, HostWindowInfo,
    MouseButton, MouseMode, MouseModePolicy,
};
use reach_proto::datagram::{self, AudioHeader, DatagramKind, MouseAbs, MouseRel};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::Gdi::ValidateRect;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize, RegisterDragDrop, RevokeDragDrop, IDropTarget};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_CONTROL, VK_MENU,
};
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_MOUSELEAVE: u32 = 0x02A3;

use crate::state::{InitialAppLaunch, SharedHandle};
use crate::win::audio::WasapiPlayer;
use crate::win::client_dnd::{run_client_drag_out, DropTargetEvent, ViewerDropTarget};
use crate::win::client_input::{
    parse_raw_mouse_delta, register_raw_mouse, CursorShapeCache, LlKeyboardHook, MouseRelHistory,
    PointerLockController,
};
use crate::win::d3d11_presenter::D3D11Presenter;
use crate::win::test_card::TestCardController;

const WM_APP_FRAME: u32 = WM_APP + 1;
const WM_APP_STATS: u32 = WM_APP + 2;
const WM_APP_CLOSE: u32 = WM_APP + 3;
const WM_APP_HOST_EVENT: u32 = WM_APP + 4;
const WM_APP_DROP_EVENT: u32 = WM_APP + 5;
const WM_APP_LL_KEY: u32 = WM_APP + 6;
const TIMER_TICK_ID: usize = 1;

enum ToNet {
    Ctrl(ClientMsg),
    MouseAbs(MouseAbs),
    MouseRel(MouseRel),
    MuteSpeakers(bool),
}

enum HostEvent {
    CursorShape {
        id: u64,
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
        rgba: Vec<u8>,
    },
    CursorSet {
        id: Option<u64>,
    },
    MouseMode(MouseMode),
    StreamColor {
        is_hdr: bool,
        metadata: Option<HdrStaticMetadata>,
    },
    StreamStart {
        width: u32,
        height: u32,
    },
    CaptureSources {
        monitors: Vec<HostMonitorInfo>,
        windows: Vec<HostWindowInfo>,
        active_monitor_id: String,
        active_window_hwnd: Option<u64>,
        active_label: String,
    },
    DragOutOffer {
        offer_id: u64,
        files: Vec<DragFileMeta>,
    },
    Reconnecting {
        attempt: u32,
        remaining_secs: u64,
        detail: String,
    },
    Reconnected,
    SessionPermissions {
        allow_input: bool,
        allow_files: bool,
        allow_clipboard: bool,
        allow_mic_gamepads: bool,
    },
    AppLaunchResult {
        launched: bool,
        message: String,
    },
}

type SessionConnSlot = Arc<Mutex<Option<(iroh::endpoint::Connection, tokio::runtime::Handle)>>>;

type ToastCallback = Box<dyn FnOnce() + Send>;

struct ActiveActionToast {
    title: String,
    detail: String,
    accent: [u8; 4],
    primary_label: Option<&'static str>,
    primary_cb: Option<ToastCallback>,
    secondary_label: Option<&'static str>,
    secondary_cb: Option<ToastCallback>,
    created_at: Instant,
    ttl: Duration,
}

#[derive(Clone)]
struct ViewerShared {
    base_title: String,
    is_local_loopback: bool,
    connected: bool,
    reconnecting: Option<(u32, u64, String)>,
    error: Option<String>,
    decoder_name: String,
    codec: Option<Codec>,
    stream_size: (u32, u32),
    stream_declared_size: (u32, u32),
    stream_refresh_hz: u32,
    stream_hdr: bool,
    resize_frozen: bool,
    fps: u64,
    decode_p50_ms: f64,
    decode_p99_ms: f64,
    cap_ms: f64,
    enc_ms: f64,
    net_ms: f64,
    present_ms: f64,
    bitrate_mbps: f64,
    target_bitrate_mbps: f64,
    rtt_ms: f64,
    fec_recovered: u64,
    frames_lost: u64,
    audio_pkts_s: u64,
    audio_peak_dbfs: f32,
    path: crate::net_cfg::PathSummary,
    stats_line: String,
    overlay_dirty: bool,
}

impl Default for ViewerShared {
    fn default() -> Self {
        Self {
            base_title: "Reach Stream Viewer".into(),
            is_local_loopback: false,
            connected: false,
            reconnecting: None,
            error: None,
            decoder_name: "init".into(),
            codec: None,
            stream_size: (0, 0),
            stream_declared_size: (0, 0),
            stream_refresh_hz: 60,
            stream_hdr: false,
            resize_frozen: false,
            fps: 0,
            decode_p50_ms: 0.0,
            decode_p99_ms: 0.0,
            cap_ms: 0.0,
            enc_ms: 0.0,
            net_ms: 0.0,
            present_ms: 0.0,
            bitrate_mbps: 0.0,
            target_bitrate_mbps: 0.0,
            rtt_ms: 0.0,
            fec_recovered: 0,
            frames_lost: 0,
            audio_pkts_s: 0,
            audio_peak_dbfs: -120.0,
            path: Default::default(),
            stats_line: "Connecting...".into(),
            overlay_dirty: true,
        }
    }
}

pub struct WinViewerController {
    hwnd_raw: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    to_net: mpsc::Sender<ToNet>,
    win_thread: Option<std::thread::JoinHandle<()>>,
    net_thread: Option<std::thread::JoinHandle<()>>,
}

impl WinViewerController {
    pub fn start(
        ticket: ConnectionTicket,
        is_local_loopback: bool,
        prefs: PerHostSettings,
        target_device: String,
        initial_launch_app: Option<InitialAppLaunch>,
        shared: SharedHandle,
        ctx: egui::Context,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let hwnd_raw = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel::<ToNet>();
        let (host_ev_tx, host_ev_rx) = mpsc::channel::<HostEvent>();
        let latest_frame: Arc<Mutex<Option<DecodedFrame>>> = Arc::new(Mutex::new(None));
        let drag_in_accepted = Arc::new(AtomicBool::new(true));
        let session_conn: SessionConnSlot = Arc::new(Mutex::new(None));
        let latest_display_req: Arc<Mutex<Option<DisplayRequest>>> = Arc::new(Mutex::new(None));
        let mic_capture_armed = Arc::new(AtomicBool::new(false));
        let mic_transmitting = Arc::new(AtomicBool::new(false));
        let mic_level_permille = Arc::new(AtomicU32::new(0));
        let (dev_tx, dev_rx) = mpsc::sync_channel::<Option<ID3D11Device>>(1);

        let base_title = if is_local_loopback {
            format!("Reach Local Test Viewer — {}", ticket.host_name)
        } else {
            match &initial_launch_app {
                Some(InitialAppLaunch::SeamlessApp { app_name, .. }) => {
                    format!("{app_name} — {}", ticket.host_name)
                }
                Some(InitialAppLaunch::SeamlessWindow { title, .. }) => {
                    format!("{title} — {}", ticket.host_name)
                }
                _ => format!("Reach — {}", ticket.host_name),
            }
        };

        let v_shared = Arc::new(Mutex::new(ViewerShared {
            base_title: base_title.clone(),
            is_local_loopback,
            ..Default::default()
        }));

        if let Ok(mut g) = shared.lock() {
            g.viewer_open = true;
            g.streaming_client = true;
            g.client_status_line = format!("Connecting to {}...", ticket.host_name);
        }

        let mute_initial = is_local_loopback || !prefs.audio_enabled;
        let test_card = if is_local_loopback {
            Some(TestCardController::start(target_device))
        } else {
            None
        };

        let stop_win = stop.clone();
        let closed_win = closed.clone();
        let vs_win = v_shared.clone();
        let shared_win = shared.clone();
        let to_net_win = tx.clone();
        let latest_win = latest_frame.clone();
        let hwnd_win = hwnd_raw.clone();
        let ctx_win = ctx.clone();
        let prefs_win = prefs.clone();
        let endpoint_id_win = ticket.endpoint_id.clone();
        let drag_acc_win = drag_in_accepted.clone();
        let sess_win = session_conn.clone();
        let disp_req_win = latest_display_req.clone();
        let mic_arm_win = mic_capture_armed.clone();
        let mic_tx_win = mic_transmitting.clone();
        let mic_lvl_win = mic_level_permille.clone();

        let win_thread = std::thread::Builder::new()
            .name("reach-win-d3d11-window".into())
            .spawn(move || {
                if let Err(e) = run_d3d11_window(
                    base_title,
                    endpoint_id_win,
                    is_local_loopback,
                    prefs_win,
                    mute_initial,
                    test_card,
                    stop_win.clone(),
                    closed_win.clone(),
                    vs_win.clone(),
                    shared_win.clone(),
                    to_net_win,
                    host_ev_rx,
                    drag_acc_win,
                    sess_win,
                    disp_req_win,
                    latest_win,
                    hwnd_win,
                    dev_tx,
                    mic_arm_win,
                    mic_tx_win,
                    mic_lvl_win,
                    ctx_win.clone(),
                ) {
                    tracing::error!("D3D11 viewer window failed: {e:#}");
                    if let Ok(mut sg) = shared_win.lock() {
                        sg.client_status_line = format!("D3D11 viewer error: {e:#}");
                    }
                }
                stop_win.store(true, Ordering::Relaxed);
                closed_win.store(true, Ordering::Relaxed);
                if let Ok(mut sg) = shared_win.lock() {
                    sg.viewer_open = false;
                    sg.streaming_client = false;
                }
                ctx_win.request_repaint();
            })
            .ok();

        let stop_net = stop.clone();
        let closed_net = closed.clone();
        let vs_net = v_shared.clone();
        let shared_net = shared.clone();
        let hwnd_net = hwnd_raw.clone();
        let latest_net = latest_frame.clone();
        let ctx_net = ctx.clone();
        let drag_acc_net = drag_in_accepted;
        let sess_net = session_conn;
        let disp_req_net = latest_display_req;
        let mic_arm_net = mic_capture_armed;
        let mic_tx_net = mic_transmitting;
        let mic_lvl_net = mic_level_permille;

        let net_thread = std::thread::Builder::new()
            .name("reach-win-viewer".into())
            .spawn(move || {
                let rt = match tokio::runtime::Runtime::new() {
                    Ok(r) => r,
                    Err(e) => {
                        if let Ok(mut g) = vs_net.lock() {
                            g.error = Some(format!("{e:#}"));
                        }
                        closed_net.store(true, Ordering::Relaxed);
                        return;
                    }
                };
                if let Err(e) = rt.block_on(run_viewer_client(
                    ticket,
                    is_local_loopback,
                    prefs,
                    mute_initial,
                    initial_launch_app,
                    rx,
                    host_ev_tx,
                    drag_acc_net,
                    sess_net,
                    disp_req_net,
                    dev_rx,
                    latest_net,
                    hwnd_net.clone(),
                    stop_net.clone(),
                    closed_net.clone(),
                    vs_net.clone(),
                    shared_net.clone(),
                    mic_arm_net,
                    mic_tx_net,
                    mic_lvl_net,
                    ctx_net.clone(),
                )) {
                    tracing::warn!("Windows viewer exited: {e:#}");
                    if let Ok(mut g) = vs_net.lock() {
                        g.error = Some(format!("{e:#}"));
                        g.stats_line = format!("Disconnected: {e}");
                        g.overlay_dirty = true;
                    }
                    if let Ok(mut sg) = shared_net.lock() {
                        sg.client_status_line = format!("Viewer disconnected: {e}");
                    }
                }
                let raw = hwnd_net.load(Ordering::Relaxed);
                if raw != 0 {
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(raw as *mut c_void)),
                            WM_APP_CLOSE,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
                if let Ok(mut sg) = shared_net.lock() {
                    sg.streaming_client = false;
                    sg.viewer_open = false;
                }
                ctx_net.request_repaint();
            })
            .ok();

        Self {
            hwnd_raw,
            stop,
            closed,
            to_net: tx,
            win_thread,
            net_thread,
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    pub fn wait_until_closed(&mut self) {
        if let Some(t) = self.win_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.net_thread.take() {
            let _ = t.join();
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.closed.store(true, Ordering::Relaxed);
        let _ = self.to_net.send(ToNet::Ctrl(ClientMsg::ReleaseAll));
        let _ = self.to_net.send(ToNet::Ctrl(ClientMsg::Goodbye));
        let raw = self.hwnd_raw.load(Ordering::Relaxed);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(raw as *mut c_void)),
                    WM_APP_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
        if let Some(t) = self.win_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.net_thread.take() {
            let _ = t.join();
        }
    }

    /// Native Win32 window runs its own D3D11 loop; nothing to draw inside `egui`.
    pub fn show_viewport(&mut self, _ctx: &egui::Context, _shared: &SharedHandle) {}
}

impl Drop for WinViewerController {
    fn drop(&mut self) {
        self.stop();
    }
}

struct WindowState {
    hwnd: HWND,
    presenter: D3D11Presenter,
    stop: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    vs: Arc<Mutex<ViewerShared>>,
    shared: SharedHandle,
    to_net: mpsc::Sender<ToNet>,
    host_ev_rx: mpsc::Receiver<HostEvent>,
    drop_ev_rx: mpsc::Receiver<DropTargetEvent>,
    ll_key_tx: mpsc::Sender<(u16, bool)>,
    ll_key_rx: mpsc::Receiver<(u16, bool)>,
    drag_in_accepted: Arc<AtomicBool>,
    session_conn: SessionConnSlot,
    latest_display_req: Arc<Mutex<Option<DisplayRequest>>>,
    latest_frame: Arc<Mutex<Option<DecodedFrame>>>,
    is_local_loopback: bool,
    endpoint_id: String,
    max_bitrate_mbps: u32,
    live_resize: bool,
    forward_input: bool,
    host_allow_input: bool,
    host_allow_files: bool,
    host_allow_clipboard: bool,
    host_allow_mic_gamepads: bool,
    forward_all_kb: bool,
    focused: bool,
    mute_speakers: bool,
    mic_enabled: bool,
    mic_ptt_mode: bool,
    ptt_hotkey: crate::prefs::PttHotkeyPreset,
    ptt_held: bool,
    mic_capture_armed: Arc<AtomicBool>,
    mic_transmitting: Arc<AtomicBool>,
    mic_level_permille: Arc<AtomicU32>,
    last_meter_draw: Instant,
    restart_confirm_until: Option<Instant>,
    show_overlay: bool,
    crisp_text: bool,
    codec_pref: CodecPref,
    codec_supported: [bool; 3],
    present_ms_ema: f64,
    quick_menu_open: bool,
    quick_menu_layout: QuickMenuLayout,
    quick_menu_hovered: Option<QuickMenuAction>,
    corner_pill_hovered: bool,
    last_corner_pill_pref: bool,
    toast: Option<(String, String, [u8; 4], Instant)>,
    action_toast: Option<ActiveActionToast>,
    action_toast_layout: ActionToastLayout,
    action_toast_hovered: Option<ToastAction>,
    drag_hover_files: Option<usize>,
    last_drag_accepted_drawn: bool,
    active_transfer_pill: Option<TransferProgressOverlayData>,
    last_transfer_poll: Instant,
    last_remote_url_seq: u64,
    latest_copied_url: Option<String>,
    last_completed_transfer_id: u64,
    simulate_fullscreen: bool,
    test_card: Option<TestCardController>,
    last_phys: (u32, u32),
    target_hz: u32,
    default_target_hz: u32,
    target_fps_override: u32,
    mon_hz: u32,
    display_scale_pct: u16,
    hdr_enabled: bool,
    last_sent_req: Option<DisplayRequest>,
    last_resize_at: Option<Instant>,
    abs_seq: u32,
    rel_history: MouseRelHistory,
    pointer_lock: PointerLockController,
    cursor_cache: CursorShapeCache,
    ll_hook: LlKeyboardHook,
    held_keys: HashSet<u16>,
    left_btn_down: bool,
    tracking_leave: bool,
    last_mouse_px: (i32, i32),
    drag_out_probe_last: Instant,
    remote_monitors: Vec<HostMonitorInfo>,
    remote_windows: Vec<HostWindowInfo>,
    active_monitor_id: String,
    active_window_hwnd: Option<u64>,
    remote_active_label: String,
    last_title: String,
    egui_ctx: egui::Context,
}

impl WindowState {
    fn sync_overlay_and_title(&mut self, force_overlay: bool) {
        let Ok(mut g) = self.vs.lock() else { return };
        let need_ov = force_overlay || g.overlay_dirty;
        let snap = g.clone();
        if need_ov {
            g.overlay_dirty = false;
        }
        drop(g);

        let mode_lbl = self.presenter.present_mode_label();
        let color_lbl = self.presenter.color_path_label();
        let lock_tag = if self.pointer_lock.locked { " [LOCKED]" } else { "" };
        let fw_tag = if self.forward_all_kb { " [FW-ALL]" } else { "" };
        let vo_tag = if !self.host_allow_input { " [VIEW-ONLY]" } else { "" };
        let target_tag = if self.remote_active_label.is_empty() {
            String::new()
        } else {
            format!(" [{}]", self.remote_active_label)
        };
        let reconn_tag = snap
            .reconnecting
            .as_ref()
            .map(|(attempt, rem, _)| format!(" | RECONNECTING #{attempt} ({rem}s)"))
            .unwrap_or_default();
        let new_title = format!(
            "{}{} | {} | {} | {} fps ({}Hz){} | {}{}{}{}{}{}  (Ctrl+Alt+H menu)",
            snap.base_title,
            target_tag,
            mode_lbl,
            color_lbl,
            snap.fps,
            snap.stream_refresh_hz,
            if snap.stream_hdr { " HDR10" } else { "" },
            if !self.host_allow_input {
                "VIEW-ONLY"
            } else if self.forward_input {
                "Input:ON"
            } else {
                "Input:OFF"
            },
            lock_tag,
            fw_tag,
            vo_tag,
            if self.mute_speakers { " [Muted]" } else { "" },
            reconn_tag,
        );
        if new_title != self.last_title {
            self.last_title = new_title.clone();
            let wide: Vec<u16> = new_title.encode_utf16().chain(Some(0)).collect();
            unsafe {
                let _ = SetWindowTextW(self.hwnd, PCWSTR(wide.as_ptr()));
            }
        }

        let drag_accepted_now = self.drag_in_accepted.load(Ordering::Relaxed);
        self.presenter
            .set_drop_zone_highlight(self.drag_hover_files.map(|_| drag_accepted_now));

        let show_pill = self.show_corner_pill_pref();
        let want_overlay = snap.reconnecting.is_some()
            || self.quick_menu_open
            || self.drag_hover_files.is_some()
            || self.show_overlay
            || self.action_toast.is_some()
            || self.active_transfer_pill.is_some()
            || self.toast.is_some()
            || !self.host_allow_input
            || show_pill;
        if want_overlay && need_ov {
            let path_label = if let Some(err) = &snap.error {
                format!("ERR: {err}")
            } else if snap.path.is_known() {
                snap.path.short_badge.clone()
            } else if snap.connected {
                "CONNECTED".into()
            } else {
                "CONNECTING".into()
            };
            let surf = if let Some((attempt, rem, detail)) = &snap.reconnecting {
                render_reconnecting_overlay(&snap.base_title, *attempt, *rem, detail)
            } else if self.quick_menu_open {
                let (inbox_label, active_transfers) = self
                    .shared
                    .lock()
                    .ok()
                    .and_then(|g| g.file_mgr.clone())
                    .map(|m| {
                        let dir = m.inbox_dir();
                        let name = dir
                            .file_name()
                            .and_then(|s| s.to_str())
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| dir.display().to_string());
                        (name, m.active_count())
                    })
                    .unwrap_or_else(|| ("Reach Inbox".into(), 0));
                let active_monitor_idx = self
                    .remote_monitors
                    .iter()
                    .position(|m| !self.active_monitor_id.is_empty() && m.id == self.active_monitor_id);
                let active_window_idx = self
                    .active_window_hwnd
                    .and_then(|h| self.remote_windows.iter().position(|w| w.hwnd == h));
                let mouse_policy = match self.pointer_lock.policy {
                    MouseModePolicy::Auto => 0,
                    MouseModePolicy::ForceAbsolute => 1,
                    MouseModePolicy::ForceRelative => 2,
                };
                let qdata = QuickMenuOverlayData {
                    host_name: snap.base_title.clone(),
                    path_label,
                    is_direct: matches!(snap.path.kind, crate::net_cfg::PathKind::Direct),
                    rtt_ms: snap.rtt_ms,
                    target_fps: self.target_fps_override,
                    stream_fps: snap.fps as u32,
                    low_latency_mode: self.presenter.presentation_mode()
                        == PresentationMode::LowestLatency,
                    crisp_text: self.crisp_text,
                    codec_pref: codec_pref_to_u8(self.codec_pref),
                    codec_supported: self.codec_supported,
                    live_resize: self.live_resize,
                    audio_muted: self.mute_speakers,
                    mic_supported: !self.is_local_loopback && self.host_allow_mic_gamepads,
                    mic_enabled: self.mic_enabled,
                    mic_ptt_mode: self.mic_ptt_mode,
                    ptt_key_label: self.ptt_hotkey.short_label().to_string(),
                    mic_transmitting: self.mic_transmitting.load(Ordering::Relaxed),
                    mic_level: self.mic_level_permille.load(Ordering::Relaxed) as f32 / 1000.0,
                    stats_enabled: self.show_overlay,
                    forward_keys: self.forward_all_kb,
                    mouse_policy,
                    mouse_locked: self.pointer_lock.locked,
                    monitors: self
                        .remote_monitors
                        .iter()
                        .take(4)
                        .map(|m| {
                            if m.is_virtual {
                                format!("Virtual {}x{}", m.width, m.height)
                            } else if !m.name.is_empty() {
                                m.name.clone()
                            } else {
                                m.id.clone()
                            }
                        })
                        .collect(),
                    active_monitor_idx,
                    windows: self
                        .remote_windows
                        .iter()
                        .take(4)
                        .map(|w| {
                            if !w.title.is_empty() {
                                w.title.clone()
                            } else {
                                w.app_name.clone()
                            }
                        })
                        .collect(),
                    active_window_idx,
                    active_target_label: if self.remote_active_label.is_empty() {
                        "Primary / Virtual".into()
                    } else {
                        self.remote_active_label.clone()
                    },
                    inbox_label,
                    active_transfers,
                    has_copied_url: self.latest_copied_url.is_some(),
                    restart_confirm_armed: self
                        .restart_confirm_until
                        .is_some_and(|u| Instant::now() < u),
                    is_local_loopback: self.is_local_loopback,
                    view_only: !self.host_allow_input,
                    hovered: self.quick_menu_hovered,
                };
                let (surf, layout) = render_clickable_quick_menu(&qdata);
                self.quick_menu_layout = layout;
                surf
            } else if let Some(count) = self.drag_hover_files {
                self.last_drag_accepted_drawn = drag_accepted_now;
                render_drop_zone_overlay(&snap.base_title, count, drag_accepted_now)
            } else if self.show_overlay {
                let audio_label = if self.mute_speakers {
                    "Muted (Ctrl+Alt+A)".into()
                } else {
                    format!("{} pkt/s ({:.1} dBFS)", snap.audio_pkts_s, snap.audio_peak_dbfs)
                };
                let mouse_mode_label = if !self.forward_input {
                    "Paused (Ctrl+Alt+I)".into()
                } else {
                    format!(
                        "{}{}{}",
                        self.pointer_lock.policy_short_label(),
                        if self.pointer_lock.locked { " [LOCKED]" } else { "" },
                        if self.forward_all_kb { " [FW-ALL]" } else { "" }
                    )
                };
                let ov_data = StatsOverlayData {
                    path_label,
                    is_direct: matches!(snap.path.kind, crate::net_cfg::PathKind::Direct),
                    presenter_label: "D3D11".into(),
                    present_mode_label: mode_lbl.into(),
                    low_latency_mode: self.presenter.presentation_mode()
                        == PresentationMode::LowestLatency,
                    color_path_label: color_lbl.into(),
                    decoder_name: snap.decoder_name.clone(),
                    codec_label: {
                        let base = snap
                            .codec
                            .map(|c| format!("{c:?}").to_uppercase())
                            .unwrap_or_else(|| "--".into());
                        format!(
                            "{base}@{}Hz{}",
                            snap.stream_refresh_hz,
                            if snap.stream_hdr { " HDR10" } else { "" }
                        )
                    },
                    width: snap.stream_size.0,
                    height: snap.stream_size.1,
                    fps: snap.fps as u32,
                    dec_p50_ms: snap.decode_p50_ms,
                    dec_p99_ms: snap.decode_p99_ms,
                    cap_ms: snap.cap_ms,
                    enc_ms: snap.enc_ms,
                    net_ms: snap.net_ms,
                    present_ms: snap.present_ms,
                    bitrate_mbps: snap.bitrate_mbps,
                    target_bitrate_mbps: snap.target_bitrate_mbps,
                    crisp_text: self.crisp_text,
                    rtt_ms: snap.rtt_ms,
                    fec_recovered: snap.fec_recovered,
                    fec_lost: snap.frames_lost,
                    audio_label,
                    mouse_mode_label,
                    resize_frozen: snap.resize_frozen,
                };
                render_stats_overlay(&ov_data)
            } else if let Some(at) = &self.action_toast {
                let (surf, layout) = render_action_toast_overlay(
                    &at.title,
                    &at.detail,
                    at.accent,
                    at.primary_label,
                    at.secondary_label,
                    self.action_toast_hovered,
                );
                self.action_toast_layout = layout;
                surf
            } else if let Some(tp) = &self.active_transfer_pill {
                render_transfer_progress_overlay(tp)
            } else if let Some((title, detail, accent, _)) = &self.toast {
                render_toast_overlay(title, detail, *accent)
            } else if !self.host_allow_input {
                render_view_only_badge_overlay()
            } else if show_pill {
                render_corner_pill_overlay(self.corner_pill_hovered)
            } else {
                unreachable!()
            };
            let _ = self.presenter.update_overlay(&surf);
        }
    }

    fn mark_overlay_dirty(&self) {
        if let Ok(mut g) = self.vs.lock() {
            g.overlay_dirty = true;
        }
    }

    fn show_toast(&mut self, title: &str, detail: &str, accent: [u8; 4]) {
        self.toast = Some((title.to_string(), detail.to_string(), accent, Instant::now()));
        self.mark_overlay_dirty();
    }

    fn show_action_toast(&mut self, toast: ActiveActionToast) {
        self.action_toast = Some(toast);
        self.action_toast_hovered = None;
        self.mark_overlay_dirty();
    }

    fn handle_action_toast_click(&mut self, action: ToastAction) {
        let Some(mut at) = self.action_toast.take() else {
            return;
        };
        self.action_toast_hovered = None;
        self.mark_overlay_dirty();
        match action {
            ToastAction::Primary => {
                if let Some(cb) = at.primary_cb.take() {
                    cb();
                }
            }
            ToastAction::Secondary => {
                if let Some(cb) = at.secondary_cb.take() {
                    cb();
                }
            }
            ToastAction::Dismiss => {}
        }
        self.present_now();
    }

    fn refresh_latest_copied_url(&mut self) {
        let from_local = arboard::Clipboard::new()
            .ok()
            .and_then(|mut cb| cb.get_text().ok())
            .and_then(|t| reach_files::extract_handoff_url(&t));
        let from_remote = self
            .shared
            .lock()
            .ok()
            .and_then(|g| g.file_mgr.clone())
            .and_then(|m| m.clipboard().latest_remote_url().map(|(_, u)| u));
        self.latest_copied_url = from_local.or(from_remote);
    }

    fn open_file_picker_and_send(&mut self) {
        let ftx = self.shared.lock().ok().and_then(|g| g.client_file_tx.clone());
        let Some(ftx) = ftx else {
            self.show_toast("File Transfer", "Session file bridge not ready yet", [230, 175, 55, 255]);
            return;
        };
        let host_label = self
            .vs
            .lock()
            .ok()
            .map(|g| g.base_title.clone())
            .unwrap_or_else(|| "host".into());
        self.show_toast("File Picker", "Choose files to send to host Inbox", [56, 152, 236, 255]);
        std::thread::Builder::new()
            .name("reach-win-file-picker".into())
            .spawn(move || {
                if let Some(paths) = rfd::FileDialog::new()
                    .set_title(&format!("Send Files to {host_label}"))
                    .pick_files()
                {
                    for path in paths {
                        let _ = ftx.send(crate::net_cfg::OutboundFileRequest {
                            path,
                            purpose: reach_files::FileTransferPurpose::Standard,
                        });
                    }
                }
            })
            .ok();
    }

    fn preserve_aspect(&self) -> bool {
        true
    }

    fn video_rect_px(&self) -> (f32, f32, f32, f32) {
        let (ww, wh) = self.presenter.size();
        let (sw, sh) = self.vs.lock().map(|g| g.stream_size).unwrap_or((ww, wh));
        let r = compute_aspect_fit_rect(sw, sh, ww, wh, self.preserve_aspect());
        let fw = ww.max(1) as f32;
        let fh = wh.max(1) as f32;
        let left = r[0] * fw;
        let top = r[1] * fh;
        let w = ((r[2] - r[0]) * fw).max(1.0);
        let h = ((r[3] - r[1]) * fh).max(1.0);
        (left, top, w, h)
    }

    fn map_point_norm(&self, x: i32, y: i32) -> (u16, u16) {
        let (l, t, w, h) = self.video_rect_px();
        let nx = ((x as f32 - l) / w).clamp(0.0, 1.0);
        let ny = ((y as f32 - t) / h).clamp(0.0, 1.0);
        ((nx * 65535.0) as u16, (ny * 65535.0) as u16)
    }

    fn release_held(&mut self) {
        if !self.held_keys.is_empty() {
            self.held_keys.clear();
            let _ = self.to_net.send(ToNet::Ctrl(ClientMsg::ReleaseAll));
        }
    }

    fn send_resize_sync_now(&mut self) {
        let dpi = unsafe { GetDpiForWindow(self.hwnd).max(96) };
        let native_permille = ((dpi as f32 / 96.0) * 1000.0).round() as u16;
        let ov = reach_net::hosts::PerHostSettings::normalize_display_scale_pct(
            self.display_scale_pct,
        );
        let scale_permille = if ov > 0 {
            ov * 10
        } else {
            native_permille.clamp(500, 3000)
        };
        let req = DisplayRequest {
            width: self.last_phys.0,
            height: self.last_phys.1,
            scale_permille,
            refresh_mhz: self.target_hz * 1000,
        };
        self.last_resize_at = None;
        self.last_sent_req = Some(req);
        if let Ok(mut g) = self.latest_display_req.lock() {
            *g = Some(req);
        }
        let _ = self.to_net.send(ToNet::Ctrl(ClientMsg::Resize(req)));
        let _ = self.to_net.send(ToNet::Ctrl(ClientMsg::ForceResize));
    }

    fn show_corner_pill_pref(&self) -> bool {
        self.shared
            .lock()
            .ok()
            .map(|g| g.ui_prefs.show_viewer_corner_pill)
            .unwrap_or(false)
    }

    fn sync_mic_atomics(&mut self) {
        let allowed = !self.is_local_loopback && self.host_allow_mic_gamepads;
        let armed = allowed && self.mic_enabled;
        let tx = armed && (!self.mic_ptt_mode || self.ptt_held);
        self.mic_capture_armed.store(armed, Ordering::Release);
        self.mic_transmitting.store(tx, Ordering::Release);
    }

    fn set_quick_menu_open(&mut self, open: bool) {
        if self.quick_menu_open == open {
            return;
        }
        self.quick_menu_open = open;
        self.quick_menu_hovered = None;
        self.restart_confirm_until = None;
        if open {
            self.ptt_held = false;
            self.sync_mic_atomics();
            self.refresh_latest_copied_url();
            self.left_btn_down = false;
            self.ll_hook.uninstall();
            self.pointer_lock.release();
            self.rel_history.clear();
            self.release_held();
            self.cursor_cache.apply_now(false, false);
            if !self.is_local_loopback {
                let _ = self.to_net.send(ToNet::Ctrl(ClientMsg::ListCaptureSources));
            }
        } else if !self.is_local_loopback {
            if self.forward_all_kb && self.focused {
                let _ = self
                    .ll_hook
                    .install(self.hwnd, WM_APP_LL_KEY, self.ll_key_tx.clone());
            }
            self.pointer_lock
                .sync_lock(self.hwnd, self.forward_input, self.focused);
            self.cursor_cache
                .apply_now(self.pointer_lock.locked, !self.is_local_loopback);
        }
        self.mark_overlay_dirty();
        self.present_now();
    }

    fn handle_quick_menu_action(&mut self, action: QuickMenuAction) -> bool {
        match action {
            QuickMenuAction::Close => {
                self.set_quick_menu_open(false);
            }
            QuickMenuAction::SetTargetFps(fps) if !self.is_local_loopback => {
                self.target_fps_override = fps;
                self.target_hz = if fps > 0 { fps.clamp(30, 144) } else { self.mon_hz };
                let _ = self.to_net.send(ToNet::Ctrl(ClientMsg::SetVideoColorPrefs {
                    target_refresh_mhz: self.target_hz * 1000,
                    hdr_p010_supported: true,
                    hdr_enabled: self.hdr_enabled,
                }));
                self.mark_overlay_dirty();
                self.present_now();
            }
            QuickMenuAction::SetVideoCodec(code) if !self.is_local_loopback => {
                let next = u8_to_codec_pref(code);
                self.codec_pref = next;
                let _ = self.to_net.send(ToNet::Ctrl(ClientMsg::SetVideoCodec {
                    codec: next.forced(),
                }));
                if let Ok(mut store) = SavedHostStore::load(crate::identity::saved_hosts_path()) {
                    if let Some(h) = store.get(&self.endpoint_id) {
                        let mut s = h.settings.clone();
                        s.codec = next;
                        let _ = store.update_settings(&self.endpoint_id, s);
                        if let Ok(mut g) = self.shared.lock() {
                            g.saved_hosts = store.hosts().to_vec();
                        }
                    }
                }
                self.show_toast(
                    "Video Codec",
                    &format!("Switching live to {}", next.label()),
                    [96, 165, 250, 255],
                );
                self.mark_overlay_dirty();
                self.present_now();
            }
            QuickMenuAction::SetVideoCodec(_) => {}
            QuickMenuAction::ToggleCrispText => {
                self.crisp_text = !self.crisp_text;
                self.presenter.set_crisp_text(self.crisp_text);
                if let Ok(mut g) = self.shared.lock() {
                    g.ui_prefs.crisp_text_sharpening = self.crisp_text;
                    g.ui_prefs.save(&crate::identity::ui_prefs_path());
                }
                self.show_toast(
                    "Crisp Text",
                    if self.crisp_text {
                        "GPU CAS sharpening: ON"
                    } else {
                        "GPU CAS sharpening: OFF"
                    },
                    [56, 152, 236, 255],
                );
                self.mark_overlay_dirty();
                self.present_now();
            }
            QuickMenuAction::SetLowLatency(low) => {
                let next = if low {
                    PresentationMode::LowestLatency
                } else {
                    PresentationMode::Smooth
                };
                self.presenter.set_presentation_mode(next);
                self.mark_overlay_dirty();
                self.present_now();
            }
            QuickMenuAction::ToggleAudio => {
                self.mute_speakers = !self.mute_speakers;
                let _ = self.to_net.send(ToNet::MuteSpeakers(self.mute_speakers));
                self.mark_overlay_dirty();
                self.present_now();
            }
            QuickMenuAction::ToggleMic if !self.is_local_loopback && self.host_allow_mic_gamepads => {
                self.mic_enabled = !self.mic_enabled;
                if !self.mic_enabled {
                    self.ptt_held = false;
                }
                self.sync_mic_atomics();
                let _ = self.to_net.send(ToNet::Ctrl(ClientMsg::MicEnable {
                    enabled: self.mic_enabled,
                    sample_rate: reach_media::audio::MIC_SAMPLE_RATE,
                    channels: 1,
                }));
                self.mark_overlay_dirty();
                self.present_now();
            }
            QuickMenuAction::ToggleMicMode if !self.is_local_loopback && self.host_allow_mic_gamepads => {
                self.mic_ptt_mode = !self.mic_ptt_mode;
                self.ptt_held = false;
                if self.mic_ptt_mode && !self.mic_enabled {
                    self.mic_enabled = true;
                    let _ = self.to_net.send(ToNet::Ctrl(ClientMsg::MicEnable {
                        enabled: true,
                        sample_rate: reach_media::audio::MIC_SAMPLE_RATE,
                        channels: 1,
                    }));
                }
                self.sync_mic_atomics();
                if let Ok(mut g) = self.shared.lock() {
                    g.ui_prefs.mic_push_to_talk = self.mic_ptt_mode;
                    g.ui_prefs.save(&crate::identity::ui_prefs_path());
                }
                self.mark_overlay_dirty();
                self.present_now();
            }
            QuickMenuAction::CyclePttKey => {
                self.ptt_hotkey = self.ptt_hotkey.next();
                self.ptt_held = false;
                self.sync_mic_atomics();
                if let Ok(mut g) = self.shared.lock() {
                    g.ui_prefs.ptt_hotkey = self.ptt_hotkey.id().to_string();
                    g.ui_prefs.save(&crate::identity::ui_prefs_path());
                }
                self.mark_overlay_dirty();
                self.present_now();
            }
            QuickMenuAction::RequestRestartHost if !self.is_local_loopback && self.host_allow_input => {
                let confirmed = self
                    .restart_confirm_until
                    .is_some_and(|u| Instant::now() < u);
                if confirmed {
                    self.restart_confirm_until = None;
                    let _ = self.to_net.send(ToNet::Ctrl(ClientMsg::RestartHostPc));
                    self.set_quick_menu_open(false);
                    self.show_toast(
                        "Restart Host PC",
                        "Restart requested — auto-reconnect armed (90s)",
                        [251, 191, 36, 255],
                    );
                    self.present_now();
                } else {
                    self.restart_confirm_until = Some(Instant::now() + Duration::from_secs(4));
                    self.mark_overlay_dirty();
                    self.present_now();
                }
            }
            QuickMenuAction::ToggleMic
            | QuickMenuAction::ToggleMicMode
            | QuickMenuAction::RequestRestartHost
            | QuickMenuAction::SetTargetFps(_) => {}
            QuickMenuAction::ToggleHud => {
                self.show_overlay = !self.show_overlay;
                self.mark_overlay_dirty();
                self.present_now();
            }
            QuickMenuAction::ToggleForwardKeys if !self.is_local_loopback => {
                self.forward_all_kb = !self.forward_all_kb;
                if self.forward_all_kb {
                    self.forward_input = true;
                }
                self.mark_overlay_dirty();
                self.present_now();
            }
            QuickMenuAction::ToggleForwardKeys => {}
            QuickMenuAction::SetMousePolicy(pol) if !self.is_local_loopback => {
                let next = match pol {
                    1 => MouseModePolicy::ForceAbsolute,
                    2 => MouseModePolicy::ForceRelative,
                    _ => MouseModePolicy::Auto,
                };
                self.pointer_lock.policy = next;
                let _ = self.to_net.send(ToNet::Ctrl(ClientMsg::SetMouseModePolicy(next)));
                self.mark_overlay_dirty();
                self.present_now();
            }
            QuickMenuAction::SetMousePolicy(_) => {}
            QuickMenuAction::UnlockMouse => {
                self.forward_input = false;
                self.forward_all_kb = false;
                self.ll_hook.uninstall();
                self.pointer_lock.release();
                self.rel_history.clear();
                self.release_held();
                self.cursor_cache.apply_now(false, !self.is_local_loopback);
                self.set_quick_menu_open(false);
                self.show_toast("Input", "Unlocked & paused (Ctrl+Alt+I to resume)", [56, 200, 140, 255]);
                self.present_now();
            }
            QuickMenuAction::ToggleLiveResize if !self.is_local_loopback => {
                self.live_resize = !self.live_resize;
                let _ = self.to_net.send(ToNet::Ctrl(ClientMsg::SetStreamPrefs {
                    max_bitrate_mbps: self.max_bitrate_mbps,
                    live_resize: self.live_resize,
                }));
                if let Ok(mut store) = SavedHostStore::load(crate::identity::saved_hosts_path()) {
                    if let Some(h) = store.get(&self.endpoint_id) {
                        let mut s = h.settings.clone();
                        s.live_resize = self.live_resize;
                        let _ = store.update_settings(&self.endpoint_id, s);
                        if let Ok(mut g) = self.shared.lock() {
                            g.saved_hosts = store.hosts().to_vec();
                        }
                    }
                }
                if self.live_resize {
                    self.send_resize_sync_now();
                }
                self.show_toast(
                    "Display Fit",
                    if self.live_resize {
                        "Auto-resize to window: ON"
                    } else {
                        "Auto-resize to window: OFF (Fixed)"
                    },
                    [56, 152, 236, 255],
                );
                self.mark_overlay_dirty();
                self.present_now();
            }
            QuickMenuAction::ToggleLiveResize => {}
            QuickMenuAction::ForceResize => {
                if !self.is_local_loopback && !self.live_resize {
                    self.live_resize = true;
                    let _ = self.to_net.send(ToNet::Ctrl(ClientMsg::SetStreamPrefs {
                        max_bitrate_mbps: self.max_bitrate_mbps,
                        live_resize: true,
                    }));
                }
                self.send_resize_sync_now();
                self.set_quick_menu_open(false);
                self.show_toast("Display", "Requested resize sync", [56, 152, 236, 255]);
                self.present_now();
            }
            QuickMenuAction::RefreshSources if !self.is_local_loopback => {
                let _ = self.to_net.send(ToNet::Ctrl(ClientMsg::ListCaptureSources));
                self.mark_overlay_dirty();
                self.present_now();
            }
            QuickMenuAction::RefreshSources => {}
            QuickMenuAction::SelectMonitor(idx) if !self.is_local_loopback => {
                if let Some(m) = self.remote_monitors.get(idx).cloned() {
                    self.active_monitor_id = m.id.clone();
                    self.active_window_hwnd = None;
                    self.remote_active_label = if m.is_virtual {
                        format!("Virtual {}x{}", m.width, m.height)
                    } else if !m.name.is_empty() {
                        m.name.clone()
                    } else {
                        m.id.clone()
                    };
                    let _ = self.to_net.send(ToNet::Ctrl(
                        ClientMsg::SelectCaptureTarget(CaptureTarget::Monitor(m.id)),
                    ));
                    self.mark_overlay_dirty();
                    self.present_now();
                }
            }
            QuickMenuAction::SelectMonitor(_) => {}
            QuickMenuAction::SelectWindow(idx) if !self.is_local_loopback => {
                if let Some(w) = self.remote_windows.get(idx).cloned() {
                    self.active_window_hwnd = Some(w.hwnd);
                    self.active_monitor_id.clear();
                    self.remote_active_label = format!("App: {}", w.title);
                    let _ = self.to_net.send(ToNet::Ctrl(
                        ClientMsg::SelectCaptureTarget(CaptureTarget::Window(w.hwnd)),
                    ));
                    if self.live_resize {
                        self.send_resize_sync_now();
                    }
                    self.mark_overlay_dirty();
                    self.present_now();
                }
            }
            QuickMenuAction::SelectWindow(_) => {}
            QuickMenuAction::SendFile if !self.is_local_loopback => {
                self.set_quick_menu_open(false);
                self.open_file_picker_and_send();
                self.present_now();
            }
            QuickMenuAction::SendFile => {}
            QuickMenuAction::OpenInbox => {
                self.set_quick_menu_open(false);
                if let Some(mgr) = self.shared.lock().ok().and_then(|g| g.file_mgr.clone()) {
                    reach_files::open_folder(&mgr.inbox_dir());
                }
                self.present_now();
            }
            QuickMenuAction::OpenCopiedUrl => {
                self.set_quick_menu_open(false);
                if let Some(url) = self.latest_copied_url.clone() {
                    if !reach_files::open_url_in_browser(&url) {
                        self.show_toast("Link Handoff", "Rejected or could not open URL", [251, 191, 36, 255]);
                    } else {
                        self.show_toast("Opened in Browser", &url, [56, 200, 140, 255]);
                    }
                }
                self.present_now();
            }
            QuickMenuAction::Disconnect => {
                self.ll_hook.uninstall();
                self.pointer_lock.release();
                self.release_held();
                self.stop.store(true, Ordering::Relaxed);
                self.closed.store(true, Ordering::Relaxed);
                unsafe {
                    let _ = DestroyWindow(self.hwnd);
                }
                return true;
            }
        }
        false
    }

    fn present_now(&mut self) {
        self.sync_overlay_and_title(false);
        let reconn = self
            .vs
            .lock()
            .map(|g| g.reconnecting.is_some())
            .unwrap_or(false);
        let show = reconn
            || self.quick_menu_open
            || self.drag_hover_files.is_some()
            || self.show_overlay
            || self.action_toast.is_some()
            || self.active_transfer_pill.is_some()
            || self.toast.is_some()
            || self.show_corner_pill_pref();
        if let Ok(ms) = self.presenter.present(self.preserve_aspect(), show) {
            self.present_ms_ema = if self.present_ms_ema <= 0.0 {
                ms
            } else {
                0.2 * ms + 0.8 * self.present_ms_ema
            };
            if let Ok(mut g) = self.vs.lock() {
                g.present_ms = self.present_ms_ema;
            }
        }
    }
}

fn codec_pref_to_u8(pref: CodecPref) -> u8 {
    match pref {
        CodecPref::Auto => 0,
        CodecPref::Av1 => 1,
        CodecPref::Hevc => 2,
        CodecPref::H264 => 3,
    }
}

fn u8_to_codec_pref(code: u8) -> CodecPref {
    match code {
        1 => CodecPref::Av1,
        2 => CodecPref::Hevc,
        3 => CodecPref::H264,
        _ => CodecPref::Auto,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_d3d11_window(
    base_title: String,
    endpoint_id: String,
    is_local_loopback: bool,
    prefs: PerHostSettings,
    mute_initial: bool,
    test_card: Option<TestCardController>,
    stop: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    vs: Arc<Mutex<ViewerShared>>,
    shared: SharedHandle,
    to_net: mpsc::Sender<ToNet>,
    host_ev_rx: mpsc::Receiver<HostEvent>,
    drag_in_accepted: Arc<AtomicBool>,
    session_conn: SessionConnSlot,
    latest_display_req: Arc<Mutex<Option<DisplayRequest>>>,
    latest_frame: Arc<Mutex<Option<DecodedFrame>>>,
    hwnd_raw: Arc<AtomicUsize>,
    dev_tx: mpsc::SyncSender<Option<ID3D11Device>>,
    mic_capture_armed: Arc<AtomicBool>,
    mic_transmitting: Arc<AtomicBool>,
    mic_level_permille: Arc<AtomicU32>,
    egui_ctx: egui::Context,
) -> Result<()> {
    let ole_ok = unsafe { OleInitialize(None).is_ok() };
    let class_name = w!("ReachD3D11ViewerWindow");
    let hinstance = unsafe { HINSTANCE(GetModuleHandleW(None)?.0) };
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW)? };
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW | CS_OWNDC,
        lpfnWndProc: Some(viewer_wnd_proc),
        hInstance: hinstance,
        hCursor: cursor,
        lpszClassName: class_name,
        ..Default::default()
    };
    unsafe {
        RegisterClassExW(&wc);
    }

    let style = WS_OVERLAPPEDWINDOW | WS_VISIBLE;
    let init_w = 1280i32;
    let init_h = 720i32;
    let title_w: Vec<u16> = base_title.encode_utf16().chain(Some(0)).collect();
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class_name,
            PCWSTR(title_w.as_ptr()),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            init_w,
            init_h,
            None,
            None,
            Some(hinstance),
            None,
        )
        .context("CreateWindowExW for D3D11 viewer")?
    };

    // Adjust outer frame size using actual monitor DPI so client area starts near 1280x720.
    unsafe {
        let dpi = GetDpiForWindow(hwnd).max(96);
        let mut rc = RECT { left: 0, top: 0, right: init_w, bottom: init_h };
        if AdjustWindowRectExForDpi(&mut rc, style, false, WINDOW_EX_STYLE::default(), dpi).is_ok() {
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                rc.right - rc.left,
                rc.bottom - rc.top,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    if let Err(e) = register_raw_mouse(hwnd) {
        tracing::warn!("RegisterRawInputDevices(mouse) failed: {e:#}");
    }

    let (drop_ev_tx, drop_ev_rx) = mpsc::channel::<DropTargetEvent>();
    let mut registered_drop = false;
    if ole_ok {
        let cache_dir = shared
            .lock()
            .ok()
            .and_then(|sg| sg.file_mgr.as_ref().map(|m| m.clip_cache_dir().join("drop_in")))
            .unwrap_or_else(std::env::temp_dir);
        let hwnd_copy_raw = hwnd.0 as usize;
        let cb: Arc<dyn Fn(DropTargetEvent) + Send + Sync> = Arc::new(move |ev| {
            let _ = drop_ev_tx.send(ev);
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd_copy_raw as *mut c_void)),
                    WM_APP_DROP_EVENT,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        });
        let target: IDropTarget =
            ViewerDropTarget::new(hwnd, cache_dir, Arc::clone(&drag_in_accepted), cb).into();
        if let Err(e) = unsafe { RegisterDragDrop(hwnd, &target) } {
            tracing::warn!("RegisterDragDrop on viewer failed: {e:?}");
        } else {
            registered_drop = true;
        }
    }

    let mut cr = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut cr);
    }
    let cw = (cr.right - cr.left).max(64) as u32;
    let ch = (cr.bottom - cr.top).max(64) as u32;

    let presenter = match D3D11Presenter::new(hwnd, cw, ch, prefs.presentation) {
        Ok(p) => p,
        Err(e) => {
            let _ = dev_tx.try_send(None);
            unsafe {
                if registered_drop {
                    let _ = RevokeDragDrop(hwnd);
                }
                let _ = DestroyWindow(hwnd);
                if ole_ok {
                    OleUninitialize();
                }
            }
            return Err(e);
        }
    };
    let _ = dev_tx.try_send(Some(presenter.device()));

    let mon_hz = unsafe { query_hwnd_refresh_hz(hwnd) };
    let target_hz = if prefs.target_fps > 0 {
        prefs.target_fps.clamp(15, 144)
    } else {
        mon_hz
    };
    let _ = to_net.send(ToNet::Ctrl(ClientMsg::SetVideoColorPrefs {
        target_refresh_mhz: target_hz * 1000,
        hdr_p010_supported: true,
        hdr_enabled: prefs.hdr_enabled,
    }));

    let (
        default_show_hud,
        default_corner_pill,
        default_crisp_text,
        default_mic_ptt,
        default_ptt_key,
    ) = shared
        .lock()
        .ok()
        .map(|g| {
            (
                g.ui_prefs.default_show_hud,
                g.ui_prefs.show_viewer_corner_pill,
                g.ui_prefs.crisp_text_sharpening,
                g.ui_prefs.mic_push_to_talk,
                crate::prefs::PttHotkeyPreset::from_id(&g.ui_prefs.ptt_hotkey),
            )
        })
        .unwrap_or((
            false,
            false,
            true,
            false,
            crate::prefs::PttHotkeyPreset::RightAlt,
        ));
    let sup_codecs = supported_client_codecs();
    let codec_supported = [
        sup_codecs.contains(&Codec::Av1),
        sup_codecs.contains(&Codec::Hevc),
        sup_codecs.contains(&Codec::H264),
    ];
    let mut presenter = presenter;
    presenter.set_crisp_text(default_crisp_text);
    let (ll_key_tx, ll_key_rx) = mpsc::channel::<(u16, bool)>();
    let mut state = Box::new(WindowState {
        hwnd,
        presenter,
        stop: stop.clone(),
        closed: closed.clone(),
        vs,
        shared,
        to_net,
        host_ev_rx,
        drop_ev_rx,
        ll_key_tx,
        ll_key_rx,
        drag_in_accepted,
        session_conn,
        latest_display_req,
        latest_frame,
        is_local_loopback,
        endpoint_id,
        max_bitrate_mbps: prefs.max_bitrate_mbps,
        live_resize: prefs.live_resize,
        forward_input: !is_local_loopback,
        host_allow_input: true,
        host_allow_files: true,
        host_allow_clipboard: true,
        host_allow_mic_gamepads: true,
        forward_all_kb: false,
        focused: true,
        mute_speakers: mute_initial,
        mic_enabled: false,
        mic_ptt_mode: default_mic_ptt,
        ptt_hotkey: default_ptt_key,
        ptt_held: false,
        mic_capture_armed,
        mic_transmitting,
        mic_level_permille,
        last_meter_draw: Instant::now() - Duration::from_secs(1),
        restart_confirm_until: None,
        show_overlay: default_show_hud,
        crisp_text: default_crisp_text,
        codec_pref: prefs.codec,
        codec_supported,
        present_ms_ema: 0.0,
        quick_menu_open: false,
        quick_menu_layout: QuickMenuLayout::default(),
        quick_menu_hovered: None,
        corner_pill_hovered: false,
        last_corner_pill_pref: default_corner_pill,
        toast: None,
        action_toast: None,
        action_toast_layout: ActionToastLayout::default(),
        action_toast_hovered: None,
        drag_hover_files: None,
        last_drag_accepted_drawn: true,
        active_transfer_pill: None,
        last_transfer_poll: Instant::now() - Duration::from_secs(1),
        last_remote_url_seq: 0,
        latest_copied_url: None,
        last_completed_transfer_id: 0,
        simulate_fullscreen: false,
        test_card,
        last_phys: (cw, ch),
        target_hz,
        default_target_hz: target_hz,
        target_fps_override: prefs.target_fps,
        mon_hz,
        display_scale_pct: prefs.display_scale_pct,
        hdr_enabled: prefs.hdr_enabled,
        last_sent_req: None,
        last_resize_at: None,
        abs_seq: 0,
        rel_history: MouseRelHistory::new(),
        pointer_lock: PointerLockController::new(),
        cursor_cache: CursorShapeCache::new(),
        ll_hook: LlKeyboardHook::new(),
        held_keys: HashSet::new(),
        left_btn_down: false,
        tracking_leave: false,
        last_mouse_px: (cw as i32 / 2, ch as i32 / 2),
        drag_out_probe_last: Instant::now() - Duration::from_secs(1),
        remote_monitors: Vec::new(),
        remote_windows: Vec::new(),
        active_monitor_id: String::new(),
        active_window_hwnd: None,
        remote_active_label: String::new(),
        last_title: String::new(),
        egui_ctx,
    });
    state.sync_overlay_and_title(true);
    let _ = state.presenter.present(false, default_show_hud || default_corner_pill);

    let state_ptr = Box::into_raw(state);
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
        hwnd_raw.store(hwnd.0 as usize, Ordering::Relaxed);
        SetTimer(Some(hwnd), TIMER_TICK_ID, 50, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = KillTimer(Some(hwnd), TIMER_TICK_ID);
        hwnd_raw.store(0, Ordering::Relaxed);
        if registered_drop {
            let _ = RevokeDragDrop(hwnd);
        }
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let mut boxed = Box::from_raw(state_ptr);
        boxed.ll_hook.uninstall();
        boxed.pointer_lock.release();
        if let Some(mut tc) = boxed.test_card.take() {
            tc.stop();
        }
        drop(boxed);
        if ole_ok {
            OleUninitialize();
        }
    }
    Ok(())
}

extern "system" fn viewer_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowState;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let st = &mut *ptr;

        match msg {
            WM_APP_FRAME => {
                let frame = st.latest_frame.lock().ok().and_then(|mut g| g.take());
                if let Some(f) = frame {
                    if let Err(e) = st.presenter.upload_frame(&f) {
                        tracing::warn!("D3D11 upload_frame error: {e:#}");
                    }
                    st.present_now();
                }
                LRESULT(0)
            }
            WM_APP_STATS => {
                st.sync_overlay_and_title(true);
                st.present_now();
                LRESULT(0)
            }
            WM_APP_HOST_EVENT => {
                while let Ok(ev) = st.host_ev_rx.try_recv() {
                    match ev {
                        HostEvent::CursorShape {
                            id,
                            width,
                            height,
                            hotspot_x,
                            hotspot_y,
                            rgba,
                        } => {
                            st.cursor_cache
                                .insert_shape(id, width, height, hotspot_x, hotspot_y, &rgba);
                        }
                        HostEvent::CursorSet { id } => {
                            st.cursor_cache.set_current(id);
                            st.cursor_cache
                                .apply_now(st.pointer_lock.locked, !st.is_local_loopback);
                        }
                        HostEvent::MouseMode(mode) => {
                            st.pointer_lock.host_mode = mode;
                            if !st.is_local_loopback {
                                st.pointer_lock.sync_lock(
                                    hwnd,
                                    st.forward_input && st.host_allow_input,
                                    st.focused,
                                );
                            }
                            if !st.pointer_lock.locked {
                                st.rel_history.clear();
                                st.cursor_cache
                                    .apply_now(false, !st.is_local_loopback);
                            }
                            st.sync_overlay_and_title(true);
                            st.present_now();
                        }
                        HostEvent::StreamColor { is_hdr, metadata } => {
                            st.presenter.set_stream_color(is_hdr, metadata);
                            st.sync_overlay_and_title(true);
                            st.present_now();
                        }
                        HostEvent::StreamStart { width, height } => {
                            if width > 0 && height > 0 {
                                st.presenter.set_content_size(width, height);
                                if let Ok(mut g) = st.vs.lock() {
                                    g.stream_declared_size = (width, height);
                                    g.stream_size = (width, height);
                                    g.overlay_dirty = true;
                                }
                                st.sync_overlay_and_title(true);
                                st.present_now();
                            }
                        }
                        HostEvent::CaptureSources {
                            monitors,
                            windows,
                            active_monitor_id,
                            active_window_hwnd,
                            active_label,
                        } => {
                            st.remote_monitors = monitors;
                            st.remote_windows = windows;
                            st.active_monitor_id = active_monitor_id;
                            st.active_window_hwnd = active_window_hwnd;
                            st.remote_active_label = active_label;
                            st.sync_overlay_and_title(true);
                            if st.quick_menu_open {
                                st.present_now();
                            }
                        }
                        HostEvent::DragOutOffer { offer_id, files } => {
                            if !st.is_local_loopback {
                                st.pointer_lock.release();
                                st.left_btn_down = false;
                                let conn_rt = st.session_conn.lock().ok().and_then(|g| g.clone());
                                let mgr = st.shared.lock().ok().and_then(|sg| sg.file_mgr.clone());
                                if let (Some((conn, rt)), Some(mgr)) = (conn_rt, mgr) {
                                    let to_net = st.to_net.clone();
                                    let _ = to_net.send(ToNet::Ctrl(ClientMsg::DragOutCancel));
                                    run_client_drag_out(
                                        offer_id,
                                        files,
                                        mgr,
                                        conn,
                                        st.stop.clone(),
                                        rt,
                                        &|m| {
                                            let _ = to_net.send(ToNet::Ctrl(m));
                                        },
                                    );
                                }
                            }
                        }
                        HostEvent::Reconnecting { .. } => {
                            st.left_btn_down = false;
                            st.ll_hook.uninstall();
                            st.pointer_lock.release();
                            st.rel_history.clear();
                            st.release_held();
                            st.cursor_cache.apply_now(false, !st.is_local_loopback);
                            st.sync_overlay_and_title(true);
                            st.present_now();
                        }
                        HostEvent::Reconnected => {
                            st.show_toast("Connection", "Reconnected", [56, 200, 140, 255]);
                            st.sync_overlay_and_title(true);
                            st.present_now();
                        }
                        HostEvent::SessionPermissions {
                            allow_input,
                            allow_files,
                            allow_clipboard,
                            allow_mic_gamepads,
                        } => {
                            let prev_input = st.host_allow_input;
                            st.host_allow_input = allow_input;
                            st.host_allow_files = allow_files;
                            st.host_allow_clipboard = allow_clipboard;
                            st.host_allow_mic_gamepads = allow_mic_gamepads;
                            if !allow_mic_gamepads {
                                st.mic_enabled = false;
                                st.ptt_held = false;
                                st.sync_mic_atomics();
                            }
                            if !allow_input {
                                st.left_btn_down = false;
                                st.forward_all_kb = false;
                                st.ll_hook.uninstall();
                                st.pointer_lock.release();
                                st.rel_history.clear();
                                st.release_held();
                                st.cursor_cache.apply_now(false, !st.is_local_loopback);
                            }
                            if prev_input != allow_input {
                                if !allow_input {
                                    st.show_toast(
                                        "View-Only",
                                        "Host disabled remote input for this device",
                                        [251, 191, 36, 255],
                                    );
                                } else {
                                    st.show_toast(
                                        "Permissions",
                                        "Remote input restored by host",
                                        [56, 200, 140, 255],
                                    );
                                }
                            }
                            st.mark_overlay_dirty();
                            st.sync_overlay_and_title(true);
                            st.present_now();
                        }
                        HostEvent::AppLaunchResult { launched, message } => {
                            let accent = if launched {
                                [56, 200, 140, 255]
                            } else {
                                [251, 191, 36, 255]
                            };
                            st.show_toast("App Launcher", &message, accent);
                            st.present_now();
                        }
                    }
                }
                LRESULT(0)
            }
            WM_APP_DROP_EVENT => {
                while let Ok(ev) = st.drop_ev_rx.try_recv() {
                    match ev {
                        DropTargetEvent::Enter { files, x_px, y_px } => {
                            if !files.is_empty() {
                                st.drag_hover_files = Some(files.len());
                                st.last_drag_accepted_drawn =
                                    st.drag_in_accepted.load(Ordering::Relaxed);
                                st.mark_overlay_dirty();
                                st.present_now();
                            }
                            if !st.is_local_loopback && !files.is_empty() {
                                if let Some(mgr) =
                                    st.shared.lock().ok().and_then(|sg| sg.file_mgr.clone())
                                {
                                    if let Some((offer_id, entries)) =
                                        mgr.clipboard().register_local_file_offer(&files)
                                    {
                                        let (x_norm, y_norm) = st.map_point_norm(x_px, y_px);
                                        let drag_files = entries
                                            .into_iter()
                                            .map(|e| DragFileMeta {
                                                id: e.id,
                                                name: e.name,
                                                size: e.size,
                                                modified_unix: e.modified_unix,
                                            })
                                            .collect();
                                        let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::DragInEnter {
                                            offer_id,
                                            files: drag_files,
                                            x_norm,
                                            y_norm,
                                        }));
                                    }
                                }
                            }
                        }
                        DropTargetEvent::Move { x_px, y_px } => {
                            let acc = st.drag_in_accepted.load(Ordering::Relaxed);
                            if st.drag_hover_files.is_some() && acc != st.last_drag_accepted_drawn {
                                st.last_drag_accepted_drawn = acc;
                                st.mark_overlay_dirty();
                                st.present_now();
                            }
                            if !st.is_local_loopback {
                                let (x_norm, y_norm) = st.map_point_norm(x_px, y_px);
                                let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::DragInMove {
                                    x_norm,
                                    y_norm,
                                }));
                            }
                        }
                        DropTargetEvent::Leave => {
                            if st.drag_hover_files.take().is_some() {
                                st.presenter.set_drop_zone_highlight(None);
                                st.mark_overlay_dirty();
                                st.present_now();
                            }
                            if !st.is_local_loopback {
                                let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::DragInLeave));
                            }
                        }
                        DropTargetEvent::Drop { files, x_px, y_px } => {
                            if st.drag_hover_files.take().is_some() {
                                st.presenter.set_drop_zone_highlight(None);
                                st.mark_overlay_dirty();
                                st.present_now();
                            }
                            if !st.is_local_loopback {
                                let (x_norm, y_norm) = st.map_point_norm(x_px, y_px);
                                let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::DragInDrop {
                                    x_norm,
                                    y_norm,
                                }));
                            } else if let Some(ftx) =
                                st.shared.lock().ok().and_then(|sg| sg.client_file_tx.clone())
                            {
                                for path in files {
                                    let _ = ftx.send(crate::net_cfg::OutboundFileRequest {
                                        path,
                                        purpose: reach_files::FileTransferPurpose::WindowDrop,
                                    });
                                }
                            }
                        }
                    }
                }
                LRESULT(0)
            }
            WM_APP_LL_KEY => {
                while let Ok((hid, down)) = st.ll_key_rx.try_recv() {
                    if st.forward_input && st.focused {
                        if down {
                            st.held_keys.insert(hid);
                        } else {
                            st.held_keys.remove(&hid);
                        }
                        let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::Key { usage: hid, down }));
                    }
                }
                LRESULT(0)
            }
            WM_APP_CLOSE => {
                st.ll_hook.uninstall();
                st.pointer_lock.release();
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let _ = ValidateRect(Some(hwnd), None);
                st.present_now();
                LRESULT(0)
            }
            WM_SETCURSOR => {
                if (lparam.0 & 0xFFFF) as u32 == HTCLIENT {
                    if st.quick_menu_open {
                        st.cursor_cache.apply_now(false, false);
                    } else {
                        st.cursor_cache
                            .apply_now(st.pointer_lock.locked, !st.is_local_loopback);
                    }
                    return LRESULT(1);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_SIZE => {
                // SIZE_MINIMIZED == 1
                if wparam.0 != 1 {
                    let w = (lparam.0 & 0xFFFF) as u32;
                    let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
                    let cw = (w & !1).clamp(320, 7680);
                    let ch = (h & !1).clamp(240, 4320);
                    if st.presenter.resize(cw, ch).is_ok() {
                        if (cw, ch) != st.last_phys {
                            st.last_phys = (cw, ch);
                            if st.live_resize {
                                st.last_resize_at = Some(Instant::now());
                            }
                        }
                        if st.pointer_lock.locked && !st.is_local_loopback {
                            st.pointer_lock.sync_lock(hwnd, st.forward_input, st.focused);
                        }
                        st.present_now();
                    }
                }
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let rect = &*(lparam.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                LRESULT(0)
            }
            WM_TIMER => {
                if st.stop.load(Ordering::Relaxed) {
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }
                let mut need_present = false;
                let pill_pref = st.show_corner_pill_pref();
                if pill_pref != st.last_corner_pill_pref {
                    st.last_corner_pill_pref = pill_pref;
                    st.corner_pill_hovered = false;
                    st.mark_overlay_dirty();
                    need_present = true;
                }
                if let Some(at) = &st.action_toast {
                    if at.created_at.elapsed() >= at.ttl {
                        st.action_toast = None;
                        st.action_toast_hovered = None;
                        st.mark_overlay_dirty();
                        need_present = true;
                    }
                }
                if st.drag_hover_files.is_some() {
                    let acc = st.drag_in_accepted.load(Ordering::Relaxed);
                    if acc != st.last_drag_accepted_drawn {
                        st.last_drag_accepted_drawn = acc;
                        st.mark_overlay_dirty();
                        need_present = true;
                    }
                }
                if let Some((_, _, _, created_at)) = &st.toast {
                    if created_at.elapsed() >= Duration::from_millis(3500) {
                        st.toast = None;
                        st.mark_overlay_dirty();
                        need_present = true;
                    }
                }
                if let Some(until) = st.restart_confirm_until {
                    if Instant::now() >= until {
                        st.restart_confirm_until = None;
                        st.mark_overlay_dirty();
                        need_present = true;
                    }
                }
                if st.quick_menu_open
                    && st.mic_enabled
                    && st.last_meter_draw.elapsed() >= Duration::from_millis(60)
                {
                    st.last_meter_draw = Instant::now();
                    st.mark_overlay_dirty();
                    need_present = true;
                }
                if st.last_transfer_poll.elapsed() >= Duration::from_millis(120) {
                    st.last_transfer_poll = Instant::now();
                    let (mgr_opt, auto_prompt_url) = st
                        .shared
                        .lock()
                        .ok()
                        .map(|g| (g.file_mgr.clone(), g.ui_prefs.auto_prompt_link_handoff))
                        .unwrap_or((None, true));
                    if let Some(mgr) = mgr_opt {
                        let snaps = mgr.snapshots();
                        let active_list: Vec<_> = snaps
                            .iter()
                            .filter(|s| s.status == reach_files::TransferStatus::InProgress)
                            .collect();
                        let next_pill = active_list.first().map(|s| TransferProgressOverlayData {
                            direction_receiving: s.direction == reach_files::TransferDirection::Receive,
                            file_name: s.file_name.clone(),
                            transferred_bytes: s.transferred_bytes,
                            total_bytes: s.total_bytes,
                            speed_bps: s.speed_bps,
                            active_count: active_list.len(),
                        });
                        let pill_changed = match (&st.active_transfer_pill, &next_pill) {
                            (None, None) => false,
                            (Some(a), Some(b)) => {
                                a.file_name != b.file_name
                                    || a.transferred_bytes != b.transferred_bytes
                                    || a.active_count != b.active_count
                            }
                            _ => true,
                        };
                        if pill_changed {
                            st.active_transfer_pill = next_pill;
                            st.mark_overlay_dirty();
                            need_present = true;
                        }

                        let inbox_dir = mgr.inbox_dir();
                        let inbox_name = inbox_dir
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("Reach Inbox")
                            .to_string();
                        let newest = snaps
                            .into_iter()
                            .filter(|s| {
                                s.status == reach_files::TransferStatus::Completed
                                    && s.transfer_id > st.last_completed_transfer_id
                            })
                            .max_by_key(|s| s.transfer_id);
                        if let Some(s) = newest {
                            st.last_completed_transfer_id = s.transfer_id;
                            match s.direction {
                                reach_files::TransferDirection::Receive => {
                                    let saved_path = s.saved_path.clone();
                                    let inbox_for_cb = inbox_dir.clone();
                                    let saved_for_primary = saved_path.clone();
                                    let saved_for_secondary = saved_path.clone();
                                    let primary_cb: Option<ToastCallback> =
                                        saved_for_primary.map(|p| {
                                            Box::new(move || {
                                                reach_files::open_file(&p);
                                            }) as ToastCallback
                                        });
                                    let secondary_cb: ToastCallback = Box::new(move || {
                                        if let Some(p) = saved_for_secondary {
                                            reach_files::reveal_in_folder(&p);
                                        } else {
                                            reach_files::open_folder(&inbox_for_cb);
                                        }
                                    });
                                    st.show_action_toast(ActiveActionToast {
                                        title: "File Received".into(),
                                        detail: format!("{} -> {}", s.file_name, inbox_name),
                                        accent: [56, 200, 140, 255],
                                        primary_label: primary_cb.is_some().then_some("Open File"),
                                        primary_cb,
                                        secondary_label: Some("Show in Folder"),
                                        secondary_cb: Some(secondary_cb),
                                        created_at: Instant::now(),
                                        ttl: Duration::from_secs(8),
                                    });
                                }
                                reach_files::TransferDirection::Send => {
                                    st.show_toast("File Sent", &s.file_name, [56, 152, 236, 255]);
                                }
                            }
                            need_present = true;
                        }

                        if let Some((seq, url)) = mgr.clipboard().latest_remote_url() {
                            if seq > st.last_remote_url_seq {
                                st.last_remote_url_seq = seq;
                                st.latest_copied_url = Some(url.clone());
                                if auto_prompt_url {
                                    let url_for_cb = url.clone();
                                    st.show_action_toast(ActiveActionToast {
                                        title: "Link Copied on Host".into(),
                                        detail: url,
                                        accent: [56, 152, 236, 255],
                                        primary_label: Some("Open in Browser"),
                                        primary_cb: Some(Box::new(move || {
                                            let _ = reach_files::open_url_in_browser(&url_for_cb);
                                        })),
                                        secondary_label: None,
                                        secondary_cb: None,
                                        created_at: Instant::now(),
                                        ttl: Duration::from_secs(9),
                                    });
                                    need_present = true;
                                }
                            }
                        }
                    }
                }
                if let Some(at) = st.last_resize_at {
                    if at.elapsed() >= Duration::from_millis(250) {
                        st.last_resize_at = None;
                        let dpi = GetDpiForWindow(hwnd).max(96);
                        let native_permille = ((dpi as f32 / 96.0) * 1000.0).round() as u16;
                        let ov = reach_net::hosts::PerHostSettings::normalize_display_scale_pct(
                            st.display_scale_pct,
                        );
                        let scale_permille = if ov > 0 {
                            ov * 10
                        } else {
                            native_permille.clamp(500, 3000)
                        };
                        let req = DisplayRequest {
                            width: st.last_phys.0,
                            height: st.last_phys.1,
                            scale_permille,
                            refresh_mhz: st.target_hz * 1000,
                        };
                        if st.last_sent_req != Some(req) {
                            st.last_sent_req = Some(req);
                            if let Ok(mut g) = st.latest_display_req.lock() {
                                *g = Some(req);
                            }
                            let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::Resize(req)));
                        }
                    }
                }
                if need_present {
                    st.present_now();
                }
                LRESULT(0)
            }
            WM_SETFOCUS => {
                st.focused = true;
                if !st.is_local_loopback {
                    st.pointer_lock
                        .sync_lock(hwnd, st.forward_input && st.host_allow_input, true);
                }
                LRESULT(0)
            }
            WM_KILLFOCUS => {
                st.focused = false;
                st.left_btn_down = false;
                st.ptt_held = false;
                st.sync_mic_atomics();
                st.forward_all_kb = false;
                st.ll_hook.uninstall();
                st.pointer_lock.release();
                st.rel_history.clear();
                st.release_held();
                st.sync_overlay_and_title(true);
                LRESULT(0)
            }
            WM_INPUT => {
                if st.focused
                    && st.forward_input
                    && st.host_allow_input
                    && st.pointer_lock.locked
                    && !st.is_local_loopback
                {
                    if let Some((dx, dy)) = parse_raw_mouse_delta(lparam) {
                        if let Some(rel) = st.rel_history.push_delta(dx, dy) {
                            let _ = st.to_net.send(ToNet::MouseRel(rel));
                        }
                    }
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_MOUSEMOVE => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                st.last_mouse_px = (x, y);
                if st.quick_menu_open {
                    let next_hover = map_window_point_to_overlay(
                        x as f32,
                        y as f32,
                        st.last_phys.0,
                        st.last_phys.1,
                        st.quick_menu_layout.width,
                        st.quick_menu_layout.height,
                        OverlayPlacement::Center,
                    )
                    .and_then(|(ox, oy)| st.quick_menu_layout.hit_test(ox, oy));
                    if next_hover != st.quick_menu_hovered {
                        st.quick_menu_hovered = next_hover;
                        st.mark_overlay_dirty();
                        st.present_now();
                    }
                    return LRESULT(0);
                }
                if !st.pointer_lock.locked && st.action_toast.is_some() && !st.show_overlay && st.drag_hover_files.is_none() {
                    let next_hover = map_window_point_to_overlay(
                        x as f32,
                        y as f32,
                        st.last_phys.0,
                        st.last_phys.1,
                        st.action_toast_layout.width,
                        st.action_toast_layout.height,
                        st.action_toast_layout.placement,
                    )
                    .and_then(|(ox, oy)| st.action_toast_layout.hit_test(ox, oy));
                    if next_hover != st.action_toast_hovered {
                        st.action_toast_hovered = next_hover;
                        st.mark_overlay_dirty();
                        st.present_now();
                    }
                }
                if !st.pointer_lock.locked
                    && st.show_corner_pill_pref()
                    && !st.show_overlay
                    && st.toast.is_none()
                    && st.action_toast.is_none()
                    && st.active_transfer_pill.is_none()
                    && st.drag_hover_files.is_none()
                {
                    let over_pill = map_window_point_to_overlay(
                        x as f32,
                        y as f32,
                        st.last_phys.0,
                        st.last_phys.1,
                        CORNER_PILL_WIDTH,
                        CORNER_PILL_HEIGHT,
                        OverlayPlacement::TopRight,
                    )
                    .is_some();
                    if over_pill != st.corner_pill_hovered {
                        st.corner_pill_hovered = over_pill;
                        st.mark_overlay_dirty();
                        st.present_now();
                    }
                }
                if !st.tracking_leave && !st.is_local_loopback {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    if TrackMouseEvent(&mut tme).is_ok() {
                        st.tracking_leave = true;
                    }
                }
                if st.forward_input && st.host_allow_input && !st.pointer_lock.locked {
                    let (nx, ny) = st.map_point_norm(x, y);
                    st.abs_seq = st.abs_seq.wrapping_add(1);
                    let _ = st.to_net.send(ToNet::MouseAbs(MouseAbs {
                        seq: st.abs_seq,
                        x: nx,
                        y: ny,
                    }));
                }
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                st.tracking_leave = false;
                if !st.is_local_loopback
                    && st.forward_input
                    && st.host_allow_input
                    && !st.pointer_lock.locked
                    && st.left_btn_down
                    && st.drag_out_probe_last.elapsed() >= Duration::from_millis(250)
                {
                    st.drag_out_probe_last = Instant::now();
                    let (x_norm, y_norm) = st.map_point_norm(st.last_mouse_px.0, st.last_mouse_px.1);
                    let _ = st
                        .to_net
                        .send(ToNet::Ctrl(ClientMsg::DragOutProbe { x_norm, y_norm }));
                }
                LRESULT(0)
            }
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
            | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
                if st.quick_menu_open {
                    if msg == WM_LBUTTONDOWN {
                        let x = (lparam.0 & 0xFFFF) as i16 as i32;
                        let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                        let hit = map_window_point_to_overlay(
                            x as f32,
                            y as f32,
                            st.last_phys.0,
                            st.last_phys.1,
                            st.quick_menu_layout.width,
                            st.quick_menu_layout.height,
                            OverlayPlacement::Center,
                        );
                        if let Some((ox, oy)) = hit {
                            if let Some(action) = st.quick_menu_layout.hit_test(ox, oy) {
                                let _ = st.handle_quick_menu_action(action);
                            }
                        } else {
                            st.set_quick_menu_open(false);
                        }
                    }
                    return LRESULT(0);
                }
                if msg == WM_LBUTTONDOWN {
                    let x = (lparam.0 & 0xFFFF) as i16 as i32;
                    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                    if !st.pointer_lock.locked
                        && st.action_toast.is_some()
                        && !st.show_overlay
                        && st.drag_hover_files.is_none()
                    {
                        if let Some((ox, oy)) = map_window_point_to_overlay(
                            x as f32,
                            y as f32,
                            st.last_phys.0,
                            st.last_phys.1,
                            st.action_toast_layout.width,
                            st.action_toast_layout.height,
                            st.action_toast_layout.placement,
                        ) {
                            if let Some(action) = st.action_toast_layout.hit_test(ox, oy) {
                                st.handle_action_toast_click(action);
                            }
                            return LRESULT(0);
                        }
                    }
                    if !st.pointer_lock.locked
                        && st.show_corner_pill_pref()
                        && !st.show_overlay
                        && st.toast.is_none()
                        && st.action_toast.is_none()
                        && st.active_transfer_pill.is_none()
                        && st.drag_hover_files.is_none()
                        && map_window_point_to_overlay(
                            x as f32,
                            y as f32,
                            st.last_phys.0,
                            st.last_phys.1,
                            CORNER_PILL_WIDTH,
                            CORNER_PILL_HEIGHT,
                            OverlayPlacement::TopRight,
                        )
                        .is_some()
                    {
                        st.set_quick_menu_open(true);
                        return LRESULT(0);
                    }
                    st.left_btn_down = true;
                } else if msg == WM_LBUTTONUP {
                    st.left_btn_down = false;
                }
                if matches!(msg, WM_XBUTTONDOWN | WM_XBUTTONUP)
                    && !st.is_local_loopback
                    && st.mic_ptt_mode
                    && st.mic_enabled
                    && st.host_allow_mic_gamepads
                    && st.ptt_hotkey.is_mouse_back()
                {
                    let xb = (wparam.0 >> 16) & 0xFFFF;
                    if xb == 1 {
                        st.ptt_held = msg == WM_XBUTTONDOWN;
                        st.sync_mic_atomics();
                        if st.quick_menu_open {
                            st.mark_overlay_dirty();
                            st.present_now();
                        }
                        return LRESULT(0);
                    }
                }
                if st.forward_input && st.host_allow_input {
                    let (btn, down) = match msg {
                        WM_LBUTTONDOWN => (MouseButton::Left, true),
                        WM_LBUTTONUP => (MouseButton::Left, false),
                        WM_RBUTTONDOWN => (MouseButton::Right, true),
                        WM_RBUTTONUP => (MouseButton::Right, false),
                        WM_MBUTTONDOWN => (MouseButton::Middle, true),
                        WM_MBUTTONUP => (MouseButton::Middle, false),
                        WM_XBUTTONDOWN | WM_XBUTTONUP => {
                            let xb = (wparam.0 >> 16) & 0xFFFF;
                            let b = if xb == 1 { MouseButton::Back } else { MouseButton::Forward };
                            (b, msg == WM_XBUTTONDOWN)
                        }
                        _ => unreachable!(),
                    };
                    let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::Button { button: btn, down }));
                }
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                if st.quick_menu_open {
                    return LRESULT(0);
                }
                if matches!(msg, WM_XBUTTONDOWN | WM_XBUTTONUP)
                    && !st.is_local_loopback
                    && st.mic_ptt_mode
                    && st.mic_enabled
                    && st.host_allow_mic_gamepads
                    && st.ptt_hotkey.is_mouse_back()
                {
                    let xb = (wparam.0 >> 16) & 0xFFFF;
                    if xb == 1 {
                        st.ptt_held = msg == WM_XBUTTONDOWN;
                        st.sync_mic_atomics();
                        if st.quick_menu_open {
                            st.mark_overlay_dirty();
                            st.present_now();
                        }
                        return LRESULT(0);
                    }
                }
                if st.forward_input && st.host_allow_input {
                    let dy = ((wparam.0 >> 16) as u16 as i16) as i32;
                    if dy != 0 {
                        let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::Scroll { dx: 0, dy }));
                    }
                }
                LRESULT(0)
            }
            WM_MOUSEHWHEEL => {
                if st.quick_menu_open {
                    return LRESULT(0);
                }
                if matches!(msg, WM_XBUTTONDOWN | WM_XBUTTONUP)
                    && !st.is_local_loopback
                    && st.mic_ptt_mode
                    && st.mic_enabled
                    && st.host_allow_mic_gamepads
                    && st.ptt_hotkey.is_mouse_back()
                {
                    let xb = (wparam.0 >> 16) & 0xFFFF;
                    if xb == 1 {
                        st.ptt_held = msg == WM_XBUTTONDOWN;
                        st.sync_mic_atomics();
                        if st.quick_menu_open {
                            st.mark_overlay_dirty();
                            st.present_now();
                        }
                        return LRESULT(0);
                    }
                }
                if st.forward_input && st.host_allow_input {
                    let dx = ((wparam.0 >> 16) as u16 as i16) as i32;
                    if dx != 0 {
                        let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::Scroll { dx, dy: 0 }));
                    }
                }
                LRESULT(0)
            }
            WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
                let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
                let repeat = down && ((lparam.0 >> 30) & 1) != 0;
                let vk = wparam.0 as u32;
                let sc = ((lparam.0 >> 16) & 0xFF) as u16;
                let ext = ((lparam.0 >> 24) & 1) != 0;

                let ctrl_down = GetKeyState(VK_CONTROL.0 as i32) < 0;
                let alt_down = GetKeyState(VK_MENU.0 as i32) < 0;
                if down && !repeat && vk == 0x1B && !(ctrl_down && alt_down) {
                    let is_reconnecting = st
                        .vs
                        .lock()
                        .map(|g| g.reconnecting.is_some())
                        .unwrap_or(false);
                    if is_reconnecting {
                        st.ll_hook.uninstall();
                        st.pointer_lock.release();
                        st.release_held();
                        st.stop.store(true, Ordering::Relaxed);
                        st.closed.store(true, Ordering::Relaxed);
                        let _ = DestroyWindow(hwnd);
                        return LRESULT(0);
                    }
                }
                if st.quick_menu_open && down && !repeat && !(ctrl_down && alt_down) {
                    let handled = match vk {
                        0x48 | 0x1B => {
                            st.set_quick_menu_open(false);
                            true
                        }
                        0x46 if !st.is_local_loopback => {
                            st.quick_menu_open = false;
                            st.open_file_picker_and_send();
                            st.present_now();
                            true
                        }
                        0x53 => {
                            st.quick_menu_open = false;
                            st.show_overlay = !st.show_overlay;
                            st.show_toast(
                                "Stats HUD",
                                if st.show_overlay { "Shown" } else { "Hidden" },
                                [56, 152, 236, 255],
                            );
                            st.present_now();
                            true
                        }
                        0x41 => {
                            st.quick_menu_open = false;
                            st.mute_speakers = !st.mute_speakers;
                            let _ = st.to_net.send(ToNet::MuteSpeakers(st.mute_speakers));
                            st.show_toast(
                                "Host Audio",
                                if st.mute_speakers { "Muted" } else { "Unmuted" },
                                if st.mute_speakers { [230, 175, 55, 255] } else { [56, 200, 140, 255] },
                            );
                            st.present_now();
                            true
                        }
                        0x56 if !st.is_local_loopback && st.host_allow_mic_gamepads => {
                            st.quick_menu_open = false;
                            st.mic_enabled = !st.mic_enabled;
                            if !st.mic_enabled {
                                st.ptt_held = false;
                            }
                            st.sync_mic_atomics();
                            let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::MicEnable {
                                enabled: st.mic_enabled,
                                sample_rate: reach_media::audio::MIC_SAMPLE_RATE,
                                channels: 1,
                            }));
                            st.show_toast(
                                "Microphone",
                                if st.mic_enabled {
                                    if st.mic_ptt_mode { "PTT Armed" } else { "Live to host" }
                                } else {
                                    "Muted"
                                },
                                if st.mic_enabled { [56, 200, 140, 255] } else { [120, 130, 150, 255] },
                            );
                            st.present_now();
                            true
                        }
                        0x4D if !st.is_local_loopback => {
                            st.quick_menu_open = false;
                            let next = st.pointer_lock.cycle_policy();
                            let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::SetMouseModePolicy(next)));
                            st.pointer_lock.sync_lock(
                                hwnd,
                                st.forward_input && st.host_allow_input,
                                st.focused,
                            );
                            if !st.pointer_lock.locked {
                                st.rel_history.clear();
                                st.cursor_cache
                                    .apply_now(false, !st.is_local_loopback);
                            }
                            let lbl = st.pointer_lock.policy_short_label();
                            st.show_toast("Mouse Mode", lbl, [56, 152, 236, 255]);
                            st.present_now();
                            true
                        }
                        0x5A => {
                            st.quick_menu_open = false;
                            st.forward_input = false;
                            st.forward_all_kb = false;
                            st.ll_hook.uninstall();
                            st.pointer_lock.release();
                            st.rel_history.clear();
                            st.release_held();
                            st.cursor_cache
                                .apply_now(false, !st.is_local_loopback);
                            st.show_toast("Input", "Unlocked & paused (Ctrl+Alt+I to resume)", [56, 200, 140, 255]);
                            st.present_now();
                            true
                        }
                        0x50 => {
                            st.quick_menu_open = false;
                            let next = match st.presenter.presentation_mode() {
                                PresentationMode::LowestLatency => PresentationMode::Smooth,
                                PresentationMode::Smooth => PresentationMode::LowestLatency,
                            };
                            st.presenter.set_presentation_mode(next);
                            let lbl = match next {
                                PresentationMode::LowestLatency => "Low Latency (Tearing)",
                                PresentationMode::Smooth => "Smooth (VSync)",
                            };
                            st.show_toast("Presentation Mode", lbl, [56, 152, 236, 255]);
                            st.present_now();
                            true
                        }
                        0x54 if !st.is_local_loopback => {
                            st.quick_menu_open = false;
                            st.target_hz = if st.target_hz == 30 {
                                if st.default_target_hz == 30 {
                                    60
                                } else {
                                    st.default_target_hz
                                }
                            } else {
                                30
                            };
                            let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::SetVideoColorPrefs {
                                target_refresh_mhz: st.target_hz * 1000,
                                hdr_p010_supported: true,
                                hdr_enabled: st.hdr_enabled,
                            }));
                            let lbl = if st.target_hz <= 15 {
                                "15 fps (Low BW)".to_string()
                            } else if st.target_hz == 30 {
                                "30 fps (Stability)".to_string()
                            } else {
                                format!("{} fps", st.target_hz)
                            };
                            st.show_toast("Frame Rate", &lbl, [56, 152, 236, 255]);
                            st.present_now();
                            true
                        }
                        0x4E if !st.is_local_loopback && !st.remote_monitors.is_empty() => {
                            st.quick_menu_open = false;
                            let cur_idx = st
                                .remote_monitors
                                .iter()
                                .position(|m| m.id == st.active_monitor_id)
                                .unwrap_or(0);
                            let next = &st.remote_monitors[(cur_idx + 1) % st.remote_monitors.len()];
                            st.active_monitor_id = next.id.clone();
                            let name = next.name.clone();
                            let _ = st.to_net.send(ToNet::Ctrl(
                                ClientMsg::SelectCaptureTarget(CaptureTarget::Monitor(next.id.clone())),
                            ));
                            st.show_toast("Monitor", &name, [56, 152, 236, 255]);
                            st.present_now();
                            true
                        }
                        0x52 => {
                            st.quick_menu_open = false;
                            let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::ForceResize));
                            st.show_toast("Display", "Requested resize sync", [56, 152, 236, 255]);
                            st.present_now();
                            true
                        }
                        _ => false,
                    };
                    if handled {
                        st.release_held();
                        return LRESULT(0);
                    }
                }
                if ctrl_down && alt_down && down && !repeat {
                    let handled = match vk {
                        0x48 => {
                            st.set_quick_menu_open(!st.quick_menu_open);
                            true
                        }
                        0x46 if !st.is_local_loopback => {
                            st.open_file_picker_and_send();
                            st.present_now();
                            true
                        }
                        0x53 => {
                            // Ctrl+Alt+S -> Stats Overlay
                            st.show_overlay = !st.show_overlay;
                            st.show_toast(
                                "Stats HUD",
                                if st.show_overlay { "Shown" } else { "Hidden" },
                                [56, 152, 236, 255],
                            );
                            st.present_now();
                            true
                        }
                        0x50 => {
                            // Ctrl+Alt+P -> PresentationMode (Tearing / VSync)
                            let next = match st.presenter.presentation_mode() {
                                PresentationMode::LowestLatency => PresentationMode::Smooth,
                                PresentationMode::Smooth => PresentationMode::LowestLatency,
                            };
                            st.presenter.set_presentation_mode(next);
                            let lbl = match next {
                                PresentationMode::LowestLatency => "Low Latency (Tearing)",
                                PresentationMode::Smooth => "Smooth (VSync)",
                            };
                            st.show_toast("Presentation Mode", lbl, [56, 152, 236, 255]);
                            st.present_now();
                            true
                        }
                        0x49 => {
                            // Ctrl+Alt+I -> Toggle input forwarding
                            st.forward_input = !st.forward_input;
                            if !st.forward_input {
                                st.forward_all_kb = false;
                                st.ll_hook.uninstall();
                                st.pointer_lock.release();
                                st.release_held();
                            } else if !st.is_local_loopback {
                                st.pointer_lock.sync_lock(hwnd, true, st.focused);
                            }
                            st.cursor_cache
                                .apply_now(st.pointer_lock.locked, !st.is_local_loopback);
                            st.show_toast(
                                "Input Forwarding",
                                if st.forward_input { "Resumed" } else { "Paused" },
                                [56, 152, 236, 255],
                            );
                            st.present_now();
                            true
                        }
                        0x4D if !st.is_local_loopback => {
                            // Ctrl+Alt+M -> Cycle mouse mode (Auto / ForceRelative / ForceAbsolute)
                            let next = st.pointer_lock.cycle_policy();
                            let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::SetMouseModePolicy(next)));
                            st.pointer_lock.sync_lock(
                                hwnd,
                                st.forward_input && st.host_allow_input,
                                st.focused,
                            );
                            if !st.pointer_lock.locked {
                                st.rel_history.clear();
                                st.cursor_cache
                                    .apply_now(false, !st.is_local_loopback);
                            }
                            let lbl = st.pointer_lock.policy_short_label();
                            st.show_toast("Mouse Mode", lbl, [56, 152, 236, 255]);
                            st.present_now();
                            true
                        }
                        0x4B if !st.is_local_loopback => {
                            if !st.host_allow_input {
                                st.show_toast(
                                    "View-Only",
                                    "Host disabled remote input for this device",
                                    [251, 191, 36, 255],
                                );
                                st.present_now();
                                return LRESULT(0);
                            }
                            // Ctrl+Alt+K -> Toggle Forward-All keyboard hook (Win / Alt+Tab)
                            if st.forward_all_kb {
                                st.forward_all_kb = false;
                                st.ll_hook.uninstall();
                            } else if st
                                .ll_hook
                                .install(hwnd, WM_APP_LL_KEY, st.ll_key_tx.clone())
                                .is_ok()
                            {
                                st.forward_all_kb = true;
                                st.forward_input = true;
                            }
                            st.show_toast(
                                "Win/Alt+Tab Keys",
                                if st.forward_all_kb { "Forwarding to host" } else { "Local desktop" },
                                [56, 152, 236, 255],
                            );
                            st.present_now();
                            true
                        }
                        0x5A => {
                            // Ctrl+Alt+Z -> Unlock mouse, disable Forward-All, pause input, release keys
                            st.forward_input = false;
                            st.forward_all_kb = false;
                            st.ll_hook.uninstall();
                            st.pointer_lock.release();
                            st.rel_history.clear();
                            st.release_held();
                            st.cursor_cache
                                .apply_now(false, !st.is_local_loopback);
                            st.show_toast("Input", "Unlocked & paused (Ctrl+Alt+I to resume)", [56, 200, 140, 255]);
                            st.present_now();
                            true
                        }
                        0x41 => {
                            // Ctrl+Alt+A -> Mute/Unmute speakers
                            st.mute_speakers = !st.mute_speakers;
                            let _ = st.to_net.send(ToNet::MuteSpeakers(st.mute_speakers));
                            st.show_toast(
                                "Host Audio",
                                if st.mute_speakers { "Muted" } else { "Unmuted" },
                                if st.mute_speakers { [230, 175, 55, 255] } else { [56, 200, 140, 255] },
                            );
                            st.present_now();
                            true
                        }
                        0x56 if !st.is_local_loopback && st.host_allow_mic_gamepads => {
                            // Ctrl+Alt+V -> Toggle Microphone (or arm/mute PTT)
                            st.mic_enabled = !st.mic_enabled;
                            if !st.mic_enabled {
                                st.ptt_held = false;
                            }
                            st.sync_mic_atomics();
                            let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::MicEnable {
                                enabled: st.mic_enabled,
                                sample_rate: reach_media::audio::MIC_SAMPLE_RATE,
                                channels: 1,
                            }));
                            st.show_toast(
                                "Microphone",
                                if st.mic_enabled {
                                    if st.mic_ptt_mode { "PTT Armed" } else { "Live to host" }
                                } else {
                                    "Muted"
                                },
                                if st.mic_enabled { [56, 200, 140, 255] } else { [120, 130, 150, 255] },
                            );
                            st.present_now();
                            true
                        }
                        0x52 => {
                            // Ctrl+Alt+R -> Enable live resize & Force Resize
                            if !st.is_local_loopback && !st.live_resize {
                                st.live_resize = true;
                                let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::SetStreamPrefs {
                                    max_bitrate_mbps: st.max_bitrate_mbps,
                                    live_resize: true,
                                }));
                            }
                            st.send_resize_sync_now();
                            st.show_toast("Display", "Requested resize sync", [56, 152, 236, 255]);
                            st.present_now();
                            true
                        }
                        0x54 if !st.is_local_loopback => {
                            st.quick_menu_open = false;
                            st.target_hz = if st.target_hz == 30 {
                                if st.default_target_hz == 30 {
                                    60
                                } else {
                                    st.default_target_hz
                                }
                            } else {
                                30
                            };
                            let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::SetVideoColorPrefs {
                                target_refresh_mhz: st.target_hz * 1000,
                                hdr_p010_supported: true,
                                hdr_enabled: st.hdr_enabled,
                            }));
                            let lbl = if st.target_hz <= 15 {
                                "15 fps (Low BW)".to_string()
                            } else if st.target_hz == 30 {
                                "30 fps (Stability)".to_string()
                            } else {
                                format!("{} fps", st.target_hz)
                            };
                            st.show_toast("Frame Rate", &lbl, [56, 152, 236, 255]);
                            st.present_now();
                            true
                        }
                        0x4E if !st.is_local_loopback && !st.remote_monitors.is_empty() => {
                            // Ctrl+Alt+N -> Cycle host monitor
                            let cur_idx = st
                                .remote_monitors
                                .iter()
                                .position(|m| m.id == st.active_monitor_id)
                                .unwrap_or(0);
                            let next = &st.remote_monitors[(cur_idx + 1) % st.remote_monitors.len()];
                            st.active_monitor_id = next.id.clone();
                            let name = next.name.clone();
                            let _ = st.to_net.send(ToNet::Ctrl(
                                ClientMsg::SelectCaptureTarget(CaptureTarget::Monitor(next.id.clone())),
                            ));
                            st.show_toast("Monitor", &name, [56, 152, 236, 255]);
                            st.present_now();
                            true
                        }
                        0x31..=0x39 if !st.is_local_loopback => {
                            // Ctrl+Alt+1..9 -> Jump directly to host monitor N
                            let idx = (vk - 0x31) as usize;
                            if let Some(m) = st.remote_monitors.get(idx) {
                                st.active_monitor_id = m.id.clone();
                                let name = m.name.clone();
                                let _ = st.to_net.send(ToNet::Ctrl(
                                    ClientMsg::SelectCaptureTarget(CaptureTarget::Monitor(m.id.clone())),
                                ));
                                st.show_toast("Monitor", &name, [56, 152, 236, 255]);
                                st.present_now();
                                true
                            } else {
                                false
                            }
                        }
                        0x46 if st.is_local_loopback => {
                            // Ctrl+Alt+F -> Simulate Fullscreen Game on Test Card
                            st.simulate_fullscreen = !st.simulate_fullscreen;
                            if let Some(tc) = &st.test_card {
                                tc.set_fullscreen(st.simulate_fullscreen);
                            }
                            true
                        }
                        _ => false,
                    };
                    if handled {
                        st.release_held();
                        return LRESULT(0);
                    }
                }

                if st.quick_menu_open {
                    return LRESULT(0);
                }
                if !st.is_local_loopback
                    && st.mic_ptt_mode
                    && st.mic_enabled
                    && st.host_allow_mic_gamepads
                    && st.ptt_hotkey.matches_win_vk(vk, ext)
                    && !(ctrl_down && alt_down)
                {
                    if !repeat && st.ptt_held != down {
                        st.ptt_held = down;
                        st.sync_mic_atomics();
                    }
                    return LRESULT(0);
                }
                if st.forward_input && st.host_allow_input && !repeat {
                    if let Some(hid) = win_scancode_to_hid(sc, ext) {
                        if down {
                            st.held_keys.insert(hid);
                        } else {
                            st.held_keys.remove(&hid);
                        }
                        let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::Key { usage: hid, down }));
                    }
                    return LRESULT(0);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_CLOSE => {
                st.ll_hook.uninstall();
                st.pointer_lock.release();
                st.release_held();
                st.stop.store(true, Ordering::Relaxed);
                st.closed.store(true, Ordering::Relaxed);
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                st.ll_hook.uninstall();
                st.pointer_lock.release();
                st.stop.store(true, Ordering::Relaxed);
                st.closed.store(true, Ordering::Relaxed);
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

type ActiveTxSlot = Arc<
    Mutex<
        Option<(
            iroh::endpoint::Connection,
            tokio::sync::mpsc::UnboundedSender<ClientMsg>,
        )>,
    >,
>;

struct ViewerAttemptOutcome {
    kind: DisconnectKind,
    connected_this_attempt: bool,
    reason: String,
    reboot_window_secs: Option<u16>,
}

#[allow(clippy::too_many_arguments)]
async fn run_viewer_client(
    ticket: ConnectionTicket,
    is_local_loopback: bool,
    prefs: PerHostSettings,
    mute_initial: bool,
    mut pending_launch_app: Option<InitialAppLaunch>,
    from_ui: mpsc::Receiver<ToNet>,
    host_ev_tx: mpsc::Sender<HostEvent>,
    drag_in_accepted: Arc<AtomicBool>,
    session_conn: SessionConnSlot,
    latest_display_req: Arc<Mutex<Option<DisplayRequest>>>,
    dev_rx: mpsc::Receiver<Option<ID3D11Device>>,
    latest_frame: Arc<Mutex<Option<DecodedFrame>>>,
    hwnd_raw: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    vs: Arc<Mutex<ViewerShared>>,
    shared: SharedHandle,
    mic_capture_armed: Arc<AtomicBool>,
    mic_transmitting: Arc<AtomicBool>,
    mic_level_permille: Arc<AtomicU32>,
    egui_ctx: egui::Context,
) -> Result<()> {
    let codecs = prefs.codec.apply_to_supported(&supported_client_codecs());
    tracing::info!(
        "Windows viewer advertising codecs: {codecs:?} ({})",
        prefs.presentation.short_tag()
    );

    let d3d11_device = dev_rx.recv_timeout(Duration::from_secs(3)).ok().flatten();
    let player = Arc::new(WasapiPlayer::start(mute_initial).ok());
    let active_tx: ActiveTxSlot = Arc::new(Mutex::new(None));

    // Persistent UI -> active session forwarding thread so `from_ui` survives reconnects.
    let stop_tx = stop.clone();
    let active_tx_c = active_tx.clone();
    let player_mute = player.clone();
    let tx_thread = std::thread::Builder::new()
        .name("reach-viewer-tx".into())
        .spawn(move || {
            let mut dgram = Vec::with_capacity(64);
            while !stop_tx.load(Ordering::Relaxed) {
                match from_ui.recv_timeout(Duration::from_millis(50)) {
                    Ok(ToNet::Ctrl(m)) => {
                        if let Ok(g) = active_tx_c.lock() {
                            if let Some((_, ctrl_tx)) = g.as_ref() {
                                let _ = ctrl_tx.send(m);
                            }
                        }
                    }
                    Ok(ToNet::MouseAbs(m)) => {
                        dgram.clear();
                        m.encode(&mut dgram);
                        let conn_opt = active_tx_c.lock().ok().and_then(|g| g.as_ref().map(|(c, _)| c.clone()));
                        if let Some(conn) = conn_opt {
                            let _ = conn.send_datagram(Bytes::copy_from_slice(&dgram));
                        }
                    }
                    Ok(ToNet::MouseRel(m)) => {
                        dgram.clear();
                        m.encode(&mut dgram);
                        let conn_opt = active_tx_c.lock().ok().and_then(|g| g.as_ref().map(|(c, _)| c.clone()));
                        if let Some(conn) = conn_opt {
                            let _ = conn.send_datagram(Bytes::copy_from_slice(&dgram));
                        }
                    }
                    Ok(ToNet::MuteSpeakers(muted)) => {
                        if let Some(p) = player_mute.as_ref() {
                            p.set_muted(muted);
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })?;

    let mut backoff = ReconnectBackoff::default();
    let mut had_connected = false;
    let mut last_err: Option<String> = None;

    while !stop.load(Ordering::Relaxed) {
        let is_reconnect = had_connected;
        let max_attempt_timeout = if backoff.window_secs() > 30 { 6 } else { 8 };
        let connect_timeout = if is_reconnect {
            backoff
                .remaining_at(Instant::now())
                .clamp(Duration::from_secs(2), Duration::from_secs(max_attempt_timeout))
        } else {
            Duration::from_secs(8)
        };
        let outcome = run_viewer_attempt(
            &ticket,
            is_local_loopback,
            &prefs,
            &codecs,
            &mut pending_launch_app,
            d3d11_device.clone(),
            is_reconnect,
            connect_timeout,
            active_tx.clone(),
            host_ev_tx.clone(),
            drag_in_accepted.clone(),
            session_conn.clone(),
            latest_display_req.clone(),
            latest_frame.clone(),
            hwnd_raw.clone(),
            stop.clone(),
            closed.clone(),
            vs.clone(),
            shared.clone(),
            mic_capture_armed.clone(),
            mic_transmitting.clone(),
            mic_level_permille.clone(),
            egui_ctx.clone(),
            player.clone(),
        )
        .await;

        if let Ok(mut g) = active_tx.lock() {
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

        if is_local_loopback || !had_connected {
            last_err = Some(outcome.reason);
            break;
        }

        let Some(step) = backoff.next_step(Instant::now()) else {
            last_err = Some(format!(
                "Reconnect timed out after {}s ({})",
                backoff.window_secs(),
                outcome.reason
            ));
            break;
        };

        tracing::info!(
            "Windows viewer unexpected drop ({}); reconnecting attempt #{} in {:?} ({}s left)",
            outcome.reason,
            step.attempt,
            step.delay,
            step.remaining_secs
        );
        if let Ok(mut g) = vs.lock() {
            g.connected = false;
            g.reconnecting = Some((step.attempt, step.remaining_secs, outcome.reason.clone()));
            g.stats_line = format!(
                "Connection lost — reconnecting to {} (attempt #{}, {}s left)",
                ticket.host_name, step.attempt, step.remaining_secs
            );
            g.overlay_dirty = true;
        }
        if let Ok(mut sg) = shared.lock() {
            sg.client_status_line = format!(
                "Reconnecting to {} (attempt #{}, {}s left)...",
                ticket.host_name, step.attempt, step.remaining_secs
            );
        }
        let _ = host_ev_tx.send(HostEvent::Reconnecting {
            attempt: step.attempt,
            remaining_secs: step.remaining_secs,
            detail: outcome.reason.clone(),
        });
        post_host_event(&hwnd_raw);
        egui_ctx.request_repaint();

        let sleep_start = Instant::now();
        let mut last_shown_rem = step.remaining_secs;
        while sleep_start.elapsed() < step.delay && !stop.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let rem_now = backoff.remaining_at(Instant::now()).as_secs().max(1);
            if rem_now != last_shown_rem {
                last_shown_rem = rem_now;
                if let Ok(mut g) = vs.lock() {
                    if let Some(ref mut r) = g.reconnecting {
                        r.1 = rem_now;
                    }
                    g.overlay_dirty = true;
                }
                let _ = host_ev_tx.send(HostEvent::Reconnecting {
                    attempt: step.attempt,
                    remaining_secs: rem_now,
                    detail: outcome.reason.clone(),
                });
                post_host_event(&hwnd_raw);
                egui_ctx.request_repaint();
            }
        }
    }

    stop.store(true, Ordering::Relaxed);
    let _ = tx_thread.join();
    if let Some(err) = last_err {
        Err(anyhow::anyhow!("{err}"))
    } else {
        Ok(())
    }
}

fn post_host_event(hwnd_raw: &Arc<AtomicUsize>) {
    let raw = hwnd_raw.load(Ordering::Relaxed);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(raw as *mut c_void)),
                WM_APP_HOST_EVENT,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_viewer_attempt(
    ticket: &ConnectionTicket,
    is_local_loopback: bool,
    prefs: &PerHostSettings,
    codecs: &[Codec],
    pending_launch_app: &mut Option<InitialAppLaunch>,
    d3d11_device: Option<ID3D11Device>,
    is_reconnect: bool,
    connect_timeout: Duration,
    active_tx: ActiveTxSlot,
    host_ev_tx: mpsc::Sender<HostEvent>,
    drag_in_accepted: Arc<AtomicBool>,
    session_conn: SessionConnSlot,
    latest_display_req: Arc<Mutex<Option<DisplayRequest>>>,
    latest_frame: Arc<Mutex<Option<DecodedFrame>>>,
    hwnd_raw: Arc<AtomicUsize>,
    user_stop: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    vs: Arc<Mutex<ViewerShared>>,
    shared: SharedHandle,
    mic_capture_armed: Arc<AtomicBool>,
    mic_transmitting: Arc<AtomicBool>,
    mic_level_permille: Arc<AtomicU32>,
    egui_ctx: egui::Context,
    player: Arc<Option<WasapiPlayer>>,
) -> ViewerAttemptOutcome {
    let attempt_stop = Arc::new(AtomicBool::new(false));
    let client_key =
        crate::identity::client_secret_key_for_target(&ticket.endpoint_id, is_local_loopback);
    let (builder, relay_label) = crate::net_cfg::endpoint_builder(false);
    tracing::info!("Windows viewer relay mode: {relay_label}");
    let ep = match builder
        .secret_key(client_key)
        .alpns(vec![reach_proto::ALPN.to_vec()])
        .bind()
        .await
    {
        Ok(e) => e,
        Err(e) => {
            return ViewerAttemptOutcome {
                kind: DisconnectKind::UnexpectedDrop,
                connected_this_attempt: false,
                reason: format!("bind viewer iroh endpoint: {e:#}"),
                reboot_window_secs: None,
            };
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(3), ep.online()).await;

    let ticket_for_auth = ticket.clone();
    let id: EndpointId = match ticket.endpoint_id.parse() {
        Ok(id) => id,
        Err(e) => {
            ep.close().await;
            return ViewerAttemptOutcome {
                kind: DisconnectKind::Terminal,
                connected_this_attempt: false,
                reason: format!("parse host endpoint_id: {e:#}"),
                reboot_window_secs: None,
            };
        }
    };
    let mut t_addrs: Vec<TransportAddr> =
        ticket.addrs.iter().copied().map(TransportAddr::Ip).collect();
    if let Some(r) = ticket.relay_url.as_ref().and_then(|s| s.parse::<RelayUrl>().ok()) {
        t_addrs.push(TransportAddr::Relay(r));
    }
    let target = if t_addrs.is_empty() {
        EndpointAddr::from(id)
    } else {
        EndpointAddr::from_parts(id, t_addrs)
    };

    let connect_fut = ep.connect(target, reach_proto::ALPN);
    let conn = match tokio::time::timeout(connect_timeout, connect_fut).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            ep.close().await;
            return ViewerAttemptOutcome {
                kind: DisconnectKind::UnexpectedDrop,
                connected_this_attempt: false,
                reason: format!("connect failed: {e}"),
                reboot_window_secs: None,
            };
        }
        Err(_) => {
            ep.close().await;
            return ViewerAttemptOutcome {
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
        return ViewerAttemptOutcome {
            kind: DisconnectKind::Terminal,
            connected_this_attempt: false,
            reason: String::new(),
            reboot_window_secs: None,
        };
    }

    if let Ok(mut g) = session_conn.lock() {
        *g = Some((conn.clone(), tokio::runtime::Handle::current()));
    }
    let initial_path = crate::net_cfg::describe_connection_path(&conn);
    if let Ok(mut g) = vs.lock() {
        g.connected = true;
        g.path = initial_path.clone();
        if !is_reconnect {
            g.stats_line = format!(
                "Connected to {} ({}) — waiting for stream...",
                ticket.host_name, initial_path.label
            );
            g.overlay_dirty = true;
        }
    }
    if let Ok(mut sg) = shared.lock() {
        sg.client_path = initial_path;
        if !is_reconnect {
            sg.client_status_line = format!("Viewer connected to {}", ticket.host_name);
        }
    }

    let (mut send_stream, mut recv_stream) = match conn.open_bi().await {
        Ok(s) => s,
        Err(e) => {
            if let Ok(mut g) = session_conn.lock() {
                *g = None;
            }
            ep.close().await;
            return ViewerAttemptOutcome {
                kind: DisconnectKind::UnexpectedDrop,
                connected_this_attempt: false,
                reason: format!("open_bi control: {e}"),
                reboot_window_secs: None,
            };
        }
    };
    let init_hz = if prefs.target_fps > 0 {
        prefs.target_fps.clamp(15, 144)
    } else {
        60
    };
    let display = latest_display_req
        .lock()
        .ok()
        .and_then(|g| *g)
        .unwrap_or(DisplayRequest {
            width: 1280,
            height: 720,
            scale_permille: prefs.resolve_scale_permille(1000),
            refresh_mhz: init_hz * 1000,
        });
    let hello = ClientMsg::Hello {
        version: reach_proto::PROTOCOL_VERSION,
        caps: ClientCaps {
            codecs: codecs.to_vec(),
            max_width: 7680,
            max_height: 4320,
            cursor_forwarding: !is_local_loopback,
            relative_mouse: !is_local_loopback,
        },
        display,
    };
    let mut wire = Vec::new();
    let send_res = encode_frame(&hello, &mut wire)
        .and_then(|_| {
            encode_frame(
                &ClientMsg::SetStreamPrefs {
                    max_bitrate_mbps: prefs.max_bitrate_mbps,
                    live_resize: prefs.live_resize,
                },
                &mut wire,
            )
        })
        .and_then(|_| {
            encode_frame(
                &ClientMsg::SetVideoColorPrefs {
                    target_refresh_mhz: display.refresh_mhz.max(30_000),
                    hdr_p010_supported: true,
                    hdr_enabled: prefs.hdr_enabled,
                },
                &mut wire,
            )
        });
    if let Err(e) = send_res {
        if let Ok(mut g) = session_conn.lock() {
            *g = None;
        }
        ep.close().await;
        return ViewerAttemptOutcome {
            kind: DisconnectKind::Terminal,
            connected_this_attempt: false,
            reason: format!("encode hello: {e:#}"),
            reboot_window_secs: None,
        };
    }
    if let Err(e) = send_stream.write_all(&wire).await {
        if let Ok(mut g) = session_conn.lock() {
            *g = None;
        }
        ep.close().await;
        return ViewerAttemptOutcome {
            kind: DisconnectKind::UnexpectedDrop,
            connected_this_attempt: false,
            reason: format!("send hello: {e}"),
            reboot_window_secs: None,
        };
    }

    let epoch = Instant::now();
    let rtt_us = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let net_us_atomic = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let host_enc_us_atomic = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let fec_rec_atomic = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let fec_lost_atomic = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let audio_pkts_atomic = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let audio_peak_bits = Arc::new(std::sync::atomic::AtomicU32::new((-120.0f32).to_bits()));

    let (ctrl_tx, mut ctrl_rx) = tokio::sync::mpsc::unbounded_channel::<ClientMsg>();
    if let Ok(mut g) = active_tx.lock() {
        *g = Some((conn.clone(), ctrl_tx.clone()));
    }
    if let Ok(mut sg) = shared.lock() {
        sg.client_ctrl_tx = Some(ctrl_tx.clone());
    }
    let file_bridge = shared
        .lock()
        .ok()
        .and_then(|g| g.file_mgr.clone())
        .map(|mgr| {
            mgr.set_allow_incoming(prefs.allow_files);
            mgr.clipboard().set_enabled(prefs.allow_clipboard);
            let (tx, bridge) = crate::net_cfg::FileSessionBridge::start(
                mgr,
                conn.clone(),
                attempt_stop.clone(),
                Some(egui_ctx.clone()),
                !is_local_loopback,
            );
            if let Ok(mut sg) = shared.lock() {
                sg.client_file_tx = Some(tx);
            }
            bridge
        });

    // Control stream writer + 1s RTT Ping.
    let stop_writer = attempt_stop.clone();
    let user_stop_writer = user_stop.clone();
    let ctrl_ping = ctrl_tx.clone();
    tokio::spawn(async move {
        let mut wire = Vec::with_capacity(512);
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let _ = ctrl_ping.send(ClientMsg::Ping { client_ts_us: epoch.elapsed().as_micros() as u64 });
                }
                msg = ctrl_rx.recv() => {
                    let Some(m) = msg else { break };
                    wire.clear();
                    if encode_frame(&m, &mut wire).is_ok() && send_stream.write_all(&wire).await.is_err() {
                        break;
                    }
                }
            }
            if stop_writer.load(Ordering::Relaxed) || user_stop_writer.load(Ordering::Relaxed) {
                break;
            }
        }
    });

    // Video decode thread: outputs zero-copy D3D11Nv12 / Nv12 directly to D3D11Presenter.
    let vframe_queue = VideoFrameQueue::new(4);
    let vframe_queue_dec = vframe_queue.clone();
    let (vcodec_tx, vcodec_rx) = mpsc::channel::<(Codec, u32, u32, bool)>();
    let stop_vdec = attempt_stop.clone();
    let user_stop_vdec = user_stop.clone();
    let vs_vdec = vs.clone();
    let shared_vdec = shared.clone();
    let ctx_vdec = egui_ctx.clone();
    let rtt_c = rtt_us.clone();
    let net_c = net_us_atomic.clone();
    let fec_rec_c = fec_rec_atomic.clone();
    let fec_lost_c = fec_lost_atomic.clone();
    let apkt_c = audio_pkts_atomic.clone();
    let apeak_c = audio_peak_bits.clone();
    let ctrl_kf = ctrl_tx.clone();
    let conn_vdec = conn.clone();
    let hwnd_vdec = hwnd_raw.clone();
    let presentation_tag = prefs.presentation.short_tag();

    let vdec_thread = std::thread::Builder::new()
        .name("reach-viewer-vdec".into())
        .spawn(move || {
            let mut dec: Option<Box<dyn reach_media::VideoDecoder>> = None;
            let mut cur_dim = (0u32, 0u32);
            let mut cur_hdr = false;
            let mut hist = Histogram::<u64>::new_with_bounds(1, 10_000_000, 3).unwrap();
            let mut fps = 0u64;
            let mut last_rep = Instant::now();
            let mut last_kf_req = Instant::now() - Duration::from_secs(1);

            while !stop_vdec.load(Ordering::Relaxed) && !user_stop_vdec.load(Ordering::Relaxed) {
                while let Ok((c, w, h, hdr)) = vcodec_rx.try_recv() {
                    if dec.as_ref().map(|d| d.codec()) != Some(c) || cur_dim != (w, h) || cur_hdr != hdr {
                        // Drop old hardware decoder before opening replacement for the new mode.
                        drop(dec.take());
                        match create_decoder_with_d3d11_hdr(c, w, h, d3d11_device.clone(), hdr) {
                            Ok(d) => {
                                tracing::info!(
                                    "Windows D3D11 viewer decoder: {} ({c:?} {w}x{h} hdr={hdr})",
                                    d.name()
                                );
                                cur_dim = (w, h);
                                cur_hdr = hdr;
                                if let Ok(mut g) = vs_vdec.lock() {
                                    g.decoder_name = d.name().to_string();
                                    g.codec = Some(c);
                                    g.stream_declared_size = (w, h);
                                    g.stream_size = (w, h);
                                    g.overlay_dirty = true;
                                }
                                dec = Some(d);
                                let _ = ctrl_kf.send(ClientMsg::RequestKeyframe);
                                last_kf_req = Instant::now();
                            }
                            Err(e) => {
                                tracing::error!("viewer decoder init failed ({c:?}): {e:#}");
                                if let Ok(mut g) = vs_vdec.lock() {
                                    g.error = Some(format!("{e:#}"));
                                    g.overlay_dirty = true;
                                }
                                user_stop_vdec.store(true, Ordering::Relaxed);
                                stop_vdec.store(true, Ordering::Relaxed);
                                return;
                            }
                        }
                    }
                }

                match vframe_queue_dec.pop_timeout(Duration::from_millis(25)) {
                    Ok(Some(qf)) => {
                        let Some(d) = dec.as_mut() else { continue };
                        let t0 = Instant::now();
                        match d.decode_raw(&qf.data, qf.capture_ts_us) {
                            Ok(Some(raw_frame)) => {
                                let _ = hist.record(t0.elapsed().as_micros().max(1) as u64);
                                let fw = raw_frame.width();
                                let fh = raw_frame.height();
                                if let Ok(mut g) = latest_frame.lock() {
                                    *g = Some(raw_frame);
                                }
                                if let Ok(mut g) = vs_vdec.lock() {
                                    let (vis_w, vis_h) = compute_content_crop_and_dims(
                                        fw,
                                        fh,
                                        g.stream_declared_size.0,
                                        g.stream_declared_size.1,
                                    )
                                    .0;
                                    if g.stream_size != (vis_w, vis_h) {
                                        g.stream_size = (vis_w, vis_h);
                                        g.overlay_dirty = true;
                                    }
                                }
                                let raw = hwnd_vdec.load(Ordering::Relaxed);
                                if raw != 0 {
                                    unsafe {
                                        let _ = PostMessageW(
                                            Some(HWND(raw as *mut c_void)),
                                            WM_APP_FRAME,
                                            WPARAM(0),
                                            LPARAM(0),
                                        );
                                    }
                                }
                                fps += 1;
                            }
                            Ok(None) => {}
                            Err(e) => {
                                tracing::warn!("viewer decode error: {e:#}");
                                if last_kf_req.elapsed() >= Duration::from_millis(500) {
                                    let _ = ctrl_kf.send(ClientMsg::RequestKeyframe);
                                    last_kf_req = Instant::now();
                                }
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(()) => break,
                }

                if last_rep.elapsed() >= Duration::from_secs(1) {
                    let dec_name = dec.as_ref().map(|d| d.name()).unwrap_or("none");
                    let p50 = hist.value_at_quantile(0.5) as f64 / 1e3;
                    let p99 = hist.value_at_quantile(0.99) as f64 / 1e3;
                    let rtt = rtt_c.load(Ordering::Relaxed) as f64 / 1e3;
                    let net_ms = net_c.load(Ordering::Relaxed) as f64 / 1e3;
                    let fec_r = fec_rec_c.load(Ordering::Relaxed);
                    let fec_l = fec_lost_c.load(Ordering::Relaxed);
                    let apkts = apkt_c.swap(0, Ordering::Relaxed);
                    let apeak = f32::from_bits(apeak_c.swap((-120.0f32).to_bits(), Ordering::Relaxed));
                    let path = crate::net_cfg::describe_connection_path(&conn_vdec);

                    let line = format!(
                        "[{p_lbl}] {dec_name} {}x{} | {fps} fps | dec {p50:.2}/{p99:.2}ms | rtt {rtt:.1}ms | audio {apkts} pkt/s ({apeak:.1} dBFS) | {presentation_tag}",
                        cur_dim.0,
                        cur_dim.1,
                        p_lbl = path.label,
                    );
                    reach_log::set_section("Windows Stream Viewer", &line);
                    if let Ok(mut g) = vs_vdec.lock() {
                        g.fps = fps;
                        g.decode_p50_ms = p50;
                        g.decode_p99_ms = p99;
                        g.net_ms = net_ms;
                        g.rtt_ms = rtt;
                        g.fec_recovered = fec_r;
                        g.frames_lost = fec_l;
                        g.audio_pkts_s = apkts;
                        g.audio_peak_dbfs = apeak;
                        g.path = path.clone();
                        g.stats_line = line.clone();
                        g.overlay_dirty = true;
                    }
                    if let Ok(mut sg) = shared_vdec.lock() {
                        sg.client_path = path;
                        sg.client_status_line = line;
                    }
                    let raw = hwnd_vdec.load(Ordering::Relaxed);
                    if raw != 0 {
                        unsafe {
                            let _ = PostMessageW(
                                Some(HWND(raw as *mut c_void)),
                                WM_APP_STATS,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                    ctx_vdec.request_repaint();
                    fps = 0;
                    hist.reset();
                    last_rep = Instant::now();
                }
            }
        });

    // Audio decode thread.
    let (a_tx, a_rx) = mpsc::channel::<(u32, Vec<u8>)>();
    let stop_adec = attempt_stop.clone();
    let user_stop_adec = user_stop.clone();
    let player_c = player;
    let apkt_a = audio_pkts_atomic.clone();
    let apeak_a = audio_peak_bits.clone();
    let adec_thread = std::thread::Builder::new()
        .name("reach-viewer-adec".into())
        .spawn(move || {
            let Ok(mut opus) = AudioOpusDecoder::new() else { return };
            let mut pcm = Vec::with_capacity(2048);
            while !stop_adec.load(Ordering::Relaxed) && !user_stop_adec.load(Ordering::Relaxed) {
                match a_rx.recv_timeout(Duration::from_millis(25)) {
                    Ok((seq, bytes)) => {
                        pcm.clear();
                        if opus.decode_packet(seq, &bytes, &mut pcm).is_ok() && !pcm.is_empty() {
                            let pk = peak_dbfs(&pcm);
                            let prev = f32::from_bits(apeak_a.load(Ordering::Relaxed));
                            if pk > prev {
                                apeak_a.store(pk.to_bits(), Ordering::Relaxed);
                            }
                            apkt_a.fetch_add(1, Ordering::Relaxed);
                            if let Some(p) = player_c.as_ref() {
                                p.push_samples(&pcm);
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });

    // Reader loop: control + video/audio datagrams.
    let mut dec_ctrl = FrameDecoder::new();
    let mut clock_sync = ClockSyncEstimator::new();
    let mut ctrl_buf = [0u8; 8192];
    let mut reasm = Reassembler::new();
    let mut last_lost = 0u64;
    let mut need_kf = false;
    let mut last_lost_kf = Instant::now() - Duration::from_secs(1);
    let mut last_host_activity = Instant::now();
    let mut last_stream_cfg: Option<(Codec, u32, u32, bool)> = None;
    let mut outcome_kind = DisconnectKind::UnexpectedDrop;
    let mut outcome_reason = "Connection lost".to_string();
    let mut outcome_reboot_window: Option<u16> = None;
    let mut session_established = false;
    let mic_input = (!is_local_loopback).then(|| {
        crate::win::audio::WasapiMicInput::start(
            conn.clone(),
            epoch,
            mic_capture_armed.clone(),
            mic_transmitting.clone(),
            mic_level_permille.clone(),
            attempt_stop.clone(),
        )
    });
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
                    let stats = reasm.stats();
                    fec_lost_atomic.store(stats.frames_lost, Ordering::Relaxed);
                    last_lost = stats.frames_lost;
                    need_kf = true;
                    if session_established && last_lost_kf.elapsed() >= Duration::from_millis(350) {
                        last_lost_kf = Instant::now();
                        let _ = ctrl_tx.send(ClientMsg::RequestKeyframe);
                    }
                } else if need_kf && session_established && last_lost_kf.elapsed() >= Duration::from_millis(450) {
                    last_lost_kf = Instant::now();
                    let _ = ctrl_tx.send(ClientMsg::RequestKeyframe);
                }
                if session_established
                    && !is_local_loopback
                    && last_host_activity.elapsed() >= Duration::from_secs(9)
                {
                    tracing::warn!("Windows viewer host unresponsive for 9s; reconnecting");
                    outcome_reason = "Host stopped responding".into();
                    break;
                }
            }
            r = recv_stream.read(&mut ctrl_buf) => {
                match r {
                    Ok(Some(n)) => {
                        last_host_activity = Instant::now();
                        dec_ctrl.push(&ctrl_buf[..n]);
                        while let Ok(Some(msg)) = dec_ctrl.next::<HostMsg>() {
                            match msg {
                                HostMsg::Welcome { .. } => {
                                    if !session_established {
                                        session_established = true;
                                        if let Ok(mut g) = vs.lock() {
                                            g.connected = true;
                                            g.reconnecting = None;
                                            g.error = None;
                                            g.overlay_dirty = true;
                                        }
                                        if let Ok(mut sg) = shared.lock() {
                                            sg.client_status_line = format!(
                                                "Viewer connected to {}",
                                                ticket.host_name
                                            );
                                        }
                                        if is_reconnect {
                                            let _ = host_ev_tx.send(HostEvent::Reconnected);
                                            post_host_event(&hwnd_raw);
                                        }
                                    }
                                    if !is_local_loopback {
                                        if let Some(launch) = pending_launch_app.take() {
                                            match launch {
                                                InitialAppLaunch::DesktopApp { app_id } => {
                                                    let _ = ctrl_tx.send(ClientMsg::LaunchApp { app_id });
                                                }
                                                InitialAppLaunch::SeamlessApp { app_id, .. } => {
                                                    let _ = ctrl_tx.send(ClientMsg::LaunchAppSeamless { app_id });
                                                }
                                                InitialAppLaunch::SeamlessWindow { hwnd, .. } => {
                                                    let _ = ctrl_tx.send(ClientMsg::SelectCaptureTarget(
                                                        CaptureTarget::Window(hwnd),
                                                    ));
                                                }
                                            }
                                        }
                                    }
                                }
                                HostMsg::HostNetworkInfo { wol_macs } => {
                                    if !is_local_loopback && !wol_macs.is_empty() {
                                        let store_path = crate::identity::saved_hosts_path();
                                        if let Ok(mut store) = SavedHostStore::load(&store_path) {
                                            if store.update_wol_macs(&ticket.endpoint_id, wol_macs).unwrap_or(false) {
                                                let updated = store.hosts().to_vec();
                                                if let Ok(mut sg) = shared.lock() {
                                                    sg.saved_hosts = updated;
                                                }
                                                egui_ctx.request_repaint();
                                            }
                                        }
                                    }
                                }
                                HostMsg::PinnedApps { apps } => {
                                    if !is_local_loopback {
                                        let store_path = crate::identity::saved_hosts_path();
                                        let updated_hosts = SavedHostStore::load(&store_path)
                                            .ok()
                                            .and_then(|mut store| {
                                                if store.update_pinned_apps(&ticket.endpoint_id, apps.clone()).unwrap_or(false) {
                                                    Some(store.hosts().to_vec())
                                                } else {
                                                    None
                                                }
                                            });
                                        if let Ok(mut sg) = shared.lock() {
                                            sg.remote_pinned_apps = apps;
                                            if let Some(h) = updated_hosts {
                                                sg.saved_hosts = h;
                                            }
                                        }
                                        egui_ctx.request_repaint();
                                    }
                                }
                                HostMsg::AppLaunchResult { launched, message, .. } => {
                                    let _ = host_ev_tx.send(HostEvent::AppLaunchResult {
                                        launched,
                                        message,
                                    });
                                    post_host_event(&hwnd_raw);
                                }
                                HostMsg::SessionPermissions {
                                    allow_input,
                                    allow_files,
                                    allow_clipboard,
                                    allow_mic_gamepads,
                                } => {
                                    if let Some(mgr) = shared.lock().ok().and_then(|g| g.file_mgr.clone()) {
                                        mgr.set_allow_incoming(prefs.allow_files && allow_files);
                                        mgr.clipboard()
                                            .set_enabled(prefs.allow_clipboard && allow_clipboard);
                                    }
                                    let _ = host_ev_tx.send(HostEvent::SessionPermissions {
                                        allow_input,
                                        allow_files,
                                        allow_clipboard,
                                        allow_mic_gamepads,
                                    });
                                    post_host_event(&hwnd_raw);
                                }
                                HostMsg::StreamStart { codec, width, height, refresh_mhz, .. } => {
                                    if !session_established {
                                        session_established = true;
                                        if let Ok(mut g) = vs.lock() {
                                            g.connected = true;
                                            g.reconnecting = None;
                                            g.error = None;
                                            g.overlay_dirty = true;
                                        }
                                        if is_reconnect {
                                            let _ = host_ev_tx.send(HostEvent::Reconnected);
                                            post_host_event(&hwnd_raw);
                                        }
                                    }
                                    let hdr = last_stream_cfg.map(|t| t.3).unwrap_or(false);
                                    last_stream_cfg = Some((codec, width, height, hdr));
                                    if let Ok(mut g) = vs.lock() {
                                        g.stream_refresh_hz = (refresh_mhz / 1000).max(30);
                                        if width > 0 && height > 0 {
                                            g.stream_declared_size = (width, height);
                                            g.stream_size = (width, height);
                                        }
                                        g.overlay_dirty = true;
                                    }
                                    if width > 0 && height > 0 {
                                        let _ = host_ev_tx.send(HostEvent::StreamStart { width, height });
                                        post_host_event(&hwnd_raw);
                                    }
                                    let _ = vcodec_tx.send((codec, width, height, hdr));
                                }
                                HostMsg::StreamColorInfo { bit_depth, transfer, hdr_metadata, .. } => {
                                    let is_hdr = transfer == ColorTransfer::Hdr10PqBt2020 || bit_depth >= 10;
                                    if let Ok(mut g) = vs.lock() {
                                        g.stream_hdr = is_hdr;
                                        g.overlay_dirty = true;
                                    }
                                    if let Some((c, w, h, _)) = last_stream_cfg {
                                        last_stream_cfg = Some((c, w, h, is_hdr));
                                        let _ = vcodec_tx.send((c, w, h, is_hdr));
                                    }
                                    let _ = host_ev_tx.send(HostEvent::StreamColor {
                                        is_hdr,
                                        metadata: hdr_metadata,
                                    });
                                    post_host_event(&hwnd_raw);
                                }
                                HostMsg::CursorShape { id, width, height, hotspot_x, hotspot_y, rgba } => {
                                    let _ = host_ev_tx.send(HostEvent::CursorShape {
                                        id,
                                        width,
                                        height,
                                        hotspot_x,
                                        hotspot_y,
                                        rgba,
                                    });
                                    post_host_event(&hwnd_raw);
                                }
                                HostMsg::CursorSet { id } => {
                                    let _ = host_ev_tx.send(HostEvent::CursorSet { id });
                                    post_host_event(&hwnd_raw);
                                }
                                HostMsg::MouseMode(mode) => {
                                    let _ = host_ev_tx.send(HostEvent::MouseMode(mode));
                                    post_host_event(&hwnd_raw);
                                }
                                HostMsg::DragInState { accepted } => {
                                    drag_in_accepted.store(accepted, Ordering::Relaxed);
                                }
                                HostMsg::DragOutOffer { offer_id, files } => {
                                    let _ = host_ev_tx.send(HostEvent::DragOutOffer { offer_id, files });
                                    post_host_event(&hwnd_raw);
                                }
                                HostMsg::ResizeFrozen(frozen) => {
                                    if let Ok(mut g) = vs.lock() {
                                        g.resize_frozen = frozen;
                                        g.overlay_dirty = true;
                                    }
                                    let raw = hwnd_raw.load(Ordering::Relaxed);
                                    if raw != 0 {
                                        unsafe {
                                            let _ = PostMessageW(
                                                Some(HWND(raw as *mut c_void)),
                                                WM_APP_STATS,
                                                WPARAM(0),
                                                LPARAM(0),
                                            );
                                        }
                                    }
                                }
                                HostMsg::CaptureSources { monitors, windows, active } => {
                                    let (active_mon_id, active_label) = match &active {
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
                                            (id.clone(), lbl)
                                        }
                                        CaptureTarget::Window(hwnd) => {
                                            let lbl = windows
                                                .iter()
                                                .find(|w| w.hwnd == *hwnd)
                                                .map(|w| format!("App: {}", w.title))
                                                .unwrap_or_else(|| format!("App: 0x{hwnd:x}"));
                                            (String::new(), lbl)
                                        }
                                    };
                                    let active_window_hwnd = match &active {
                                        CaptureTarget::Window(hwnd) => Some(*hwnd),
                                        CaptureTarget::Monitor(_) => None,
                                    };
                                    if let Ok(mut sg) = shared.lock() {
                                        sg.remote_monitors = monitors.clone();
                                        sg.remote_windows = windows.clone();
                                        sg.remote_active_target = Some(active);
                                    }
                                    egui_ctx.request_repaint();
                                    let _ = host_ev_tx.send(HostEvent::CaptureSources {
                                        monitors,
                                        windows,
                                        active_monitor_id: active_mon_id,
                                        active_window_hwnd,
                                        active_label,
                                    });
                                    post_host_event(&hwnd_raw);
                                }
                                HostMsg::Pong { client_ts_us, host_ts_us } => {
                                    let now_us = epoch.elapsed().as_micros() as u64;
                                    rtt_us.store(now_us.saturating_sub(client_ts_us), Ordering::Relaxed);
                                    clock_sync.on_pong(client_ts_us, host_ts_us, now_us, Instant::now());
                                }
                                HostMsg::HostPipelineStats {
                                    capture_p50_us,
                                    encode_p50_us,
                                    target_kbps,
                                    sent_kbps,
                                    ..
                                } => {
                                    host_enc_us_atomic.store(encode_p50_us, Ordering::Relaxed);
                                    if let Ok(mut g) = vs.lock() {
                                        g.cap_ms = capture_p50_us as f64 / 1e3;
                                        g.enc_ms = encode_p50_us as f64 / 1e3;
                                        g.target_bitrate_mbps = target_kbps as f64 / 1e3;
                                        g.bitrate_mbps = sent_kbps as f64 / 1e3;
                                    }
                                }
                                HostMsg::TakenOver => {
                                    tracing::info!("session taken over by another device");
                                    if let Ok(mut g) = vs.lock() {
                                        g.error = Some("Session taken over by another device.".into());
                                        g.stats_line = "Taken over by another device".into();
                                        g.overlay_dirty = true;
                                    }
                                    if let Ok(mut g) = session_conn.lock() {
                                        *g = None;
                                    }
                                    if let Ok(mut sg) = shared.lock() {
                                        sg.client_status_line =
                                            "Session taken over by another device".into();
                                    }
                                    outcome_kind = DisconnectKind::Terminal;
                                    outcome_reason = "Session taken over by another device.".into();
                                    user_stop.store(true, Ordering::Relaxed);
                                    attempt_stop.store(true, Ordering::Relaxed);
                                    egui_ctx.request_repaint();
                                    break;
                                }
                                HostMsg::AuthRequired { host_name, pairing_open, message } => {
                                    tracing::info!("host requires pairing: {message}");
                                    if let Ok(mut g) = session_conn.lock() {
                                        *g = None;
                                    }
                                    if let Ok(mut sg) = shared.lock() {
                                        sg.auth_prompt = Some(crate::state::AuthPromptState {
                                            ticket: ticket_for_auth.clone(),
                                            host_name,
                                            pairing_open,
                                            message: message.clone(),
                                            prefilled_pin: String::new(),
                                        });
                                        sg.client_status_line = format!("Pairing required: {message}");
                                    }
                                    outcome_kind = DisconnectKind::Terminal;
                                    outcome_reason = format!("Pairing required: {message}");
                                    closed.store(true, Ordering::Relaxed);
                                    user_stop.store(true, Ordering::Relaxed);
                                    attempt_stop.store(true, Ordering::Relaxed);
                                    egui_ctx.request_repaint();
                                    break;
                                }
                                HostMsg::HostRebooting {
                                    reconnect_window_secs,
                                    message,
                                } => {
                                    tracing::info!(
                                        "host rebooting (arming {reconnect_window_secs}s reconnect): {message}"
                                    );
                                    outcome_kind = DisconnectKind::UnexpectedDrop;
                                    outcome_reason = message;
                                    outcome_reboot_window = Some(reconnect_window_secs);
                                    attempt_stop.store(true, Ordering::Relaxed);
                                    break;
                                }
                                HostMsg::Error { message } => {
                                    if let Ok(mut g) = vs.lock() {
                                        g.error = Some(message.clone());
                                        g.stats_line = format!("Host error: {message}");
                                        g.overlay_dirty = true;
                                    }
                                    if let Ok(mut g) = session_conn.lock() {
                                        *g = None;
                                    }
                                    if let Ok(mut sg) = shared.lock() {
                                        sg.client_status_line = format!("Host error: {message}");
                                    }
                                    outcome_kind = DisconnectKind::Terminal;
                                    outcome_reason = message;
                                    user_stop.store(true, Ordering::Relaxed);
                                    attempt_stop.store(true, Ordering::Relaxed);
                                    egui_ctx.request_repaint();
                                    break;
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
                            let maybe_frame = reasm.push(&bytes);
                            let stats = reasm.stats();
                            fec_rec_atomic.store(stats.frames_recovered, Ordering::Relaxed);
                            fec_lost_atomic.store(stats.frames_lost, Ordering::Relaxed);
                            if stats.frames_lost > last_lost {
                                last_lost = stats.frames_lost;
                                need_kf = true;
                                if last_lost_kf.elapsed() >= Duration::from_millis(450) {
                                    last_lost_kf = Instant::now();
                                    let _ = ctrl_tx.send(ClientMsg::RequestKeyframe);
                                }
                            }
                            if let Some(frame) = maybe_frame {
                                let now_us = epoch.elapsed().as_micros() as u64;
                                let rtt_ms_now = rtt_us.load(Ordering::Relaxed) as f64 / 1e3;
                                let enc_us_now = host_enc_us_atomic.load(Ordering::Relaxed);
                                let net_ms = clock_sync.estimate_net_ms(
                                    frame.capture_ts_us,
                                    now_us,
                                    enc_us_now,
                                    rtt_ms_now,
                                );
                                net_us_atomic.store((net_ms * 1000.0) as u64, Ordering::Relaxed);
                                let is_kf = frame.flags.keyframe();
                                if is_kf {
                                    need_kf = false;
                                }
                                if need_kf {
                                    if last_lost_kf.elapsed() >= Duration::from_millis(450) {
                                        last_lost_kf = Instant::now();
                                        let _ = ctrl_tx.send(ClientMsg::RequestKeyframe);
                                    }
                                } else if !vframe_queue.push(QueuedVideoFrame {
                                    data: frame.data,
                                    capture_ts_us: frame.capture_ts_us,
                                    stream_gen: frame.stream_gen,
                                    is_keyframe: is_kf,
                                }) {
                                    need_kf = true;
                                    if last_lost_kf.elapsed() >= Duration::from_millis(250) {
                                        last_lost_kf = Instant::now();
                                        let _ = ctrl_tx.send(ClientMsg::RequestKeyframe);
                                    }
                                }
                            }
                        }
                        Ok(DatagramKind::Audio) => {
                            if let Ok((hdr, opus_bytes)) = AudioHeader::decode(&bytes) {
                                let _ = a_tx.send((hdr.seq, opus_bytes.to_vec()));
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
    drop(mic_input);
    vframe_queue.close();
    drop(a_tx);
    let _ = tokio::task::spawn_blocking(move || {
        if let Ok(t) = vdec_thread {
            let _ = t.join();
        }
        if let Ok(t) = adec_thread {
            let _ = t.join();
        }
    })
    .await;
    if let Some(fb) = file_bridge {
        fb.stop();
    }
    if let Ok(mut g) = session_conn.lock() {
        *g = None;
    }
    if let Ok(mut sg) = shared.lock() {
        sg.client_file_tx = None;
        sg.client_path = Default::default();
        sg.clear_remote_capture_sources();
    }
    ep.close().await;

    if user_stop.load(Ordering::Relaxed) {
        outcome_kind = DisconnectKind::Terminal;
    }
    ViewerAttemptOutcome {
        kind: outcome_kind,
        connected_this_attempt: session_established,
        reason: outcome_reason,
        reboot_window_secs: outcome_reboot_window,
    }
}

unsafe fn query_hwnd_refresh_hz(hwnd: HWND) -> u32 {
    use windows::Win32::Graphics::Gdi::{
        EnumDisplaySettingsExW, GetMonitorInfoW, MonitorFromWindow, DEVMODEW,
        ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS, MONITORINFOEXW,
        MONITOR_DEFAULTTONEAREST,
    };
    let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if GetMonitorInfoW(hmon, (&mut mi as *mut MONITORINFOEXW).cast()).as_bool() {
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if EnumDisplaySettingsExW(
            PCWSTR(mi.szDevice.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut dm,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
        .as_bool()
            && dm.dmDisplayFrequency >= 30
        {
            return dm.dmDisplayFrequency.clamp(30, 144);
        }
    }
    60
}
