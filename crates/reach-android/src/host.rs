//! Android QUIC remote desktop host (`MediaProjection` + `MediaCodec` feeder -> `iroh` QUIC).

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use iroh::endpoint::{presets, Connection, QuicTransportConfig, RecvStream, SendStream};
use iroh::{Endpoint, RelayMode, SecretKey, TransportAddr};
use reach_net::abr::{AbrConfig, AbrController};
use reach_net::discovery::LanBroadcaster;
use reach_net::fec::{FrameMeta, Packetizer, PacketizerConfig};
use reach_net::ticket::ConnectionTicket;
use reach_net::trust::{
    now_unix_secs, short_id, PairingSession, PairingTicket, PeerPermissions, TrustedPeerStore,
};
use reach_proto::control::{
    encode_frame, ClientMsg, Codec, FrameDecoder, HostMsg, MouseButton, MouseMode,
};
use reach_proto::datagram::{kind_of, DatagramKind, MouseAbs, MouseRel, VideoFlags};
use reach_proto::PROTOCOL_VERSION;
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};

use crate::{
    core_err, input, relay_mode_from_dir, runtime, with_core_state, AndroidHostSnapshot,
    AndroidTrustedPeerInfo, HostEncoderControl, HostInputEvent, ReachCoreError,
};

static ANDROID_HOST: OnceLock<Mutex<Option<AndroidHostController>>> = OnceLock::new();
static ANDROID_HOST_INPUT: OnceLock<Arc<HostInputQueue>> = OnceLock::new();

fn host_slot() -> &'static Mutex<Option<AndroidHostController>> {
    ANDROID_HOST.get_or_init(|| Mutex::new(None))
}

fn input_queue() -> &'static Arc<HostInputQueue> {
    ANDROID_HOST_INPUT.get_or_init(|| Arc::new(HostInputQueue::new()))
}

struct InputQueueInner {
    events: VecDeque<HostInputEvent>,
    closed: bool,
}

struct HostInputQueue {
    inner: Mutex<InputQueueInner>,
    cv: Condvar,
}

impl HostInputQueue {
    fn new() -> Self {
        Self {
            inner: Mutex::new(InputQueueInner {
                events: VecDeque::with_capacity(64),
                closed: false,
            }),
            cv: Condvar::new(),
        }
    }

    fn reset_open(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.events.clear();
            g.closed = false;
        }
        self.cv.notify_all();
    }

    fn close(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.closed = true;
            g.events.clear();
        }
        self.cv.notify_all();
    }

    fn push(&self, ev: HostInputEvent) {
        let Ok(mut g) = self.inner.lock() else {
            return;
        };
        if g.closed {
            return;
        }
        if let Some(last) = g.events.back_mut() {
            if last.kind == ev.kind {
                match ev.kind.as_str() {
                    "mouse_abs" => {
                        last.x = ev.x;
                        last.y = ev.y;
                        self.cv.notify_one();
                        return;
                    }
                    "mouse_rel" | "scroll" => {
                        last.x += ev.x;
                        last.y += ev.y;
                        self.cv.notify_one();
                        return;
                    }
                    _ => {}
                }
            }
        }
        if g.events.len() >= 256 {
            g.events.pop_front();
        }
        g.events.push_back(ev);
        self.cv.notify_one();
    }

    fn wait_drain(&self, timeout_ms: u32) -> Vec<HostInputEvent> {
        let Ok(mut g) = self.inner.lock() else {
            return Vec::new();
        };
        if g.events.is_empty() && !g.closed {
            let wait = Duration::from_millis((timeout_ms as u64).clamp(5, 1000));
            if let Ok((guard, _)) = self.cv.wait_timeout(g, wait) {
                g = guard;
            } else {
                return Vec::new();
            }
        }
        g.events.drain(..).collect()
    }
}

/// Preserve exact device aspect ratio, clamping long edge to `max_long_edge` and aligning
/// both dimensions down to multiples of 16 (minimum 256x256) for MediaCodec hardware encoders.
pub fn compute_host_encode_size(phys_w: u32, phys_h: u32, max_long_edge: u32) -> (u32, u32) {
    let pw = phys_w.max(256);
    let ph = phys_h.max(256);
    let cap = max_long_edge.clamp(480, 3840);
    let long_edge = pw.max(ph);
    let (scaled_w, scaled_h) = if long_edge > cap {
        let ratio = cap as f64 / long_edge as f64;
        (
            ((pw as f64) * ratio).round() as u32,
            ((ph as f64) * ratio).round() as u32,
        )
    } else {
        (pw, ph)
    };
    let w = (scaled_w & !15).max(256);
    let h = (scaled_h & !15).max(256);
    (w, h)
}

fn codec_to_str(c: Codec) -> &'static str {
    match c {
        Codec::Av1 => "av1",
        Codec::Hevc => "hevc",
        Codec::H264 => "h264",
    }
}

fn str_to_codec(s: &str) -> Codec {
    match s.trim().to_ascii_lowercase().as_str() {
        "av1" => Codec::Av1,
        "hevc" | "h265" => Codec::Hevc,
        _ => Codec::H264,
    }
}

fn choose_android_host_codec(supported_host: &[Codec], client_codecs: &[Codec]) -> Codec {
    for pref in [Codec::Av1, Codec::Hevc, Codec::H264] {
        if supported_host.contains(&pref) && client_codecs.contains(&pref) {
            return pref;
        }
    }
    supported_host.first().copied().unwrap_or(Codec::H264)
}

fn transport_config() -> QuicTransportConfig {
    let mut b = QuicTransportConfig::builder()
        .datagram_receive_buffer_size(Some(4 << 20))
        .datagram_send_buffer_size(2 << 20)
        .keep_alive_interval(Duration::from_secs(2));
    if let Ok(idle) = Duration::from_secs(10).try_into() {
        b = b.max_idle_timeout(Some(idle));
    }
    b.build()
}

fn describe_path(conn: &Connection) -> (String, String, f64) {
    let paths = conn.paths();
    let chosen = paths.iter().find(|p| p.is_selected()).or_else(|| paths.iter().next());
    let Some(p) = chosen else {
        return ("CONNECTING".into(), "Negotiating path...".into(), 0.0);
    };
    let rtt_ms = p.rtt().as_secs_f64() * 1e3;
    match p.remote_addr() {
        TransportAddr::Ip(sa) => ("DIRECT".into(), format!("Direct ({sa}, {rtt_ms:.1}ms)"), rtt_ms),
        TransportAddr::Relay(url) => {
            let s = url.to_string();
            let host = s
                .strip_prefix("https://")
                .or_else(|| s.strip_prefix("http://"))
                .unwrap_or(&s)
                .split('/')
                .next()
                .unwrap_or(&s);
            ("RELAY".into(), format!("Relay ({host}, {rtt_ms:.1}ms)"), rtt_ms)
        }
        other => ("PATH".into(), format!("{other:?} ({rtt_ms:.1}ms)"), rtt_ms),
    }
}

type ClipboardOutbound = ([u8; 32], Option<[u8; 32]>, reach_files::ClipboardPayload);

struct ActiveHostStream {
    conn: Option<Connection>,
    msg_tx: Option<mpsc::UnboundedSender<HostMsg>>,
    file_tx: Option<mpsc::UnboundedSender<(PathBuf, reach_files::FileTransferPurpose)>>,
    clip_tx: Option<mpsc::UnboundedSender<ClipboardOutbound>>,
    text_focus_seq: u32,
    abr: AbrController,
    max_bps_cap: u64,
    codec: Codec,
    width: u32,
    height: u32,
    refresh_mhz: u32,
    stream_gen: u8,
    frame_id: u32,
    force_keyframe: bool,
    kf_reqs_pending: u64,
    last_abr_tick: Instant,
    last_report: Instant,
    sent_frames_1s: u32,
    sent_bytes_1s: u64,
    bp_drops_1s: u32,
    dgram_scratch: Vec<u8>,
}

