use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use eframe::egui;
use hdrhistogram::Histogram;
use iroh::{EndpointAddr, EndpointId, RelayUrl, TransportAddr};
use reach_files::{
    format_bytes, format_gnome_copied_files, format_uri_list, parse_uri_list, ClipboardFileEntry,
    FileTransferPurpose,
};
use reach_input::{evdev_to_hid, HID_LEFT_META, HID_RIGHT_META};
use reach_media::presenter_assets::{
    blend_overlay_into_bgra, compute_content_crop_and_dims, draw_drop_zone_border_bgra,
    map_window_point_to_overlay, map_window_point_to_video_norm, render_action_toast_overlay,
    render_clickable_quick_menu, render_connecting_overlay, render_corner_pill_overlay,
    render_drop_zone_overlay, render_reconnecting_overlay, render_stats_overlay,
    render_toast_overlay, render_transfer_progress_overlay, render_view_only_badge_overlay,
    ActionToastLayout, OverlayPlacement, OverlaySurface, QuickMenuAction, QuickMenuLayout,
    QuickMenuOverlayData, StatsOverlayData, ToastAction, TransferProgressOverlayData,
    CORNER_PILL_HEIGHT, CORNER_PILL_WIDTH,
};
use reach_media::{nvdec, DecodedFrame, ExternalNv12SlotDesc, VideoDecoder};
use reach_net::abr::ClockSyncEstimator;
use reach_net::fec::{QueuedVideoFrame, Reassembler, VideoFrameQueue};
use reach_net::hosts::{CodecPref, PerHostSettings, PresentationMode, SavedHostStore};
use reach_net::reconnect::{DisconnectKind, ReconnectBackoff};
use reach_net::ticket::ConnectionTicket;
use reach_proto::control::{
    encode_frame, CaptureTarget, ClientCaps, ClientMsg, Codec, ColorTransfer, DisplayRequest,
    DragFileMeta, FrameDecoder, HostMonitorInfo, HostMsg, HostWindowInfo, MouseButton, MouseMode,
    MouseModePolicy,
};
use reach_proto::datagram::{self, DatagramKind, MouseAbs, MouseRel};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use smithay_client_toolkit::data_device_manager::data_device::{DataDevice, DataDeviceData, DataDeviceHandler};
use smithay_client_toolkit::data_device_manager::data_offer::{DataOfferHandler, DragOffer};
use smithay_client_toolkit::data_device_manager::data_source::{DataSourceHandler, DragSource};
use smithay_client_toolkit::data_device_manager::{DataDeviceManagerState, WritePipe};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::delegate_registry;
use smithay_client_toolkit::globals::ProvidesBoundGlobal;
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::registry_handlers;
use smithay_client_toolkit::seat::pointer::{PointerEvent, PointerEventKind, PointerHandler};
use smithay_client_toolkit::seat::pointer_constraints::{
    PointerConstraintsHandler, PointerConstraintsState,
};
use smithay_client_toolkit::seat::relative_pointer::{
    RelativeMotionEvent, RelativePointerHandler, RelativePointerState,
};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::xdg::window::{
    Window, WindowConfigure, WindowDecorations, WindowHandler,
};
use smithay_client_toolkit::shell::xdg::XdgShell;
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shm::slot::{Buffer, SlotPool};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{
    wl_data_device::WlDataDevice, wl_data_device_manager::DndAction,
    wl_data_source::WlDataSource, wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm,
    wl_surface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_confined_pointer_v1, zwp_locked_pointer_v1, zwp_pointer_constraints_v1,
};
use wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_v1;
use wayland_protocols::wp::tearing_control::v1::client::{
    wp_tearing_control_manager_v1, wp_tearing_control_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};

use super::vulkan_presenter::{close_external_slot_fds, VulkanPresenter};
use crate::hyprland_proto::{
    min_window_edge_distance, should_begin_drag_out_at_edge, should_send_drag_out_probe,
};
use crate::state::{InitialAppLaunch, SharedHandle};

// Linux evdev keycodes (linux/input-event-codes.h)
const KEY_ESC: u32 = 1;
const KEY_1: u32 = 2;
const KEY_9: u32 = 10;
const KEY_Q: u32 = 16;
const KEY_R: u32 = 19;
const KEY_T: u32 = 20;
const KEY_P: u32 = 25;
const KEY_S: u32 = 31;
const KEY_F: u32 = 33;
const KEY_C: u32 = 46;
const KEY_G: u32 = 34;
const KEY_H: u32 = 35;
const KEY_K: u32 = 37;
const KEY_N: u32 = 49;
const KEY_M: u32 = 50;
const KEY_Z: u32 = 44;
const KEY_A: u32 = 30;
const KEY_V: u32 = 47;
const KEY_LEFTCTRL: u32 = 29;
const KEY_RIGHTCTRL: u32 = 97;
const KEY_LEFTALT: u32 = 56;
const KEY_RIGHTALT: u32 = 100;

// Linux BTN_* evdev button codes
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;

const CURSOR_TEST_SIZE: i32 = 32;

pub enum WindowMode {
    OfflineHyprlandTest,
    LiveStream {
        ticket: ConnectionTicket,
        prefs: PerHostSettings,
        initial_launch_app: Option<InitialAppLaunch>,
    },
}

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

#[derive(Clone, Default)]
struct LinuxStreamStats {
    fps: u32,
    decoder_name: String,
    codec_label: String,
    video_w: u32,
    video_h: u32,
    dec_p50_ms: f64,
    dec_p99_ms: f64,
    cap_ms: f64,
    enc_ms: f64,
    net_ms: f64,
    bitrate_mbps: f64,
    target_bitrate_mbps: f64,
    rtt_ms: f64,
    fec_recovered: u64,
    fec_lost: u64,
    audio_label: String,
    path_label: String,
    is_direct: bool,
}

enum NetToWayland {
    Frame(DecodedFrame),
    Stats(LinuxStreamStats),
    ExternalMemRejected,
    ExternalRingDetached(u64),
    DropFilesParsed(Vec<std::path::PathBuf>),
    DragInPrepared {
        offer_id: u64,
        files: Vec<DragFileMeta>,
        x_norm: u16,
        y_norm: u16,
    },
    HostMsg(HostMsg),
    Status(String),
    Toast(String, String, [u8; 4]),
    Reconnecting {
        attempt: u32,
        remaining_secs: u64,
        detail: String,
    },
    Reconnected,
    Closed(String),
}

enum WaylandToNet {
    Ctrl(ClientMsg),
    MouseAbs(MouseAbs),
    MouseRel(MouseRel),
    DropFiles(Vec<std::path::PathBuf>),
    PrefetchDragOutFiles {
        offer_id: u64,
        files: Vec<ClipboardFileEntry>,
    },
    PullDragOutFiles {
        offer_id: u64,
        files: Vec<ClipboardFileEntry>,
        mime_type: String,
        pipe: WritePipe,
    },
    OfferExternalNv12 {
        generation: u64,
        slots: Vec<ExternalNv12SlotDesc>,
        free_slot_rx: mpsc::Receiver<usize>,
    },
}

struct ActiveDragOut {
    source: DragSource,
    offer_id: u64,
    files: Vec<ClipboardFileEntry>,
    dropped: bool,
}

#[derive(Clone)]
struct CachedCursor {
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    /// Premultiplied ARGB8888 little-endian bytes for `wl_shm::Format::Argb8888`.
    argb: Vec<u8>,
}

pub fn spawn_window(shared: SharedHandle, ctx: egui::Context, mode: WindowMode) {
    if let Ok(mut g) = shared.lock() {
        if g.streaming_client {
            return;
        }
        g.streaming_client = true;
        g.client_status_line = match &mode {
            WindowMode::OfflineHyprlandTest => "Offline Hyprland input test window open".into(),
            WindowMode::LiveStream { ticket, .. } => format!("Connecting to {}...", ticket.host_name),
        };
    }
    ctx.request_repaint();

    std::thread::Builder::new()
        .name("reach-wayland-client".into())
        .spawn(move || {
            let res = run_window(shared.clone(), ctx.clone(), mode);
            if let Err(e) = &res {
                tracing::error!("Wayland window exited with error: {e:#}");
            }
            if let Ok(mut g) = shared.lock() {
                g.streaming_client = false;
                if let Err(e) = res {
                    g.client_status_line = format!("Client error: {e}");
                } else {
                    g.client_status_line = "Client window closed".into();
                }
            }
            ctx.request_repaint();
        })
        .ok();
}

/// Run a Wayland viewer window directly on the current thread (used by `reach --connect`).
pub fn run_direct_window(shared: SharedHandle, mode: WindowMode) -> Result<()> {
    if let Ok(mut g) = shared.lock() {
        g.streaming_client = true;
        g.client_status_line = match &mode {
            WindowMode::OfflineHyprlandTest => "Offline Hyprland input test window open".into(),
            WindowMode::LiveStream { ticket, .. } => format!("Connecting to {}...", ticket.host_name),
        };
    }
    let res = run_window(shared.clone(), egui::Context::default(), mode);
    if let Ok(mut g) = shared.lock() {
        g.streaming_client = false;
        if let Err(e) = &res {
            g.client_status_line = format!("Client error: {e}");
        } else {
            g.client_status_line = "Client window closed".into();
        }
    }
    res
}