impl ActiveHostStream {
    fn new(max_bitrate_bps: u64, width: u32, height: u32, codec: Codec) -> Self {
        let cap = max_bitrate_bps.clamp(3_000_000, 80_000_000);
        Self {
            conn: None,
            msg_tx: None,
            file_tx: None,
            clip_tx: None,
            text_focus_seq: 0,
            abr: AbrController::new(AbrConfig {
                min_bps: 3_000_000,
                max_bps: cap,
                initial_bps: cap,
            }),
            max_bps_cap: cap,
            codec,
            width,
            height,
            refresh_mhz: 60_000,
            stream_gen: 0,
            frame_id: 0,
            force_keyframe: true,
            kf_reqs_pending: 0,
            last_abr_tick: Instant::now(),
            last_report: Instant::now(),
            sent_frames_1s: 0,
            sent_bytes_1s: 0,
            bp_drops_1s: 0,
            dgram_scratch: Vec::with_capacity(1500),
        }
    }
}

struct AndroidHostAuth {
    store: TrustedPeerStore,
    pairing: Option<PairingSession>,
    host_ticket: Option<ConnectionTicket>,
    active_peer_id: Option<String>,
    active_tx: Option<mpsc::UnboundedSender<HostMsg>>,
    active_cancel: Option<Arc<AtomicBool>>,
    active_perms: Option<Arc<Mutex<PeerPermissions>>>,
}

struct ActiveSessionSlot {
    #[allow(dead_code)]
    peer_id: String,
    stop: Arc<AtomicBool>,
    msg_tx: mpsc::UnboundedSender<HostMsg>,
    done_rx: oneshot::Receiver<()>,
}

struct DoneGuard(Option<oneshot::Sender<()>>);

impl Drop for DoneGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

struct AndroidHostController {
    stop: Arc<AtomicBool>,
    auth: Arc<Mutex<AndroidHostAuth>>,
    snapshot: Arc<Mutex<AndroidHostSnapshot>>,
    stream: Arc<Mutex<ActiveHostStream>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

fn default_snapshot() -> AndroidHostSnapshot {
    AndroidHostSnapshot {
        hosting: false,
        status_message: "Idle".into(),
        ticket_code: String::new(),
        active_peer_id: String::new(),
        active_peer_name: String::new(),
        pairing_open: false,
        pairing_pin: String::new(),
        pairing_code: String::new(),
        pairing_expires_at_unix: 0,
        qr_size: 0,
        qr_modules: Vec::new(),
        path_badge: "OFFLINE".into(),
        path_label: String::new(),
        rtt_ms: 0.0,
        stream_codec: "h264".into(),
        stream_width: 0,
        stream_height: 0,
        fps: 0,
        mbps: 0.0,
        target_bitrate_mbps: 20.0,
        stats_line: String::new(),
        last_error: String::new(),
        input_backend: "Not configured".into(),
        input_events_injected: 0,
    }
}

pub fn start_host(
    supported_codecs: Vec<String>,
    initial_width: u32,
    initial_height: u32,
    max_bitrate_mbps: u32,
) -> Result<AndroidHostSnapshot, ReachCoreError> {
    stop_host();
    input_queue().reset_open();

    let (data_dir, device_name, secret_key, relay_mode, file_mgr) = with_core_state(|state| {
        let (rm, _, _) = relay_mode_from_dir(&state.data_dir);
        Ok((
            state.data_dir.clone(),
            state.device_name.clone(),
            state.secret_key.clone(),
            rm,
            Arc::clone(&state.file_mgr),
        ))
    })?;

    let host_codecs: Vec<Codec> = {
        let mut v: Vec<Codec> = supported_codecs.iter().map(|s| str_to_codec(s)).collect();
        if v.is_empty() {
            v.push(Codec::H264);
        }
        v
    };
    let init_codec = host_codecs.first().copied().unwrap_or(Codec::H264);
    let max_bps = (max_bitrate_mbps.clamp(3, 80) as u64) * 1_000_000;
    let init_w = initial_width.max(256);
    let init_h = initial_height.max(256);

    let store = TrustedPeerStore::load(data_dir.join("trusted_peers.json"))?;
    let auth = Arc::new(Mutex::new(AndroidHostAuth {
        store,
        pairing: None,
        host_ticket: None,
        active_peer_id: None,
        active_tx: None,
        active_cancel: None,
        active_perms: None,
    }));

    let mut init_snap = default_snapshot();
    init_snap.hosting = true;
    init_snap.status_message = "Starting Android host...".into();
    init_snap.stream_codec = codec_to_str(init_codec).into();
    init_snap.stream_width = init_w;
    init_snap.stream_height = init_h;
    init_snap.target_bitrate_mbps = (max_bps as f64) / 1e6;

    let snapshot = Arc::new(Mutex::new(init_snap.clone()));
    let stream = Arc::new(Mutex::new(ActiveHostStream::new(max_bps, init_w, init_h, init_codec)));
    let stop = Arc::new(AtomicBool::new(false));

    let rt = runtime()?;
    let stop_bg = Arc::clone(&stop);
    let auth_bg = Arc::clone(&auth);
    let snap_bg = Arc::clone(&snapshot);
    let stream_bg = Arc::clone(&stream);
    let task = rt.spawn(async move {
        if let Err(e) = run_android_host(
            device_name,
            secret_key,
            relay_mode,
            file_mgr,
            host_codecs,
            auth_bg,
            snap_bg.clone(),
            stream_bg,
            stop_bg,
        )
        .await
        {
            tracing::error!("Android host crashed: {e:#}");
            if let Ok(mut g) = snap_bg.lock() {
                g.hosting = false;
                g.status_message = format!("Host error: {e:#}");
                g.last_error = format!("{e:#}");
            }
        }
    });

    let mut slot = host_slot().lock().unwrap();
    *slot = Some(AndroidHostController {
        stop,
        auth,
        snapshot,
        stream,
        task: Some(task),
    });
    Ok(init_snap)
}

pub fn stop_host() {
    input_queue().close();
    let old = { host_slot().lock().unwrap().take() };
    if let Some(mut ctrl) = old {
        ctrl.stop.store(true, Ordering::Relaxed);
        if let Some(task) = ctrl.task.take() {
            if let Ok(rt) = runtime() {
                let _ = rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), task).await });
            }
        }
    }
}

pub fn wait_input_events(timeout_ms: u32) -> Vec<HostInputEvent> {
    input_queue().wait_drain(timeout_ms)
}

pub fn set_input_status(backend: String, detail: String) {
    reach_log::set_section("Android Host Input", &detail);
    if let Ok(slot) = host_slot().lock() {
        if let Some(ctrl) = slot.as_ref() {
            if let Ok(mut snap) = ctrl.snapshot.lock() {
                snap.input_backend = backend;
            }
        }
    }
}

pub fn notify_text_focus(active: bool) {
    let Ok(slot) = host_slot().lock() else {
        return;
    };
    let Some(ctrl) = slot.as_ref() else {
        return;
    };
    let Ok(mut st) = ctrl.stream.lock() else {
        return;
    };
    st.text_focus_seq = st.text_focus_seq.wrapping_add(1);
    let seq = st.text_focus_seq;
    if let Some(tx) = &st.msg_tx {
        let _ = tx.send(HostMsg::TextInputFocus { active, seq });
    }
}

pub fn active_connection() -> Option<Connection> {
    let slot = host_slot().lock().ok()?;
    let ctrl = slot.as_ref()?;
    let st = ctrl.stream.lock().ok()?;
    st.conn.clone()
}

pub fn send_file(path: PathBuf, purpose: reach_files::FileTransferPurpose) -> Result<(), ReachCoreError> {
    let tx = {
        let slot = host_slot().lock().map_err(|_| core_err("host slot poisoned"))?;
        let ctrl = slot
            .as_ref()
            .ok_or_else(|| core_err("no active remote session or Android host"))?;
        let st = ctrl.stream.lock().map_err(|_| core_err("host stream poisoned"))?;
        st.file_tx
            .clone()
            .ok_or_else(|| core_err("no client connected to Android host"))?
    };
    tx.send((path, purpose))
        .map_err(|_| core_err("Android host file channel closed"))
}

pub fn send_clipboard(
    canon_hash: [u8; 32],
    secondary_hash: Option<[u8; 32]>,
    payload: reach_files::ClipboardPayload,
) -> Result<bool, ReachCoreError> {
    let tx = {
        let Ok(slot) = host_slot().lock() else {
            return Err(core_err("host slot poisoned"));
        };
        let Some(ctrl) = slot.as_ref() else {
            return Ok(false);
        };
        let Ok(st) = ctrl.stream.lock() else {
            return Err(core_err("host stream poisoned"));
        };
        let Some(tx) = st.clip_tx.clone() else {
            return Ok(false);
        };
        tx
    };
    tx.send((canon_hash, secondary_hash, payload))
        .map_err(|_| core_err("Android host clipboard channel closed"))?;
    Ok(true)
}

pub fn get_snapshot() -> AndroidHostSnapshot {
    let slot = host_slot().lock().unwrap();
    let Some(ctrl) = slot.as_ref() else {
        return default_snapshot();
    };
    let snap = ctrl.snapshot.lock().unwrap().clone();
    snap
}

pub fn start_pairing() -> Result<AndroidHostSnapshot, ReachCoreError> {
    let slot = host_slot().lock().unwrap();
    let ctrl = slot
        .as_ref()
        .ok_or_else(|| core_err("Start Android host before pairing"))?;

    let mut a = ctrl.auth.lock().unwrap();
    let ticket = a
        .host_ticket
        .clone()
        .ok_or_else(|| core_err("Android host is still starting up — wait a moment"))?;
    let sess = PairingSession::new_random(PairingSession::DEFAULT_TTL_SECS);
    let pin_display = sess.formatted_pin();
    let expires_at_unix = sess.expires_at_unix;
    let bundle = PairingTicket {
        ticket,
        pin: sess.pin.clone(),
    };
    let pairing_code = bundle.encode()?;
    let (qr_size, qr_modules) = bundle.qr_matrix()?;
    a.pairing = Some(sess);
    drop(a);

    let mut snap = ctrl.snapshot.lock().unwrap();
    snap.pairing_open = true;
    snap.pairing_pin = pin_display.clone();
    snap.pairing_code = pairing_code;
    snap.pairing_expires_at_unix = expires_at_unix;
    snap.qr_size = qr_size as u32;
    snap.qr_modules = qr_modules;
    tracing::info!("Android host opened pairing (PIN {pin_display}, expires in 5m)");
    Ok(snap.clone())
}

pub fn cancel_pairing() {
    let slot = host_slot().lock().unwrap();
    if let Some(ctrl) = slot.as_ref() {
        if let Ok(mut a) = ctrl.auth.lock() {
            a.pairing = None;
        }
        if let Ok(mut s) = ctrl.snapshot.lock() {
            s.pairing_open = false;
            s.pairing_pin.clear();
            s.pairing_code.clear();
            s.qr_size = 0;
            s.qr_modules.clear();
        }
    }
}

pub fn list_trusted_peers() -> Vec<AndroidTrustedPeerInfo> {
    with_core_state(|state| {
        let store = TrustedPeerStore::load(state.data_dir.join("trusted_peers.json"))?;
        Ok(store
            .peers()
            .iter()
            .map(|p| AndroidTrustedPeerInfo {
                short_id: short_id(&p.endpoint_id),
                endpoint_id: p.endpoint_id.clone(),
                name: p.name.clone(),
                paired_at_unix: p.paired_at_unix,
                last_seen_unix: p.last_seen_unix,
                allow_input: p.permissions.allow_input,
                allow_files: p.permissions.allow_files,
                allow_clipboard: p.permissions.allow_clipboard,
                allow_mic_gamepads: p.permissions.allow_mic_gamepads,
            })
            .collect())
    })
    .unwrap_or_default()
}

pub fn revoke_trusted_peer(endpoint_id: String) -> Result<Vec<AndroidTrustedPeerInfo>, ReachCoreError> {
    let slot = host_slot().lock().unwrap();
    if let Some(ctrl) = slot.as_ref() {
        let mut a = ctrl.auth.lock().unwrap();
        a.store.revoke(&endpoint_id)?;
        let kick = a.active_peer_id.as_deref() == Some(endpoint_id.as_str());
        let tx = if kick { a.active_tx.take() } else { None };
        let cancel = if kick { a.active_cancel.take() } else { None };
        if kick {
            a.active_peer_id = None;
            a.active_perms = None;
        }
        drop(a);

        if let Some(tx) = tx {
            let _ = tx.send(HostMsg::Error {
                message: "Device access revoked by Android host.".into(),
            });
        }
        if let Some(cancel) = cancel {
            cancel.store(true, Ordering::Relaxed);
        }
    } else {
        with_core_state(|state| {
            let mut store = TrustedPeerStore::load(state.data_dir.join("trusted_peers.json"))?;
            store.revoke(&endpoint_id)?;
            Ok(())
        })?;
    }
    drop(slot);
    Ok(list_trusted_peers())
}

pub fn set_trusted_peer_permissions(
    endpoint_id: String,
    allow_input: bool,
    allow_files: bool,
    allow_clipboard: bool,
    allow_mic_gamepads: bool,
) -> Result<Vec<AndroidTrustedPeerInfo>, ReachCoreError> {
    let perms = PeerPermissions {
        allow_input,
        allow_files,
        allow_clipboard,
        allow_mic_gamepads,
    };
    let file_mgr = with_core_state(|state| Ok(Arc::clone(&state.file_mgr))).ok();
    let slot = host_slot().lock().unwrap();
    if let Some(ctrl) = slot.as_ref() {
        let mut a = ctrl.auth.lock().unwrap();
        let _ = a.store.set_permissions(&endpoint_id, perms)?;
        let live_tx = if a.active_peer_id.as_deref() == Some(endpoint_id.as_str()) {
            if let Some(ap) = &a.active_perms {
                *ap.lock().unwrap() = perms;
            }
            a.active_tx.clone()
        } else {
            None
        };
        drop(a);

        if let Some(tx) = live_tx {
            if let Some(mgr) = file_mgr {
                mgr.set_allow_incoming(perms.allow_files);
                mgr.clipboard().set_enabled(perms.allow_clipboard);
            }
            let _ = tx.send(HostMsg::SessionPermissions {
                allow_input: perms.allow_input,
                allow_files: perms.allow_files,
                allow_clipboard: perms.allow_clipboard,
                allow_mic_gamepads: perms.allow_mic_gamepads,
            });
        }
    } else {
        with_core_state(|state| {
            let mut store = TrustedPeerStore::load(state.data_dir.join("trusted_peers.json"))?;
            let _ = store.set_permissions(&endpoint_id, perms)?;
            Ok(())
        })?;
    }
    drop(slot);
    Ok(list_trusted_peers())
}

pub fn update_stream_geometry(codec: String, width: u32, height: u32, refresh_mhz: u32) {
    let slot = host_slot().lock().unwrap();
    let Some(ctrl) = slot.as_ref() else {
        return;
    };
    let parsed_codec = str_to_codec(&codec);
    let mut st = ctrl.stream.lock().unwrap();
    let changed = st.width != width || st.height != height || st.codec != parsed_codec || st.refresh_mhz != refresh_mhz;
    st.codec = parsed_codec;
    st.width = width;
    st.height = height;
    st.refresh_mhz = refresh_mhz.max(30_000);
    if changed {
        st.stream_gen = st.stream_gen.wrapping_add(1);
        st.force_keyframe = true;
        if let Some(tx) = &st.msg_tx {
            let _ = tx.send(HostMsg::ResizeFrozen(true));
            let _ = tx.send(HostMsg::StreamStart {
                stream_gen: st.stream_gen,
                codec: st.codec,
                width: st.width,
                height: st.height,
                refresh_mhz: st.refresh_mhz,
            });
        }
    }
    if let Ok(mut snap) = ctrl.snapshot.lock() {
        snap.stream_codec = codec_to_str(st.codec).into();
        snap.stream_width = st.width;
        snap.stream_height = st.height;
    };
}