fn run_window(shared: SharedHandle, egui_ctx: egui::Context, mode: WindowMode) -> Result<()> {
    let conn = Connection::connect_to_env().context("connect to Wayland display")?;
    let (globals, mut queue) = registry_queue_init::<App>(&conn)?;
    let qh = queue.handle();

    let compositor = CompositorState::bind(&globals, &qh).context("wl_compositor")?;
    let shm = Shm::bind(&globals, &qh).context("wl_shm")?;
    let xdg = XdgShell::bind(&globals, &qh).context("xdg_wm_base")?;

    let surface = compositor.create_surface(&qh);
    let (title, app_id, seamless_app_title) = match &mode {
        WindowMode::OfflineHyprlandTest => (
            "Reach — Hyprland Input Test (G=lock Esc=unlock C=cursor Q=quit)".to_string(),
            "dev.reach.client".to_string(),
            None,
        ),
        WindowMode::LiveStream { ticket, initial_launch_app, .. } => match initial_launch_app {
            Some(InitialAppLaunch::SeamlessApp { app_id: aid, app_name }) => {
                let slug = crate::shortcuts::shortcut_slug(aid);
                (
                    format!("{app_name} — {}", ticket.host_name),
                    format!("dev.reach.app.{slug}"),
                    Some(app_name.clone()),
                )
            }
            Some(InitialAppLaunch::SeamlessWindow { title: wtitle, .. }) => {
                let slug = crate::shortcuts::shortcut_slug(wtitle);
                (
                    format!("{wtitle} — {}", ticket.host_name),
                    format!("dev.reach.app.{slug}"),
                    Some(wtitle.clone()),
                )
            }
            _ => (
                format!("Reach — {}", ticket.host_name),
                "dev.reach.client".to_string(),
                None,
            ),
        },
    };
    let window = xdg.create_window(surface.clone(), WindowDecorations::ServerDefault, &qh);
    window.set_title(&title);
    window.set_app_id(&app_id);
    window.set_min_size(Some((320, 240)));

    let fractional_mgr = globals
        .bind::<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1, _, _>(&qh, 1..=1, ())
        .ok();
    let viewporter = globals.bind::<wp_viewporter::WpViewporter, _, _>(&qh, 1..=1, ()).ok();
    let tearing_mgr = globals
        .bind::<wp_tearing_control_manager_v1::WpTearingControlManagerV1, _, _>(&qh, 1..=1, ())
        .ok();

    let want_live_resize = match &mode {
        WindowMode::OfflineHyprlandTest => true,
        WindowMode::LiveStream { prefs, .. } => prefs.live_resize,
    };
    let presentation_mode = match &mode {
        WindowMode::OfflineHyprlandTest => PresentationMode::LowestLatency,
        WindowMode::LiveStream { prefs, .. } => prefs.presentation,
    };
    let target_fps_override = match &mode {
        WindowMode::OfflineHyprlandTest => 0,
        WindowMode::LiveStream { prefs, .. } => prefs.target_fps,
    };
    let display_scale_pct = match &mode {
        WindowMode::OfflineHyprlandTest => 0,
        WindowMode::LiveStream { prefs, .. } => prefs.display_scale_pct,
    };
    let hdr_enabled = match &mode {
        WindowMode::OfflineHyprlandTest => false,
        WindowMode::LiveStream { prefs, .. } => prefs.hdr_enabled,
    };

    let fractional = fractional_mgr.as_ref().map(|m| m.get_fractional_scale(&surface, &qh, ()));
    let viewport = viewporter.as_ref().map(|v| v.get_viewport(&surface, &qh, ()));
    let tearing_control = tearing_mgr.as_ref().map(|m| {
        let t = m.get_tearing_control(&surface, &qh, ());
        let hint = match presentation_mode {
            PresentationMode::LowestLatency => wp_tearing_control_v1::PresentationHint::Async,
            PresentationMode::Smooth => wp_tearing_control_v1::PresentationHint::Vsync,
        };
        t.set_presentation_hint(hint);
        t
    });
    window.commit();
    let _ = conn.flush();

    let cursor_surface = compositor.create_surface(&qh);
    let drag_icon_surface = compositor.create_surface(&qh);
    let pool = SlotPool::new(16 << 20, &shm)?;
    let cursor_pool = SlotPool::new(1 << 20, &shm)?;

    let (wake_rx, wake_tx) = UnixStream::pair()?;
    wake_rx.set_nonblocking(true)?;
    wake_tx.set_nonblocking(true)?;

    let (to_wl_tx, to_wl_rx) = mpsc::channel::<NetToWayland>();
    let to_wl_self = to_wl_tx.clone();
    let wake_self = wake_tx.try_clone()?;
    let stop_flag = Arc::new(AtomicBool::new(false));
    let audio_muted = Arc::new(AtomicBool::new(false));
    let mic_enabled = Arc::new(AtomicBool::new(false));
    let mic_transmitting = Arc::new(AtomicBool::new(false));
    let mic_level_permille = Arc::new(AtomicU32::new(0));
    let window_focused = Arc::new(AtomicBool::new(true));
    let is_live = matches!(mode, WindowMode::LiveStream { .. });

    let (init_host_name, init_endpoint_id, init_max_bps, init_codec_pref) = match &mode {
        WindowMode::OfflineHyprlandTest => (String::new(), String::new(), 30, CodecPref::Auto),
        WindowMode::LiveStream { ticket, prefs, .. } => (
            ticket.host_name.clone(),
            ticket.endpoint_id.clone(),
            prefs.max_bitrate_mbps,
            prefs.codec,
        ),
    };
    let nv_probe = nvdec::probe();
    let codec_supported = [
        nv_probe.supports(Codec::Av1),
        nv_probe.supports(Codec::Hevc),
        true,
    ];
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
    let data_device_mgr = DataDeviceManagerState::bind(&globals, &qh).ok();
    let mut app = App {
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        conn: conn.clone(),
        _compositor: compositor,
        shm,
        _xdg: xdg,
        data_device_mgr,
        data_device: None,
        pending_drop_offer: None,
        active_drag_out: None,
        left_button_down: false,
        last_press_serial: 0,
        pointer_inside: false,
        drag_press_pos: None,
        drag_out_probed: false,
        drag_out_probe_last: Instant::now() - Duration::from_secs(1),
        drag_out_started_for_press: false,
        staged_drag_out: None,
        drag_icon_surface,
        current_drag_icon_buf: None,
        last_abs_norm: (32768, 32768),
        last_cursor_logical: (0.0, 0.0),
        drag_in_offer_active: false,
        drag_in_active: false,
        drag_in_accepted: false,
        drag_in_last_norm: (32768, 32768),
        drag_in_last_move: Instant::now(),
        to_wl_self,
        wake_tx: wake_self,
        relative_state: RelativePointerState::bind(&globals, &qh),
        constraints_state: PointerConstraintsState::bind(&globals, &qh),
        window,
        viewport,
        tearing_control,
        _fractional: fractional,
        vulkan: None,
        presentation_mode,
        overlay_enabled: default_show_hud,
        crisp_text: default_crisp_text,
        codec_pref: init_codec_pref,
        codec_supported,
        stream_codec: None,
        present_ms_ema: 0.0,
        quick_menu_open: false,
        quick_menu_layout: QuickMenuLayout::default(),
        quick_menu_hovered: None,
        corner_pill_hovered: false,
        was_locked_before_menu: false,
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
        seamless_app_title,
        reconnecting: None,
        last_completed_transfer_id: 0,
        overlay_dirty: true,
        overlay_surface: None,
        latest_stats: LinuxStreamStats::default(),
        resize_frozen: false,
        last_ext_ring_dims: None,
        ext_ring_failed: false,
        pool,
        cursor_pool,
        current_buffer: None,
        current_cursor_buf: None,
        cursor_surface,
        offline_cursor_shape: 0,
        cursor_cache: HashMap::new(),
        active_cursor_id: None,
        cursor_hidden: false,
        logical: (1280, 720),
        scale120: 120,
        configured: false,
        surface_dirty: false,
        window_resizing: false,
        pointer: None,
        keyboard: None,
        relative: None,
        lock: None,
        locked_active: false,
        pointer_lock_wanted: false,
        enter_serial: 0,
        is_live,
        live_resize: want_live_resize,
        detected_refresh_mhz: 60_000,
        target_fps_override,
        default_target_fps_override: target_fps_override,
        display_scale_pct,
        hdr_enabled,
        stream_refresh_hz: 60,
        stream_bit_depth: 8,
        stream_hdr: false,
        stream_declared_dims: (0, 0),
        last_frame_dims: (0, 0),
        session_ready: false,
        connect_status_detail: if is_live {
            "Opening secure connection...".into()
        } else {
            String::new()
        },
        host_endpoint_id: init_endpoint_id,
        max_bitrate_mbps: init_max_bps,
        base_host_name: init_host_name,
        remote_monitors: Vec::new(),
        remote_windows: Vec::new(),
        active_monitor_id: String::new(),
        active_window_hwnd: None,
        remote_active_label: String::new(),
        to_net: None,
        audio_muted: audio_muted.clone(),
        mic_enabled: mic_enabled.clone(),
        mic_ptt_mode: default_mic_ptt,
        ptt_hotkey: default_ptt_key,
        ptt_held: false,
        mic_transmitting: mic_transmitting.clone(),
        mic_level_permille: mic_level_permille.clone(),
        last_meter_draw: Instant::now() - Duration::from_secs(1),
        restart_confirm_until: None,
        window_focused: window_focused.clone(),
        held_ctrl: false,
        held_alt: false,
        forward_super: false,
        host_allow_input: true,
        host_allow_files: true,
        host_allow_clipboard: true,
        host_allow_mic_gamepads: true,
        policy: MouseModePolicy::Auto,
        abs_seq: 0,
        rel_seq: 0,
        rel_history: VecDeque::with_capacity(16),
        rel_rem: (0.0, 0.0),
        last_resize_sent: None,
        latest_display_req: Arc::new(std::sync::Mutex::new(None)),
        last_size_change: None,
        latest_frame: None,
        offline_rel: OfflineRelStats::default(),
        offline_abs_events: 0,
        last_offline_report: Instant::now(),
        shared: shared.clone(),
        egui_ctx: egui_ctx.clone(),
        exit: false,
    };

    // Wait for Hyprland/Wayland compositor's initial xdg_surface configure (plus fractional scale)
    // BEFORE initializing Vulkan swapchain or sending ClientMsg::Hello, preventing unconfigured
    // swapchain creation and launch-time double-resizes.
    let cfg_deadline = Instant::now() + Duration::from_millis(1200);
    while !app.configured && !app.exit && Instant::now() < cfg_deadline {
        queue.dispatch_pending(&mut app)?;
        let _ = conn.flush();
        if app.configured || app.exit {
            break;
        }
        if let Some(guard) = conn.prepare_read() {
            let conn_fd = conn.as_fd();
            let mut fds = [PollFd::new(&conn_fd, PollFlags::IN)];
            let ts = Timespec { tv_sec: 0, tv_nsec: 25_000_000 };
            let _ = poll(&mut fds, Some(&ts));
            let wl_ready = !fds[0].revents().is_empty();
            drop(fds);
            if wl_ready {
                let _ = guard.read();
            } else {
                drop(guard);
            }
        }
        queue.dispatch_pending(&mut app)?;
    }
    if app.exit {
        return Ok(());
    }
    if !app.configured {
        app.configured = true;
    }
    if app.data_device.is_none() {
        if let Some(seat) = app.seat_state.seats().next() {
            if let Some(ddm) = &app.data_device_mgr {
                app.data_device = Some(ddm.get_data_device(&qh, &seat));
            }
        }
    }

    let (init_phys_w, init_phys_h) = app.surface_pixels();
    app.last_size_change = None;

    app.vulkan = if matches!(mode, WindowMode::LiveStream { .. }) {
        match VulkanPresenter::new(
            conn.backend().display_ptr().cast(),
            surface.id().as_ptr().cast(),
            init_phys_w,
            init_phys_h,
            presentation_mode,
        ) {
            Ok(mut vk) => {
                vk.set_crisp_text(app.crisp_text);
                let info = format!(
                    "Vulkan presenter ready: {} | {}x{} | present_mode={} | ext_mem_fd={}",
                    vk.gpu_name(),
                    init_phys_w,
                    init_phys_h,
                    vk.present_mode_label(),
                    vk.supports_external_memory()
                );
                tracing::info!("{info}");
                reach_log::set_section("Linux Vulkan Presenter", &info);
                Some(vk)
            }
            Err(e) => {
                let msg = format!("Vulkan unavailable, using wl_shm fallback: {e:#}");
                tracing::warn!("{msg}");
                reach_log::set_section("Linux Vulkan Presenter", &msg);
                None
            }
        }
    } else {
        None
    };

    // Commit a dark connecting frame immediately so Hyprland maps the window into its real
    // master/stack tile right away (instead of staying invisible during iroh connect).
    if app.is_live {
        app.draw_live(&qh);
        let _ = conn.flush();
        let map_deadline = Instant::now() + Duration::from_millis(80);
        while !app.exit && Instant::now() < map_deadline {
            queue.dispatch_pending(&mut app)?;
            let _ = conn.flush();
            if app.exit {
                break;
            }
            if let Some(guard) = conn.prepare_read() {
                let conn_fd = conn.as_fd();
                let mut fds = [PollFd::new(&conn_fd, PollFlags::IN)];
                let ts = Timespec { tv_sec: 0, tv_nsec: 15_000_000 };
                let _ = poll(&mut fds, Some(&ts));
                let wl_ready = !fds[0].revents().is_empty();
                drop(fds);
                if wl_ready {
                    let _ = guard.read();
                } else {
                    drop(guard);
                }
            }
            queue.dispatch_pending(&mut app)?;
            if app.surface_dirty {
                app.surface_dirty = false;
                app.draw_live(&qh);
                let _ = conn.flush();
            }
        }
        if app.exit {
            app.vulkan = None;
            return Ok(());
        }
        app.last_size_change = None;
    }

    let (init_remote_w, init_remote_h) = app.remote_desktop_size();
    let init_scale_permille = app.effective_scale_permille();

    let net_thread = match mode {
        WindowMode::OfflineHyprlandTest => None,
        WindowMode::LiveStream { ticket, prefs, initial_launch_app } => {
            let (tx, rx) = mpsc::channel::<WaylandToNet>();
            app.to_net = Some(tx);
            let initial_display = DisplayRequest {
                width: init_remote_w,
                height: init_remote_h,
                scale_permille: init_scale_permille,
                refresh_mhz: app.effective_refresh_mhz(),
            };
            app.last_resize_sent = Some(initial_display);
            let latest_display_req = Arc::new(std::sync::Mutex::new(Some(initial_display)));
            app.latest_display_req = latest_display_req.clone();
            let stop_c = stop_flag.clone();
            let muted_c = audio_muted;
            let mic_c = mic_enabled;
            let mic_tx_c = mic_transmitting;
            let mic_lvl_c = mic_level_permille;
            let focused_c = window_focused;
            let shared_c = shared.clone();
            let ctx_c = egui_ctx.clone();
            let wake_c = wake_tx.try_clone()?;
            let handle = std::thread::Builder::new()
                .name("reach-net-client".into())
                .spawn(move || {
                    let rt = match tokio::runtime::Runtime::new() {
                        Ok(r) => r,
                        Err(e) => {
                            let _ = to_wl_tx.send(NetToWayland::Closed(format!("{e:#}")));
                            return;
                        }
                    };
                    if let Err(e) = rt.block_on(run_net_client(
                        ticket,
                        prefs,
                        initial_launch_app,
                        initial_display,
                        latest_display_req,
                        to_wl_tx.clone(),
                        rx,
                        wake_c,
                        stop_c,
                        muted_c,
                        mic_c,
                        mic_tx_c,
                        mic_lvl_c,
                        focused_c,
                        shared_c,
                        ctx_c,
                    )) {
                        let _ = to_wl_tx.send(NetToWayland::Closed(format!("{e:#}")));
                    }
                })?;
            Some(handle)
        }
    };

    while !app.exit {
        // Drain network messages first (coalescing queued video frames to newest).
        let mut got_frame = false;
        while let Ok(ev) = to_wl_rx.try_recv() {
            match ev {
                NetToWayland::Frame(frame) => {
                    if let Some(DecodedFrame::GpuNv12(prev)) = app.latest_frame.replace(frame) {
                        if let Some(vk) = app.vulkan.as_ref() {
                            vk.release_external_slot(prev.generation, prev.slot_index);
                        }
                    }
                    got_frame = true;
                }
                NetToWayland::Stats(st) => {
                    app.latest_stats = st;
                    app.overlay_dirty = true;
                    got_frame = true;
                }
                NetToWayland::ExternalMemRejected => {
                    app.ext_ring_failed = true;
                    if let Some(vk) = app.vulkan.as_mut() {
                        vk.drop_external_ring();
                    }
                }
                NetToWayland::ExternalRingDetached(gen_id) => {
                    if let Some(vk) = app.vulkan.as_mut() {
                        vk.reclaim_retired_external_rings(gen_id);
                    }
                }
                NetToWayland::DropFilesParsed(paths) => {
                    if let Some(offer) = app.pending_drop_offer.take() {
                        offer.finish();
                        offer.destroy();
                    }
                    if !paths.is_empty() && app.is_live {
                        let count = paths.len();
                        if let Some(tx) = &app.to_net {
                            let _ = tx.send(WaylandToNet::DropFiles(paths));
                        }
                        if let Ok(mut g) = shared.lock() {
                            g.client_status_line =
                                format!("Dropped {count} file(s) -> sending to host Inbox & CF_HDROP");
                        }
                        egui_ctx.request_repaint();
                    }
                }
                NetToWayland::DragInPrepared { offer_id, files, x_norm, y_norm } => {
                    if app.is_live && app.drag_in_offer_active {
                        app.drag_in_active = true;
                        app.drag_in_last_move = Instant::now();
                        let (nx, ny) = app.drag_in_last_norm;
                        let send_x = if (x_norm, y_norm) != (nx, ny) { nx } else { x_norm };
                        let send_y = if (x_norm, y_norm) != (nx, ny) { ny } else { y_norm };
                        app.send_ctrl(ClientMsg::DragInEnter {
                            offer_id,
                            files,
                            x_norm: send_x,
                            y_norm: send_y,
                        });
                    }
                }
                NetToWayland::HostMsg(msg) => app.on_host_msg(msg, &qh),
                NetToWayland::Status(s) => {
                    if app.latest_frame.is_none() {
                        app.connect_status_detail = s.clone();
                        app.overlay_dirty = true;
                        got_frame = true;
                    }
                    if let Ok(mut g) = shared.lock() {
                        g.client_status_line = s;
                    }
                    egui_ctx.request_repaint();
                }
                NetToWayland::Toast(title, detail, accent) => {
                    app.show_toast(&title, &detail, accent);
                    got_frame = true;
                }
                NetToWayland::Reconnecting { attempt, remaining_secs, detail } => {
                    let was_reconn = app.reconnecting.is_some();
                    app.reconnecting = Some((attempt, remaining_secs, detail));
                    if !was_reconn {
                        app.left_button_down = false;
                        app.set_pointer_lock(false, &qh);
                        app.rel_history.clear();
                        app.rel_rem = (0.0, 0.0);
                    }
                    let host_lbl = if app.base_host_name.is_empty() {
                        "Host"
                    } else {
                        &app.base_host_name
                    };
                    app.window.set_title(&format!(
                        "Reach — {host_lbl} | RECONNECTING #{attempt} ({remaining_secs}s)"
                    ));
                    app.overlay_dirty = true;
                    got_frame = true;
                }
                NetToWayland::Reconnected => {
                    app.reconnecting = None;
                    app.show_toast("Connection", "Reconnected", [56, 200, 140, 255]);
                    if !app.base_host_name.is_empty() {
                        if let Some(seam) = &app.seamless_app_title {
                            app.window.set_title(&format!("{seam} — {}", app.base_host_name));
                        } else if app.remote_active_label.is_empty() {
                            app.window.set_title(&format!("Reach — {}", app.base_host_name));
                        } else {
                            app.window.set_title(&format!(
                                "Reach — {} [{}]",
                                app.base_host_name, app.remote_active_label
                            ));
                        }
                    }
                    app.overlay_dirty = true;
                    got_frame = true;
                }
                NetToWayland::Closed(why) => {
                    tracing::info!("stream ended: {why}");
                    if let Ok(mut g) = shared.lock() {
                        g.client_status_line = format!("Disconnected: {why}");
                    }
                    app.exit = true;
                }
            }
        }
        let swapchain_needs_final_sync = app.is_live
            && app.configured
            && app
                .last_size_change
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(55))
            && app.vulkan.as_ref().is_some_and(|vk| {
                let (sw, sh) = app.surface_pixels();
                !vk.swapchain_matches(sw, sh)
            });
        if (got_frame || app.surface_dirty || swapchain_needs_final_sync) && app.is_live {
            app.surface_dirty = false;
            app.draw_live(&qh);
        }

        // Poll file-transfer completions and toast expiry without blocking the render loop.
        if app.is_live {
            let mut need_overlay_redraw = false;
            if let Some(at) = &app.action_toast {
                if at.created_at.elapsed() >= at.ttl {
                    app.action_toast = None;
                    app.action_toast_hovered = None;
                    app.overlay_dirty = true;
                    need_overlay_redraw = true;
                }
            }
            if app.drag_hover_files.is_some() && app.drag_in_accepted != app.last_drag_accepted_drawn {
                app.last_drag_accepted_drawn = app.drag_in_accepted;
                app.overlay_dirty = true;
                need_overlay_redraw = true;
            }
            if let Some((_, _, _, created_at)) = &app.toast {
                if created_at.elapsed() >= Duration::from_millis(3500) {
                    app.toast = None;
                    app.overlay_dirty = true;
                    need_overlay_redraw = true;
                }
            }
            if app.last_transfer_poll.elapsed() >= Duration::from_millis(120) {
                app.last_transfer_poll = Instant::now();
                let (mgr_opt, auto_prompt_url) = shared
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
                    let pill_changed = match (&app.active_transfer_pill, &next_pill) {
                        (None, None) => false,
                        (Some(a), Some(b)) => {
                            a.file_name != b.file_name
                                || a.transferred_bytes != b.transferred_bytes
                                || a.active_count != b.active_count
                        }
                        _ => true,
                    };
                    if pill_changed {
                        app.active_transfer_pill = next_pill;
                        app.overlay_dirty = true;
                        need_overlay_redraw = true;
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
                                && s.transfer_id > app.last_completed_transfer_id
                        })
                        .max_by_key(|s| s.transfer_id);
                    if let Some(s) = newest {
                        app.last_completed_transfer_id = s.transfer_id;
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
                                app.show_action_toast(ActiveActionToast {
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
                                app.show_toast("File Sent", &s.file_name, [56, 152, 236, 255]);
                            }
                        }
                        need_overlay_redraw = true;
                    }

                    if let Some((seq, url)) = mgr.clipboard().latest_remote_url() {
                        if seq > app.last_remote_url_seq {
                            app.last_remote_url_seq = seq;
                            app.latest_copied_url = Some(url.clone());
                            if auto_prompt_url {
                                let url_for_cb = url.clone();
                                app.show_action_toast(ActiveActionToast {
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
                                need_overlay_redraw = true;
                            }
                        }
                    }
                }
            }
            if let Some(until) = app.restart_confirm_until {
                if Instant::now() >= until {
                    app.restart_confirm_until = None;
                    app.overlay_dirty = true;
                    need_overlay_redraw = true;
                }
            }
            if app.quick_menu_open
                && app.mic_enabled.load(Ordering::Relaxed)
                && app.last_meter_draw.elapsed() >= Duration::from_millis(60)
            {
                app.last_meter_draw = Instant::now();
                app.overlay_dirty = true;
                need_overlay_redraw = true;
            }
            if need_overlay_redraw {
                app.draw_live(&qh);
            }
        }

        queue.dispatch_pending(&mut app)?;
        let _ = conn.flush();

        if app.exit {
            break;
        }

        if let Some(guard) = conn.prepare_read() {
            let conn_fd = conn.as_fd();
            let wake_fd = wake_rx.as_fd();
            let mut fds = [
                PollFd::new(&conn_fd, PollFlags::IN),
                PollFd::new(&wake_fd, PollFlags::IN),
            ];
            let ts = Timespec { tv_sec: 0, tv_nsec: 25_000_000 };
            let _ = poll(&mut fds, Some(&ts));
            let wl_ready = !fds[0].revents().is_empty();
            drop(fds);
            if wl_ready {
                let _ = guard.read();
            } else {
                drop(guard);
            }
            // Drain wake pipe.
            let mut drain = [0u8; 64];
            let mut rx_ref = &wake_rx;
            while rx_ref.read(&mut drain).is_ok() {}
        }
        queue.dispatch_pending(&mut app)?;

        // Send debounced live resize AFTER draining Wayland configure events so Hyprland's
        // bezier animation settles cleanly before requesting a remote virtual display switch.
        if app.is_live && app.live_resize && app.configured {
            if let Some(at) = app.last_size_change {
                let debounce = if app.window_resizing {
                    Duration::from_millis(200)
                } else {
                    Duration::from_millis(120)
                };
                if at.elapsed() >= debounce {
                    app.last_size_change = None;
                    let remote = app.remote_desktop_size();
                    let req = DisplayRequest {
                        width: remote.0,
                        height: remote.1,
                        scale_permille: app.effective_scale_permille(),
                        refresh_mhz: app.effective_refresh_mhz(),
                    };
                    if let Ok(mut g) = app.latest_display_req.lock() {
                        *g = Some(req);
                    }
                    if app.session_ready && app.last_resize_sent != Some(req) {
                        app.last_resize_sent = Some(req);
                        app.send_ctrl(ClientMsg::Resize(req));
                    }
                }
            }
        }
    }

    if app.is_live {
        app.send_ctrl(ClientMsg::ReleaseAll);
        app.send_ctrl(ClientMsg::Goodbye);
    } else {
        let summary = format!(
            "Offline Hyprland Input Test finished: abs_events={}, last_physical={}x{} @ scale {:.2}",
            app.offline_abs_events,
            app.surface_pixels().0,
            app.surface_pixels().1,
            app.scale120 as f64 / 120.0
        );
        reach_log::set_section("Hyprland Offline Input Test", &summary);
        tracing::info!("{summary}");
    }

    stop_flag.store(true, Ordering::Relaxed);
    if let Some(t) = net_thread {
        let _ = t.join();
    }
    // Wayland/Vulkan invariant: destroy VkSurfaceKHR before wl_surface/wl_display.
    app.vulkan = None;
    Ok(())
}

struct ActiveWlTxTarget {
    conn: iroh::endpoint::Connection,
    ctrl_tx: tokio::sync::mpsc::UnboundedSender<ClientMsg>,
    ext_offer_tx: mpsc::Sender<(u64, Vec<ExternalNv12SlotDesc>, mpsc::Receiver<usize>)>,
    file_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::net_cfg::OutboundFileRequest>>,
    pull_mgr: Option<Arc<reach_files::FileTransferManager>>,
    pull_rt: tokio::runtime::Handle,
}

type ActiveWlTxSlot = Arc<std::sync::Mutex<Option<ActiveWlTxTarget>>>;

struct WlAttemptOutcome {
    kind: DisconnectKind,
    connected_this_attempt: bool,
    reason: String,
    reboot_window_secs: Option<u16>,
}

#[allow(clippy::too_many_arguments)]
async fn run_net_client(
    mut ticket: ConnectionTicket,
    prefs: PerHostSettings,
    mut pending_launch_app: Option<InitialAppLaunch>,
    initial_display: DisplayRequest,
    latest_display_req: Arc<std::sync::Mutex<Option<DisplayRequest>>>,
    to_wl: mpsc::Sender<NetToWayland>,
    from_wl: mpsc::Receiver<WaylandToNet>,
    mut wake: UnixStream,
    user_stop: Arc<AtomicBool>,
    audio_muted: Arc<AtomicBool>,
    mic_enabled: Arc<AtomicBool>,
    mic_transmitting: Arc<AtomicBool>,
    mic_level_permille: Arc<AtomicU32>,
    window_focused: Arc<AtomicBool>,
    shared: SharedHandle,
    egui_ctx: egui::Context,
) -> Result<()> {
    let wake_up = |w: &mut UnixStream| {
        let _ = w.write_all(&[1]);
    };

    let nv = nvdec::probe();
    let mut supported = Vec::new();
    for c in [Codec::Av1, Codec::Hevc, Codec::H264] {
        if nv.supports(c) {
            supported.push(c);
        }
    }
    if !supported.contains(&Codec::H264) {
        supported.push(Codec::H264);
    }
    let codecs = prefs.codec.apply_to_supported(&supported);
    tracing::info!(
        "Linux client advertising codecs: {codecs:?} ({})",
        prefs.presentation.short_tag()
    );

    let active_tx: ActiveWlTxSlot = Arc::new(std::sync::Mutex::new(None));
    let input_stop = user_stop.clone();
    let active_tx_in = active_tx.clone();
    let input_thread = std::thread::Builder::new()
        .name("reach-client-input-tx".into())
        .spawn(move || {
            let mut dgram = Vec::with_capacity(256);
            while !input_stop.load(Ordering::Relaxed) {
                match from_wl.recv_timeout(Duration::from_millis(50)) {
                    Ok(WaylandToNet::Ctrl(m)) => {
                        if let Ok(g) = active_tx_in.lock() {
                            if let Some(t) = g.as_ref() {
                                let _ = t.ctrl_tx.send(m);
                            }
                        }
                    }
                    Ok(WaylandToNet::MouseAbs(m)) => {
                        dgram.clear();
                        m.encode(&mut dgram);
                        let conn_opt = active_tx_in.lock().ok().and_then(|g| g.as_ref().map(|t| t.conn.clone()));
                        if let Some(conn) = conn_opt {
                            let _ = conn.send_datagram(Bytes::copy_from_slice(&dgram));
                        }
                    }
                    Ok(WaylandToNet::MouseRel(m)) => {
                        dgram.clear();
                        m.encode(&mut dgram);
                        let conn_opt = active_tx_in.lock().ok().and_then(|g| g.as_ref().map(|t| t.conn.clone()));
                        if let Some(conn) = conn_opt {
                            let _ = conn.send_datagram(Bytes::copy_from_slice(&dgram));
                        }
                    }
                    Ok(WaylandToNet::DropFiles(paths)) => {
                        let ftx = active_tx_in.lock().ok().and_then(|g| g.as_ref().and_then(|t| t.file_tx.clone()));
                        if let Some(ftx) = ftx {
                            for path in paths {
                                let _ = ftx.send(crate::net_cfg::OutboundFileRequest {
                                    path,
                                    purpose: FileTransferPurpose::WindowDrop,
                                });
                            }
                        }
                    }
                    Ok(WaylandToNet::PrefetchDragOutFiles { offer_id, files }) => {
                        let total_bytes: u64 = files.iter().map(|f| f.size).sum();
                        if total_bytes <= 512 * 1024 * 1024 {
                            let pulled = active_tx_in.lock().ok().and_then(|g| {
                                let t = g.as_ref()?;
                                Some((t.pull_mgr.clone()?, t.conn.clone(), t.pull_rt.clone()))
                            });
                            if let Some((mgr, conn_p, pull_rt)) = pulled {
                                let inbox_dir = mgr.inbox_dir();
                                pull_rt.spawn(async move {
                                    for entry in &files {
                                        match mgr
                                            .clipboard()
                                            .fetch_remote_dnd_file_to_dir(
                                                &conn_p,
                                                offer_id,
                                                entry.id,
                                                &entry.name,
                                                &inbox_dir,
                                            )
                                            .await
                                        {
                                            Ok(p) => tracing::info!(
                                                "Wayland drag-out prefetched {} -> {}",
                                                entry.name,
                                                p.display()
                                            ),
                                            Err(e) => {
                                                tracing::warn!(
                                                    "Wayland drag-out prefetch failed ({}): {e:#}",
                                                    entry.name
                                                );
                                                return;
                                            }
                                        }
                                    }
                                });
                            }
                        } else {
                            tracing::info!(
                                "Skipping drag-out prefetch for large offer ({} bytes); will pull on drop",
                                total_bytes
                            );
                        }
                    }
                    Ok(WaylandToNet::PullDragOutFiles {
                        offer_id,
                        files,
                        mime_type,
                        mut pipe,
                    }) => {
                        let pulled = active_tx_in.lock().ok().and_then(|g| {
                            let t = g.as_ref()?;
                            Some((t.pull_mgr.clone()?, t.conn.clone(), t.pull_rt.clone()))
                        });
                        if let Some((mgr, conn_p, pull_rt)) = pulled {
                            let inbox_dir = mgr.inbox_dir();
                            pull_rt.spawn(async move {
                                let mut local_paths = Vec::with_capacity(files.len());
                                for entry in &files {
                                    match mgr
                                        .clipboard()
                                        .fetch_remote_dnd_file_to_dir(
                                            &conn_p,
                                            offer_id,
                                            entry.id,
                                            &entry.name,
                                            &inbox_dir,
                                        )
                                        .await
                                    {
                                        Ok(p) => local_paths.push(p),
                                        Err(e) => {
                                            tracing::warn!(
                                                "Wayland drag-out pull failed ({}): {e:#}",
                                                entry.name
                                            );
                                            return;
                                        }
                                    }
                                }
                                let payload = if mime_type == "x-special/gnome-copied-files" {
                                    format_gnome_copied_files(&local_paths)
                                } else {
                                    format_uri_list(&local_paths)
                                };
                                tracing::info!(
                                    "Wayland drag-out serving mime={mime_type} to drop target: {:?}",
                                    local_paths
                                );
                                let _ = tokio::task::spawn_blocking(move || {
                                    let _ = pipe.write_all(payload.as_bytes());
                                    let _ = pipe.flush();
                                })
                                .await;
                            });
                        }
                    }
                    Ok(WaylandToNet::OfferExternalNv12 { generation, slots, free_slot_rx }) => {
                        let ext_tx = active_tx_in
                            .lock()
                            .ok()
                            .and_then(|g| g.as_ref().map(|t| t.ext_offer_tx.clone()));
                        if let Some(ext_tx) = ext_tx {
                            if let Err(mpsc::SendError((_gen, rejected, _rx))) =
                                ext_tx.send((generation, slots, free_slot_rx))
                            {
                                close_external_slot_fds(rejected);
                            }
                        } else {
                            close_external_slot_fds(slots);
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            while let Ok(WaylandToNet::OfferExternalNv12 { slots, .. }) = from_wl.try_recv() {
                close_external_slot_fds(slots);
            }
        })?;

    let mut backoff = ReconnectBackoff::default();
    let mut had_connected = false;
    let mut first_attempt_failed = false;
    let mut last_err: Option<String> = None;

    while !user_stop.load(Ordering::Relaxed) {
        let is_reconnect = had_connected;
        let max_attempt_timeout = if backoff.window_secs() > 30 { 6 } else { 8 };
        let connect_timeout = if is_reconnect {
            backoff
                .remaining_at(Instant::now())
                .clamp(Duration::from_secs(2), Duration::from_secs(max_attempt_timeout))
        } else {
            Duration::from_secs(5)
        };
        let outcome = run_net_attempt(
            &ticket,
            &prefs,
            &codecs,
            &mut pending_launch_app,
            initial_display,
            &latest_display_req,
            is_reconnect,
            connect_timeout,
            active_tx.clone(),
            to_wl.clone(),
            wake.try_clone()?,
            user_stop.clone(),
            audio_muted.clone(),
            mic_enabled.clone(),
            mic_transmitting.clone(),
            mic_level_permille.clone(),
            window_focused.clone(),
            shared.clone(),
            egui_ctx.clone(),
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
        if user_stop.load(Ordering::Relaxed) || outcome.kind == DisconnectKind::Terminal {
            if !outcome.reason.is_empty() && !user_stop.load(Ordering::Relaxed) {
                last_err = Some(outcome.reason);
            }
            break;
        }
        if !had_connected {
            if !first_attempt_failed && !user_stop.load(Ordering::Relaxed) {
                first_attempt_failed = true;
                if let Some(refreshed) = shared.lock().ok().and_then(|g| {
                    g.saved_hosts
                        .iter()
                        .find(|h| h.endpoint_id == ticket.endpoint_id)
                        .map(|h| h.last_ticket.clone())
                }) {
                    ticket = refreshed;
                }
                tracing::info!(
                    "Linux initial connect failed ({}); retrying once with refreshed ticket",
                    outcome.reason
                );
                let _ = to_wl.send(NetToWayland::Status("Retrying connection...".into()));
                wake_up(&mut wake);
                continue;
            }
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
            "Linux viewer unexpected drop ({}); reconnecting attempt #{} in {:?} ({}s left)",
            outcome.reason,
            step.attempt,
            step.delay,
            step.remaining_secs
        );
        if let Ok(mut g) = shared.lock() {
            g.client_status_line = format!(
                "Reconnecting to {} (attempt #{}, {}s left)...",
                ticket.host_name, step.attempt, step.remaining_secs
            );
        }
        let _ = to_wl.send(NetToWayland::Reconnecting {
            attempt: step.attempt,
            remaining_secs: step.remaining_secs,
            detail: outcome.reason.clone(),
        });
        wake_up(&mut wake);
        egui_ctx.request_repaint();

        let sleep_start = Instant::now();
        let mut last_shown_rem = step.remaining_secs;
        while sleep_start.elapsed() < step.delay && !user_stop.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let rem_now = backoff.remaining_at(Instant::now()).as_secs().max(1);
            if rem_now != last_shown_rem {
                last_shown_rem = rem_now;
                let _ = to_wl.send(NetToWayland::Reconnecting {
                    attempt: step.attempt,
                    remaining_secs: rem_now,
                    detail: outcome.reason.clone(),
                });
                wake_up(&mut wake);
                egui_ctx.request_repaint();
            }
        }
    }

    user_stop.store(true, Ordering::Relaxed);
    let _ = input_thread.join();
    if let Some(err) = last_err {
        Err(anyhow::anyhow!("{err}"))
    } else {
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_net_attempt(
    ticket: &ConnectionTicket,
    prefs: &PerHostSettings,
    codecs: &[Codec],
    pending_launch_app: &mut Option<InitialAppLaunch>,
    initial_display: DisplayRequest,
    latest_display_req: &Arc<std::sync::Mutex<Option<DisplayRequest>>>,
    is_reconnect: bool,
    connect_timeout: Duration,
    active_tx: ActiveWlTxSlot,
    to_wl: mpsc::Sender<NetToWayland>,
    mut wake: UnixStream,
    user_stop: Arc<AtomicBool>,
    audio_muted: Arc<AtomicBool>,
    mic_enabled: Arc<AtomicBool>,
    mic_transmitting: Arc<AtomicBool>,
    mic_level_permille: Arc<AtomicU32>,
    window_focused: Arc<AtomicBool>,
    shared: SharedHandle,
    egui_ctx: egui::Context,
) -> WlAttemptOutcome {
    let wake_up = |w: &mut UnixStream| {
        let _ = w.write_all(&[1]);
    };
    let attempt_stop = Arc::new(AtomicBool::new(false));

    let client_key = crate::identity::client_secret_key_for_target(&ticket.endpoint_id, false);
    let (builder, relay_label) = crate::net_cfg::endpoint_builder(false);
    tracing::info!("Linux client relay mode: {relay_label}");
    let ep = match builder
        .secret_key(client_key)
        .alpns(vec![reach_proto::ALPN.to_vec()])
        .bind()
        .await
    {
        Ok(e) => e,
        Err(e) => {
            return WlAttemptOutcome {
                kind: DisconnectKind::UnexpectedDrop,
                connected_this_attempt: false,
                reason: format!("bind client iroh endpoint: {e:#}"),
                reboot_window_secs: None,
            };
        }
    };
    let online_wait = if ticket.addrs.is_empty() {
        Duration::from_millis(2500)
    } else {
        Duration::from_millis(350)
    };
    let _ = tokio::time::timeout(online_wait, ep.online()).await;

    let ticket_for_auth = ticket.clone();
    let id: EndpointId = match ticket.endpoint_id.parse() {
        Ok(id) => id,
        Err(e) => {
            ep.close().await;
            return WlAttemptOutcome {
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

    let conn = match tokio::time::timeout(
        connect_timeout,
        ep.connect(target, reach_proto::ALPN),
    )
    .await
    {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            ep.close().await;
            return WlAttemptOutcome {
                kind: DisconnectKind::UnexpectedDrop,
                connected_this_attempt: false,
                reason: format!("connect failed: {e}"),
                reboot_window_secs: None,
            };
        }
        Err(_) => {
            ep.close().await;
            return WlAttemptOutcome {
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
        return WlAttemptOutcome {
            kind: DisconnectKind::Terminal,
            connected_this_attempt: false,
            reason: String::new(),
            reboot_window_secs: None,
        };
    }

    if !is_reconnect {
        let _ = to_wl.send(NetToWayland::Status(format!("Connected to {}", ticket.host_name)));
    }

    let net_file_mgr = shared.lock().ok().and_then(|g| g.file_mgr.clone());
    let (file_bridge, client_file_tx) = match net_file_mgr.clone() {
        Some(mgr) => {
            mgr.set_allow_incoming(prefs.allow_files);
            mgr.clipboard().set_enabled(prefs.allow_clipboard);
            let (tx, bridge) = crate::net_cfg::FileSessionBridge::start(
                mgr,
                conn.clone(),
                attempt_stop.clone(),
                Some(egui_ctx.clone()),
                true,
            );
            if let Ok(mut g) = shared.lock() {
                g.client_file_tx = Some(tx.clone());
            }
            (Some(bridge), Some(tx))
        }
        None => (None, None),
    };

    let (mut send_stream, mut recv_stream) = match conn.open_bi().await {
        Ok(s) => s,
        Err(e) => {
            if let Some(fb) = file_bridge {
                fb.stop();
            }
            ep.close().await;
            return WlAttemptOutcome {
                kind: DisconnectKind::UnexpectedDrop,
                connected_this_attempt: false,
                reason: format!("open_bi control: {e}"),
                reboot_window_secs: None,
            };
        }
    };

    let current_display = latest_display_req
        .lock()
        .ok()
        .and_then(|g| *g)
        .unwrap_or(initial_display);
    let initial_refresh_mhz = if prefs.target_fps > 0 {
        (prefs.target_fps * 1000).clamp(15_000, 144_000)
    } else {
        current_display.refresh_mhz
    };
    let hello = ClientMsg::Hello {
        version: reach_proto::PROTOCOL_VERSION,
        caps: ClientCaps {
            codecs: codecs.to_vec(),
            max_width: 7680,
            max_height: 4320,
            cursor_forwarding: true,
            relative_mouse: true,
        },
        display: DisplayRequest {
            width: current_display.width.max(640),
            height: current_display.height.max(480),
            scale_permille: current_display.scale_permille.max(500),
            refresh_mhz: initial_refresh_mhz,
        },
    };
    let mut wire = Vec::new();
    let enc_res = encode_frame(&hello, &mut wire)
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
                    target_refresh_mhz: initial_refresh_mhz,
                    hdr_p010_supported: true,
                    hdr_enabled: prefs.hdr_enabled,
                },
                &mut wire,
            )
        });
    if let Err(e) = enc_res {
        if let Some(fb) = file_bridge {
            fb.stop();
        }
        ep.close().await;
        return WlAttemptOutcome {
            kind: DisconnectKind::Terminal,
            connected_this_attempt: false,
            reason: format!("encode hello: {e:#}"),
            reboot_window_secs: None,
        };
    }
    if let Err(e) = send_stream.write_all(&wire).await {
        if let Some(fb) = file_bridge {
            fb.stop();
        }
        ep.close().await;
        return WlAttemptOutcome {
            kind: DisconnectKind::UnexpectedDrop,
            connected_this_attempt: false,
            reason: format!("send hello: {e}"),
            reboot_window_secs: None,
        };
    }

    let epoch = Instant::now();
    let rtt_ms = Arc::new(AtomicU64::new(0));
    let net_us = Arc::new(AtomicU64::new(0));
    let host_cap_us = Arc::new(AtomicU64::new(0));
    let host_enc_us = Arc::new(AtomicU64::new(0));
    let host_target_kbps = Arc::new(AtomicU64::new(0));
    let host_sent_kbps = Arc::new(AtomicU64::new(0));
    let fec_recovered = Arc::new(AtomicU64::new(0));
    let fec_lost = Arc::new(AtomicU64::new(0));
    let (ext_offer_tx, ext_offer_rx) =
        mpsc::channel::<(u64, Vec<ExternalNv12SlotDesc>, mpsc::Receiver<usize>)>();

    let (ctrl_tx, mut ctrl_rx) = tokio::sync::mpsc::unbounded_channel::<ClientMsg>();
    if let Ok(mut g) = active_tx.lock() {
        *g = Some(ActiveWlTxTarget {
            conn: conn.clone(),
            ctrl_tx: ctrl_tx.clone(),
            ext_offer_tx,
            file_tx: client_file_tx,
            pull_mgr: net_file_mgr,
            pull_rt: tokio::runtime::Handle::current(),
        });
    }

    // Control stream writer + periodic Ping.
    let writer_stop = attempt_stop.clone();
    let writer_user_stop = user_stop.clone();
    let ctrl_tx_ping = ctrl_tx.clone();
    tokio::spawn(async move {
        let mut wire = Vec::with_capacity(512);
        let mut ping_tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = ping_tick.tick() => {
                    let _ = ctrl_tx_ping.send(ClientMsg::Ping {
                        client_ts_us: epoch.elapsed().as_micros() as u64,
                    });
                }
                msg = ctrl_rx.recv() => {
                    let Some(m) = msg else { break };
                    wire.clear();
                    if encode_frame(&m, &mut wire).is_ok() {
                        if send_stream.write_all(&wire).await.is_err() {
                            break;
                        }
                    }
                }
            }
            if writer_stop.load(Ordering::Relaxed) || writer_user_stop.load(Ordering::Relaxed) {
                break;
            }
        }
    });

    let mut audio_out: Option<super::pipewire_audio::PipeWireAudioOutput> = None;
    let mic_input = super::pipewire_audio::PipeWireMicInput::start(
        conn.clone(),
        epoch,
        mic_enabled.clone(),
        mic_transmitting.clone(),
        mic_level_permille.clone(),
        attempt_stop.clone(),
    );
    let host_mic_status = Arc::new(std::sync::Mutex::new(String::new()));
    let gamepad_mgr = super::gamepad::LinuxGamepadManager::start(
        ctrl_tx.clone(),
        conn.clone(),
        window_focused,
        attempt_stop.clone(),
    );
    let initial_audio_label = if prefs.audio_enabled {
        "Audio init...".to_string()
    } else {
        "Off".to_string()
    };
    let audio_label_slot = Arc::new(std::sync::Mutex::new(initial_audio_label));

    // Video decode pipeline on dedicated thread fed by datagrams.
    let frame_queue = VideoFrameQueue::new(4);
    let frame_queue_dec = frame_queue.clone();
    let (codec_tx, codec_rx) = mpsc::channel::<(Codec, u32, u32)>();
    let dec_stop = attempt_stop.clone();
    let dec_user_stop = user_stop.clone();
    let to_wl_dec = to_wl.clone();
    let shared_dec = shared.clone();
    let ctx_dec = egui_ctx.clone();
    let rtt_dec = rtt_ms.clone();
    let net_dec = net_us.clone();
    let cap_dec = host_cap_us.clone();
    let enc_dec = host_enc_us.clone();
    let target_kbps_dec = host_target_kbps.clone();
    let sent_kbps_dec = host_sent_kbps.clone();
    let fec_rec_dec = fec_recovered.clone();
    let fec_lost_dec = fec_lost.clone();
    let audio_label_dec = audio_label_slot.clone();
    let ctrl_kf = ctrl_tx.clone();
    let conn_dec = conn.clone();
    let mut wake_dec = match wake.try_clone() {
        Ok(w) => w,
        Err(e) => {
            attempt_stop.store(true, Ordering::Relaxed);
            drop(mic_input);
            drop(gamepad_mgr);
            if let Some(fb) = file_bridge {
                fb.stop();
            }
            ep.close().await;
            return WlAttemptOutcome {
                kind: DisconnectKind::UnexpectedDrop,
                connected_this_attempt: false,
                reason: format!("clone wake fd: {e}"),
                reboot_window_secs: None,
            };
        }
    };
    let dec_thread = std::thread::Builder::new()
        .name("reach-client-decode".into())
        .spawn(move || {
            let mut decoder: Option<Box<dyn VideoDecoder>> = None;
            let mut active_codec: Option<Codec> = None;
            let mut active_ext_gen: Option<u64> = None;
            let mut last_dims = (0u32, 0u32);
            let mut pending_ext: Option<(u64, Vec<ExternalNv12SlotDesc>, mpsc::Receiver<usize>)> =
                None;
            let mut hist = Histogram::<u64>::new_with_bounds(1, 10_000_000, 3).unwrap();
            let mut fps = 0u64;
            let mut last_rep = Instant::now();
            let mut last_kf_req = Instant::now() - Duration::from_secs(1);
            let mut consecutive_dec_errors: u32 = 0;
            while !dec_stop.load(Ordering::Relaxed) && !dec_user_stop.load(Ordering::Relaxed) {
                while let Ok((new_c, w, h)) = codec_rx.try_recv() {
                    last_dims = (w, h);
                    if decoder.as_ref().map(|d| d.codec()) != Some(new_c) {
                        // Drop old hardware decoder and detach any active external NV12 ring
                        // BEFORE opening the replacement codec decoder to avoid VRAM/context races.
                        drop(decoder.take());
                        if let Some(prev_gen) = active_ext_gen.take() {
                            let _ = to_wl_dec.send(NetToWayland::ExternalRingDetached(prev_gen));
                            wake_up(&mut wake_dec);
                        }
                        match reach_media::create_decoder_with_size(new_c, w, h) {
                            Ok(d) => {
                                tracing::info!("decoder active: {} ({new_c:?} {w}x{h})", d.name());
                                decoder = Some(d);
                                active_codec = Some(new_c);
                                let _ = ctrl_kf.send(ClientMsg::RequestKeyframe);
                                last_kf_req = Instant::now();
                            }
                            Err(e) => {
                                tracing::error!("failed to init decoder for {new_c:?}: {e:#}");
                                dec_user_stop.store(true, Ordering::Relaxed);
                                dec_stop.store(true, Ordering::Relaxed);
                                let _ = to_wl_dec.send(NetToWayland::Closed(format!("{e:#}")));
                                wake_up(&mut wake_dec);
                                return;
                            }
                        }
                    }
                }
                while let Ok((gen_id, slots, free_rx)) = ext_offer_rx.try_recv() {
                    if let Some((_g, old_slots, _rx)) = pending_ext.replace((gen_id, slots, free_rx))
                    {
                        close_external_slot_fds(old_slots);
                    }
                }
                if let (Some(dec), Some((gen_id, slots, free_rx))) =
                    (decoder.as_mut(), pending_ext.take())
                {
                    let res = dec.configure_external_nv12(gen_id, slots, free_rx);
                    if let Some(prev_gen) = active_ext_gen.take() {
                        let _ = to_wl_dec.send(NetToWayland::ExternalRingDetached(prev_gen));
                        wake_up(&mut wake_dec);
                    }
                    match res {
                        Ok(true) => {
                            active_ext_gen = Some(gen_id);
                            tracing::info!(
                                "CUDA<->Vulkan external NV12 zero-copy active (gen {gen_id})"
                            );
                        }
                        Ok(false) => {
                            tracing::info!(
                                "Decoder {} declined CUDA external NV12; using GPU NV12 upload",
                                dec.name()
                            );
                            let _ = to_wl_dec.send(NetToWayland::ExternalMemRejected);
                            let _ = to_wl_dec.send(NetToWayland::ExternalRingDetached(gen_id));
                            wake_up(&mut wake_dec);
                        }
                        Err(e) => {
                            tracing::warn!(
                                "CUDA external NV12 import failed, falling back to GPU NV12 upload: {e:#}"
                            );
                            let _ = to_wl_dec.send(NetToWayland::ExternalMemRejected);
                            let _ = to_wl_dec.send(NetToWayland::ExternalRingDetached(gen_id));
                            wake_up(&mut wake_dec);
                        }
                    }
                }
                match frame_queue_dec.pop_timeout(Duration::from_millis(50)) {
                    Ok(Some(qf)) => {
                        let Some(dec) = decoder.as_mut() else { continue };
                        let t0 = Instant::now();
                        match dec.decode_raw(&qf.data, qf.capture_ts_us) {
                            Ok(Some(raw)) => {
                                consecutive_dec_errors = 0;
                                last_dims = (raw.width(), raw.height());
                                let _ = hist.record(t0.elapsed().as_micros().max(1) as u64);
                                fps += 1;
                                let _ = to_wl_dec.send(NetToWayland::Frame(raw));
                                wake_up(&mut wake_dec);
                            }
                            Ok(None) => {}
                            Err(e) => {
                                consecutive_dec_errors += 1;
                                tracing::warn!("decode error ({consecutive_dec_errors}): {e:#}");
                                if consecutive_dec_errors >= 3 {
                                    consecutive_dec_errors = 0;
                                    if let Some(c) = active_codec {
                                        drop(decoder.take());
                                        if let Some(prev_gen) = active_ext_gen.take() {
                                            let _ = to_wl_dec.send(NetToWayland::ExternalRingDetached(prev_gen));
                                            wake_up(&mut wake_dec);
                                        }
                                        let rw = last_dims.0.max(64);
                                        let rh = last_dims.1.max(64);
                                        match reach_media::create_decoder_with_size(c, rw, rh) {
                                            Ok(d) => {
                                                tracing::info!("decoder recreated after errors: {} ({c:?} {rw}x{rh})", d.name());
                                                decoder = Some(d);
                                            }
                                            Err(re) => {
                                                tracing::error!("decoder recreate failed: {re:#}");
                                            }
                                        }
                                    }
                                }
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
                    let dec_name = decoder.as_ref().map(|d| d.name()).unwrap_or("none");
                    let p50 = hist.value_at_quantile(0.5) as f64 / 1e3;
                    let p99 = hist.value_at_quantile(0.99) as f64 / 1e3;
                    let rtt = rtt_dec.load(Ordering::Relaxed) as f64 / 1e3;
                    let f_rec = fec_rec_dec.load(Ordering::Relaxed);
                    let f_lost = fec_lost_dec.load(Ordering::Relaxed);
                    let path = crate::net_cfg::describe_connection_path(&conn_dec);
                    let audio_lbl = audio_label_dec
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_else(|_| "Off".into());
                    let codec_label = match active_codec {
                        Some(Codec::Av1) => "AV1",
                        Some(Codec::Hevc) => "HEVC",
                        Some(Codec::H264) => "H264",
                        None => "--",
                    };
                    let line = format!(
                        "[{}] {dec_name} {codec_label} {}x{} | {fps} fps | dec p50 {p50:.2}ms p99 {p99:.2}ms | rtt {rtt:.1}ms | fec {f_rec}/{f_lost} | {audio_lbl}",
                        path.label, last_dims.0, last_dims.1
                    );
                    reach_log::set_section("Live Client Stream", &line);
                    let _ = to_wl_dec.send(NetToWayland::Stats(LinuxStreamStats {
                        fps: fps as u32,
                        decoder_name: dec_name.into(),
                        codec_label: codec_label.into(),
                        video_w: last_dims.0,
                        video_h: last_dims.1,
                        dec_p50_ms: p50,
                        dec_p99_ms: p99,
                        cap_ms: cap_dec.load(Ordering::Relaxed) as f64 / 1e3,
                        enc_ms: enc_dec.load(Ordering::Relaxed) as f64 / 1e3,
                        net_ms: net_dec.load(Ordering::Relaxed) as f64 / 1e3,
                        bitrate_mbps: sent_kbps_dec.load(Ordering::Relaxed) as f64 / 1e3,
                        target_bitrate_mbps: target_kbps_dec.load(Ordering::Relaxed) as f64 / 1e3,
                        rtt_ms: rtt,
                        fec_recovered: f_rec,
                        fec_lost: f_lost,
                        audio_label: audio_lbl,
                        path_label: path.short_badge.clone(),
                        is_direct: path.kind == crate::net_cfg::PathKind::Direct,
                    }));
                    wake_up(&mut wake_dec);
                    if let Ok(mut g) = shared_dec.lock() {
                        g.client_path = path;
                        g.client_status_line = line;
                    }
                    ctx_dec.request_repaint();
                    fps = 0;
                    hist.reset();
                    last_rep = Instant::now();
                }
            }
            drop(decoder);
            if let Some(prev_gen) = active_ext_gen.take() {
                let _ = to_wl_dec.send(NetToWayland::ExternalRingDetached(prev_gen));
                wake_up(&mut wake_dec);
            }
            if let Some((_g, slots, _rx)) = pending_ext {
                close_external_slot_fds(slots);
            }
            while let Ok((_g, slots, _rx)) = ext_offer_rx.try_recv() {
                close_external_slot_fds(slots);
            }
        });

    // Control reader + datagram reader.
    let mut dec_ctrl = FrameDecoder::new();
    let mut clock_sync = ClockSyncEstimator::new();
    let mut ctrl_buf = [0u8; 8192];
    let mut reasm = Reassembler::new();
    let mut last_lost = 0u64;
    let mut need_kf = false;
    let mut last_lost_kf = Instant::now() - Duration::from_secs(1);
    let mut last_host_activity = Instant::now();
    let mut audio_stats_tick = tokio::time::interval(Duration::from_millis(500));
    let mut stop_poll = tokio::time::interval(Duration::from_millis(100));
    let mut outcome_kind = DisconnectKind::UnexpectedDrop;
    let mut outcome_reason = "Connection lost".to_string();
    let mut outcome_reboot_window: Option<u16> = None;
    let mut session_established = false;

    let audio_muted_net = audio_muted;
    if let Ok(mut g) = shared.lock() {
        g.client_ctrl_tx = Some(ctrl_tx.clone());
    }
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
                    fec_lost.store(stats.frames_lost, Ordering::Relaxed);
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
                if session_established && last_host_activity.elapsed() >= Duration::from_secs(9) {
                    tracing::warn!("Linux viewer host unresponsive for 9s; reconnecting");
                    outcome_reason = "Host stopped responding".into();
                    break;
                }
            }
            _ = audio_stats_tick.tick() => {
                let mic_suffix = if mic_enabled.load(Ordering::Relaxed) {
                    let local_m = mic_input.status_label();
                    let host_m = host_mic_status
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_default();
                    if host_m.is_empty() {
                        format!(" | {local_m}")
                    } else {
                        format!(" | {local_m} -> {host_m}")
                    }
                } else {
                    String::new()
                };
                let base = audio_out
                    .as_ref()
                    .map(|o| o.summary_label())
                    .unwrap_or_else(|| if prefs.audio_enabled { "Audio init...".into() } else { "Off".into() });
                if let Ok(mut g) = audio_label_slot.lock() {
                    *g = format!("{base}{mic_suffix}");
                }
            }
            r = recv_stream.read(&mut ctrl_buf) => {
                match r {
                    Ok(Some(n)) => {
                        last_host_activity = Instant::now();
                        dec_ctrl.push(&ctrl_buf[..n]);
                        while let Ok(Some(msg)) = dec_ctrl.next::<HostMsg>() {
                            match &msg {
                                HostMsg::Welcome { .. } => {
                                    if !session_established {
                                        session_established = true;
                                        let _ = to_wl.send(NetToWayland::Status(format!(
                                            "Connected to {}",
                                            ticket.host_name
                                        )));
                                        if is_reconnect {
                                            let _ = to_wl.send(NetToWayland::Reconnected);
                                            wake_up(&mut wake);
                                        }
                                    }
                                    if audio_out.is_none() {
                                        tracing::info!("opening PipeWire audio output (enabled={})", prefs.audio_enabled);
                                        let opened = super::pipewire_audio::PipeWireAudioOutput::open(
                                            prefs.audio_enabled,
                                            audio_muted_net.clone(),
                                        );
                                        if let Ok(mut g) = audio_label_slot.lock() {
                                            *g = opened.summary_label();
                                        }
                                        audio_out = Some(opened);
                                    }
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
                                HostMsg::HostNetworkInfo { wol_macs } => {
                                    if !wol_macs.is_empty() {
                                        let store_path = crate::identity::saved_hosts_path();
                                        if let Ok(mut store) = SavedHostStore::load(&store_path) {
                                            if store.update_wol_macs(&ticket.endpoint_id, wol_macs.clone()).unwrap_or(false) {
                                                let updated = store.hosts().to_vec();
                                                if let Ok(mut g) = shared.lock() {
                                                    g.saved_hosts = updated;
                                                }
                                                egui_ctx.request_repaint();
                                            }
                                        }
                                    }
                                }
                                HostMsg::PinnedApps { apps } => {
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
                                    if let Ok(mut g) = shared.lock() {
                                        g.remote_pinned_apps = apps.clone();
                                        if let Some(h) = updated_hosts {
                                            g.saved_hosts = h;
                                        }
                                    }
                                    egui_ctx.request_repaint();
                                }
                                HostMsg::AppLaunchResult { launched, message, .. } => {
                                    let accent = if *launched {
                                        [56, 200, 140, 255]
                                    } else {
                                        [251, 191, 36, 255]
                                    };
                                    let _ = to_wl.send(NetToWayland::Toast(
                                        "App Launcher".into(),
                                        message.clone(),
                                        accent,
                                    ));
                                    wake_up(&mut wake);
                                }
                                HostMsg::StreamStart { codec, width, height, .. } => {
                                    if !session_established {
                                        session_established = true;
                                        if is_reconnect {
                                            let _ = to_wl.send(NetToWayland::Reconnected);
                                            wake_up(&mut wake);
                                        }
                                    }
                                    let _ = codec_tx.send((*codec, *width, *height));
                                }
                                HostMsg::Pong { client_ts_us, host_ts_us } => {
                                    let now_us = epoch.elapsed().as_micros() as u64;
                                    rtt_ms.store(now_us.saturating_sub(*client_ts_us), Ordering::Relaxed);
                                    clock_sync.on_pong(*client_ts_us, *host_ts_us, now_us, Instant::now());
                                }
                                HostMsg::HostPipelineStats {
                                    capture_p50_us,
                                    encode_p50_us,
                                    target_kbps,
                                    sent_kbps,
                                    ..
                                } => {
                                    host_cap_us.store(*capture_p50_us as u64, Ordering::Relaxed);
                                    host_enc_us.store(*encode_p50_us as u64, Ordering::Relaxed);
                                    host_target_kbps.store(*target_kbps as u64, Ordering::Relaxed);
                                    host_sent_kbps.store(*sent_kbps as u64, Ordering::Relaxed);
                                }
                                HostMsg::TakenOver => {
                                    outcome_kind = DisconnectKind::Terminal;
                                    outcome_reason = "taken over by another device".into();
                                    user_stop.store(true, Ordering::Relaxed);
                                    attempt_stop.store(true, Ordering::Relaxed);
                                    let _ = to_wl.send(NetToWayland::Closed(outcome_reason.clone()));
                                    wake_up(&mut wake);
                                    break;
                                }
                                HostMsg::AuthRequired { host_name, pairing_open, message } => {
                                    tracing::info!("host requires pairing: {message}");
                                    if let Ok(mut g) = shared.lock() {
                                        g.auth_prompt = Some(crate::state::AuthPromptState {
                                            ticket: ticket_for_auth.clone(),
                                            host_name: host_name.clone(),
                                            pairing_open: *pairing_open,
                                            message: message.clone(),
                                            prefilled_pin: String::new(),
                                        });
                                        g.client_status_line = format!("Pairing required: {message}");
                                    }
                                    egui_ctx.request_repaint();
                                    outcome_kind = DisconnectKind::Terminal;
                                    outcome_reason = format!("Pairing required: {message}");
                                    user_stop.store(true, Ordering::Relaxed);
                                    attempt_stop.store(true, Ordering::Relaxed);
                                    let _ = to_wl.send(NetToWayland::Closed(outcome_reason.clone()));
                                    wake_up(&mut wake);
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
                                    outcome_reason = message.clone();
                                    outcome_reboot_window = Some(*reconnect_window_secs);
                                    attempt_stop.store(true, Ordering::Relaxed);
                                    break;
                                }
                                HostMsg::Error { message } => {
                                    outcome_kind = DisconnectKind::Terminal;
                                    outcome_reason = message.clone();
                                    user_stop.store(true, Ordering::Relaxed);
                                    attempt_stop.store(true, Ordering::Relaxed);
                                    let _ = to_wl.send(NetToWayland::Closed(message.clone()));
                                    wake_up(&mut wake);
                                    break;
                                }
                                HostMsg::GamepadRumble {
                                    pad_id,
                                    large_motor,
                                    small_motor,
                                } => {
                                    gamepad_mgr.set_rumble(*pad_id, *large_motor, *small_motor);
                                }
                                HostMsg::GamepadStatus {
                                    pad_id,
                                    connected,
                                    backend,
                                } => {
                                    tracing::info!(
                                        "host virtual gamepad #{pad_id}: connected={connected} ({backend})"
                                    );
                                }
                                HostMsg::MicStatus {
                                    active,
                                    device_name,
                                    message,
                                } => {
                                    let lbl = if *active {
                                        device_name.clone()
                                    } else {
                                        message.clone()
                                    };
                                    tracing::info!("host virtual mic: active={active} ({lbl})");
                                    if let Ok(mut g) = host_mic_status.lock() {
                                        *g = lbl;
                                    }
                                }
                                _ => {}
                            }
                            let _ = to_wl.send(NetToWayland::HostMsg(msg));
                            wake_up(&mut wake);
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
                                fec_recovered.store(stats.frames_recovered, Ordering::Relaxed);
                                fec_lost.store(stats.frames_lost, Ordering::Relaxed);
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
                                    let rtt_ms_now = rtt_ms.load(Ordering::Relaxed) as f64 / 1e3;
                                    let enc_us_now = host_enc_us.load(Ordering::Relaxed) as u32;
                                    let net_ms = clock_sync.estimate_net_ms(
                                        frame.capture_ts_us,
                                        now_us,
                                        enc_us_now,
                                        rtt_ms_now,
                                    );
                                    net_us.store((net_ms * 1000.0) as u64, Ordering::Relaxed);
                                    let is_kf = frame.flags.keyframe();
                                    if is_kf {
                                        need_kf = false;
                                    }
                                    if need_kf {
                                        if last_lost_kf.elapsed() >= Duration::from_millis(450) {
                                            last_lost_kf = Instant::now();
                                            let _ = ctrl_tx.send(ClientMsg::RequestKeyframe);
                                        }
                                    } else if !frame_queue.push(QueuedVideoFrame {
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
                            Ok(DatagramKind::Audio) if prefs.audio_enabled => {
                                if audio_out.is_none() {
                                    tracing::info!("opening PipeWire audio output on first audio packet (enabled={})", prefs.audio_enabled);
                                    let opened = super::pipewire_audio::PipeWireAudioOutput::open(
                                        prefs.audio_enabled,
                                        audio_muted_net.clone(),
                                    );
                                    if let Ok(mut g) = audio_label_slot.lock() {
                                        *g = opened.summary_label();
                                    }
                                    audio_out = Some(opened);
                                }
                                if let Some(out) = audio_out.as_mut() {
                                    if let Ok((hdr, opus_payload)) = datagram::AudioHeader::decode(&bytes) {
                                        out.push_opus(hdr.seq, opus_payload);
                                    }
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
    frame_queue.close();
    let _ = tokio::task::spawn_blocking(move || {
        if let Ok(t) = dec_thread {
            let _ = t.join();
        }
    })
    .await;
    drop(mic_input);
    drop(gamepad_mgr);
    if let Some(fb) = file_bridge {
        fb.stop();
    }
    if let Ok(mut g) = shared.lock() {
        g.client_file_tx = None;
        g.client_path = Default::default();
        g.clear_remote_capture_sources();
    }
    ep.close().await;

    if user_stop.load(Ordering::Relaxed) {
        outcome_kind = DisconnectKind::Terminal;
    }
    WlAttemptOutcome {
        kind: outcome_kind,
        connected_this_attempt: session_established,
        reason: outcome_reason,
        reboot_window_secs: outcome_reboot_window,
    }
}

// ---------------------------------------------------------------------------------------------
// Wayland App state & handlers
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct OfflineRelStats {
    window_start: Option<Instant>,
    events: u64,
    sum_raw: (f64, f64),
}

struct App {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    conn: Connection,
    _compositor: CompositorState,
    shm: Shm,
    _xdg: XdgShell,
    data_device_mgr: Option<DataDeviceManagerState>,
    data_device: Option<DataDevice>,
    pending_drop_offer: Option<DragOffer>,
    active_drag_out: Option<ActiveDragOut>,
    left_button_down: bool,
    last_press_serial: u32,
    pointer_inside: bool,
    drag_press_pos: Option<(f64, f64)>,
    drag_out_probed: bool,
    drag_out_probe_last: Instant,
    drag_out_started_for_press: bool,
    staged_drag_out: Option<(u64, Vec<ClipboardFileEntry>)>,
    drag_icon_surface: wl_surface::WlSurface,
    current_drag_icon_buf: Option<Buffer>,
    last_abs_norm: (u16, u16),
    last_cursor_logical: (f64, f64),
    drag_in_offer_active: bool,
    drag_in_active: bool,
    drag_in_accepted: bool,
    drag_in_last_norm: (u16, u16),
    drag_in_last_move: Instant,
    to_wl_self: mpsc::Sender<NetToWayland>,
    wake_tx: UnixStream,
    relative_state: RelativePointerState,
    constraints_state: PointerConstraintsState,
    window: Window,
    viewport: Option<wp_viewport::WpViewport>,
    tearing_control: Option<wp_tearing_control_v1::WpTearingControlV1>,
    _fractional: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
    vulkan: Option<VulkanPresenter>,
    presentation_mode: PresentationMode,
    overlay_enabled: bool,
    crisp_text: bool,
    codec_pref: CodecPref,
    codec_supported: [bool; 3],
    stream_codec: Option<Codec>,
    present_ms_ema: f64,
    quick_menu_open: bool,
    quick_menu_layout: QuickMenuLayout,
    quick_menu_hovered: Option<QuickMenuAction>,
    corner_pill_hovered: bool,
    was_locked_before_menu: bool,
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
    seamless_app_title: Option<String>,
    reconnecting: Option<(u32, u64, String)>,
    last_completed_transfer_id: u64,
    overlay_dirty: bool,
    overlay_surface: Option<OverlaySurface>,
    latest_stats: LinuxStreamStats,
    resize_frozen: bool,
    last_ext_ring_dims: Option<(u32, u32)>,
    ext_ring_failed: bool,
    pool: SlotPool,
    cursor_pool: SlotPool,
    current_buffer: Option<Buffer>,
    current_cursor_buf: Option<Buffer>,
    cursor_surface: wl_surface::WlSurface,
    offline_cursor_shape: usize,
    cursor_cache: HashMap<u64, CachedCursor>,
    active_cursor_id: Option<u64>,
    cursor_hidden: bool,
    logical: (u32, u32),
    scale120: u32,
    configured: bool,
    surface_dirty: bool,
    window_resizing: bool,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    relative: Option<zwp_relative_pointer_v1::ZwpRelativePointerV1>,
    lock: Option<zwp_locked_pointer_v1::ZwpLockedPointerV1>,
    locked_active: bool,
    pointer_lock_wanted: bool,
    enter_serial: u32,
    is_live: bool,
    live_resize: bool,
    detected_refresh_mhz: u32,
    target_fps_override: u32,
    default_target_fps_override: u32,
    display_scale_pct: u16,
    hdr_enabled: bool,
    stream_refresh_hz: u32,
    stream_bit_depth: u8,
    stream_hdr: bool,
    stream_declared_dims: (u32, u32),
    last_frame_dims: (u32, u32),
    session_ready: bool,
    connect_status_detail: String,
    host_endpoint_id: String,
    max_bitrate_mbps: u32,
    base_host_name: String,
    remote_monitors: Vec<HostMonitorInfo>,
    remote_windows: Vec<HostWindowInfo>,
    active_monitor_id: String,
    active_window_hwnd: Option<u64>,
    remote_active_label: String,
    to_net: Option<mpsc::Sender<WaylandToNet>>,
    audio_muted: Arc<AtomicBool>,
    mic_enabled: Arc<AtomicBool>,
    mic_ptt_mode: bool,
    ptt_hotkey: crate::prefs::PttHotkeyPreset,
    ptt_held: bool,
    mic_transmitting: Arc<AtomicBool>,
    mic_level_permille: Arc<AtomicU32>,
    last_meter_draw: Instant,
    restart_confirm_until: Option<Instant>,
    window_focused: Arc<AtomicBool>,
    held_ctrl: bool,
    held_alt: bool,
    forward_super: bool,
    host_allow_input: bool,
    host_allow_files: bool,
    host_allow_clipboard: bool,
    host_allow_mic_gamepads: bool,
    policy: MouseModePolicy,
    abs_seq: u32,
    rel_seq: u32,
    rel_history: VecDeque<(i16, i16)>,
    rel_rem: (f64, f64),
    last_resize_sent: Option<DisplayRequest>,
    latest_display_req: Arc<std::sync::Mutex<Option<DisplayRequest>>>,
    last_size_change: Option<Instant>,
    latest_frame: Option<DecodedFrame>,
    offline_rel: OfflineRelStats,
    offline_abs_events: u64,
    last_offline_report: Instant,
    shared: SharedHandle,
    egui_ctx: egui::Context,
    exit: bool,
}

impl App {
    fn surface_pixels(&self) -> (u32, u32) {
        let w = (self.logical.0 as u64 * self.scale120 as u64 + 60) / 120;
        let h = (self.logical.1 as u64 * self.scale120 as u64 + 60) / 120;
        ((w as u32).max(2), (h as u32).max(2))
    }

    fn remote_desktop_size(&self) -> (u32, u32) {
        let (sw, sh) = self.surface_pixels();
        if sw < 640 || sh < 480 {
            let scale = (640.0 / sw as f64).max(480.0 / sh as f64);
            let rw = ((sw as f64 * scale).round() as u32 & !1).clamp(640, 7680);
            let rh = ((sh as f64 * scale).round() as u32 & !1).clamp(480, 4320);
            (rw, rh)
        } else {
            ((sw & !1).clamp(640, 7680), (sh & !1).clamp(480, 4320))
        }
    }

    fn effective_video_dims(&self) -> (u32, u32) {
        if self.last_frame_dims.0 > 0 && self.last_frame_dims.1 > 0 {
            compute_content_crop_and_dims(
                self.last_frame_dims.0,
                self.last_frame_dims.1,
                self.stream_declared_dims.0,
                self.stream_declared_dims.1,
            )
            .0
        } else {
            self.stream_declared_dims
        }
    }

    fn send_force_resize(&mut self) {
        if self.is_live && !self.live_resize {
            self.live_resize = true;
            self.send_ctrl(ClientMsg::SetStreamPrefs {
                max_bitrate_mbps: self.max_bitrate_mbps,
                live_resize: true,
            });
            self.persist_live_resize_pref(true);
        }
        let remote = self.remote_desktop_size();
        let req = DisplayRequest {
            width: remote.0,
            height: remote.1,
            scale_permille: self.effective_scale_permille(),
            refresh_mhz: self.effective_refresh_mhz(),
        };
        self.last_size_change = None;
        self.last_resize_sent = Some(req);
        if let Ok(mut g) = self.latest_display_req.lock() {
            *g = Some(req);
        }
        self.send_ctrl(ClientMsg::Resize(req));
        self.send_ctrl(ClientMsg::ForceResize);
    }

    fn persist_live_resize_pref(&self, enabled: bool) {
        if !self.is_live || self.host_endpoint_id.is_empty() {
            return;
        }
        if let Ok(mut store) = SavedHostStore::load(crate::identity::saved_hosts_path()) {
            if let Some(h) = store.get(&self.host_endpoint_id) {
                let mut s = h.settings.clone();
                s.live_resize = enabled;
                let _ = store.update_settings(&self.host_endpoint_id, s);
                if let Ok(mut g) = self.shared.lock() {
                    g.saved_hosts = store.hosts().to_vec();
                }
            }
        }
    }

    fn send_ctrl(&self, msg: ClientMsg) {
        if let Some(tx) = &self.to_net {
            let _ = tx.send(WaylandToNet::Ctrl(msg));
        }
    }

    fn effective_refresh_mhz(&self) -> u32 {
        if self.target_fps_override > 0 {
            (self.target_fps_override * 1000).clamp(15_000, 144_000)
        } else {
            self.detected_refresh_mhz.clamp(30_000, 144_000)
        }
    }

    fn effective_scale_permille(&self) -> u16 {
        let native = ((self.scale120 as u32 * 1000 + 60) / 120) as u16;
        let ov = reach_net::hosts::PerHostSettings::normalize_display_scale_pct(self.display_scale_pct);
        if ov > 0 {
            ov * 10
        } else {
            native.clamp(500, 3000)
        }
    }

    fn refresh_from_output(&mut self, output: &wl_output::WlOutput) {
        if let Some(info) = self.output_state.info(output) {
            if let Some(m) = info.modes.iter().find(|m| m.current) {
                let mhz = (m.refresh_rate.max(30_000) as u32).clamp(30_000, 144_000);
                if mhz != self.detected_refresh_mhz {
                    self.detected_refresh_mhz = mhz;
                    tracing::info!("Wayland output '{}' refresh: {} Hz", info.model, mhz / 1000);
                    let eff = self.effective_refresh_mhz();
                    if self.is_live {
                        self.send_ctrl(ClientMsg::SetVideoColorPrefs {
                            target_refresh_mhz: eff,
                            hdr_p010_supported: true,
                            hdr_enabled: self.hdr_enabled,
                        });
                        if self.live_resize && self.configured {
                            self.last_size_change = Some(Instant::now());
                        }
                    }
                }
            }
        }
    }

    fn norm_from_surface(&self, x: f64, y: f64) -> (u16, u16) {
        let vid = self.effective_video_dims();
        if self.is_live && self.vulkan.is_some() && vid.0 > 0 && vid.1 > 0 {
            let (surf_w, surf_h) = self.surface_pixels();
            let px = x * surf_w.max(1) as f64 / self.logical.0.max(1) as f64;
            let py = y * surf_h.max(1) as f64 / self.logical.1.max(1) as f64;
            return map_window_point_to_video_norm(
                px,
                py,
                surf_w.max(1),
                surf_h.max(1),
                vid.0,
                vid.1,
                true,
            );
        }
        let nx = (x / self.logical.0.max(1) as f64).clamp(0.0, 1.0);
        let ny = (y / self.logical.1.max(1) as f64).clamp(0.0, 1.0);
        ((nx * 65535.0) as u16, (ny * 65535.0) as u16)
    }

    fn on_host_msg(&mut self, msg: HostMsg, qh: &QueueHandle<Self>) {
        match msg {
            HostMsg::Welcome { host_name, .. } => {
                self.session_ready = true;
                self.base_host_name = host_name.clone();
                if let Some(seam) = &self.seamless_app_title {
                    self.window.set_title(&format!("{seam} — {host_name}"));
                } else if self.remote_active_label.is_empty() {
                    self.window.set_title(&format!("Reach — {host_name}"));
                } else {
                    self.window
                        .set_title(&format!("Reach — {host_name} [{}]", self.remote_active_label));
                }
                if self.live_resize {
                    let remote = self.remote_desktop_size();
                    let req = DisplayRequest {
                        width: remote.0,
                        height: remote.1,
                        scale_permille: self.effective_scale_permille(),
                        refresh_mhz: self.effective_refresh_mhz(),
                    };
                    if let Ok(mut g) = self.latest_display_req.lock() {
                        *g = Some(req);
                    }
                    if self.last_resize_sent != Some(req) {
                        self.last_resize_sent = Some(req);
                        self.send_ctrl(ClientMsg::Resize(req));
                    }
                }
            }
            HostMsg::CaptureSources { monitors, windows, active } => {
                let (mon_id, label) = match &active {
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
                self.remote_monitors = monitors.clone();
                self.remote_windows = windows.clone();
                self.active_monitor_id = mon_id;
                self.active_window_hwnd = active_window_hwnd;
                self.remote_active_label = label.clone();
                if self.quick_menu_open {
                    self.overlay_dirty = true;
                }
                if !self.base_host_name.is_empty() {
                    self.window
                        .set_title(&format!("Reach — {} [{label}]", self.base_host_name));
                }
                if let Ok(mut g) = self.shared.lock() {
                    g.remote_monitors = monitors;
                    g.remote_windows = windows;
                    g.remote_active_target = Some(active);
                }
                self.egui_ctx.request_repaint();
            }
            HostMsg::StreamStart { codec, width, height, refresh_mhz, .. } => {
                let codec_changed = self.stream_codec != Some(codec);
                let dims_changed = width > 0 && height > 0 && self.stream_declared_dims != (width, height);
                if codec_changed || dims_changed {
                    self.stream_codec = Some(codec);
                    if width > 0 && height > 0 {
                        self.stream_declared_dims = (width, height);
                    }
                    // Force external NV12 ring re-check on codec switch or A -> B -> A resize bounce.
                    self.last_ext_ring_dims = None;
                    self.ext_ring_failed = false;
                }
                self.stream_refresh_hz = (refresh_mhz / 1000).clamp(30, 144);
                self.overlay_dirty = true;
            }
            HostMsg::StreamColorInfo { bit_depth, transfer, hdr_metadata, .. } => {
                self.stream_bit_depth = bit_depth;
                self.stream_hdr = transfer == ColorTransfer::Hdr10PqBt2020;
                self.overlay_dirty = true;
                let max_nits = hdr_metadata
                    .map(|m| m.max_luminance_nits.max(200) as f32)
                    .unwrap_or(1000.0);
                if let Some(vk) = self.vulkan.as_mut() {
                    vk.set_stream_color(transfer, max_nits);
                }
            }
            HostMsg::CursorShape { id, width, height, hotspot_x, hotspot_y, rgba } => {
                let mut argb = vec![0u8; rgba.len()];
                for (dst, src) in argb.chunks_exact_mut(4).zip(rgba.chunks_exact(4)) {
                    let a = src[3] as u16;
                    let r = (src[0] as u16 * a / 255) as u8;
                    let g = (src[1] as u16 * a / 255) as u8;
                    let b = (src[2] as u16 * a / 255) as u8;
                    // Little-endian Argb8888: bytes [B, G, R, A]
                    dst[0] = b;
                    dst[1] = g;
                    dst[2] = r;
                    dst[3] = src[3];
                }
                if self.cursor_cache.len() > 256 {
                    self.cursor_cache.clear();
                }
                self.cursor_cache.insert(
                    id,
                    CachedCursor { width, height, hotspot_x, hotspot_y, argb },
                );
            }
            HostMsg::CursorSet { id } => {
                self.active_cursor_id = id;
                self.cursor_hidden = id.is_none();
                self.apply_cursor();
            }
            HostMsg::MouseMode(mode) => {
                if self.host_allow_input {
                    let want = match self.policy {
                        MouseModePolicy::Auto => mode == MouseMode::Relative,
                        MouseModePolicy::ForceAbsolute => false,
                        MouseModePolicy::ForceRelative => true,
                    };
                    self.set_pointer_lock(want, qh);
                }
                self.overlay_dirty = true;
            }
            HostMsg::SessionPermissions {
                allow_input,
                allow_files,
                allow_clipboard,
                allow_mic_gamepads,
            } => {
                let prev_input = self.host_allow_input;
                self.host_allow_input = allow_input;
                self.host_allow_files = allow_files;
                self.host_allow_clipboard = allow_clipboard;
                self.host_allow_mic_gamepads = allow_mic_gamepads;
                if let Some(mgr) = self.shared.lock().ok().and_then(|g| g.file_mgr.clone()) {
                    mgr.set_allow_incoming(allow_files);
                    mgr.clipboard().set_enabled(allow_clipboard);
                }
                if !allow_input {
                    self.left_button_down = false;
                    self.forward_super = false;
                    self.set_pointer_lock(false, qh);
                    self.rel_history.clear();
                    self.rel_rem = (0.0, 0.0);
                    self.send_ctrl(ClientMsg::ReleaseAll);
                }
                if !allow_mic_gamepads {
                    self.mic_enabled.store(false, Ordering::Release);
                    self.ptt_held = false;
                    self.sync_mic_atomics();
                }
                let host_lbl = if self.base_host_name.is_empty() {
                    "Host"
                } else {
                    &self.base_host_name
                };
                let vo_tag = if !allow_input { " [VIEW-ONLY]" } else { "" };
                if self.remote_active_label.is_empty() {
                    self.window.set_title(&format!("Reach — {host_lbl}{vo_tag}"));
                } else {
                    self.window.set_title(&format!(
                        "Reach — {host_lbl} [{}]{vo_tag}",
                        self.remote_active_label
                    ));
                }
                if prev_input != allow_input {
                    if !allow_input {
                        self.show_toast(
                            "View-Only",
                            "Host disabled remote input for this device",
                            [251, 191, 36, 255],
                        );
                    } else {
                        self.show_toast(
                            "Permissions",
                            "Remote input restored by host",
                            [56, 200, 140, 255],
                        );
                    }
                }
                self.overlay_dirty = true;
                if self.is_live {
                    self.draw_live(qh);
                }
            }
            HostMsg::ResizeFrozen(frozen) => {
                tracing::info!("host resize_frozen={frozen}");
                self.resize_frozen = frozen;
                self.overlay_dirty = true;
                if self.is_live {
                    self.draw_live(qh);
                }
            }
            HostMsg::DragInState { accepted } => {
                self.drag_in_accepted = accepted;
                if self.drag_hover_files.is_some() && accepted != self.last_drag_accepted_drawn {
                    self.last_drag_accepted_drawn = accepted;
                    self.overlay_dirty = true;
                    if self.is_live {
                        self.draw_live(qh);
                    }
                }
            }
            HostMsg::DragOutOffer { offer_id, files } => {
                let entries: Vec<ClipboardFileEntry> = files
                    .into_iter()
                    .map(|f| ClipboardFileEntry {
                        id: f.id,
                        name: f.name,
                        size: f.size,
                        modified_unix: f.modified_unix,
                    })
                    .collect();
                if entries.is_empty() {
                    return;
                }
                if let Some(mgr) = self.shared.lock().ok().and_then(|g| g.file_mgr.clone()) {
                    mgr.clipboard()
                        .set_remote_file_offer(offer_id, entries.clone());
                }
                if self.left_button_down && self.pointer_inside && !self.drag_out_started_for_press {
                    let edge_dist = min_window_edge_distance(
                        self.last_cursor_logical.0,
                        self.last_cursor_logical.1,
                        self.logical.0 as f64,
                        self.logical.1 as f64,
                    );
                    if edge_dist <= 20.0 {
                        self.begin_wayland_drag_out(qh, offer_id, entries);
                    } else {
                        tracing::info!(
                            "Wayland staged drag-out offer_id={offer_id} ({} file(s)); waiting for edge crossing",
                            entries.len()
                        );
                        self.staged_drag_out = Some((offer_id, entries));
                    }
                } else {
                    tracing::warn!(
                        "Wayland DragOutOffer (offer_id={offer_id}) arrived while pointer_inside={} left_button_down={} started={}",
                        self.pointer_inside,
                        self.left_button_down,
                        self.drag_out_started_for_press
                    );
                    self.show_toast(
                        "File Ready",
                        "Drag slightly slower across the border to drop into apps",
                        [251, 191, 36, 255],
                    );
                    if self.is_live {
                        self.draw_live(qh);
                    }
                }
            }
            _ => {}
        }
    }

    fn prepare_drag_icon_surface(&mut self) -> bool {
        let s: i32 = 32;
        let Ok((buffer, canvas)) =
            self.cursor_pool
                .create_buffer(s, s, s * 4, wl_shm::Format::Argb8888)
        else {
            return false;
        };
        for (i, px) in canvas.chunks_exact_mut(4).enumerate() {
            let x = (i as i32) % s;
            let y = (i as i32) / s;
            let in_doc = (5..=26).contains(&x) && (3..=28).contains(&y);
            let corner_cut = x >= 21 && y <= 9 && (x - 21) + (9 - y) > 6;
            let argb: u32 = if !in_doc || corner_cut {
                0x00_00_00_00
            } else {
                let is_border = x == 5 || x == 26 || y == 3 || y == 28;
                let is_fold = x >= 21 && y <= 9 && (x - 21) + (9 - y) >= 5;
                let is_fold_edge = x == 21 && y <= 9 || y == 9 && x >= 21;
                if is_border || is_fold_edge {
                    0xe6_1e_29_3b
                } else if is_fold {
                    0xee_f8_fa_fc
                } else if (9..=22).contains(&x) && matches!(y, 14 | 18 | 22) {
                    0xee_db_ea_fe
                } else {
                    0xee_25_63_eb
                }
            };
            px.copy_from_slice(&argb.to_le_bytes());
        }
        let _ = buffer.attach_to(&self.drag_icon_surface);
        self.drag_icon_surface.damage_buffer(0, 0, s, s);
        self.drag_icon_surface.commit();
        self.current_drag_icon_buf = Some(buffer);
        true
    }

    fn begin_wayland_drag_out(
        &mut self,
        qh: &QueueHandle<Self>,
        offer_id: u64,
        entries: Vec<ClipboardFileEntry>,
    ) {
        if self.data_device_mgr.is_none() || self.data_device.is_none() {
            tracing::warn!(
                "Cannot start Wayland drag-out (offer_id={offer_id}): wl_data_device unavailable"
            );
            return;
        }
        let has_icon = self.prepare_drag_icon_surface();
        let (Some(ddm), Some(dev)) = (&self.data_device_mgr, &self.data_device) else {
            return;
        };
        let src = ddm.create_drag_and_drop_source(
            qh,
            ["text/uri-list", "x-special/gnome-copied-files"],
            DndAction::Copy,
        );
        let icon_ref = has_icon.then_some(&self.drag_icon_surface);
        src.start_drag(
            dev,
            self.window.wl_surface(),
            icon_ref,
            self.last_press_serial,
        );
        let _ = self.conn.flush();
        let file_count = entries.len();
        let total_bytes: u64 = entries.iter().map(|f| f.size).sum();
        let detail = if file_count == 1 {
            format!("{} ({}) — drop into slicer or app", entries[0].name, format_bytes(total_bytes))
        } else {
            format!("{file_count} files ({}) — drop into any app", format_bytes(total_bytes))
        };
        if let Some(tx) = &self.to_net {
            let _ = tx.send(WaylandToNet::PrefetchDragOutFiles {
                offer_id,
                files: entries.clone(),
            });
        }
        self.active_drag_out = Some(ActiveDragOut {
            source: src,
            offer_id,
            files: entries,
            dropped: false,
        });
        self.left_button_down = false;
        self.drag_out_started_for_press = true;
        self.staged_drag_out = None;
        self.send_ctrl(ClientMsg::DragOutCancel);
        self.show_toast("Dragging to Linux", &detail, [56, 152, 236, 255]);
        if self.is_live {
            self.draw_live(qh);
        }
        tracing::info!(
            "Wayland started in-focus wl_data_source drag-out (offer_id={offer_id}, files={file_count}, serial={})",
            self.last_press_serial
        );
    }

    fn set_pointer_lock(&mut self, want: bool, qh: &QueueHandle<Self>) {
        if want == self.pointer_lock_wanted {
            return;
        }
        self.pointer_lock_wanted = want;
        if want {
            if let (Some(pointer), Ok(_)) = (&self.pointer, self.constraints_state.bound_global()) {
                if let Ok(lock) = self.constraints_state.lock_pointer(
                    self.window.wl_surface(),
                    pointer,
                    None,
                    zwp_pointer_constraints_v1::Lifetime::Persistent,
                    qh,
                ) {
                    self.lock = Some(lock);
                }
            }
            self.rel_history.clear();
            self.rel_rem = (0.0, 0.0);
        } else {
            if let Some(lock) = self.lock.take() {
                lock.destroy();
            }
            self.locked_active = false;
        }
        self.apply_cursor();
        if !self.is_live {
            self.draw_offline();
        }
    }

    fn apply_cursor(&mut self) {
        let Some(pointer) = self.pointer.clone() else { return };
        if self.quick_menu_open {
            // Always show a visible crisp local arrow pointer over the clickable overlay.
            let s = CURSOR_TEST_SIZE;
            if let Ok((buffer, canvas)) =
                self.cursor_pool.create_buffer(s, s, s * 4, wl_shm::Format::Argb8888)
            {
                for (i, px) in canvas.chunks_exact_mut(4).enumerate() {
                    let x = (i as i32) % s;
                    let y = (i as i32) / s;
                    let inside = x <= y && x + y / 2 < 20 && y < 26;
                    let edge = inside && (x == 0 || x == y || y == 25 || x + y / 2 >= 19);
                    let argb: u32 = if edge {
                        0xff_00_00_00
                    } else if inside {
                        0xff_ff_ff_ff
                    } else {
                        0x00_00_00_00
                    };
                    px.copy_from_slice(&argb.to_le_bytes());
                }
                let _ = buffer.attach_to(&self.cursor_surface);
                self.cursor_surface.damage_buffer(0, 0, s, s);
                self.cursor_surface.commit();
                self.current_cursor_buf = Some(buffer);
                pointer.set_cursor(self.enter_serial, Some(&self.cursor_surface), 0, 0);
            }
            return;
        }
        if self.pointer_lock_wanted || (self.is_live && self.cursor_hidden) {
            pointer.set_cursor(self.enter_serial, None, 0, 0);
            return;
        }
        if self.is_live {
            if let Some(id) = self.active_cursor_id {
                if let Some(c) = self.cursor_cache.get(&id).cloned() {
                    let (w, h) = (c.width as i32, c.height as i32);
                    if let Ok((buffer, canvas)) =
                        self.cursor_pool.create_buffer(w, h, w * 4, wl_shm::Format::Argb8888)
                    {
                        let n = canvas.len().min(c.argb.len());
                        canvas[..n].copy_from_slice(&c.argb[..n]);
                        let _ = buffer.attach_to(&self.cursor_surface);
                        self.cursor_surface.damage_buffer(0, 0, w, h);
                        self.cursor_surface.commit();
                        self.current_cursor_buf = Some(buffer);
                        pointer.set_cursor(
                            self.enter_serial,
                            Some(&self.cursor_surface),
                            c.hotspot_x as i32,
                            c.hotspot_y as i32,
                        );
                    }
                }
            }
            return;
        }
        // Offline test cursor shapes (arrow / crosshair / I-beam).
        let s = CURSOR_TEST_SIZE;
        if let Ok((buffer, canvas)) =
            self.cursor_pool.create_buffer(s, s, s * 4, wl_shm::Format::Argb8888)
        {
            let shape = self.offline_cursor_shape % 3;
            for (i, px) in canvas.chunks_exact_mut(4).enumerate() {
                let x = (i as i32) % s;
                let y = (i as i32) / s;
                let on = match shape {
                    0 => x <= y && x + y / 2 < 20 && y < 26,
                    1 => (x == s / 2 || y == s / 2) && (x - s / 2).abs() + (y - s / 2).abs() > 3,
                    _ => {
                        (x == s / 2 && y > 3 && y < s - 4)
                            || ((y == 4 || y == s - 5) && (x - s / 2).abs() < 5)
                    }
                };
                let argb: u32 = if on { 0xff_ff_ff_ff } else { 0x00_00_00_00 };
                px.copy_from_slice(&argb.to_le_bytes());
            }
            let _ = buffer.attach_to(&self.cursor_surface);
            self.cursor_surface.damage_buffer(0, 0, s, s);
            self.cursor_surface.commit();
            self.current_cursor_buf = Some(buffer);
            let (hx, hy) = if shape == 0 { (0, 0) } else { (s / 2, s / 2) };
            pointer.set_cursor(self.enter_serial, Some(&self.cursor_surface), hx, hy);
        }
    }

    fn build_overlay_data(&self, color_path: &str) -> StatsOverlayData {
        let mouse_label = if self.pointer_lock_wanted {
            if self.locked_active {
                "Relative (LOCKED)"
            } else {
                "Relative (pending)"
            }
        } else {
            "Absolute"
        };
        let (presenter_label, present_mode_label) = match &self.vulkan {
            Some(vk) => ("Vulkan".to_string(), vk.present_mode_label().to_string()),
            None => (
                "wl_shm".to_string(),
                match self.presentation_mode {
                    PresentationMode::LowestLatency => "ASYNC",
                    PresentationMode::Smooth => "VSYNC",
                }
                .to_string(),
            ),
        };
        StatsOverlayData {
            path_label: if self.latest_stats.path_label.is_empty() {
                "CONNECTING".into()
            } else {
                self.latest_stats.path_label.clone()
            },
            is_direct: self.latest_stats.is_direct,
            presenter_label,
            present_mode_label,
            low_latency_mode: self.presentation_mode == PresentationMode::LowestLatency,
            color_path_label: color_path.into(),
            decoder_name: if self.latest_stats.decoder_name.is_empty() {
                "init".into()
            } else {
                self.latest_stats.decoder_name.clone()
            },
            codec_label: {
                let base = if self.latest_stats.codec_label.is_empty() {
                    "--"
                } else {
                    self.latest_stats.codec_label.as_str()
                };
                let hdr_tag = if self.stream_hdr {
                    " HDR10"
                } else if self.stream_bit_depth >= 10 {
                    " 10b"
                } else {
                    ""
                };
                format!("{base} {}Hz{hdr_tag}", self.stream_refresh_hz)
            },
            width: self.latest_stats.video_w,
            height: self.latest_stats.video_h,
            fps: self.latest_stats.fps,
            dec_p50_ms: self.latest_stats.dec_p50_ms,
            dec_p99_ms: self.latest_stats.dec_p99_ms,
            cap_ms: self.latest_stats.cap_ms,
            enc_ms: self.latest_stats.enc_ms,
            net_ms: self.latest_stats.net_ms,
            present_ms: self.present_ms_ema,
            bitrate_mbps: self.latest_stats.bitrate_mbps,
            target_bitrate_mbps: self.latest_stats.target_bitrate_mbps,
            crisp_text: self.crisp_text,
            rtt_ms: self.latest_stats.rtt_ms,
            fec_recovered: self.latest_stats.fec_recovered,
            fec_lost: self.latest_stats.fec_lost,
            audio_label: if self.latest_stats.audio_label.is_empty() {
                "Off".into()
            } else {
                self.latest_stats.audio_label.clone()
            },
            mouse_mode_label: mouse_label.into(),
            resize_frozen: self.resize_frozen,
        }
    }

    fn toggle_presentation_mode(&mut self, qh: &QueueHandle<Self>) {
        self.presentation_mode = match self.presentation_mode {
            PresentationMode::LowestLatency => PresentationMode::Smooth,
            PresentationMode::Smooth => PresentationMode::LowestLatency,
        };
        if let Some(tc) = &self.tearing_control {
            let hint = match self.presentation_mode {
                PresentationMode::LowestLatency => wp_tearing_control_v1::PresentationHint::Async,
                PresentationMode::Smooth => wp_tearing_control_v1::PresentationHint::Vsync,
            };
            tc.set_presentation_hint(hint);
        }
        if let Some(vk) = self.vulkan.as_mut() {
            if let Err(e) = vk.set_presentation_mode(self.presentation_mode) {
                tracing::warn!("Vulkan set_presentation_mode failed: {e:#}");
            }
        }
        let label = match self.presentation_mode {
            PresentationMode::LowestLatency => "Low Latency (Async)",
            PresentationMode::Smooth => "Smooth (VSync)",
        };
        self.show_toast("Presentation Mode", label, [56, 152, 236, 255]);
        tracing::info!("presentation_mode={:?}", self.presentation_mode);
        if self.is_live {
            self.draw_live(qh);
        }
    }

    fn show_toast(&mut self, title: &str, detail: &str, accent: [u8; 4]) {
        self.toast = Some((title.to_string(), detail.to_string(), accent, Instant::now()));
        self.overlay_dirty = true;
    }

    fn show_action_toast(&mut self, toast: ActiveActionToast) {
        self.action_toast = Some(toast);
        self.action_toast_hovered = None;
        self.overlay_dirty = true;
    }

    fn handle_action_toast_click(&mut self, action: ToastAction, qh: &QueueHandle<Self>) {
        let Some(mut at) = self.action_toast.take() else {
            return;
        };
        self.action_toast_hovered = None;
        self.overlay_dirty = true;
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
        if self.is_live {
            self.draw_live(qh);
        }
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
        let Some(tx) = self.to_net.clone() else {
            return;
        };
        let to_wl = self.to_wl_self.clone();
        let mut wake = self.wake_tx.try_clone().ok();
        let host_label = if self.base_host_name.is_empty() {
            "host".to_string()
        } else {
            self.base_host_name.clone()
        };
        std::thread::Builder::new()
            .name("reach-wl-file-picker".into())
            .spawn(move || {
                if let Some(paths) = rfd::FileDialog::new()
                    .set_title(&format!("Send Files to {host_label}"))
                    .pick_files()
                {
                    if !paths.is_empty() {
                        let count = paths.len();
                        let _ = tx.send(WaylandToNet::DropFiles(paths));
                        let _ = to_wl.send(NetToWayland::Toast(
                            "Sending Files".into(),
                            format!("{count} file(s) queued to {host_label}"),
                            [56, 152, 236, 255],
                        ));
                        if let Some(w) = wake.as_mut() {
                            let _ = w.write_all(&[1]);
                        }
                    }
                }
            })
            .ok();
    }

    fn show_corner_pill_pref(&self) -> bool {
        self.shared
            .lock()
            .ok()
            .map(|g| g.ui_prefs.show_viewer_corner_pill)
            .unwrap_or(false)
    }

    fn sync_mic_atomics(&self) {
        let armed = self.host_allow_mic_gamepads && self.mic_enabled.load(Ordering::Relaxed);
        let tx = armed && (!self.mic_ptt_mode || self.ptt_held);
        self.mic_transmitting.store(tx, Ordering::Release);
    }

    fn set_quick_menu_open(&mut self, open: bool, qh: &QueueHandle<Self>) {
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
            self.was_locked_before_menu = self.pointer_lock_wanted;
            self.left_button_down = false;
            self.set_pointer_lock(false, qh);
            if self.is_live {
                self.send_ctrl(ClientMsg::ReleaseAll);
                self.send_ctrl(ClientMsg::ListCaptureSources);
            }
        } else if self.was_locked_before_menu && self.policy != MouseModePolicy::ForceAbsolute {
            self.set_pointer_lock(true, qh);
        }
        self.apply_cursor();
        self.overlay_dirty = true;
        if self.is_live {
            self.draw_live(qh);
        }
    }

    fn handle_quick_menu_action(&mut self, action: QuickMenuAction, qh: &QueueHandle<Self>) {
        match action {
            QuickMenuAction::Close => self.set_quick_menu_open(false, qh),
            QuickMenuAction::SetTargetFps(fps) => {
                self.target_fps_override = fps;
                let eff = self.effective_refresh_mhz();
                self.send_ctrl(ClientMsg::SetVideoColorPrefs {
                    target_refresh_mhz: eff,
                    hdr_p010_supported: true,
                    hdr_enabled: self.hdr_enabled,
                });
                self.overlay_dirty = true;
                self.draw_live(qh);
            }
            QuickMenuAction::SetVideoCodec(code) => {
                let next = match code {
                    1 => CodecPref::Av1,
                    2 => CodecPref::Hevc,
                    3 => CodecPref::H264,
                    _ => CodecPref::Auto,
                };
                self.codec_pref = next;
                self.send_ctrl(ClientMsg::SetVideoCodec {
                    codec: next.forced(),
                });
                if self.is_live && !self.host_endpoint_id.is_empty() {
                    if let Ok(mut store) = SavedHostStore::load(crate::identity::saved_hosts_path()) {
                        if let Some(h) = store.get(&self.host_endpoint_id) {
                            let mut s = h.settings.clone();
                            s.codec = next;
                            let _ = store.update_settings(&self.host_endpoint_id, s);
                            if let Ok(mut g) = self.shared.lock() {
                                g.saved_hosts = store.hosts().to_vec();
                            }
                        }
                    }
                }
                self.show_toast(
                    "Video Codec",
                    &format!("Switching live to {}", next.label()),
                    [96, 165, 250, 255],
                );
                self.overlay_dirty = true;
                self.draw_live(qh);
            }
            QuickMenuAction::ToggleCrispText => {
                self.crisp_text = !self.crisp_text;
                if let Some(vk) = self.vulkan.as_mut() {
                    vk.set_crisp_text(self.crisp_text);
                }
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
                self.overlay_dirty = true;
                self.draw_live(qh);
            }
            QuickMenuAction::SetLowLatency(low) => {
                let want = if low {
                    PresentationMode::LowestLatency
                } else {
                    PresentationMode::Smooth
                };
                if self.presentation_mode != want {
                    self.toggle_presentation_mode(qh);
                }
            }
            QuickMenuAction::ToggleAudio => {
                let next = !self.audio_muted.load(Ordering::Relaxed);
                self.audio_muted.store(next, Ordering::Release);
                self.overlay_dirty = true;
                self.draw_live(qh);
            }
            QuickMenuAction::ToggleMic => {
                let next = !self.mic_enabled.load(Ordering::Relaxed);
                self.mic_enabled.store(next, Ordering::Release);
                if !next {
                    self.ptt_held = false;
                }
                self.sync_mic_atomics();
                self.send_ctrl(ClientMsg::MicEnable {
                    enabled: next,
                    sample_rate: reach_media::audio::MIC_SAMPLE_RATE,
                    channels: 1,
                });
                self.overlay_dirty = true;
                self.draw_live(qh);
            }
            QuickMenuAction::ToggleMicMode => {
                self.mic_ptt_mode = !self.mic_ptt_mode;
                self.ptt_held = false;
                if self.mic_ptt_mode && !self.mic_enabled.load(Ordering::Relaxed) {
                    self.mic_enabled.store(true, Ordering::Release);
                    self.send_ctrl(ClientMsg::MicEnable {
                        enabled: true,
                        sample_rate: reach_media::audio::MIC_SAMPLE_RATE,
                        channels: 1,
                    });
                }
                self.sync_mic_atomics();
                if let Ok(mut g) = self.shared.lock() {
                    g.ui_prefs.mic_push_to_talk = self.mic_ptt_mode;
                    g.ui_prefs.save(&crate::identity::ui_prefs_path());
                }
                self.overlay_dirty = true;
                self.draw_live(qh);
            }
            QuickMenuAction::CyclePttKey => {
                self.ptt_hotkey = self.ptt_hotkey.next();
                self.ptt_held = false;
                self.sync_mic_atomics();
                if let Ok(mut g) = self.shared.lock() {
                    g.ui_prefs.ptt_hotkey = self.ptt_hotkey.id().to_string();
                    g.ui_prefs.save(&crate::identity::ui_prefs_path());
                }
                self.overlay_dirty = true;
                self.draw_live(qh);
            }
            QuickMenuAction::RequestRestartHost => {
                if self.is_live && self.host_allow_input {
                    let confirmed = self
                        .restart_confirm_until
                        .is_some_and(|u| Instant::now() < u);
                    if confirmed {
                        self.restart_confirm_until = None;
                        self.send_ctrl(ClientMsg::RestartHostPc);
                        self.set_quick_menu_open(false, qh);
                        self.show_toast(
                            "Restart Host PC",
                            "Restart requested — auto-reconnect armed (90s)",
                            [251, 191, 36, 255],
                        );
                        self.draw_live(qh);
                    } else {
                        self.restart_confirm_until = Some(Instant::now() + Duration::from_secs(4));
                        self.overlay_dirty = true;
                        self.draw_live(qh);
                    }
                }
            }
            QuickMenuAction::ToggleHud => {
                self.overlay_enabled = !self.overlay_enabled;
                self.overlay_dirty = true;
                self.draw_live(qh);
            }
            QuickMenuAction::ToggleForwardKeys => {
                self.forward_super = !self.forward_super;
                self.overlay_dirty = true;
                self.draw_live(qh);
            }
            QuickMenuAction::SetMousePolicy(pol) => {
                self.policy = match pol {
                    1 => MouseModePolicy::ForceAbsolute,
                    2 => MouseModePolicy::ForceRelative,
                    _ => MouseModePolicy::Auto,
                };
                self.was_locked_before_menu = matches!(self.policy, MouseModePolicy::ForceRelative);
                self.send_ctrl(ClientMsg::SetMouseModePolicy(self.policy));
                self.overlay_dirty = true;
                self.draw_live(qh);
            }
            QuickMenuAction::UnlockMouse => {
                self.policy = MouseModePolicy::Auto;
                self.was_locked_before_menu = false;
                self.set_pointer_lock(false, qh);
                self.send_ctrl(ClientMsg::SetMouseModePolicy(self.policy));
                self.set_quick_menu_open(false, qh);
                self.show_toast("Cursor", "Unlocked to Hyprland", [56, 200, 140, 255]);
                self.draw_live(qh);
            }
            QuickMenuAction::ToggleLiveResize => {
                self.live_resize = !self.live_resize;
                self.send_ctrl(ClientMsg::SetStreamPrefs {
                    max_bitrate_mbps: self.max_bitrate_mbps,
                    live_resize: self.live_resize,
                });
                self.persist_live_resize_pref(self.live_resize);
                if self.live_resize {
                    self.send_force_resize();
                }
                self.show_toast(
                    "Display Fit",
                    if self.live_resize {
                        "Auto-resize to tile: ON"
                    } else {
                        "Auto-resize to tile: OFF (Fixed)"
                    },
                    [56, 152, 236, 255],
                );
                self.overlay_dirty = true;
                self.draw_live(qh);
            }
            QuickMenuAction::ForceResize => {
                self.send_force_resize();
                self.set_quick_menu_open(false, qh);
                self.show_toast("Display", "Requested window resize sync", [56, 152, 236, 255]);
                self.draw_live(qh);
            }
            QuickMenuAction::RefreshSources => {
                self.send_ctrl(ClientMsg::ListCaptureSources);
                self.overlay_dirty = true;
                self.draw_live(qh);
            }
            QuickMenuAction::SelectMonitor(idx) => {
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
                    self.send_ctrl(ClientMsg::SelectCaptureTarget(CaptureTarget::Monitor(m.id)));
                    self.overlay_dirty = true;
                    self.draw_live(qh);
                }
            }
            QuickMenuAction::SelectWindow(idx) => {
                if let Some(w) = self.remote_windows.get(idx).cloned() {
                    self.active_window_hwnd = Some(w.hwnd);
                    self.active_monitor_id.clear();
                    self.remote_active_label = format!("App: {}", w.title);
                    if !self.base_host_name.is_empty() && !w.title.is_empty() {
                        self.window.set_title(&format!("{} — {}", w.title, self.base_host_name));
                    }
                    self.send_ctrl(ClientMsg::SelectCaptureTarget(CaptureTarget::Window(w.hwnd)));
                    if self.live_resize {
                        self.send_force_resize();
                    }
                    self.overlay_dirty = true;
                    self.draw_live(qh);
                }
            }
            QuickMenuAction::SendFile => {
                self.set_quick_menu_open(false, qh);
                self.open_file_picker_and_send();
                self.draw_live(qh);
            }
            QuickMenuAction::OpenInbox => {
                self.set_quick_menu_open(false, qh);
                if let Some(mgr) = self.shared.lock().ok().and_then(|g| g.file_mgr.clone()) {
                    reach_files::open_folder(&mgr.inbox_dir());
                }
                self.draw_live(qh);
            }
            QuickMenuAction::OpenCopiedUrl => {
                self.set_quick_menu_open(false, qh);
                if let Some(url) = self.latest_copied_url.clone() {
                    if !reach_files::open_url_in_browser(&url) {
                        self.show_toast("Link Handoff", "Rejected or could not open URL", [251, 191, 36, 255]);
                    } else {
                        self.show_toast("Opened in Browser", &url, [56, 200, 140, 255]);
                    }
                }
                self.draw_live(qh);
            }
            QuickMenuAction::Disconnect => {
                self.exit = true;
            }
        }
    }

    fn build_quick_menu_data(&self) -> QuickMenuOverlayData {
        let active_monitor_idx = self
            .remote_monitors
            .iter()
            .position(|m| !self.active_monitor_id.is_empty() && m.id == self.active_monitor_id);
        let active_window_idx = self
            .active_window_hwnd
            .and_then(|h| self.remote_windows.iter().position(|w| w.hwnd == h));
        let active_target_label = self
            .remote_monitors
            .iter()
            .find(|m| m.id == self.active_monitor_id)
            .map(|m| m.name.clone())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                (!self.remote_active_label.is_empty()).then(|| self.remote_active_label.clone())
            })
            .unwrap_or_else(|| "Primary / Virtual".into());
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
        let mouse_policy = match self.policy {
            MouseModePolicy::Auto => 0,
            MouseModePolicy::ForceAbsolute => 1,
            MouseModePolicy::ForceRelative => 2,
        };
        QuickMenuOverlayData {
            host_name: if self.base_host_name.is_empty() {
                "Reach Host".into()
            } else {
                self.base_host_name.clone()
            },
            path_label: if self.latest_stats.path_label.is_empty() {
                "CONNECTED".into()
            } else {
                self.latest_stats.path_label.clone()
            },
            is_direct: self.latest_stats.is_direct,
            rtt_ms: self.latest_stats.rtt_ms,
            target_fps: self.target_fps_override,
            stream_fps: self.latest_stats.fps as u32,
            low_latency_mode: self.presentation_mode == PresentationMode::LowestLatency,
            crisp_text: self.crisp_text,
            codec_pref: match self.codec_pref {
                CodecPref::Auto => 0,
                CodecPref::Av1 => 1,
                CodecPref::Hevc => 2,
                CodecPref::H264 => 3,
            },
            codec_supported: self.codec_supported,
            live_resize: self.live_resize,
            audio_muted: self.audio_muted.load(Ordering::Relaxed),
            mic_supported: self.host_allow_mic_gamepads,
            mic_enabled: self.mic_enabled.load(Ordering::Relaxed),
            mic_ptt_mode: self.mic_ptt_mode,
            ptt_key_label: self.ptt_hotkey.short_label().to_string(),
            mic_transmitting: self.mic_transmitting.load(Ordering::Relaxed),
            mic_level: self.mic_level_permille.load(Ordering::Relaxed) as f32 / 1000.0,
            stats_enabled: self.overlay_enabled,
            forward_keys: self.forward_super,
            mouse_policy,
            mouse_locked: self.locked_active || self.was_locked_before_menu,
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
            active_target_label,
            inbox_label,
            active_transfers,
            has_copied_url: self.latest_copied_url.is_some(),
            restart_confirm_armed: self
                .restart_confirm_until
                .is_some_and(|u| Instant::now() < u),
            is_local_loopback: !self.is_live,
            view_only: !self.host_allow_input,
            hovered: self.quick_menu_hovered,
        }
    }

    fn draw_live(&mut self, _qh: &QueueHandle<Self>) {
        if !self.configured {
            return;
        }
        if self.latest_frame.is_none() {
            let overlay_surf = if let Some((attempt, rem, detail)) = &self.reconnecting {
                let host_lbl = if self.base_host_name.is_empty() {
                    "Host"
                } else {
                    &self.base_host_name
                };
                render_reconnecting_overlay(host_lbl, *attempt, *rem, detail)
            } else {
                render_connecting_overlay(&self.base_host_name, &self.connect_status_detail)
            };
            let ov_dirty = self.overlay_dirty || self.overlay_surface.is_none();
            if ov_dirty {
                self.overlay_surface = Some(overlay_surf);
                self.overlay_dirty = false;
            }
            let (surf_w, surf_h) = self.surface_pixels();
            if let Some(vp) = &self.viewport {
                vp.set_destination(self.logical.0 as i32, self.logical.1 as i32);
                let _ = self.conn.flush();
            }
            if let Some(vk) = self.vulkan.as_mut() {
                let allow_sc_resize = self.viewport.is_none()
                    || self
                        .last_size_change
                        .is_none_or(|t| t.elapsed() >= Duration::from_millis(55));
                if let Err(e) = vk.present_blank_overlay(
                    surf_w,
                    surf_h,
                    allow_sc_resize,
                    self.overlay_surface.as_ref(),
                    ov_dirty,
                ) {
                    tracing::error!("Vulkan connecting present failed, dropping to wl_shm: {e:#}");
                    self.vulkan = None;
                } else {
                    return;
                }
            }
            let (w, h) = (surf_w.max(2), surf_h.max(2));
            let stride = w as i32 * 4;
            if let Ok((buffer, canvas)) =
                self.pool.create_buffer(w as i32, h as i32, stride, wl_shm::Format::Xrgb8888)
            {
                for px in canvas.chunks_exact_mut(4) {
                    px.copy_from_slice(&[13, 10, 10, 255]);
                }
                if let Some(ov) = self.overlay_surface.as_ref() {
                    blend_overlay_into_bgra(canvas, w, h, ov);
                }
                let surface = self.window.wl_surface();
                if let Some(vp) = &self.viewport {
                    vp.set_destination(self.logical.0 as i32, self.logical.1 as i32);
                }
                let _ = buffer.attach_to(surface);
                surface.damage_buffer(0, 0, w as i32, h as i32);
                surface.commit();
                self.current_buffer = Some(buffer);
            }
            return;
        }
        let Some(frame) = self.latest_frame.as_ref() else {
            return;
        };

        if self.vulkan.is_some() {
            let dims = (frame.width().max(2), frame.height().max(2));
            let want_ring = !self.ext_ring_failed
                && matches!(frame, DecodedFrame::Nv12(_))
                && self.last_ext_ring_dims != Some(dims)
                && self
                    .vulkan
                    .as_ref()
                    .map(|v| v.supports_external_memory())
                    .unwrap_or(false);
            if want_ring {
                self.last_ext_ring_dims = Some(dims);
                let alloc_res = self
                    .vulkan
                    .as_mut()
                    .expect("vk")
                    .allocate_external_nv12_ring(dims.0, dims.1);
                match alloc_res {
                    Ok(Some(alloc)) => {
                        if let Some(tx) = &self.to_net {
                            if let Err(mpsc::SendError(WaylandToNet::OfferExternalNv12 {
                                slots,
                                ..
                            })) = tx.send(WaylandToNet::OfferExternalNv12 {
                                generation: alloc.generation,
                                slots: alloc.slots,
                                free_slot_rx: alloc.free_rx,
                            }) {
                                close_external_slot_fds(slots);
                            }
                        } else {
                            close_external_slot_fds(alloc.slots);
                        }
                    }
                    Ok(None) => self.ext_ring_failed = true,
                    Err(e) => {
                        tracing::warn!("external NV12 ring allocation failed: {e:#}");
                        self.ext_ring_failed = true;
                    }
                }
            }

            let color_path = match frame {
                DecodedFrame::GpuNv12(_) => "NV12 Zero-Copy",
                DecodedFrame::Nv12(_) => "NV12 GPU",
                DecodedFrame::P010(p) => {
                    if p.is_hdr_pq || self.stream_hdr {
                        "P010 HDR10->SDR"
                    } else {
                        "P010 10-bit"
                    }
                }
                DecodedFrame::Bgra(_) => "BGRA GPU",
            };
            let show_pill = self.show_corner_pill_pref();
            if show_pill != self.last_corner_pill_pref {
                self.last_corner_pill_pref = show_pill;
                self.corner_pill_hovered = false;
                self.overlay_dirty = true;
            }
            let want_overlay = self.reconnecting.is_some()
                || self.quick_menu_open
                || self.drag_hover_files.is_some()
                || self.overlay_enabled
                || self.action_toast.is_some()
                || self.active_transfer_pill.is_some()
                || self.toast.is_some()
                || !self.host_allow_input
                || show_pill;
            let mut ov_dirty = self.overlay_dirty;
            if want_overlay && (self.overlay_dirty || self.overlay_surface.is_none()) {
                let surface = if let Some((attempt, rem, detail)) = &self.reconnecting {
                    let host_lbl = if self.base_host_name.is_empty() {
                        "Host"
                    } else {
                        &self.base_host_name
                    };
                    render_reconnecting_overlay(host_lbl, *attempt, *rem, detail)
                } else if self.quick_menu_open {
                    let qdata = self.build_quick_menu_data();
                    let (surf, layout) = render_clickable_quick_menu(&qdata);
                    self.quick_menu_layout = layout;
                    surf
                } else if let Some(count) = self.drag_hover_files {
                    self.last_drag_accepted_drawn = self.drag_in_accepted;
                    let host_lbl = if self.base_host_name.is_empty() {
                        "Host"
                    } else {
                        &self.base_host_name
                    };
                    render_drop_zone_overlay(host_lbl, count, self.drag_in_accepted)
                } else if self.overlay_enabled {
                    let data = self.build_overlay_data(color_path);
                    render_stats_overlay(&data)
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
                self.overlay_surface = Some(surface);
                self.overlay_dirty = false;
                ov_dirty = true;
            } else {
                self.overlay_dirty = false;
            }
            let ov_ref = if want_overlay {
                self.overlay_surface.as_ref()
            } else {
                None
            };

            let (surf_w, surf_h) = self.surface_pixels();
            let (fw, fh) = (frame.width(), frame.height());
            if fw > 0 && fh > 0 {
                self.last_frame_dims = (fw, fh);
            }
            if let Some(vp) = &self.viewport {
                vp.set_destination(self.logical.0 as i32, self.logical.1 as i32);
                let _ = self.conn.flush();
            }
            let allow_sc_resize = self.viewport.is_none()
                || self
                    .last_size_change
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(55));
            let t_prs0 = Instant::now();
            self.vulkan
                .as_mut()
                .expect("vk")
                .set_drop_zone_highlight(self.drag_hover_files.map(|_| self.drag_in_accepted));
            let present_res = self.vulkan.as_mut().expect("vk").present_frame(
                frame,
                self.stream_declared_dims,
                surf_w,
                surf_h,
                allow_sc_resize,
                true,
                ov_ref,
                ov_dirty,
            );
            match present_res {
                Ok(()) => {
                    let ms = t_prs0.elapsed().as_secs_f64() * 1e3;
                    self.present_ms_ema = if self.present_ms_ema <= 0.0 {
                        ms
                    } else {
                        0.2 * ms + 0.8 * self.present_ms_ema
                    };
                    return;
                }
                Err(e) => {
                    tracing::error!("Vulkan present failed, dropping to wl_shm fallback: {e:#}");
                    self.vulkan = None;
                }
            }
        }

        // Software wl_shm fallback (only used if Vulkan is unavailable or failed).
        let converted;
        let frame = match frame {
            DecodedFrame::Bgra(b) => b,
            DecodedFrame::Nv12(nv) => match nv.to_bgra() {
                Ok(b) => {
                    converted = b;
                    &converted
                }
                Err(e) => {
                    tracing::warn!("wl_shm NV12->BGRA conversion failed: {e:#}");
                    return;
                }
            },
            DecodedFrame::P010(p) => match reach_media::p010_to_bgra(
                &p.y,
                p.y_stride,
                &p.uv,
                p.uv_stride,
                p.width,
                p.height,
                p.is_hdr_pq || self.stream_hdr,
            ) {
                Ok(b) => {
                    converted = b;
                    &converted
                }
                Err(e) => {
                    tracing::warn!("wl_shm P010->BGRA conversion failed: {e:#}");
                    return;
                }
            },
            DecodedFrame::GpuNv12(_) => return,
        };
        let (fw, fh) = (frame.width.max(2), frame.height.max(2));
        self.last_frame_dims = (fw, fh);
        let (w, h) = compute_content_crop_and_dims(
            fw,
            fh,
            self.stream_declared_dims.0,
            self.stream_declared_dims.1,
        )
        .0;
        let show_pill = self.show_corner_pill_pref();
        let want_overlay = self.reconnecting.is_some()
            || self.quick_menu_open
            || self.drag_hover_files.is_some()
            || self.overlay_enabled
            || self.action_toast.is_some()
            || self.active_transfer_pill.is_some()
            || self.toast.is_some()
            || !self.host_allow_input
            || show_pill;
        if want_overlay && (self.overlay_dirty || self.overlay_surface.is_none()) {
            let surface = if let Some((attempt, rem, detail)) = &self.reconnecting {
                let host_lbl = if self.base_host_name.is_empty() {
                    "Host"
                } else {
                    &self.base_host_name
                };
                render_reconnecting_overlay(host_lbl, *attempt, *rem, detail)
            } else if self.quick_menu_open {
                let qdata = self.build_quick_menu_data();
                let (surf, layout) = render_clickable_quick_menu(&qdata);
                self.quick_menu_layout = layout;
                surf
            } else if let Some(count) = self.drag_hover_files {
                self.last_drag_accepted_drawn = self.drag_in_accepted;
                let host_lbl = if self.base_host_name.is_empty() {
                    "Host"
                } else {
                    &self.base_host_name
                };
                render_drop_zone_overlay(host_lbl, count, self.drag_in_accepted)
            } else if self.overlay_enabled {
                let data = self.build_overlay_data("wl_shm");
                render_stats_overlay(&data)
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
            } else {
                render_corner_pill_overlay(self.corner_pill_hovered)
            };
            self.overlay_surface = Some(surface);
            self.overlay_dirty = false;
        }
        let stride = w as i32 * 4;
        let Ok((buffer, canvas)) =
            self.pool.create_buffer(w as i32, h as i32, stride, wl_shm::Format::Xrgb8888)
        else {
            return;
        };
        let src_row_bytes = frame.stride.max(w as usize * 4);
        let dst_row_bytes = w as usize * 4;
        for row in 0..h as usize {
            let src_start = row * src_row_bytes;
            let dst_start = row * dst_row_bytes;
            if src_start + dst_row_bytes <= frame.data.len()
                && dst_start + dst_row_bytes <= canvas.len()
            {
                canvas[dst_start..dst_start + dst_row_bytes]
                    .copy_from_slice(&frame.data[src_start..src_start + dst_row_bytes]);
            }
        }
        if self.drag_hover_files.is_some() {
            draw_drop_zone_border_bgra(canvas, w, h, self.drag_in_accepted);
        }
        if want_overlay {
            if let Some(ov) = self.overlay_surface.as_ref() {
                blend_overlay_into_bgra(canvas, w, h, ov);
            }
        }
        let surface = self.window.wl_surface();
        if let Some(vp) = &self.viewport {
            vp.set_destination(self.logical.0 as i32, self.logical.1 as i32);
        }
        let _ = buffer.attach_to(surface);
        surface.damage_buffer(0, 0, w as i32, h as i32);
        surface.commit();
        self.current_buffer = Some(buffer);
    }

    fn draw_offline(&mut self) {
        if !self.configured {
            return;
        }
        let (w, h) = if self.viewport.is_some() { self.surface_pixels() } else { self.logical };
        let (w, h) = (w.max(2), h.max(2));
        let Ok((buffer, canvas)) =
            self.pool.create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Xrgb8888)
        else {
            return;
        };
        let tint: u32 = if self.pointer_lock_wanted { 0x00_35_12_12 } else { 0x00_12_22_38 };
        for (i, px) in canvas.chunks_exact_mut(4).enumerate() {
            let x = (i as u32) % w;
            let y = (i as u32) / w;
            let c = if ((x / 32) + (y / 32)) % 2 == 0 { 0x00_38_38_38 } else { 0x00_58_58_58 };
            px.copy_from_slice(&(c + tint).to_le_bytes());
        }
        let surface = self.window.wl_surface();
        if let Some(vp) = &self.viewport {
            vp.set_destination(self.logical.0 as i32, self.logical.1 as i32);
        }
        let _ = buffer.attach_to(surface);
        surface.damage_buffer(0, 0, w as i32, h as i32);
        surface.commit();
        self.current_buffer = Some(buffer);
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, f: i32) {
        if self._fractional.is_none() {
            self.scale120 = (f.max(1) as u32) * 120;
            self.last_size_change = Some(Instant::now());
        }
    }
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, output: &wl_output::WlOutput) {
        self.refresh_from_output(output);
    }
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: wl_output::WlOutput) {
        self.refresh_from_output(&output);
    }
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: wl_output::WlOutput) {
        self.refresh_from_output(&output);
    }
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl WindowHandler for App {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.exit = true;
    }
    fn configure(&mut self, _: &Connection, _qh: &QueueHandle<Self>, _: &Window, c: WindowConfigure, _: u32) {
        let w = c.new_size.0.map(|v| v.get()).unwrap_or(self.logical.0);
        let h = c.new_size.1.map(|v| v.get()).unwrap_or(self.logical.1);
        let was_resizing = self.window_resizing;
        self.window_resizing = c.is_resizing();
        let changed = (w, h) != self.logical || !self.configured;
        self.logical = (w, h);
        self.configured = true;
        if changed || (was_resizing && !self.window_resizing) {
            self.last_size_change = Some(Instant::now());
            tracing::info!(
                "Wayland configure: logical={}x{} -> surface={}x{} remote={}x{} (scale {:.2}, resizing={})",
                w,
                h,
                self.surface_pixels().0,
                self.surface_pixels().1,
                self.remote_desktop_size().0,
                self.remote_desktop_size().1,
                self.scale120 as f64 / 120.0,
                self.window_resizing
            );
        }
        if self.is_live {
            self.surface_dirty = true;
        } else {
            self.draw_offline();
        }
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if self.data_device.is_none() {
            if let Some(ddm) = &self.data_device_mgr {
                self.data_device = Some(ddm.get_data_device(qh, &seat));
            }
        }
    }
    fn new_capability(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat, cap: Capability) {
        if self.data_device.is_none() {
            if let Some(ddm) = &self.data_device_mgr {
                self.data_device = Some(ddm.get_data_device(qh, &seat));
            }
        }
        if cap == Capability::Pointer && self.pointer.is_none() {
            let pointer = self.seat_state.get_pointer(qh, &seat).expect("pointer");
            self.relative = self.relative_state.get_relative_pointer(&pointer, qh).ok();
            self.pointer = Some(pointer);
        }
        if cap == Capability::Keyboard && self.keyboard.is_none() {
            self.keyboard = Some(seat.get_keyboard(qh, ()));
        }
    }
    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, cap: Capability) {
        if cap == Capability::Pointer {
            if let Some(p) = self.pointer.take() {
                p.release();
            }
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl DataDeviceHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        data_device: &WlDataDevice,
        x: f64,
        y: f64,
        _: &wl_surface::WlSurface,
    ) {
        if !self.is_live {
            return;
        }
        let Some(offer) = data_device.data::<DataDeviceData>().and_then(|d| d.drag_offer()) else {
            return;
        };
        let has_uri_list = offer.with_mime_types(|m| m.iter().any(|t| t == "text/uri-list"));
        if !has_uri_list {
            offer.accept_mime_type(offer.serial, None);
            return;
        }
        offer.set_actions(DndAction::Copy, DndAction::Copy);
        offer.accept_mime_type(offer.serial, Some("text/uri-list".into()));
        let (x_norm, y_norm) = self.norm_from_surface(x, y);
        self.drag_in_offer_active = true;
        self.drag_in_active = false;
        self.drag_in_last_norm = (x_norm, y_norm);
        self.drag_hover_files = Some(1);
        self.last_drag_accepted_drawn = self.drag_in_accepted;
        self.overlay_dirty = true;
        self.surface_dirty = true;

        // Preemptively inspect text/uri-list on enter so we can drive remote OLE DoDragDrop on host.
        if let Ok(mut pipe) = offer.receive("text/uri-list".into()) {
            let shared_c = self.shared.clone();
            let tx = self.to_wl_self.clone();
            let mut wake = self.wake_tx.try_clone().ok();
            std::thread::Builder::new()
                .name("reach-wl-dragin-prep".into())
                .spawn(move || {
                    let mut raw = String::new();
                    let _ = pipe.read_to_string(&mut raw);
                    let paths: Vec<std::path::PathBuf> =
                        parse_uri_list(&raw).into_iter().filter(|p| p.is_file()).collect();
                    if paths.is_empty() {
                        return;
                    }
                    let mgr_opt = shared_c.lock().ok().and_then(|g| g.file_mgr.clone());
                    if let Some(mgr) = mgr_opt {
                        if let Some((offer_id, entries)) = mgr.clipboard().register_local_file_offer(&paths) {
                            let files = entries
                                .into_iter()
                                .map(|e| DragFileMeta {
                                    id: e.id,
                                    name: e.name,
                                    size: e.size,
                                    modified_unix: e.modified_unix,
                                })
                                .collect();
                            let _ = tx.send(NetToWayland::DragInPrepared {
                                offer_id,
                                files,
                                x_norm,
                                y_norm,
                            });
                            if let Some(w) = wake.as_mut() {
                                let _ = w.write_all(&[1]);
                            }
                        }
                    }
                })
                .ok();
        }
    }

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {
        self.drag_in_offer_active = false;
        if self.drag_hover_files.take().is_some() {
            self.overlay_dirty = true;
            self.surface_dirty = true;
        }
        if self.drag_in_active {
            self.drag_in_active = false;
            self.send_ctrl(ClientMsg::DragInLeave);
        }
    }

    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        data_device: &WlDataDevice,
        x: f64,
        y: f64,
    ) {
        if !self.is_live {
            return;
        }
        let (x_norm, y_norm) = self.norm_from_surface(x, y);
        self.drag_in_last_norm = (x_norm, y_norm);
        if self.drag_in_active && self.drag_in_last_move.elapsed() >= Duration::from_millis(12) {
            self.drag_in_last_move = Instant::now();
            self.send_ctrl(ClientMsg::DragInMove { x_norm, y_norm });
        }
        if let Some(offer) = data_device.data::<DataDeviceData>().and_then(|d| d.drag_offer()) {
            let has_uri_list = offer.with_mime_types(|m| m.iter().any(|t| t == "text/uri-list"));
            if has_uri_list {
                offer.set_actions(DndAction::Copy, DndAction::Copy);
                offer.accept_mime_type(offer.serial, Some("text/uri-list".into()));
            }
        }
    }

    fn selection(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}

    fn drop_performed(&mut self, _: &Connection, _: &QueueHandle<Self>, data_device: &WlDataDevice) {
        if !self.is_live {
            return;
        }
        self.drag_in_offer_active = false;
        if self.drag_hover_files.take().is_some() {
            self.overlay_dirty = true;
            self.surface_dirty = true;
        }
        let Some(offer) = data_device.data::<DataDeviceData>().and_then(|d| d.drag_offer()) else {
            return;
        };
        if self.drag_in_active {
            self.drag_in_active = false;
            let (x_norm, y_norm) = self.drag_in_last_norm;
            self.send_ctrl(ClientMsg::DragInDrop { x_norm, y_norm });
            offer.finish();
            offer.destroy();
            return;
        }

        // Fallback to post-drop WindowDrop if source app refused pre-drop uri-list inspection.
        let Ok(mut pipe) = offer.receive("text/uri-list".into()) else {
            offer.finish();
            offer.destroy();
            return;
        };
        if let Some(old) = self.pending_drop_offer.replace(offer) {
            old.finish();
            old.destroy();
        }
        let tx = self.to_wl_self.clone();
        let mut wake = self.wake_tx.try_clone().ok();
        std::thread::Builder::new()
            .name("reach-wl-drop-read".into())
            .spawn(move || {
                let mut raw = String::new();
                let _ = pipe.read_to_string(&mut raw);
                let paths: Vec<std::path::PathBuf> =
                    parse_uri_list(&raw).into_iter().filter(|p| p.is_file()).collect();
                let _ = tx.send(NetToWayland::DropFilesParsed(paths));
                if let Some(w) = wake.as_mut() {
                    let _ = w.write_all(&[1]);
                }
            })
            .ok();
    }
}

impl DataOfferHandler for App {
    fn source_actions(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }

    fn selected_action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }
}

impl DataSourceHandler for App {
    fn accept_mime(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource, mime: Option<String>) {
        tracing::debug!("Wayland drag-out target accepted mime={mime:?}");
    }

    fn send_request(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        source: &WlDataSource,
        mime: String,
        pipe: WritePipe,
    ) {
        if let Some(active) = &self.active_drag_out {
            if active.source.inner() == source {
                tracing::info!(
                    "Wayland drag-out send_request: offer_id={} mime={mime}",
                    active.offer_id
                );
                if let Some(tx) = &self.to_net {
                    let _ = tx.send(WaylandToNet::PullDragOutFiles {
                        offer_id: active.offer_id,
                        files: active.files.clone(),
                        mime_type: mime,
                        pipe,
                    });
                }
            }
        }
    }

    fn cancelled(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        if self
            .active_drag_out
            .as_ref()
            .is_some_and(|a| a.source.inner() == source)
        {
            tracing::info!("Wayland drag-out cancelled");
            self.active_drag_out = None;
            self.drag_icon_surface.attach(None, 0, 0);
            self.drag_icon_surface.commit();
            self.current_drag_icon_buf = None;
            self.send_ctrl(ClientMsg::DragOutCancel);
        }
    }

    fn dnd_dropped(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        if let Some(active) = &mut self.active_drag_out {
            if active.source.inner() == source {
                active.dropped = true;
                tracing::info!("Wayland drag-out dropped (offer_id={})", active.offer_id);
            }
        }
    }

    fn dnd_finished(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        if self
            .active_drag_out
            .as_ref()
            .is_some_and(|a| a.source.inner() == source)
        {
            tracing::info!("Wayland drag-out finished");
            self.active_drag_out = None;
            self.drag_icon_surface.attach(None, 0, 0);
            self.drag_icon_surface.commit();
            self.current_drag_icon_buf = None;
            self.send_ctrl(ClientMsg::DragOutCancel);
        }
    }

    fn action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource, action: DndAction) {
        tracing::debug!("Wayland drag-out negotiated action={action:?}");
    }
}

impl PointerHandler for App {
    fn pointer_frame(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: &wl_pointer::WlPointer, events: &[PointerEvent]) {
        for ev in events {
            match ev.kind {
                PointerEventKind::Enter { serial } => {
                    self.pointer_inside = true;
                    self.enter_serial = serial;
                    self.apply_cursor();
                }
                PointerEventKind::Leave { .. } => {
                    self.pointer_inside = false;
                    if self.is_live
                        && self.left_button_down
                        && !self.pointer_lock_wanted
                        && !self.drag_out_started_for_press
                        && self.staged_drag_out.is_none()
                        && self.drag_out_probe_last.elapsed() >= Duration::from_millis(160)
                    {
                        self.drag_out_probe_last = Instant::now();
                        let (x_norm, y_norm) = self.last_abs_norm;
                        self.send_ctrl(ClientMsg::DragOutProbe { x_norm, y_norm });
                    }
                    if self.staged_drag_out.is_none() {
                        self.left_button_down = false;
                    }
                }
                PointerEventKind::Motion { .. } => {
                    let prev_pos = self.last_cursor_logical;
                    self.last_cursor_logical = ev.position;
                    let scale = self.scale120 as f32 / 120.0;
                    let px = ev.position.0 as f32 * scale;
                    let py = ev.position.1 as f32 * scale;
                    let (pw, ph) = self.surface_pixels();
                    if self.is_live && self.quick_menu_open {
                        let next_hover = map_window_point_to_overlay(
                            px,
                            py,
                            pw,
                            ph,
                            self.quick_menu_layout.width,
                            self.quick_menu_layout.height,
                            OverlayPlacement::Center,
                        )
                        .and_then(|(ox, oy)| self.quick_menu_layout.hit_test(ox, oy));
                        if next_hover != self.quick_menu_hovered {
                            self.quick_menu_hovered = next_hover;
                            self.overlay_dirty = true;
                            self.draw_live(qh);
                        }
                        continue;
                    }
                    if self.is_live
                        && !self.pointer_lock_wanted
                        && self.action_toast.is_some()
                        && !self.overlay_enabled
                        && self.drag_hover_files.is_none()
                    {
                        let next_hover = map_window_point_to_overlay(
                            px,
                            py,
                            pw,
                            ph,
                            self.action_toast_layout.width,
                            self.action_toast_layout.height,
                            self.action_toast_layout.placement,
                        )
                        .and_then(|(ox, oy)| self.action_toast_layout.hit_test(ox, oy));
                        if next_hover != self.action_toast_hovered {
                            self.action_toast_hovered = next_hover;
                            self.overlay_dirty = true;
                            self.draw_live(qh);
                        }
                    }
                    if self.is_live
                        && !self.pointer_lock_wanted
                        && self.show_corner_pill_pref()
                        && !self.overlay_enabled
                        && self.toast.is_none()
                        && self.action_toast.is_none()
                        && self.active_transfer_pill.is_none()
                        && self.drag_hover_files.is_none()
                    {
                        let over_pill = map_window_point_to_overlay(
                            px,
                            py,
                            pw,
                            ph,
                            CORNER_PILL_WIDTH,
                            CORNER_PILL_HEIGHT,
                            OverlayPlacement::TopRight,
                        )
                        .is_some();
                        if over_pill != self.corner_pill_hovered {
                            self.corner_pill_hovered = over_pill;
                            self.overlay_dirty = true;
                            self.draw_live(qh);
                        }
                    }
                    if !self.pointer_lock_wanted {
                        self.offline_abs_events += 1;
                        if self.is_live {
                            if self.host_allow_input {
                                let (x_norm, y_norm) =
                                    self.norm_from_surface(ev.position.0, ev.position.1);
                                self.last_abs_norm = (x_norm, y_norm);
                                self.abs_seq = self.abs_seq.wrapping_add(1);
                                if let Some(tx) = &self.to_net {
                                    let _ = tx.send(WaylandToNet::MouseAbs(MouseAbs {
                                        seq: self.abs_seq,
                                        x: x_norm,
                                        y: y_norm,
                                    }));
                                }
                                if self.left_button_down
                                    && self.pointer_inside
                                    && !self.quick_menu_open
                                    && self.host_allow_files
                                    && !self.drag_out_started_for_press
                                {
                                    if let Some((px, py)) = self.drag_press_pos {
                                        let drag_dist = (ev.position.0 - px).hypot(ev.position.1 - py);
                                        let edge_dist = min_window_edge_distance(
                                            ev.position.0,
                                            ev.position.1,
                                            self.logical.0 as f64,
                                            self.logical.1 as f64,
                                        );
                                        if self.staged_drag_out.is_some()
                                            && should_begin_drag_out_at_edge(
                                                ev.position.0,
                                                ev.position.1,
                                                prev_pos.0,
                                                prev_pos.1,
                                                px,
                                                py,
                                                self.logical.0 as f64,
                                                self.logical.1 as f64,
                                                drag_dist,
                                            )
                                        {
                                            if let Some((offer_id, entries)) = self.staged_drag_out.take() {
                                                self.begin_wayland_drag_out(qh, offer_id, entries);
                                            }
                                        } else if should_send_drag_out_probe(
                                            drag_dist,
                                            edge_dist,
                                            self.drag_out_probed,
                                            self.staged_drag_out.is_some(),
                                            self.drag_out_probe_last.elapsed().as_millis(),
                                        ) {
                                            self.drag_out_probed = true;
                                            self.drag_out_probe_last = Instant::now();
                                            self.send_ctrl(ClientMsg::DragOutProbe { x_norm, y_norm });
                                        }
                                    }
                                }
                            }
                        } else if self.last_offline_report.elapsed() >= Duration::from_secs(1) {
                            self.last_offline_report = Instant::now();
                            if let Ok(mut g) = self.shared.lock() {
                                g.client_status_line = format!(
                                    "Offline test (Absolute): {} events, physical {}x{}",
                                    self.offline_abs_events,
                                    self.surface_pixels().0,
                                    self.surface_pixels().1
                                );
                            }
                            self.egui_ctx.request_repaint();
                        }
                    }
                }
                PointerEventKind::Press { button, serial, .. }
                | PointerEventKind::Release { button, serial, .. } => {
                    let down = matches!(ev.kind, PointerEventKind::Press { .. });
                    let scale = self.scale120 as f32 / 120.0;
                    let px = self.last_cursor_logical.0 as f32 * scale;
                    let py = self.last_cursor_logical.1 as f32 * scale;
                    let (pw, ph) = self.surface_pixels();
                    if self.is_live && self.quick_menu_open {
                        if button == BTN_LEFT && down {
                            let hit = map_window_point_to_overlay(
                                px,
                                py,
                                pw,
                                ph,
                                self.quick_menu_layout.width,
                                self.quick_menu_layout.height,
                                OverlayPlacement::Center,
                            );
                            if let Some((ox, oy)) = hit {
                                if let Some(action) = self.quick_menu_layout.hit_test(ox, oy) {
                                    self.handle_quick_menu_action(action, qh);
                                }
                            } else {
                                self.set_quick_menu_open(false, qh);
                            }
                        }
                        continue;
                    }
                    if self.is_live
                        && !self.pointer_lock_wanted
                        && button == BTN_LEFT
                        && down
                        && self.action_toast.is_some()
                        && !self.overlay_enabled
                        && self.drag_hover_files.is_none()
                    {
                        if let Some((ox, oy)) = map_window_point_to_overlay(
                            px,
                            py,
                            pw,
                            ph,
                            self.action_toast_layout.width,
                            self.action_toast_layout.height,
                            self.action_toast_layout.placement,
                        ) {
                            if let Some(action) = self.action_toast_layout.hit_test(ox, oy) {
                                self.handle_action_toast_click(action, qh);
                            }
                            continue;
                        }
                    }
                    if self.is_live
                        && !self.pointer_lock_wanted
                        && button == BTN_LEFT
                        && down
                        && self.show_corner_pill_pref()
                        && !self.overlay_enabled
                        && self.toast.is_none()
                        && self.action_toast.is_none()
                        && self.active_transfer_pill.is_none()
                        && self.drag_hover_files.is_none()
                        && map_window_point_to_overlay(
                            px,
                            py,
                            pw,
                            ph,
                            CORNER_PILL_WIDTH,
                            CORNER_PILL_HEIGHT,
                            OverlayPlacement::TopRight,
                        )
                        .is_some()
                    {
                        self.set_quick_menu_open(true, qh);
                        continue;
                    }
                    if button == BTN_LEFT {
                        self.left_button_down = down;
                        if down {
                            self.last_press_serial = serial;
                            self.drag_press_pos = Some(self.last_cursor_logical);
                            self.drag_out_probed = false;
                            self.drag_out_started_for_press = false;
                            self.staged_drag_out = None;
                        } else {
                            self.drag_press_pos = None;
                            self.drag_out_probed = false;
                            self.drag_out_started_for_press = false;
                            self.staged_drag_out = None;
                        }
                    }
                    if self.is_live
                        && button == BTN_SIDE
                        && self.mic_ptt_mode
                        && self.mic_enabled.load(Ordering::Relaxed)
                        && self.host_allow_mic_gamepads
                        && self.ptt_hotkey.is_mouse_back()
                    {
                        self.ptt_held = down;
                        self.sync_mic_atomics();
                        if self.quick_menu_open {
                            self.overlay_dirty = true;
                            self.draw_live(qh);
                        }
                        continue;
                    }
                    let btn = match button {
                        BTN_LEFT => Some(MouseButton::Left),
                        BTN_RIGHT => Some(MouseButton::Right),
                        BTN_MIDDLE => Some(MouseButton::Middle),
                        BTN_SIDE => Some(MouseButton::Back),
                        BTN_EXTRA => Some(MouseButton::Forward),
                        _ => None,
                    };
                    if let Some(b) = btn {
                        if self.host_allow_input {
                            self.send_ctrl(ClientMsg::Button { button: b, down });
                        }
                    }
                }
                PointerEventKind::Axis { ref horizontal, ref vertical, .. } => {
                    if self.is_live && self.quick_menu_open {
                        continue;
                    }
                    let dy = if vertical.value120 != 0 {
                        -vertical.value120
                    } else {
                        -(vertical.absolute * 12.0) as i32
                    };
                    let dx = if horizontal.value120 != 0 {
                        horizontal.value120
                    } else {
                        (horizontal.absolute * 12.0) as i32
                    };
                    if dx != 0 || dy != 0 {
                        if self.host_allow_input {
                            self.send_ctrl(ClientMsg::Scroll { dx, dy });
                        }
                    }
                }
            }
        }
    }
}

impl PointerConstraintsHandler for App {
    fn confined(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &zwp_confined_pointer_v1::ZwpConfinedPointerV1, _: &wl_surface::WlSurface, _: &wl_pointer::WlPointer) {}
    fn unconfined(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &zwp_confined_pointer_v1::ZwpConfinedPointerV1, _: &wl_surface::WlSurface, _: &wl_pointer::WlPointer) {}
    fn locked(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &zwp_locked_pointer_v1::ZwpLockedPointerV1, _: &wl_surface::WlSurface, _: &wl_pointer::WlPointer) {
        self.locked_active = true;
        tracing::info!("Wayland pointer LOCKED");
    }
    fn unlocked(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &zwp_locked_pointer_v1::ZwpLockedPointerV1, _: &wl_surface::WlSurface, _: &wl_pointer::WlPointer) {
        self.locked_active = false;
        tracing::info!("Wayland pointer UNLOCKED");
    }
}

impl RelativePointerHandler for App {
    fn relative_pointer_motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &zwp_relative_pointer_v1::ZwpRelativePointerV1,
        _: &wl_pointer::WlPointer,
        ev: RelativeMotionEvent,
    ) {
        if !self.pointer_lock_wanted {
            return;
        }
        if self.is_live {
            if !self.host_allow_input {
                return;
            }
            self.rel_rem.0 += ev.delta_unaccel.0;
            self.rel_rem.1 += ev.delta_unaccel.1;
            let dx = self.rel_rem.0.trunc() as i16;
            let dy = self.rel_rem.1.trunc() as i16;
            self.rel_rem.0 -= dx as f64;
            self.rel_rem.1 -= dy as f64;
            if dx != 0 || dy != 0 {
                self.rel_seq = self.rel_seq.wrapping_add(1);
                self.rel_history.push_front((dx, dy));
                self.rel_history.truncate(MouseRel::MAX_DELTAS);
                if let Some(tx) = &self.to_net {
                    let _ = tx.send(WaylandToNet::MouseRel(MouseRel {
                        newest_seq: self.rel_seq,
                        deltas: self.rel_history.iter().copied().collect(),
                    }));
                }
            }
        } else {
            let r = &mut self.offline_rel;
            let start = *r.window_start.get_or_insert_with(Instant::now);
            r.events += 1;
            r.sum_raw.0 += ev.delta_unaccel.0;
            r.sum_raw.1 += ev.delta_unaccel.1;
            if start.elapsed() >= Duration::from_secs(1) {
                let line = format!(
                    "Offline test (LOCKED): {} ev/s | raw sum ({:.1}, {:.1}) | locked={}",
                    r.events, r.sum_raw.0, r.sum_raw.1, self.locked_active
                );
                tracing::info!("{line}");
                if let Ok(mut g) = self.shared.lock() {
                    g.client_status_line = line;
                }
                self.egui_ctx.request_repaint();
                self.offline_rel = OfflineRelStats::default();
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        ev: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match ev {
            wl_keyboard::Event::Enter { .. } => {
                app.window_focused.store(true, Ordering::Release);
            }
            wl_keyboard::Event::Leave { .. } => {
                app.window_focused.store(false, Ordering::Release);
                app.held_ctrl = false;
                app.held_alt = false;
                app.ptt_held = false;
                app.sync_mic_atomics();
                if app.is_live && !app.left_button_down && app.active_drag_out.is_none() {
                    app.send_ctrl(ClientMsg::ReleaseAll);
                }
            }
            wl_keyboard::Event::Key { key, state, .. } => {
                let down = matches!(state, WEnum::Value(wl_keyboard::KeyState::Pressed));
                match key {
                    KEY_LEFTCTRL | KEY_RIGHTCTRL => app.held_ctrl = down,
                    KEY_LEFTALT | KEY_RIGHTALT => app.held_alt = down,
                    _ => {}
                }

                if app.is_live
                    && down
                    && (app.reconnecting.is_some() || app.latest_frame.is_none())
                    && key == KEY_ESC
                    && !(app.held_ctrl && app.held_alt)
                {
                    app.exit = true;
                    return;
                }
                if app.is_live && down && app.quick_menu_open && !(app.held_ctrl && app.held_alt) {
                    match key {
                        KEY_H | KEY_ESC => {
                            app.set_quick_menu_open(false, qh);
                            return;
                        }
                        KEY_F => {
                            app.quick_menu_open = false;
                            app.overlay_dirty = true;
                            app.open_file_picker_and_send();
                            app.draw_live(qh);
                            return;
                        }
                        KEY_S => {
                            app.quick_menu_open = false;
                            app.overlay_enabled = !app.overlay_enabled;
                            app.show_toast(
                                "Stats HUD",
                                if app.overlay_enabled { "Shown" } else { "Hidden" },
                                [56, 152, 236, 255],
                            );
                            app.draw_live(qh);
                            return;
                        }
                        KEY_A => {
                            let next = !app.audio_muted.load(Ordering::Relaxed);
                            app.audio_muted.store(next, Ordering::Release);
                            app.quick_menu_open = false;
                            app.show_toast(
                                "Host Audio",
                                if next { "Muted" } else { "Unmuted" },
                                if next { [230, 175, 55, 255] } else { [56, 200, 140, 255] },
                            );
                            app.draw_live(qh);
                            return;
                        }
                        KEY_V => {
                            let next = !app.mic_enabled.load(Ordering::Relaxed);
                            app.mic_enabled.store(next, Ordering::Release);
                            if !next {
                                app.ptt_held = false;
                            }
                            app.sync_mic_atomics();
                            app.send_ctrl(ClientMsg::MicEnable {
                                enabled: next,
                                sample_rate: reach_media::audio::MIC_SAMPLE_RATE,
                                channels: 1,
                            });
                            app.quick_menu_open = false;
                            app.show_toast(
                                "Microphone",
                                if next {
                                    if app.mic_ptt_mode { "PTT Armed" } else { "Live to host" }
                                } else {
                                    "Muted"
                                },
                                if next { [56, 200, 140, 255] } else { [120, 130, 150, 255] },
                            );
                            app.draw_live(qh);
                            return;
                        }
                        KEY_M => {
                            app.policy = match app.policy {
                                MouseModePolicy::Auto => MouseModePolicy::ForceAbsolute,
                                MouseModePolicy::ForceAbsolute => MouseModePolicy::ForceRelative,
                                MouseModePolicy::ForceRelative => MouseModePolicy::Auto,
                            };
                            match app.policy {
                                MouseModePolicy::ForceAbsolute => app.set_pointer_lock(false, qh),
                                MouseModePolicy::ForceRelative => app.set_pointer_lock(true, qh),
                                MouseModePolicy::Auto => {}
                            }
                            app.send_ctrl(ClientMsg::SetMouseModePolicy(app.policy));
                            app.quick_menu_open = false;
                            let lbl = match app.policy {
                                MouseModePolicy::Auto => "Auto (Game / Desktop)",
                                MouseModePolicy::ForceAbsolute => "Absolute Pointer",
                                MouseModePolicy::ForceRelative => "Relative Locked",
                            };
                            app.show_toast("Mouse Mode", lbl, [56, 152, 236, 255]);
                            app.draw_live(qh);
                            return;
                        }
                        KEY_Z => {
                            app.policy = MouseModePolicy::Auto;
                            app.set_pointer_lock(false, qh);
                            app.send_ctrl(ClientMsg::SetMouseModePolicy(app.policy));
                            app.quick_menu_open = false;
                            app.show_toast("Cursor", "Unlocked to Hyprland", [56, 200, 140, 255]);
                            app.draw_live(qh);
                            return;
                        }
                        KEY_P => {
                            app.quick_menu_open = false;
                            app.toggle_presentation_mode(qh);
                            return;
                        }
                        KEY_T => {
                            app.target_fps_override = if app.target_fps_override == 30 {
                                if app.default_target_fps_override == 30 {
                                    60
                                } else {
                                    app.default_target_fps_override
                                }
                            } else {
                                30
                            };
                            let eff = app.effective_refresh_mhz();
                            app.send_ctrl(ClientMsg::SetVideoColorPrefs {
                                target_refresh_mhz: eff,
                                hdr_p010_supported: true,
                                hdr_enabled: app.hdr_enabled,
                            });
                            app.quick_menu_open = false;
                            let lbl = if eff <= 15_000 {
                                "15 fps (Low BW)".to_string()
                            } else if eff <= 30_000 {
                                "30 fps (Stability)".to_string()
                            } else {
                                format!("{} fps", eff / 1000)
                            };
                            app.show_toast("Frame Rate", &lbl, [56, 152, 236, 255]);
                            app.draw_live(qh);
                            return;
                        }
                        KEY_N if !app.remote_monitors.is_empty() => {
                            let cur_idx = app
                                .remote_monitors
                                .iter()
                                .position(|m| m.id == app.active_monitor_id)
                                .unwrap_or(0);
                            let next = &app.remote_monitors[(cur_idx + 1) % app.remote_monitors.len()];
                            app.active_monitor_id = next.id.clone();
                            let name = next.name.clone();
                            app.send_ctrl(ClientMsg::SelectCaptureTarget(
                                CaptureTarget::Monitor(next.id.clone()),
                            ));
                            app.quick_menu_open = false;
                            app.show_toast("Monitor", &name, [56, 152, 236, 255]);
                            app.draw_live(qh);
                            return;
                        }
                        KEY_R => {
                            app.send_force_resize();
                            app.quick_menu_open = false;
                            app.show_toast("Display", "Requested window resize sync", [56, 152, 236, 255]);
                            app.draw_live(qh);
                            return;
                        }
                        _ => {}
                    }
                }

                if down && app.held_ctrl && app.held_alt {
                    match key {
                        KEY_H => {
                            app.set_quick_menu_open(!app.quick_menu_open, qh);
                            return;
                        }
                        KEY_F if app.is_live => {
                            app.open_file_picker_and_send();
                            return;
                        }
                        KEY_S => {
                            app.overlay_enabled = !app.overlay_enabled;
                            app.show_toast(
                                "Stats HUD",
                                if app.overlay_enabled { "Shown" } else { "Hidden" },
                                [56, 152, 236, 255],
                            );
                            tracing::info!("Ctrl+Alt+S: stats overlay={}", app.overlay_enabled);
                            if app.is_live {
                                app.draw_live(qh);
                            }
                            return;
                        }
                        KEY_P => {
                            app.toggle_presentation_mode(qh);
                            return;
                        }
                        KEY_Z => {
                            app.policy = if app.pointer_lock_wanted {
                                MouseModePolicy::ForceAbsolute
                            } else {
                                MouseModePolicy::Auto
                            };
                            app.set_pointer_lock(false, qh);
                            app.send_ctrl(ClientMsg::SetMouseModePolicy(app.policy));
                            app.show_toast("Cursor", "Unlocked", [56, 200, 140, 255]);
                            tracing::info!("Ctrl+Alt+Z: pointer unlocked, policy={:?}", app.policy);
                            if app.is_live {
                                app.draw_live(qh);
                            }
                            return;
                        }
                        KEY_M => {
                            app.policy = match app.policy {
                                MouseModePolicy::Auto => MouseModePolicy::ForceAbsolute,
                                MouseModePolicy::ForceAbsolute => MouseModePolicy::ForceRelative,
                                MouseModePolicy::ForceRelative => MouseModePolicy::Auto,
                            };
                            match app.policy {
                                MouseModePolicy::ForceAbsolute => app.set_pointer_lock(false, qh),
                                MouseModePolicy::ForceRelative => app.set_pointer_lock(true, qh),
                                MouseModePolicy::Auto => {}
                            }
                            app.send_ctrl(ClientMsg::SetMouseModePolicy(app.policy));
                            let lbl = match app.policy {
                                MouseModePolicy::Auto => "Auto",
                                MouseModePolicy::ForceAbsolute => "Absolute",
                                MouseModePolicy::ForceRelative => "Relative Locked",
                            };
                            app.show_toast("Mouse Mode", lbl, [56, 152, 236, 255]);
                            tracing::info!("Ctrl+Alt+M: policy={:?}", app.policy);
                            if app.is_live {
                                app.draw_live(qh);
                            }
                            return;
                        }
                        KEY_K => {
                            app.forward_super = !app.forward_super;
                            app.show_toast(
                                "Super Key",
                                if app.forward_super { "Forwarding to host" } else { "Kept on local desktop" },
                                [56, 152, 236, 255],
                            );
                            tracing::info!("Ctrl+Alt+K: forward_super={}", app.forward_super);
                            if app.is_live {
                                app.draw_live(qh);
                            }
                            return;
                        }
                        KEY_R => {
                            app.send_force_resize();
                            app.show_toast("Display", "Requested resize sync", [56, 152, 236, 255]);
                            tracing::info!("Ctrl+Alt+R: requested ForceResize");
                            if app.is_live {
                                app.draw_live(qh);
                            }
                            return;
                        }
                        KEY_N if app.is_live && !app.remote_monitors.is_empty() => {
                            let cur_idx = app
                                .remote_monitors
                                .iter()
                                .position(|m| m.id == app.active_monitor_id)
                                .unwrap_or(0);
                            let next = &app.remote_monitors[(cur_idx + 1) % app.remote_monitors.len()];
                            app.active_monitor_id = next.id.clone();
                            let name = next.name.clone();
                            app.send_ctrl(ClientMsg::SelectCaptureTarget(
                                CaptureTarget::Monitor(next.id.clone()),
                            ));
                            app.show_toast("Monitor", &name, [56, 152, 236, 255]);
                            app.draw_live(qh);
                            return;
                        }
                        k @ KEY_1..=KEY_9 if app.is_live => {
                            let idx = (k - KEY_1) as usize;
                            if let Some(m) = app.remote_monitors.get(idx) {
                                app.active_monitor_id = m.id.clone();
                                let name = m.name.clone();
                                app.send_ctrl(ClientMsg::SelectCaptureTarget(
                                    CaptureTarget::Monitor(m.id.clone()),
                                ));
                                app.show_toast("Monitor", &name, [56, 152, 236, 255]);
                                app.draw_live(qh);
                            }
                            return;
                        }
                        KEY_A => {
                            let next = !app.audio_muted.load(Ordering::Relaxed);
                            app.audio_muted.store(next, Ordering::Release);
                            app.show_toast(
                                "Host Audio",
                                if next { "Muted" } else { "Unmuted" },
                                if next { [230, 175, 55, 255] } else { [56, 200, 140, 255] },
                            );
                            tracing::info!("Ctrl+Alt+A: audio_muted={next}");
                            if app.is_live {
                                app.draw_live(qh);
                            }
                            return;
                        }
                        KEY_V => {
                            let next = !app.mic_enabled.load(Ordering::Relaxed);
                            app.mic_enabled.store(next, Ordering::Release);
                            if !next {
                                app.ptt_held = false;
                            }
                            app.sync_mic_atomics();
                            app.send_ctrl(ClientMsg::MicEnable {
                                enabled: next,
                                sample_rate: reach_media::audio::MIC_SAMPLE_RATE,
                                channels: 1,
                            });
                            app.show_toast(
                                "Microphone",
                                if next {
                                    if app.mic_ptt_mode { "PTT Armed" } else { "Live to host" }
                                } else {
                                    "Muted"
                                },
                                if next { [56, 200, 140, 255] } else { [120, 130, 150, 255] },
                            );
                            tracing::info!("Ctrl+Alt+V: mic_enabled={next}");
                            if app.is_live {
                                app.draw_live(qh);
                            }
                            return;
                        }
                        _ => {}
                    }
                }

                if !app.is_live && down {
                    match key {
                        KEY_G => {
                            let want = !app.pointer_lock_wanted;
                            app.set_pointer_lock(want, qh);
                        }
                        KEY_ESC => app.set_pointer_lock(false, qh),
                        KEY_C => {
                            app.offline_cursor_shape += 1;
                            app.apply_cursor();
                        }
                        KEY_Q => app.exit = true,
                        _ => {}
                    }
                    return;
                }

                if app.is_live {
                    if app.quick_menu_open {
                        return;
                    }
                    if app.mic_ptt_mode
                        && app.mic_enabled.load(Ordering::Relaxed)
                        && app.host_allow_mic_gamepads
                        && app.ptt_hotkey.matches_linux_evdev_key(key)
                        && !(app.held_ctrl && app.held_alt)
                    {
                        if app.ptt_held != down {
                            app.ptt_held = down;
                            app.sync_mic_atomics();
                        }
                        return;
                    }
                    if !app.host_allow_input {
                        return;
                    }
                    if let Some(usage) = evdev_to_hid(key) {
                        let is_super = usage == HID_LEFT_META || usage == HID_RIGHT_META;
                        if is_super && !(app.forward_super || app.pointer_lock_wanted) {
                            return;
                        }
                        app.send_ctrl(ClientMsg::Key { usage, down });
                    }
                }
            }
            _ => {}
        }
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(App);
smithay_client_toolkit::delegate_dispatch2!(App);

impl Dispatch<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1, ()> for App {
    fn event(_: &mut Self, _: &wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1, _: wp_fractional_scale_manager_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ()> for App {
    fn event(app: &mut Self, _: &wp_fractional_scale_v1::WpFractionalScaleV1, ev: wp_fractional_scale_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = ev {
            if scale != app.scale120 {
                app.scale120 = scale;
                app.last_size_change = Some(Instant::now());
                if !app.is_live {
                    app.draw_offline();
                }
            }
        }
    }
}

impl Dispatch<wp_viewporter::WpViewporter, ()> for App {
    fn event(_: &mut Self, _: &wp_viewporter::WpViewporter, _: wp_viewporter::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wp_viewport::WpViewport, ()> for App {
    fn event(_: &mut Self, _: &wp_viewport::WpViewport, _: wp_viewport::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wp_tearing_control_manager_v1::WpTearingControlManagerV1, ()> for App {
    fn event(_: &mut Self, _: &wp_tearing_control_manager_v1::WpTearingControlManagerV1, _: wp_tearing_control_manager_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wp_tearing_control_v1::WpTearingControlV1, ()> for App {
    fn event(_: &mut Self, _: &wp_tearing_control_v1::WpTearingControlV1, _: wp_tearing_control_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