pub fn poll_encoder_control() -> HostEncoderControl {
    let slot = host_slot().lock().unwrap();
    let Some(ctrl) = slot.as_ref() else {
        return HostEncoderControl {
            has_client: false,
            negotiated_codec: "h264".into(),
            target_bitrate_bps: 15_000_000,
            force_keyframe: false,
        };
    };
    let mut st = ctrl.stream.lock().unwrap();
    let force_kf = st.force_keyframe;
    st.force_keyframe = false;
    HostEncoderControl {
        has_client: st.conn.is_some(),
        negotiated_codec: codec_to_str(st.codec).into(),
        target_bitrate_bps: st.abr.current_bps(),
        force_keyframe: force_kf,
    }
}

pub fn submit_video_frame(data: Vec<u8>, capture_ts_us: u64, is_keyframe: bool) -> bool {
    let slot = host_slot().lock().unwrap();
    let Some(ctrl) = slot.as_ref() else {
        return false;
    };

    let mut st = ctrl.stream.lock().unwrap();
    let Some(conn) = st.conn.clone() else {
        return false;
    };

    if st.last_abr_tick.elapsed() >= Duration::from_millis(120) {
        st.last_abr_tick = Instant::now();
        let (_, _, rtt_ms) = describe_path(&conn);
        if rtt_ms > 0.0 {
            st.abr.on_rtt_ms(rtt_ms);
        }
        let kf_n = st.kf_reqs_pending;
        st.kf_reqs_pending = 0;
        for _ in 0..kf_n {
            st.abr.on_keyframe_request();
        }
        st.abr.tick(Instant::now());
    }

    let max_dgram = conn.max_datagram_size().unwrap_or(1160);
    let space = conn.datagram_send_buffer_space();
    if space < data.len() + data.len() / 5 + 4096 {
        st.bp_drops_1s = st.bp_drops_1s.saturating_add(1);
        st.abr.on_backpressure_drop();
        st.force_keyframe = true;
        return false;
    }

    let parity_permille = st.abr.fec_parity_permille();
    let Ok(mut pk) = Packetizer::new(PacketizerConfig {
        max_datagram: max_dgram,
        parity_permille: parity_permille as u32,
        min_parity: 1,
    }) else {
        return false;
    };

    let meta = FrameMeta {
        frame_id: st.frame_id,
        capture_ts_us,
        stream_gen: st.stream_gen,
        flags: VideoFlags(if is_keyframe { VideoFlags::KEYFRAME } else { 0 }),
    };

    let mut scratch = std::mem::take(&mut st.dgram_scratch);
    let mut bytes_sent = 0u64;
    let res = pk.packetize(&data, meta, |d| {
        scratch.clear();
        scratch.extend_from_slice(d);
        let _ = conn.send_datagram(Bytes::copy_from_slice(&scratch));
        bytes_sent += d.len() as u64;
    });
    st.dgram_scratch = scratch;
    if res.is_err() {
        return false;
    }

    st.frame_id = st.frame_id.wrapping_add(1);
    st.sent_frames_1s = st.sent_frames_1s.saturating_add(1);
    st.sent_bytes_1s += bytes_sent;

    if st.last_report.elapsed() >= Duration::from_secs(1) {
        let secs = st.last_report.elapsed().as_secs_f64().max(0.001);
        let fps = (st.sent_frames_1s as f64 / secs).round() as u32;
        let mbps = st.sent_bytes_1s as f64 * 8.0 / 1e6 / secs;
        let target_mbps = st.abr.current_bps() as f64 / 1e6;
        let (badge, label, rtt_ms) = describe_path(&conn);
        let stats_line = format!(
            "[{badge}] {:?} {}x{} | {fps} fps {mbps:.1} Mbps (target {target_mbps:.1}M fec {:.0}%) | bp-drops {}",
            st.codec,
            st.width,
            st.height,
            parity_permille as f64 / 10.0,
            st.bp_drops_1s,
        );
        reach_log::set_section("Live Android Host Stream", &stats_line);
        if let Ok(mut snap) = ctrl.snapshot.lock() {
            snap.path_badge = badge;
            snap.path_label = label;
            snap.rtt_ms = rtt_ms;
            snap.fps = fps;
            snap.mbps = mbps;
            snap.target_bitrate_mbps = target_mbps;
            snap.stats_line = stats_line;
        }
        st.sent_frames_1s = 0;
        st.sent_bytes_1s = 0;
        st.bp_drops_1s = 0;
        st.last_report = Instant::now();
    }
    true
}

#[allow(clippy::too_many_arguments)]
async fn run_android_host(
    device_name: String,
    secret_key: SecretKey,
    relay_mode: RelayMode,
    file_mgr: Arc<reach_files::FileTransferManager>,
    host_codecs: Vec<Codec>,
    auth: Arc<Mutex<AndroidHostAuth>>,
    snapshot: Arc<Mutex<AndroidHostSnapshot>>,
    stream: Arc<Mutex<ActiveHostStream>>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let ep = Endpoint::builder(presets::N0)
        .relay_mode(relay_mode)
        .secret_key(secret_key)
        .alpns(vec![reach_proto::ALPN.to_vec()])
        .transport_config(transport_config())
        .bind()
        .await
        .context("bind Android host endpoint")?;
    let _ = tokio::time::timeout(Duration::from_secs(4), ep.online()).await;

    let addr = ep.addr();
    let ticket = ConnectionTicket {
        endpoint_id: ep.id().to_string(),
        addrs: addr.ip_addrs().copied().collect(),
        relay_url: addr.relay_urls().next().map(|u| u.to_string()),
        host_name: device_name.clone(),
    };
    let ticket_str = ticket.encode()?;
    tracing::info!(
        "Android host online: endpoint_id={}, addrs={:?}, relay={:?}",
        ticket.endpoint_id,
        ticket.addrs,
        ticket.relay_url
    );

    if let Ok(mut a) = auth.lock() {
        a.host_ticket = Some(ticket.clone());
    }
    let _broadcaster = LanBroadcaster::start(ticket);
    if let Ok(mut s) = snapshot.lock() {
        s.hosting = true;
        s.ticket_code = ticket_str;
        s.status_message = "Hosting Android screen (waiting for connection)".into();
    }

    let session_slot: Arc<AsyncMutex<Option<ActiveSessionSlot>>> = Arc::new(AsyncMutex::new(None));

    while !stop.load(Ordering::Relaxed) {
        let incoming = tokio::select! {
            inc = ep.accept() => inc,
            _ = tokio::time::sleep(Duration::from_millis(200)) => {
                let expired = {
                    let mut a = auth.lock().unwrap();
                    if let Some(p) = &a.pairing {
                        if p.is_expired(now_unix_secs()) {
                            a.pairing = None;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                if expired {
                    if let Ok(mut s) = snapshot.lock() {
                        s.pairing_open = false;
                        s.pairing_pin.clear();
                        s.pairing_code.clear();
                        s.qr_size = 0;
                        s.qr_modules.clear();
                    }
                }
                continue;
            }
        };
        let Some(incoming) = incoming else { break };
        let Ok(mut accepting) = incoming.accept() else {
            continue;
        };
        if accepting.alpn().await.is_err() {
            continue;
        }
        let Ok(conn) = accepting.await else {
            continue;
        };

        let device_name_c = device_name.clone();
        let host_codecs_c = host_codecs.clone();
        let auth_c = auth.clone();
        let slot_c = session_slot.clone();
        let snap_c = snapshot.clone();
        let stream_c = stream.clone();
        let file_mgr_c = file_mgr.clone();
        let stop_master = stop.clone();
        tokio::spawn(async move {
            let _ = handle_incoming_conn(
                conn,
                device_name_c,
                host_codecs_c,
                auth_c,
                slot_c,
                snap_c,
                stream_c,
                file_mgr_c,
                stop_master,
            )
            .await;
        });
    }

    let prev = session_slot.lock().await.take();
    if let Some(prev) = prev {
        let _ = prev.msg_tx.send(HostMsg::Error {
            message: "Android host stopped.".into(),
        });
        prev.stop.store(true, Ordering::Relaxed);
        let _ = tokio::time::timeout(Duration::from_secs(2), prev.done_rx).await;
    }
    ep.close().await;
    if let Ok(mut s) = snapshot.lock() {
        *s = default_snapshot();
    }
    Ok(())
}

async fn classify_first_msg(
    conn: &Connection,
) -> Result<(SendStream, RecvStream, FrameDecoder, ClientMsg)> {
    let (send_stream, mut recv_stream) =
        tokio::time::timeout(Duration::from_secs(10), conn.accept_bi())
            .await
            .context("accept_bi timed out")?
            .context("accept_bi")?;

    let mut dec = FrameDecoder::new();
    let mut buf = [0u8; 4096];
    let first = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let n = recv_stream
                .read(&mut buf)
                .await
                .context("read initial ClientMsg")?
                .context("peer closed stream before initial message")?;
            dec.push(&buf[..n]);
            if let Some(m) = dec.next::<ClientMsg>()? {
                return anyhow::Ok(m);
            }
        }
    })
    .await
    .context("initial ClientMsg timed out")??;

    Ok((send_stream, recv_stream, dec, first))
}

#[allow(clippy::too_many_arguments)]
async fn handle_incoming_conn(
    conn: Connection,
    device_name: String,
    host_codecs: Vec<Codec>,
    auth: Arc<Mutex<AndroidHostAuth>>,
    session_slot: Arc<AsyncMutex<Option<ActiveSessionSlot>>>,
    snapshot: Arc<Mutex<AndroidHostSnapshot>>,
    stream: Arc<Mutex<ActiveHostStream>>,
    file_mgr: Arc<reach_files::FileTransferManager>,
    stop_master: Arc<AtomicBool>,
) -> Result<()> {
    let peer_id = conn.remote_id().to_string();
    let (mut send_stream, mut recv_stream, mut dec, first) = classify_first_msg(&conn).await?;

    let authorized = { auth.lock().unwrap().store.is_trusted(&peer_id) };

    if matches!(first, ClientMsg::StatusProbe) {
        let busy = auth.lock().unwrap().active_peer_id.is_some();
        let mut wire = Vec::new();
        encode_frame(
            &HostMsg::StatusReply {
                host_name: device_name,
                busy_with_peer: busy,
                paired: authorized,
            },
            &mut wire,
        )?;
        send_stream.write_all(&wire).await?;
        let _ = send_stream.finish();
        tokio::time::sleep(Duration::from_millis(100)).await;
        return Ok(());
    }

    if !authorized {
        let reply = match first {
            ClientMsg::PairRequest {
                pin,
                device_name: peer_name,
            } => {
                let mut a = auth.lock().unwrap();
                let now = now_unix_secs();
                let res = match a.pairing.as_mut() {
                    None => Err("Pairing is not open on the Android host. Tap Pair New Device first."),
                    Some(sess) => sess.verify_and_consume(&pin, now),
                };
                match res {
                    Ok(()) => {
                        a.pairing = None;
                        let added = a.store.trust_peer(peer_id.clone(), peer_name);
                        drop(a);
                        if let Ok(mut s) = snapshot.lock() {
                            s.pairing_open = false;
                            s.pairing_pin.clear();
                            s.pairing_code.clear();
                            s.qr_size = 0;
                            s.qr_modules.clear();
                        }
                        match added {
                            Ok(_) => HostMsg::PairResult {
                                accepted: true,
                                host_name: device_name.clone(),
                                message: format!("Paired with {device_name}"),
                            },
                            Err(e) => HostMsg::PairResult {
                                accepted: false,
                                host_name: device_name,
                                message: format!("Failed saving trusted peer: {e}"),
                            },
                        }
                    }
                    Err(reason) => HostMsg::PairResult {
                        accepted: false,
                        host_name: device_name,
                        message: reason.to_string(),
                    },
                }
            }
            ClientMsg::Hello { .. } => {
                let open = auth.lock().unwrap().pairing.is_some();
                HostMsg::AuthRequired {
                    host_name: device_name.clone(),
                    pairing_open: open,
                    message: if open {
                        format!("Enter the 6-digit PIN shown on {device_name}.")
                    } else {
                        format!("Pair this device on {device_name} first.")
                    },
                }
            }
            _ => HostMsg::Error {
                message: "Untrusted device; pair first.".into(),
            },
        };
        let mut wire = Vec::new();
        encode_frame(&reply, &mut wire)?;
        send_stream.write_all(&wire).await?;
        let _ = send_stream.finish();
        tokio::time::sleep(Duration::from_millis(150)).await;
        return Ok(());
    }

    let ClientMsg::Hello { caps, .. } = first else {
        anyhow::bail!("unexpected initial message from trusted peer: {first:?}");
    };
    let peer_name = {
        let mut a = auth.lock().unwrap();
        let _ = a.store.touch_last_seen(&peer_id);
        a.store
            .peers()
            .iter()
            .find(|p| p.endpoint_id == peer_id)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| short_id(&peer_id))
    };

    let mut slot = session_slot.lock().await;
    if let Some(prev) = slot.take() {
        let _ = prev.msg_tx.send(HostMsg::TakenOver);
        prev.stop.store(true, Ordering::Relaxed);
        let _ = tokio::time::timeout(Duration::from_secs(2), prev.done_rx).await;
    }

    let sess_stop = Arc::new(AtomicBool::new(false));
    let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
    let (done_tx, done_rx) = oneshot::channel();
    *slot = Some(ActiveSessionSlot {
        peer_id: peer_id.clone(),
        stop: sess_stop.clone(),
        msg_tx: msg_tx.clone(),
        done_rx,
    });
    drop(slot);
    let _done_guard = DoneGuard(Some(done_tx));

    let initial_perms = auth.lock().unwrap().store.permissions_for(&peer_id);
    let active_perms = Arc::new(Mutex::new(initial_perms));

    {
        let mut a = auth.lock().unwrap();
        a.active_peer_id = Some(peer_id.clone());
        a.active_tx = Some(msg_tx.clone());
        a.active_cancel = Some(sess_stop.clone());
        a.active_perms = Some(active_perms.clone());
    }

    let negotiated = choose_android_host_codec(&host_codecs, &caps.codecs);
    let epoch = Instant::now();
    let _ = msg_tx.send(HostMsg::Welcome {
        version: PROTOCOL_VERSION,
        host_name: device_name,
    });
    let _ = msg_tx.send(HostMsg::SessionPermissions {
        allow_input: initial_perms.allow_input,
        allow_files: initial_perms.allow_files,
        allow_clipboard: initial_perms.allow_clipboard,
        allow_mic_gamepads: initial_perms.allow_mic_gamepads,
    });
    file_mgr.set_allow_incoming(initial_perms.allow_files);
    file_mgr.clipboard().set_enabled(initial_perms.allow_clipboard);
    // Android host keeps its fixed device aspect ratio; tell clients to scale/letterbox cleanly.
    let _ = msg_tx.send(HostMsg::MouseMode(MouseMode::Absolute));
    let _ = msg_tx.send(HostMsg::ResizeFrozen(true));

    let (file_tx, mut file_rx) = mpsc::unbounded_channel::<(PathBuf, reach_files::FileTransferPurpose)>();
    let (clip_tx, mut clip_rx) = mpsc::unbounded_channel::<ClipboardOutbound>();

    {
        let mut st = stream.lock().unwrap();
        st.codec = negotiated;
        st.stream_gen = st.stream_gen.wrapping_add(1);
        st.force_keyframe = true;
        st.conn = Some(conn.clone());
        st.msg_tx = Some(msg_tx.clone());
        st.file_tx = Some(file_tx);
        st.clip_tx = Some(clip_tx);
        let _ = msg_tx.send(HostMsg::StreamStart {
            stream_gen: st.stream_gen,
            codec: st.codec,
            width: st.width,
            height: st.height,
            refresh_mhz: st.refresh_mhz,
        });
    }

    if let Ok(mut s) = snapshot.lock() {
        s.active_peer_id = peer_id.clone();
        s.active_peer_name = peer_name.clone();
        s.stream_codec = codec_to_str(negotiated).into();
        s.input_events_injected = 0;
        s.status_message = format!("Streaming to {peer_name}");
    }

    let file_accept = file_mgr.spawn_accept_loop(conn.clone(), sess_stop.clone());
    let file_send_task = {
        let file_mgr = Arc::clone(&file_mgr);
        let conn = conn.clone();
        let sess_stop = sess_stop.clone();
        tokio::spawn(async move {
            while !sess_stop.load(Ordering::Relaxed) {
                tokio::select! {
                    Some((path, purpose)) = file_rx.recv() => {
                        let mgr = Arc::clone(&file_mgr);
                        let c = conn.clone();
                        tokio::spawn(async move {
                            if let Err(e) = mgr.send_file_with_purpose(&c, path, purpose).await {
                                tracing::warn!("Android host file send failed: {e:#}");
                            }
                        });
                    }
                    Some((canon_h, sec_h, payload)) = clip_rx.recv() => {
                        let mgr = Arc::clone(&file_mgr);
                        let c = conn.clone();
                        tokio::spawn(async move {
                            if let Err(e) = mgr.clipboard().send_payload(&c, canon_h, sec_h, payload).await {
                                tracing::debug!("Android host clipboard send failed: {e:#}");
                            }
                        });
                    }
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
            }
        })
    };

    let writer_stop = sess_stop.clone();
    let writer_task = tokio::spawn(async move {
        let mut wire = Vec::with_capacity(4096);
        loop {
            tokio::select! {
                maybe_msg = msg_rx.recv() => {
                    let Some(msg) = maybe_msg else { break };
                    wire.clear();
                    if encode_frame(&msg, &mut wire).is_ok() {
                        if send_stream.write_all(&wire).await.is_err() {
                            break;
                        }
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(25)) => {
                    if writer_stop.load(Ordering::Relaxed) {
                        break;
                    }
                }
            }
        }
        while let Ok(msg) = msg_rx.try_recv() {
            wire.clear();
            if encode_frame(&msg, &mut wire).is_ok() {
                if send_stream.write_all(&wire).await.is_err() {
                    break;
                }
            }
        }
        let _ = send_stream.finish();
        tokio::time::sleep(Duration::from_millis(60)).await;
    });

    let queue = Arc::clone(input_queue());
    let dgram_task = {
        let conn = conn.clone();
        let sess_stop = sess_stop.clone();
        let master_stop = stop_master.clone();
        let queue = Arc::clone(&queue);
        let snap_dgram = Arc::clone(&snapshot);
        let perms_dgram = active_perms.clone();
        tokio::spawn(async move {
            let mut last_abs_seq = 0u32;
            let mut last_rel_seq = 0u32;
            while !sess_stop.load(Ordering::Relaxed) && !master_stop.load(Ordering::Relaxed) {
                let Ok(dgram) = conn.read_datagram().await else {
                    break;
                };
                if !perms_dgram.lock().unwrap().allow_input {
                    continue;
                }
                if let Some(ev) = process_input_datagram(&dgram, &mut last_abs_seq, &mut last_rel_seq) {
                    queue.push(ev);
                    if let Ok(mut s) = snap_dgram.lock() {
                        s.input_events_injected = s.input_events_injected.saturating_add(1);
                    }
                }
            }
        })
    };

    let mut shift_down = false;
    let mut ctrl_buf = [0u8; 8192];
    while !sess_stop.load(Ordering::Relaxed) && !stop_master.load(Ordering::Relaxed) {
        while let Ok(Some(msg)) = dec.next::<ClientMsg>() {
            match msg {
                ClientMsg::SetStreamPrefs { max_bitrate_mbps, .. } => {
                    let bps = (max_bitrate_mbps as u64 * 1_000_000).clamp(3_000_000, 80_000_000);
                    let mut st = stream.lock().unwrap();
                    let capped = bps.min(st.max_bps_cap).max(3_000_000);
                    st.abr.set_max_bps(capped);
                }
                ClientMsg::RequestKeyframe => {
                    let mut st = stream.lock().unwrap();
                    st.force_keyframe = true;
                    st.kf_reqs_pending = st.kf_reqs_pending.saturating_add(1);
                }
                ClientMsg::Ping { client_ts_us } => {
                    let _ = msg_tx.send(HostMsg::Pong {
                        client_ts_us,
                        host_ts_us: epoch.elapsed().as_micros() as u64,
                    });
                }
                ClientMsg::ListPinnedApps => {
                    let _ = msg_tx.send(HostMsg::PinnedApps { apps: Vec::new() });
                }
                ClientMsg::LaunchApp { app_id } | ClientMsg::LaunchAppSeamless { app_id } => {
                    let _ = msg_tx.send(HostMsg::AppLaunchResult {
                        app_id,
                        launched: false,
                        message: "Direct app launching is not supported on Android hosts.".into(),
                    });
                }
                ClientMsg::SetVideoCodec { codec } => {
                    let next = match codec {
                        Some(req) if host_codecs.contains(&req) => req,
                        Some(_) => continue,
                        None => choose_android_host_codec(&host_codecs, &caps.codecs),
                    };
                    let mut st = stream.lock().unwrap();
                    if st.codec != next {
                        st.codec = next;
                        st.stream_gen = st.stream_gen.wrapping_add(1);
                        st.force_keyframe = true;
                        st.abr.on_stream_reset();
                        let _ = msg_tx.send(HostMsg::StreamStart {
                            stream_gen: st.stream_gen,
                            codec: st.codec,
                            width: st.width,
                            height: st.height,
                            refresh_mhz: st.refresh_mhz,
                        });
                        if let Ok(mut s) = snapshot.lock() {
                            s.stream_codec = codec_to_str(st.codec).into();
                        }
                    }
                }
                ClientMsg::RestartHostPc => {
                    let _ = msg_tx.send(HostMsg::AppLaunchResult {
                        app_id: "__restart__".into(),
                        launched: false,
                        message: "Remote PC restart is only supported on Windows hosts.".into(),
                    });
                }
                ClientMsg::Goodbye => {
                    sess_stop.store(true, Ordering::Relaxed);
                    break;
                }
                other => {
                    if !active_perms.lock().unwrap().allow_input {
                        continue;
                    }
                    if let Some(ev) = process_control_input(&other, &mut shift_down) {
                        queue.push(ev);
                        if let Ok(mut s) = snapshot.lock() {
                            s.input_events_injected = s.input_events_injected.saturating_add(1);
                        }
                    }
                }
            }
        }
        if sess_stop.load(Ordering::Relaxed) || stop_master.load(Ordering::Relaxed) {
            break;
        }
        tokio::select! {
            res = recv_stream.read(&mut ctrl_buf) => {
                match res {
                    Ok(Some(n)) => dec.push(&ctrl_buf[..n]),
                    _ => break,
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(100)) => {
                if conn.close_reason().is_some() {
                    break;
                }
            }
        }
    }

    sess_stop.store(true, Ordering::Relaxed);
    {
        let mut st = stream.lock().unwrap();
        st.conn = None;
        st.msg_tx = None;
        st.file_tx = None;
        st.clip_tx = None;
    }
    file_send_task.abort();
    file_accept.abort();
    dgram_task.abort();
    let _ = tokio::time::timeout(Duration::from_millis(350), writer_task).await;
    conn.close(0u32.into(), b"session ended");

    {
        let mut a = auth.lock().unwrap();
        if a.active_peer_id.as_deref() == Some(peer_id.as_str()) {
            a.active_peer_id = None;
            a.active_tx = None;
            a.active_cancel = None;
            a.active_perms = None;
        }
    }
    if let Ok(mut s) = snapshot.lock() {
        s.active_peer_id.clear();
        s.active_peer_name.clear();
        s.fps = 0;
        s.mbps = 0.0;
        s.stats_line.clear();
        if s.hosting {
            s.status_message = "Hosting Android screen (waiting for connection)".into();
        }
    }
    let _ = &caps;
    Ok(())
}

fn mouse_button_str(btn: MouseButton) -> &'static str {
    match btn {
        MouseButton::Left => "left",
        MouseButton::Right => "right",
        MouseButton::Middle => "middle",
        MouseButton::Back => "back",
        MouseButton::Forward => "forward",
    }
}

fn empty_input_event(kind: &str) -> HostInputEvent {
    HostInputEvent {
        kind: kind.into(),
        x: 0.0,
        y: 0.0,
        button: String::new(),
        hid_usage: 0,
        android_keycode: 0,
        down: false,
        text: String::new(),
    }
}

fn process_input_datagram(
    buf: &[u8],
    last_abs_seq: &mut u32,
    last_rel_seq: &mut u32,
) -> Option<HostInputEvent> {
    match kind_of(buf).ok()? {
        DatagramKind::MouseAbs => {
            let ma = MouseAbs::decode(buf).ok()?;
            let delta_seq = ma.seq.wrapping_sub(*last_abs_seq);
            if *last_abs_seq != 0 && (delta_seq == 0 || delta_seq > u32::MAX / 2) {
                return None;
            }
            *last_abs_seq = ma.seq;
            let mut ev = empty_input_event("mouse_abs");
            ev.x = (ma.x as f32) / (u16::MAX as f32);
            ev.y = (ma.y as f32) / (u16::MAX as f32);
            Some(ev)
        }
        DatagramKind::MouseRel => {
            let mr = MouseRel::decode(buf).ok()?;
            let mut sum_x = 0i32;
            let mut sum_y = 0i32;
            let mut any = false;
            for (dx, dy) in mr.unseen_since(*last_rel_seq) {
                sum_x += dx as i32;
                sum_y += dy as i32;
                any = true;
            }
            if mr.newest_seq.wrapping_sub(*last_rel_seq) < u32::MAX / 2 {
                *last_rel_seq = mr.newest_seq;
            }
            if !any || (sum_x == 0 && sum_y == 0) {
                return None;
            }
            let mut ev = empty_input_event("mouse_rel");
            ev.x = sum_x as f32;
            ev.y = sum_y as f32;
            Some(ev)
        }
        _ => None,
    }
}

fn process_control_input(msg: &ClientMsg, shift_down: &mut bool) -> Option<HostInputEvent> {
    match msg {
        ClientMsg::Button { button, down } => {
            let mut ev = empty_input_event("button");
            ev.button = mouse_button_str(*button).into();
            ev.down = *down;
            Some(ev)
        }
        ClientMsg::Scroll { dx, dy } => {
            let mut ev = empty_input_event("scroll");
            ev.x = (*dx as f32) / 120.0;
            ev.y = (*dy as f32) / 120.0;
            Some(ev)
        }
        ClientMsg::Key { usage, down } => {
            if *usage == 0xE1 || *usage == 0xE5 {
                *shift_down = *down;
            }
            let mut ev = empty_input_event("key");
            ev.hid_usage = *usage as u32;
            ev.android_keycode = input::hid_to_android_keycode(*usage).unwrap_or(0);
            ev.down = *down;
            if *down {
                if let Some(ch) = input::hid_to_ascii(*usage, *shift_down) {
                    ev.text = ch.to_string();
                }
            }
            Some(ev)
        }
        ClientMsg::Text(text) if !text.is_empty() => {
            let mut ev = empty_input_event("text");
            ev.text = text.clone();
            Some(ev)
        }
        ClientMsg::ReleaseAll => {
            *shift_down = false;
            Some(empty_input_event("release_all"))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reach_net::fec::Reassembler;
    use reach_proto::control::{ClientCaps, DisplayRequest};

    #[test]
    fn encode_size_preserves_aspect_and_aligns_to_16() {
        // Portrait phone (1080x2400 -> 864x1920 when capped at 1920)
        let (pw, ph) = compute_host_encode_size(1080, 2400, 1920);
        assert_eq!(pw % 16, 0);
        assert_eq!(ph % 16, 0);
        assert_eq!((pw, ph), (864, 1920));

        // Landscape tablet already <= 1920 (1920x1200)
        assert_eq!(compute_host_encode_size(1920, 1200, 1920), (1920, 1200));

        // High-res tablet (2800x1752 -> 1920x1200)
        let (tw, th) = compute_host_encode_size(2800, 1752, 1920);
        assert_eq!((tw, th), (1920, 1200));
        assert_eq!(tw % 16, 0);
        assert_eq!(th % 16, 0);
    }

    #[test]
    fn android_host_quic_video_stream_e2e_roundtrip() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            let host_ep = Endpoint::builder(presets::N0)
                .relay_mode(RelayMode::Disabled)
                .alpns(vec![reach_proto::ALPN.to_vec()])
                .transport_config(transport_config())
                .bind()
                .await
                .unwrap();

            let client_ep = Endpoint::builder(presets::N0)
                .relay_mode(RelayMode::Disabled)
                .alpns(vec![reach_proto::ALPN.to_vec()])
                .transport_config(transport_config())
                .bind()
                .await
                .unwrap();

            let host_addr = host_ep.addr();
            let host_task = tokio::spawn(async move {
                let inc = host_ep.accept().await.unwrap();
                let conn = inc.accept().unwrap().await.unwrap();
                let (mut send, _recv, _dec, first) = classify_first_msg(&conn).await.unwrap();
                assert!(matches!(first, ClientMsg::Hello { .. }));

                let mut wire = Vec::new();
                encode_frame(
                    &HostMsg::Welcome {
                        version: PROTOCOL_VERSION,
                        host_name: "Android-Test-Host".into(),
                    },
                    &mut wire,
                )
                .unwrap();
                encode_frame(&HostMsg::ResizeFrozen(true), &mut wire).unwrap();
                encode_frame(
                    &HostMsg::StreamStart {
                        stream_gen: 1,
                        codec: Codec::H264,
                        width: 720,
                        height: 1280,
                        refresh_mhz: 60_000,
                    },
                    &mut wire,
                )
                .unwrap();
                send.write_all(&wire).await.unwrap();

                let pk = Packetizer::new(PacketizerConfig {
                    max_datagram: conn.max_datagram_size().unwrap_or(1160),
                    parity_permille: 100,
                    min_parity: 1,
                })
                .unwrap();
                let mut pk = pk;
                for frame_id in 0..6u32 {
                    let is_kf = frame_id == 0 || frame_id == 3;
                    let mut payload = vec![0, 0, 0, 1, if is_kf { 0x65 } else { 0x41 }];
                    payload.resize(1500, frame_id as u8);
                    let meta = FrameMeta {
                        frame_id,
                        capture_ts_us: (frame_id as u64) * 16_666,
                        stream_gen: 1,
                        flags: VideoFlags(if is_kf { VideoFlags::KEYFRAME } else { 0 }),
                    };
                    pk.packetize(&payload, meta, |d| {
                        let _ = conn.send_datagram(Bytes::copy_from_slice(d));
                    })
                    .unwrap();
                    tokio::time::sleep(Duration::from_millis(8)).await;
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
            });

            let conn = client_ep.connect(host_addr, reach_proto::ALPN).await.unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            let mut wire = Vec::new();
            encode_frame(
                &ClientMsg::Hello {
                    version: PROTOCOL_VERSION,
                    caps: ClientCaps {
                        codecs: vec![Codec::Hevc, Codec::H264],
                        max_width: 1920,
                        max_height: 1080,
                        cursor_forwarding: true,
                        relative_mouse: true,
                    },
                    display: DisplayRequest {
                        width: 1920,
                        height: 1080,
                        scale_permille: 1000,
                        refresh_mhz: 60_000,
                    },
                },
                &mut wire,
            )
            .unwrap();
            send.write_all(&wire).await.unwrap();

            let mut dec = FrameDecoder::new();
            let mut buf = [0u8; 4096];
            let mut got_welcome = false;
            let mut got_frozen = false;
            let mut got_start = false;
            while !got_welcome || !got_frozen || !got_start {
                let n = recv.read(&mut buf).await.unwrap().unwrap();
                dec.push(&buf[..n]);
                while let Some(hm) = dec.next::<HostMsg>().unwrap() {
                    match hm {
                        HostMsg::Welcome { .. } => got_welcome = true,
                        HostMsg::ResizeFrozen(true) => got_frozen = true,
                        HostMsg::StreamStart {
                            codec: Codec::H264,
                            width: 720,
                            height: 1280,
                            ..
                        } => got_start = true,
                        _ => {}
                    }
                }
            }

            let mut reasm = Reassembler::new();
            let mut received_frames = 0usize;
            let mut saw_keyframe = false;
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && received_frames < 5 {
                let Ok(Ok(d)) =
                    tokio::time::timeout(Duration::from_millis(150), conn.read_datagram()).await
                else {
                    break;
                };
                if let Some(cf) = reasm.push(&d) {
                    if cf.flags.keyframe() {
                        saw_keyframe = true;
                    }
                    received_frames += 1;
                }
            }
            assert!(saw_keyframe, "expected at least one keyframe");
            assert!(received_frames >= 4, "expected >=4 frames, got {received_frames}");
            let _ = host_task.await;
        });
    }

    #[test]
    fn android_host_input_and_clipboard_e2e_roundtrip() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let tmp_inbox = std::env::temp_dir().join(format!("reach-android-host-92-{nanos}"));
            let host_fm = Arc::new(reach_files::FileTransferManager::new(tmp_inbox.clone()));

            let host_ep = Endpoint::builder(presets::N0)
                .relay_mode(RelayMode::Disabled)
                .alpns(vec![reach_proto::ALPN.to_vec()])
                .transport_config(transport_config())
                .bind()
                .await
                .unwrap();
            let client_ep = Endpoint::builder(presets::N0)
                .relay_mode(RelayMode::Disabled)
                .alpns(vec![reach_proto::ALPN.to_vec()])
                .transport_config(transport_config())
                .bind()
                .await
                .unwrap();

            let host_addr = host_ep.addr();
            let q = Arc::new(HostInputQueue::new());
            let q_host = Arc::clone(&q);
            let fm_host = Arc::clone(&host_fm);

            let host_task = tokio::spawn(async move {
                let inc = host_ep.accept().await.unwrap();
                let conn = inc.accept().unwrap().await.unwrap();
                let (mut send, mut recv, mut dec, first) = classify_first_msg(&conn).await.unwrap();
                assert!(matches!(first, ClientMsg::Hello { .. }));

                let stop = Arc::new(AtomicBool::new(false));
                let _accept = fm_host.spawn_accept_loop(conn.clone(), stop.clone());

                let mut wire = Vec::new();
                encode_frame(&HostMsg::MouseMode(MouseMode::Absolute), &mut wire).unwrap();
                send.write_all(&wire).await.unwrap();

                let q_dgram = Arc::clone(&q_host);
                let stop_dgram = Arc::clone(&stop);
                let conn_dgram = conn.clone();
                let d_task = tokio::spawn(async move {
                    let mut last_abs = 0u32;
                    let mut last_rel = 0u32;
                    while !stop_dgram.load(Ordering::Relaxed) {
                        let Ok(Ok(d)) =
                            tokio::time::timeout(Duration::from_millis(120), conn_dgram.read_datagram()).await
                        else {
                            if stop_dgram.load(Ordering::Relaxed) {
                                break;
                            }
                            continue;
                        };
                        if let Some(ev) = process_input_datagram(&d, &mut last_abs, &mut last_rel) {
                            q_dgram.push(ev);
                        }
                    }
                });

                let mut shift = false;
                let mut buf = [0u8; 4096];
                let deadline = Instant::now() + Duration::from_secs(3);
                while Instant::now() < deadline {
                    while let Ok(Some(msg)) = dec.next::<ClientMsg>() {
                        if matches!(msg, ClientMsg::Goodbye) {
                            stop.store(true, Ordering::Relaxed);
                            break;
                        }
                        if let Some(ev) = process_control_input(&msg, &mut shift) {
                            q_host.push(ev);
                        }
                    }
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    match tokio::time::timeout(Duration::from_millis(200), recv.read(&mut buf)).await {
                        Ok(Ok(Some(n))) => dec.push(&buf[..n]),
                        _ => break,
                    }
                }
                stop.store(true, Ordering::Relaxed);
                let _ = d_task.await;
            });

            let conn = client_ep.connect(host_addr, reach_proto::ALPN).await.unwrap();
            let (mut send, _recv) = conn.open_bi().await.unwrap();

            let mut inp = input::AndroidInputState::new();
            let mut wire = Vec::new();
            encode_frame(
                &ClientMsg::Hello {
                    version: PROTOCOL_VERSION,
                    caps: ClientCaps {
                        codecs: vec![Codec::H264],
                        max_width: 1920,
                        max_height: 1080,
                        cursor_forwarding: false,
                        relative_mouse: true,
                    },
                    display: DisplayRequest {
                        width: 1920,
                        height: 1080,
                        scale_permille: 1000,
                        refresh_mhz: 60_000,
                    },
                },
                &mut wire,
            )
            .unwrap();
            encode_frame(&ClientMsg::Button { button: MouseButton::Left, down: true }, &mut wire).unwrap();
            encode_frame(&ClientMsg::Scroll { dx: 0, dy: 240 }, &mut wire).unwrap();
            encode_frame(&ClientMsg::Key { usage: 0x04, down: true }, &mut wire).unwrap();
            encode_frame(&ClientMsg::Text("reach-9.2".into()), &mut wire).unwrap();
            encode_frame(&ClientMsg::ReleaseAll, &mut wire).unwrap();
            send.write_all(&wire).await.unwrap();

            let abs_pkt = inp.encode_abs(0.25, 0.75);
            let rel_pkt = inp.encode_rel(12, -8).unwrap();
            let _ = conn.send_datagram(Bytes::copy_from_slice(&abs_pkt));
            let _ = conn.send_datagram(Bytes::copy_from_slice(&rel_pkt));

            let clip_text = "Clipboard from Linux desktop".to_string();
            let h = reach_files::hash_clipboard_text(&clip_text);
            let client_fm = reach_files::FileTransferManager::new(tmp_inbox.join("client"));
            client_fm
                .clipboard()
                .send_payload(&conn, h, None, reach_files::ClipboardPayload::Text(clip_text.clone()))
                .await
                .unwrap();

            tokio::time::sleep(Duration::from_millis(120)).await;
            let mut bye = Vec::new();
            encode_frame(&ClientMsg::Goodbye, &mut bye).unwrap();
            send.write_all(&bye).await.unwrap();
            let _ = host_task.await;

            let events = q.wait_drain(50);
            assert!(events.iter().any(|e| e.kind == "button" && e.button == "left" && e.down));
            assert!(events.iter().any(|e| e.kind == "scroll" && (e.y - 2.0).abs() < 0.01));
            assert!(events.iter().any(|e| e.kind == "key" && e.android_keycode == 29 && e.text == "a"));
            assert!(events.iter().any(|e| e.kind == "text" && e.text == "reach-9.2"));
            assert!(events.iter().any(|e| e.kind == "release_all"));
            assert!(events.iter().any(|e| e.kind == "mouse_abs" && (e.x - 0.25).abs() < 0.01));
            assert!(events.iter().any(|e| e.kind == "mouse_rel" && (e.x - 12.0).abs() < 0.01 && (e.y + 8.0).abs() < 0.01));

            let inc_clip = host_fm.clipboard().take_incoming().expect("expected incoming clipboard");
            match inc_clip.payload {
                reach_files::ClipboardPayload::Text(t) => assert_eq!(t, clip_text),
                other => panic!("unexpected payload: {other:?}"),
            }
            let _ = std::fs::remove_dir_all(&tmp_inbox);
        });
    }
}
