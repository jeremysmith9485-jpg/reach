use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use eframe::egui;
use hdrhistogram::Histogram;
use iroh::endpoint::{presets, Connection, QuicTransportConfig};
use iroh::Endpoint;
use reach_net::abr::{AbrConfig, AbrController, NetImpairment};
use reach_net::discovery::LanBroadcaster;
use reach_net::fec::{FrameMeta, Packetizer, PacketizerConfig};
use reach_net::ticket::ConnectionTicket;
use reach_net::trust::{
    now_unix_secs, short_id, PairingSession, PairingTicket, TrustedPeerStore,
};
use reach_proto::control::{
    encode_frame, ClientMsg, Codec, DisplayRequest, FrameDecoder, HostMsg, MouseMode,
    MouseModePolicy,
};
use reach_proto::datagram::{self, DatagramKind, MouseAbs, MouseRel, VideoFlags};
use tokio::sync::mpsc;

use crate::identity;
use crate::state::{ActivePairingUi, HostSettings, SharedHandle};
use crate::win::amf::{AmfEncoder, EncoderConfig, Runtime};
use crate::win::capture::{monitor_rect_for_device, Capturer};
use crate::win::gpu_priority;
use crate::win::input::{CursorTracker, InputInjector};
use crate::win::vdd::{self, SoloGuard};

pub struct HostAuth {
    pub store: TrustedPeerStore,
    pub pairing: Option<PairingSession>,
    pub own_loopback_id: Option<String>,
    pub host_ticket: Option<ConnectionTicket>,
    pub active_peer_id: Option<String>,
    pub active_cancel: Option<Arc<AtomicBool>>,
    pub active_tx: Option<mpsc::UnboundedSender<HostMsg>>,
}

pub type HostAuthHandle = Arc<Mutex<HostAuth>>;

impl HostAuth {
    pub fn new(store: TrustedPeerStore, own_loopback_id: Option<String>) -> Self {
        Self {
            store,
            pairing: None,
            own_loopback_id,
            host_ticket: None,
            active_peer_id: None,
            active_cancel: None,
            active_tx: None,
        }
    }
}

pub struct HostController {
    stop: Arc<AtomicBool>,
    auth: HostAuthHandle,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl HostController {
    pub fn start(shared: SharedHandle, settings: HostSettings, ctx: egui::Context) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let store = TrustedPeerStore::load(identity::trusted_peers_path(false))
            .unwrap_or_else(|_| TrustedPeerStore::load(identity::trusted_peers_path(false)).unwrap());
        let own_loopback = Some(identity::loopback_secret_key().public().to_string());
        let auth = Arc::new(Mutex::new(HostAuth::new(store, own_loopback)));

        let stop_bg = stop.clone();
        let auth_bg = auth.clone();
        let thread = std::thread::Builder::new()
            .name("reach-win-host".into())
            .spawn(move || {
                let rt = match tokio::runtime::Runtime::new() {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::error!("tokio runtime init failed: {e:#}");
                        return;
                    }
                };
                if let Err(e) = rt.block_on(run_host(
                    shared.clone(),
                    settings,
                    auth_bg,
                    stop_bg,
                    Some(ctx.clone()),
                    false,
                )) {
                    tracing::error!("host stopped with error: {e:#}");
                    if let Ok(mut g) = shared.lock() {
                        g.status_badge = format!("Host error: {e}");
                        g.hosting = false;
                        g.host_ticket = None;
                        g.host_peer = None;
                        g.active_pairing = None;
                    }
                    ctx.request_repaint();
                }
            })
            .ok();
        Self { stop, auth, thread }
    }

    pub fn start_pairing(&self, shared: &SharedHandle) -> Result<()> {
        let mut a = self.auth.lock().unwrap();
        let Some(ticket) = a.host_ticket.clone() else {
            anyhow::bail!("Host endpoint is still starting; wait a moment and try again.");
        };
        let sess = PairingSession::new_random(PairingSession::DEFAULT_TTL_SECS);
        let pt = PairingTicket {
            ticket,
            pin: sess.pin.clone(),
        };
        let pairing_code = pt.encode()?;
        let (qr_size, qr_modules) = pt.qr_matrix()?;
        let ui_info = ActivePairingUi {
            pin_display: sess.formatted_pin(),
            pairing_code,
            expires_at_unix: sess.expires_at_unix,
            qr_size,
            qr_modules,
        };
        tracing::info!("pairing window opened (PIN expires in {}s)", PairingSession::DEFAULT_TTL_SECS);
        a.pairing = Some(sess);
        drop(a);

        if let Ok(mut g) = shared.lock() {
            g.active_pairing = Some(ui_info);
            g.pairing_feedback = None;
        }
        Ok(())
    }

    pub fn cancel_pairing(&self, shared: &SharedHandle) {
        if let Ok(mut a) = self.auth.lock() {
            a.pairing = None;
        }
        if let Ok(mut g) = shared.lock() {
            g.active_pairing = None;
        }
        tracing::info!("pairing window cancelled");
    }

    pub fn revoke_peer(&self, endpoint_id: &str, shared: &SharedHandle) -> Result<()> {
        let mut a = self.auth.lock().unwrap();
        let _ = a.store.revoke(endpoint_id)?;
        let peers = a.store.peers().to_vec();
        let kick = a.active_peer_id.as_deref() == Some(endpoint_id);
        let tx = if kick { a.active_tx.take() } else { None };
        let cancel = if kick { a.active_cancel.take() } else { None };
        if kick {
            a.active_peer_id = None;
        }
        drop(a);

        if let Some(tx) = tx {
            let _ = tx.send(HostMsg::Error {
                message: "Device access revoked by host.".into(),
            });
        }
        if let Some(cancel) = cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        if let Ok(mut g) = shared.lock() {
            g.trusted_peers = peers;
            if kick {
                g.host_peer = None;
                g.status_badge = "Hosting (waiting for connection)".into();
            }
        }
        tracing::info!("revoked trusted peer {}", short_id(endpoint_id));
        Ok(())
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub fn revoke_peer_offline(endpoint_id: &str, shared: &SharedHandle) -> Result<()> {
    let mut store = TrustedPeerStore::load(identity::trusted_peers_path(false))?;
    store.revoke(endpoint_id)?;
    let peers = store.peers().to_vec();
    if let Ok(mut g) = shared.lock() {
        g.trusted_peers = peers;
    }
    tracing::info!("revoked trusted peer (offline) {}", short_id(endpoint_id));
    Ok(())
}

impl Drop for HostController {
    fn drop(&mut self) {
        self.stop();
    }
}

fn host_computer_name() -> String {
    identity::device_name()
}

fn transport_config() -> QuicTransportConfig {
    QuicTransportConfig::builder()
        .datagram_receive_buffer_size(Some(4 << 20))
        .datagram_send_buffer_size(1 << 20)
        .keep_alive_interval(Duration::from_secs(5))
        .build()
}

fn choose_codec(settings: &HostSettings, client_codecs: &[Codec]) -> Codec {
    if let Some(forced) = settings.codec.forced() {
        if client_codecs.contains(&forced) {
            return forced;
        }
        return forced;
    }
    for pref in [Codec::Av1, Codec::Hevc, Codec::H264] {
        if client_codecs.contains(&pref) {
            return pref;
        }
    }
    Codec::H264
}

fn request_repaint(ctx: Option<&egui::Context>) {
    if let Some(c) = ctx {
        c.request_repaint();
    }
}

pub async fn run_headless_host(
    shared: SharedHandle,
    settings: HostSettings,
    stop: Arc<AtomicBool>,
    is_service: bool,
) -> Result<()> {
    let store = TrustedPeerStore::load(identity::trusted_peers_path(is_service))
        .unwrap_or_else(|_| TrustedPeerStore::load(identity::trusted_peers_path(is_service)).unwrap());
    let auth = Arc::new(Mutex::new(HostAuth::new(store, None)));
    run_host(shared, settings, auth, stop, None, is_service).await
}

async fn run_host(
    shared: SharedHandle,
    settings: HostSettings,
    auth: HostAuthHandle,
    stop: Arc<AtomicBool>,
    egui_ctx: Option<egui::Context>,
    is_service: bool,
) -> Result<()> {
    let secret = identity::device_secret_key(is_service);
    let ep = Endpoint::builder(presets::N0)
        .secret_key(secret)
        .alpns(vec![reach_proto::ALPN.to_vec()])
        .transport_config(transport_config())
        .bind()
        .await
        .context("bind iroh host endpoint")?;
    let _ = tokio::time::timeout(Duration::from_secs(4), ep.online()).await;

    let addr = ep.addr();
    let ticket = ConnectionTicket {
        endpoint_id: ep.id().to_string(),
        addrs: addr.ip_addrs().copied().collect(),
        relay_url: addr.relay_urls().next().map(|u| u.to_string()),
        host_name: host_computer_name(),
    };
    let ticket_str = ticket.encode()?;
    tracing::info!("hosting started; endpoint_id={}, addrs={:?}", ticket.endpoint_id, ticket.addrs);

    if let Ok(mut a) = auth.lock() {
        a.host_ticket = Some(ticket.clone());
    }

    if is_service {
        crate::win::service::write_service_status(Some(&ticket_str), "Hosting (waiting for connection)");
    }

    let _broadcaster = LanBroadcaster::start(ticket);
    if let Ok(mut g) = shared.lock() {
        g.hosting = true;
        g.host_ticket = Some(ticket_str.clone());
        g.status_badge = "Hosting (waiting for connection)".into();
        g.host_stats_line.clear();
    }
    request_repaint(egui_ctx.as_ref());

    while !stop.load(Ordering::Relaxed) {
        let incoming = tokio::select! {
            inc = ep.accept() => inc,
            _ = tokio::time::sleep(Duration::from_millis(200)) => {
                // Clear expired pairing session from UI automatically.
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
                    if let Ok(mut g) = shared.lock() {
                        g.active_pairing = None;
                    }
                    request_repaint(egui_ctx.as_ref());
                }
                continue;
            }
        };
        let Some(incoming) = incoming else { break };
        let mut accepting = match incoming.accept() {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!("accept error: {e:#}");
                continue;
            }
        };
        let _alpn = match accepting.alpn().await {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!("alpn error: {e:#}");
                continue;
            }
        };
        let conn = match accepting.await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("handshake failed: {e:#}");
                continue;
            }
        };

        let peer_id = conn.remote_id().to_string();
        let authorized = {
            let mut a = auth.lock().unwrap();
            if is_service {
                if let Ok(fresh) = TrustedPeerStore::load(identity::trusted_peers_path(true)) {
                    a.store = fresh;
                }
            }
            let is_trusted = a.store.is_trusted(&peer_id);
            let is_loopback = a.own_loopback_id.as_deref() == Some(peer_id.as_str());
            if is_trusted {
                a.store.touch_last_seen(&peer_id);
            }
            is_trusted || is_loopback
        };

        if !authorized {
            tracing::warn!("unpaired peer attempted connect: {}", short_id(&peer_id));
            let auth_c = auth.clone();
            let shared_c = shared.clone();
            let ctx_c = egui_ctx.clone();
            tokio::spawn(async move {
                if let Err(e) = handle_untrusted_peer(conn, auth_c, shared_c, ctx_c).await {
                    tracing::debug!("untrusted peer closed: {e:#}");
                }
            });
            continue;
        }

        // Authorized peer: take over any currently active stream cleanly.
        let (prev_tx, prev_cancel) = {
            let mut a = auth.lock().unwrap();
            (a.active_tx.take(), a.active_cancel.take())
        };
        if let Some(tx) = prev_tx {
            let _ = tx.send(HostMsg::TakenOver);
        }
        if let Some(prev) = prev_cancel {
            prev.store(true, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let sess_stop = Arc::new(AtomicBool::new(false));
        let (msg_tx, msg_rx) = mpsc::unbounded_channel::<HostMsg>();
        {
            let mut a = auth.lock().unwrap();
            a.active_peer_id = Some(peer_id);
            a.active_cancel = Some(sess_stop.clone());
            a.active_tx = Some(msg_tx.clone());
        }

        let shared_c = shared.clone();
        let settings_c = settings.clone();
        let stop_master = stop.clone();
        let ctx_c = egui_ctx.clone();
        let svc_ticket = ticket_str.clone();
        let auth_done = auth.clone();
        let sess_stop_done = sess_stop.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_session(
                conn,
                shared_c.clone(),
                settings_c,
                sess_stop,
                stop_master,
                msg_tx,
                msg_rx,
                ctx_c.clone(),
                is_service,
            )
            .await
            {
                tracing::warn!("session ended with error: {e:#}");
            }
            if let Ok(mut a) = auth_done.lock() {
                if a.active_cancel
                    .as_ref()
                    .is_some_and(|c| Arc::ptr_eq(c, &sess_stop_done))
                {
                    a.active_peer_id = None;
                    a.active_cancel = None;
                    a.active_tx = None;
                }
            }
            if is_service {
                crate::win::service::write_service_status(Some(&svc_ticket), "Hosting (waiting for connection)");
            }
            if let Ok(mut g) = shared_c.lock() {
                if g.hosting {
                    g.host_peer = None;
                    g.status_badge = "Hosting (waiting for connection)".into();
                }
            }
            request_repaint(ctx_c.as_ref());
        });
    }

    let prev_cancel = {
        let mut a = auth.lock().unwrap();
        a.pairing = None;
        a.host_ticket = None;
        a.active_peer_id = None;
        a.active_tx = None;
        a.active_cancel.take()
    };
    if let Some(prev) = prev_cancel {
        prev.store(true, Ordering::Relaxed);
    }
    ep.close().await;
    if is_service {
        crate::win::service::write_service_status(None, "Stopped");
    }
    if let Ok(mut g) = shared.lock() {
        g.hosting = false;
        g.host_ticket = None;
        g.host_peer = None;
        g.active_pairing = None;
        g.status_badge = "Idle".into();
    }
    request_repaint(egui_ctx.as_ref());
    tracing::info!("hosting stopped");
    Ok(())
}

/// Handle a connection from an unpaired `EndpointId`: process `PairRequest` against the active
/// one-time PIN or reject `Hello` with `HostMsg::AuthRequired` without disturbing any live stream.
pub async fn handle_untrusted_peer(
    conn: Connection,
    auth: HostAuthHandle,
    shared: SharedHandle,
    egui_ctx: Option<egui::Context>,
) -> Result<()> {
    let peer_id = conn.remote_id().to_string();
    let (mut send_stream, mut recv_stream) = tokio::time::timeout(
        Duration::from_secs(10),
        conn.accept_bi(),
    )
    .await
    .context("accept_bi untrusted timed out")?
    .context("accept_bi untrusted")?;

    let mut dec = FrameDecoder::new();
    let mut buf = [0u8; 4096];
    let first = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let n = recv_stream
                .read(&mut buf)
                .await
                .context("read untrusted msg")?
                .context("untrusted peer closed stream")?;
            dec.push(&buf[..n]);
            if let Some(m) = dec.next::<ClientMsg>()? {
                return anyhow::Ok(m);
            }
        }
    })
    .await
    .context("untrusted handshake timed out")??;

    let host_name = host_computer_name();
    let reply = match first {
        ClientMsg::PairRequest { pin, device_name } => {
            let mut a = auth.lock().unwrap();
            let now = now_unix_secs();
            let result = match a.pairing.as_mut() {
                None => Err("Pairing is not currently open on the host. Click 'Pair New Device' on the host first."),
                Some(sess) => sess.verify_and_consume(&pin, now),
            };
            match result {
                Ok(()) => {
                    a.pairing = None;
                    let added = a.store.trust_peer(peer_id.clone(), device_name);
                    let peers = a.store.peers().to_vec();
                    drop(a);
                    if let Ok(mut g) = shared.lock() {
                        g.active_pairing = None;
                        g.trusted_peers = peers;
                        match &added {
                            Ok(p) => {
                                g.pairing_feedback = Some((
                                    true,
                                    format!("Paired new device: {} ({})", p.name, short_id(&p.endpoint_id)),
                                ));
                            }
                            Err(e) => {
                                g.pairing_feedback =
                                    Some((false, format!("Failed saving trusted peer: {e}")));
                            }
                        }
                    }
                    request_repaint(egui_ctx.as_ref());
                    match added {
                        Ok(p) => {
                            tracing::info!("paired device {} ({})", p.name, short_id(&p.endpoint_id));
                            HostMsg::PairResult {
                                accepted: true,
                                host_name,
                                message: format!("Paired with {}", host_computer_name()),
                            }
                        }
                        Err(e) => HostMsg::PairResult {
                            accepted: false,
                            host_name,
                            message: format!("Host failed storing trusted device: {e}"),
                        },
                    }
                }
                Err(reason) => {
                    let locked_or_expired = a
                        .pairing
                        .as_ref()
                        .is_some_and(|s| s.is_expired(now) || s.failed_attempts >= PairingSession::MAX_FAILED_ATTEMPTS);
                    if locked_or_expired {
                        a.pairing = None;
                        drop(a);
                        if let Ok(mut g) = shared.lock() {
                            g.active_pairing = None;
                        }
                        request_repaint(egui_ctx.as_ref());
                    }
                    tracing::warn!("rejected pairing from {}: {reason}", short_id(&peer_id));
                    HostMsg::PairResult {
                        accepted: false,
                        host_name,
                        message: reason.to_string(),
                    }
                }
            }
        }
        ClientMsg::Hello { .. } => {
            let pairing_open = {
                let mut a = auth.lock().unwrap();
                if let Some(s) = &a.pairing {
                    if s.is_expired(now_unix_secs()) {
                        a.pairing = None;
                        false
                    } else {
                        true
                    }
                } else {
                    false
                }
            };
            let message = if pairing_open {
                format!("Device not paired yet. Enter the 6-digit PIN shown on {host_name}.")
            } else {
                format!("Device not paired with {host_name}. Click 'Pair New Device' on the host to get a PIN.")
            };
            HostMsg::AuthRequired {
                host_name,
                pairing_open,
                message,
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
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_session(
    conn: Connection,
    shared: SharedHandle,
    settings: HostSettings,
    sess_stop: Arc<AtomicBool>,
    master_stop: Arc<AtomicBool>,
    msg_tx: mpsc::UnboundedSender<HostMsg>,
    mut msg_rx: mpsc::UnboundedReceiver<HostMsg>,
    egui_ctx: Option<egui::Context>,
    is_service: bool,
) -> Result<()> {
    let peer = conn.remote_id().to_string();
    tracing::info!("client connected: {peer}");
    if let Ok(mut g) = shared.lock() {
        g.host_peer = Some(peer.clone());
        g.status_badge = format!("Streaming to {}...", &peer[..8.min(peer.len())]);
    }
    request_repaint(egui_ctx.as_ref());

    let (mut send_stream, mut recv_stream) = conn.accept_bi().await.context("accept_bi control")?;

    // Read ClientMsg::Hello first.
    let mut decoder = FrameDecoder::new();
    let mut buf = [0u8; 8192];
    let hello = loop {
        let n = recv_stream
            .read(&mut buf)
            .await
            .context("read Hello")?
            .context("client closed before Hello")?;
        decoder.push(&buf[..n]);
        if let Some(m) = decoder.next::<ClientMsg>()? {
            break m;
        }
    };

    let (caps, initial_display) = match hello {
        ClientMsg::Hello { version, caps, display } => {
            let (dw, dh) = (display.width, display.height);
            tracing::info!("Hello v{version}: codecs={:?} display={dw}x{dh}", caps.codecs);
            (caps, display)
        }
        other => anyhow::bail!("expected Hello, got {other:?}"),
    };

    let codec = choose_codec(&settings, &caps.codecs);
    let (target_device, is_virtual) = {
        let mut dev = settings.target_device.clone();
        let monitors = vdd::list_monitors();
        if dev.is_empty() || !monitors.iter().any(|m| m.entry.device_name == dev) {
            dev = monitors
                .iter()
                .find(|m| m.entry.is_virtual)
                .or_else(|| monitors.first())
                .map(|m| m.entry.device_name.clone())
                .unwrap_or_else(|| r"\\.\DISPLAY1".into());
        }
        let is_virt = monitors
            .iter()
            .find(|m| m.entry.device_name == dev)
            .map(|m| m.entry.is_virtual)
            .unwrap_or(false);
        (dev, is_virt)
    };

    // Optional solo virtual display + initial resize.
    let _solo_guard = if is_virtual && settings.solo_virtual_display {
        match SoloGuard::enter_virtual_only() {
            Ok(g) => Some(g),
            Err(e) => {
                tracing::warn!("could not activate solo virtual display: {e:#}");
                None
            }
        }
    } else {
        None
    };

    if is_virtual && settings.live_resize_virtual {
        if let Err(e) = vdd::set_mode(initial_display.width, initial_display.height, 60) {
            tracing::warn!("initial VDD resize failed: {e:#}");
            if format!("{e:#}").contains("SETMODE_ACCESS_DENIED") {
                if let Ok(mut g) = shared.lock() {
                    g.vdd_needs_update = true;
                }
            }
        }
    }

    let _ = msg_tx.send(HostMsg::Welcome {
        version: reach_proto::PROTOCOL_VERSION,
        host_name: host_computer_name(),
    });

    // Spawn control writer task.
    let writer_stop = sess_stop.clone();
    let writer_task = tokio::spawn(async move {
        let mut wire = Vec::with_capacity(4096);
        while !writer_stop.load(Ordering::Relaxed) {
            let Some(msg) = msg_rx.recv().await else { break };
            wire.clear();
            if encode_frame(&msg, &mut wire).is_err() {
                continue;
            }
            if send_stream.write_all(&wire).await.is_err() {
                break;
            }
        }
    });

    let epoch = Instant::now();
    let injector = Arc::new(Mutex::new(InputInjector::default()));
    let force_keyframe = Arc::new(AtomicBool::new(true));
    let abr_kf_reqs = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let force_resize_now = Arc::new(AtomicBool::new(false));
    let mouse_policy = Arc::new(Mutex::new(MouseModePolicy::Auto));
    let pending_resize: Arc<Mutex<Option<(DisplayRequest, Instant)>>> = Arc::new(Mutex::new(None));

    // Spawn datagram reader task (mouse abs/rel).
    let dgram_task = {
        let conn = conn.clone();
        let injector = injector.clone();
        let target_dev = target_device.clone();
        let sess_stop = sess_stop.clone();
        let master_stop = master_stop.clone();
        tokio::spawn(async move {
            let mut mon_rect = monitor_rect_for_device(&target_dev);
            let mut last_rect_refresh = Instant::now();
            while !sess_stop.load(Ordering::Relaxed) && !master_stop.load(Ordering::Relaxed) {
                let Ok(d) = conn.read_datagram().await else { break };
                if last_rect_refresh.elapsed() > Duration::from_secs(1) {
                    mon_rect = monitor_rect_for_device(&target_dev);
                    last_rect_refresh = Instant::now();
                    if is_service {
                        crate::win::service::attach_to_input_desktop();
                    }
                }
                match datagram::kind_of(&d) {
                    Ok(DatagramKind::MouseAbs) => {
                        if let Ok(m) = MouseAbs::decode(&d) {
                            injector.lock().unwrap().inject_abs(m, mon_rect);
                        }
                    }
                    Ok(DatagramKind::MouseRel) => {
                        if let Ok(m) = MouseRel::decode(&d) {
                            injector.lock().unwrap().inject_rel(&m);
                        }
                    }
                    _ => {}
                }
            }
        })
    };

    // Spawn control reader task.
    let ctrl_task = {
        let injector = injector.clone();
        let force_keyframe = force_keyframe.clone();
        let abr_kf_reqs = abr_kf_reqs.clone();
        let force_resize_now = force_resize_now.clone();
        let mouse_policy = mouse_policy.clone();
        let pending_resize = pending_resize.clone();
        let msg_tx = msg_tx.clone();
        let sess_stop = sess_stop.clone();
        let master_stop = master_stop.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            while !sess_stop.load(Ordering::Relaxed) && !master_stop.load(Ordering::Relaxed) {
                let n = match recv_stream.read(&mut buf).await {
                    Ok(Some(n)) => n,
                    _ => break,
                };
                decoder.push(&buf[..n]);
                while let Ok(Some(msg)) = decoder.next::<ClientMsg>() {
                    match msg {
                        ClientMsg::Hello { .. } | ClientMsg::PairRequest { .. } => {}
                        ClientMsg::Resize(req) => {
                            *pending_resize.lock().unwrap() = Some((req, Instant::now()));
                        }
                        ClientMsg::ForceResize => {
                            force_resize_now.store(true, Ordering::Relaxed);
                            if let Ok(mut g) = pending_resize.lock() {
                                if let Some((_, ts)) = g.as_mut() {
                                    *ts = Instant::now() - Duration::from_secs(1);
                                }
                            }
                        }
                        ClientMsg::Key { usage, down } => {
                            injector.lock().unwrap().inject_key(usage, down);
                        }
                        ClientMsg::Button { button, down } => {
                            injector.lock().unwrap().inject_button(button, down);
                        }
                        ClientMsg::Scroll { dx, dy } => {
                            injector.lock().unwrap().inject_scroll(dx, dy);
                        }
                        ClientMsg::Text(_) => {}
                        ClientMsg::ReleaseAll => {
                            injector.lock().unwrap().release_all();
                        }
                        ClientMsg::SetMouseModePolicy(pol) => {
                            *mouse_policy.lock().unwrap() = pol;
                        }
                        ClientMsg::RequestKeyframe => {
                            force_keyframe.store(true, Ordering::Relaxed);
                            abr_kf_reqs.fetch_add(1, Ordering::Relaxed);
                        }
                        ClientMsg::Ping { client_ts_us } => {
                            let _ = msg_tx.send(HostMsg::Pong {
                                client_ts_us,
                                host_ts_us: epoch.elapsed().as_micros() as u64,
                            });
                        }
                        ClientMsg::Goodbye => {
                            sess_stop.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                }
            }
            sess_stop.store(true, Ordering::Relaxed);
        })
    };

    // Optional WASAPI Loopback -> Opus 5ms audio stream.
    let audio_thread = if settings.enable_audio {
        Some(crate::win::audio::spawn_host_audio_thread(
            conn.clone(),
            shared.clone(),
            epoch,
            sess_stop.clone(),
            master_stop.clone(),
            egui_ctx.clone(),
        ))
    } else {
        None
    };

    // Capture + Encode thread.
    let enc_thread = {
        let conn = conn.clone();
        let shared = shared.clone();
        let settings = settings.clone();
        let sess_stop = sess_stop.clone();
        let master_stop = master_stop.clone();
        let msg_tx = msg_tx.clone();
        let target_dev = target_device.clone();
        let egui_ctx = egui_ctx.clone();
        let abr_kf_reqs = abr_kf_reqs.clone();
        std::thread::Builder::new()
            .name("reach-host-capture".into())
            .spawn(move || {
                if let Err(e) = capture_encode_loop(
                    conn,
                    shared,
                    settings,
                    target_dev,
                    is_virtual,
                    codec,
                    epoch,
                    sess_stop.clone(),
                    master_stop,
                    msg_tx,
                    force_keyframe,
                    abr_kf_reqs,
                    force_resize_now,
                    mouse_policy,
                    pending_resize,
                    egui_ctx,
                    is_service,
                ) {
                    tracing::error!("capture/encode loop error: {e:#}");
                    sess_stop.store(true, Ordering::Relaxed);
                }
            })?
    };

    while !sess_stop.load(Ordering::Relaxed) && !master_stop.load(Ordering::Relaxed) {
        if conn.close_reason().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    sess_stop.store(true, Ordering::Relaxed);
    injector.lock().unwrap().release_all();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = enc_thread.join();
        if let Some(a) = audio_thread {
            let _ = a.join();
        }
    })
    .await;
    dgram_task.abort();
    ctrl_task.abort();
    writer_task.abort();
    conn.close(0u32.into(), b"session ended");
    if let Ok(mut g) = shared.lock() {
        g.host_resize_frozen = false;
        g.host_fullscreen_app = None;
        g.host_audio_stats.clear();
    }
    tracing::info!("session with {peer} closed");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn capture_encode_loop(
    conn: Connection,
    shared: SharedHandle,
    settings: HostSettings,
    target_device: String,
    is_virtual: bool,
    codec: Codec,
    epoch: Instant,
    sess_stop: Arc<AtomicBool>,
    master_stop: Arc<AtomicBool>,
    msg_tx: mpsc::UnboundedSender<HostMsg>,
    force_keyframe: Arc<AtomicBool>,
    abr_kf_reqs: Arc<std::sync::atomic::AtomicU64>,
    force_resize_now: Arc<AtomicBool>,
    mouse_policy: Arc<Mutex<MouseModePolicy>>,
    pending_resize: Arc<Mutex<Option<(DisplayRequest, Instant)>>>,
    egui_ctx: Option<egui::Context>,
    is_service: bool,
) -> Result<()> {
    if is_service {
        crate::win::service::attach_to_input_desktop();
    }
    let mut cap = Capturer::open(settings.capture_backend, &target_device)?;
    tracing::info!("host capturer adapter: {}", cap.adapter_name());
    if settings.gpu_priority {
        gpu_priority::raise(cap.device());
    }
    let rt = Runtime::load()?;
    let max_bps = (settings.bitrate_mbps as u64 * 1_000_000).max(3_000_000);
    let mut abr = AbrController::new(AbrConfig {
        min_bps: 3_000_000,
        max_bps,
        initial_bps: max_bps,
    });
    let mut net_sim = settings.net_sim.config().map(NetImpairment::new);
    let mut last_abr_tick = Instant::now();

    let (mut cur_w, mut cur_h) = cap.size();
    let mut enc = AmfEncoder::new(
        &rt,
        cap.device(),
        &EncoderConfig {
            codec,
            width: cur_w & !1,
            height: cur_h & !1,
            fps: 60,
            bitrate: abr.current_bps(),
        },
        true,
    )?;

    let mut stream_gen: u8 = 0;
    let _ = msg_tx.send(HostMsg::StreamStart {
        stream_gen,
        codec,
        width: cur_w & !1,
        height: cur_h & !1,
        refresh_mhz: 60_000,
    });

    let mut frame_id = 0u32;
    let mut gen_frames = 0u64;
    let mut bits = Vec::with_capacity(512 * 1024);
    let mut dgram_buf = Vec::with_capacity(1500);
    let mut cursor = CursorTracker::new();
    let mut cursor_msgs = Vec::new();
    let mut last_cursor_poll = Instant::now();
    let mut last_sent_policy = MouseModePolicy::Auto;

    let mut h_enc = Histogram::<u64>::new_with_bounds(1, 10_000_000, 3)?;
    let mut sent_frames = 0u64;
    let mut dropped_bp = 0u64;
    let mut sent_bytes = 0u64;
    let mut last_report = Instant::now();
    let mut last_rect = monitor_rect_for_device(&target_device);
    let mut last_fs_poll = Instant::now() - Duration::from_secs(1);
    let mut resize_frozen = false;
    let mut deferred_resize: Option<DisplayRequest> = None;

    while !sess_stop.load(Ordering::Relaxed) && !master_stop.load(Ordering::Relaxed) {
        // Poll fullscreen app freeze state & apply debounced live resize requests.
        if is_virtual && settings.live_resize_virtual {
            if settings.freeze_on_fullscreen && last_fs_poll.elapsed() >= Duration::from_millis(250) {
                last_fs_poll = Instant::now();
                if is_service {
                    crate::win::service::attach_to_input_desktop();
                }
                let fs_app = crate::win::fullscreen::detect_fullscreen_on_monitor(last_rect);
                let now_frozen = fs_app.is_some();
                if now_frozen != resize_frozen {
                    resize_frozen = now_frozen;
                    let _ = msg_tx.send(HostMsg::ResizeFrozen(resize_frozen));
                    tracing::info!(
                        "virtual display resize_frozen={resize_frozen} (app={fs_app:?})"
                    );
                    if let Ok(mut g) = shared.lock() {
                        g.host_resize_frozen = resize_frozen;
                        g.host_fullscreen_app = fs_app;
                    }
                    request_repaint(egui_ctx.as_ref());
                } else if resize_frozen {
                    if let Ok(mut g) = shared.lock() {
                        if g.host_fullscreen_app != fs_app {
                            g.host_fullscreen_app = fs_app;
                        }
                    }
                }
            }

            let forced = force_resize_now.swap(false, Ordering::Relaxed);
            let due = {
                let mut g = pending_resize.lock().unwrap();
                if let Some((req, at)) = *g {
                    if at.elapsed() >= Duration::from_millis(250) || forced {
                        *g = None;
                        Some(req)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(req) = due {
                if resize_frozen && !forced {
                    deferred_resize = Some(req);
                } else {
                    deferred_resize = None;
                    let rw = (req.width & !1).clamp(640, 7680);
                    let rh = (req.height & !1).clamp(480, 4320);
                    if (rw, rh) != (cur_w & !1, cur_h & !1) {
                        if let Err(e) = vdd::set_mode(rw, rh, 60) {
                            tracing::warn!("live resize to {rw}x{rh} failed: {e:#}");
                            if format!("{e:#}").contains("SETMODE_ACCESS_DENIED") {
                                if let Ok(mut g) = shared.lock() {
                                    g.vdd_needs_update = true;
                                }
                            }
                        } else {
                            last_rect = monitor_rect_for_device(&target_device);
                        }
                    }
                }
            } else if (!resize_frozen || forced) && deferred_resize.is_some() {
                if let Some(req) = deferred_resize.take() {
                    let rw = (req.width & !1).clamp(640, 7680);
                    let rh = (req.height & !1).clamp(480, 4320);
                    if (rw, rh) != (cur_w & !1, cur_h & !1) {
                        if let Err(e) = vdd::set_mode(rw, rh, 60) {
                            tracing::warn!("deferred resize to {rw}x{rh} failed: {e:#}");
                            if format!("{e:#}").contains("SETMODE_ACCESS_DENIED") {
                                if let Ok(mut g) = shared.lock() {
                                    g.vdd_needs_update = true;
                                }
                            }
                        } else {
                            last_rect = monitor_rect_for_device(&target_device);
                        }
                    }
                }
            }
        }

        // Poll cursor shape & mode even when desktop is static.
        if last_cursor_poll.elapsed() >= Duration::from_millis(16) {
            last_cursor_poll = Instant::now();
            let pol = *mouse_policy.lock().unwrap();
            cursor_msgs.clear();
            cursor.poll(last_rect, &mut cursor_msgs);
            for m in cursor_msgs.drain(..) {
                let _ = msg_tx.send(m);
            }
            if pol != last_sent_policy {
                last_sent_policy = pol;
                match pol {
                    MouseModePolicy::ForceAbsolute => {
                        let _ = msg_tx.send(HostMsg::MouseMode(MouseMode::Absolute));
                    }
                    MouseModePolicy::ForceRelative => {
                        let _ = msg_tx.send(HostMsg::MouseMode(MouseMode::Relative));
                    }
                    MouseModePolicy::Auto => {}
                }
            }
        }

        // Periodic ABR evaluation (queueing delay + keyframe loss requests + bufferbloat drops).
        if settings.adaptive_bitrate && last_abr_tick.elapsed() >= Duration::from_millis(250) {
            last_abr_tick = Instant::now();
            let kfs = abr_kf_reqs.swap(0, Ordering::Relaxed);
            for _ in 0..kfs {
                abr.on_keyframe_request();
            }
            if let Some(rtt) = conn.paths().iter().find(|p| p.is_selected()).map(|p| p.rtt()) {
                abr.on_rtt_ms(rtt.as_secs_f64() * 1e3);
            }
            if let Some(new_bps) = abr.tick(Instant::now()) {
                enc.set_bitrate(new_bps);
                tracing::info!(
                    "ABR {} -> {:.1} Mbps (fec {}%)",
                    abr.state_label(),
                    new_bps as f64 / 1e6,
                    abr.fec_parity_permille() as f64 / 10.0
                );
            }
        }

        let Some(frame) = cap.acquire(16)? else {
            continue;
        };

        let fw = frame.width & !1;
        let fh = frame.height & !1;
        if (fw, fh) != (cur_w & !1, cur_h & !1) && fw >= 64 && fh >= 64 {
            cur_w = fw;
            cur_h = fh;
            stream_gen = stream_gen.wrapping_add(1);
            gen_frames = 0;
            enc = AmfEncoder::new(
                &rt,
                cap.device(),
                &EncoderConfig {
                    codec,
                    width: cur_w,
                    height: cur_h,
                    fps: 60,
                    bitrate: abr.current_bps(),
                },
                true,
            )?;
            force_keyframe.store(true, Ordering::Relaxed);
            let _ = msg_tx.send(HostMsg::StreamStart {
                stream_gen,
                codec,
                width: cur_w,
                height: cur_h,
                refresh_mhz: 60_000,
            });
            last_rect = monitor_rect_for_device(&target_device);
        }

        let cap_ts = epoch.elapsed().as_micros() as u64;
        let t_enc0 = Instant::now();
        // Force IDR on frame 0 and frame 4 of every stream generation so cold GPU decoders lock on cleanly.
        let req_kf = force_keyframe.swap(false, Ordering::Relaxed) || gen_frames == 4;
        let is_kf = enc.encode_texture(&frame.texture, req_kf, &mut bits)?;
        let _ = h_enc.record(t_enc0.elapsed().as_micros().max(1) as u64);

        let max_dgram = conn.max_datagram_size().unwrap_or(1160);
        let space = conn.datagram_send_buffer_space();
        // Drop frame rather than building bufferbloat if socket send buffer is nearly full.
        if space < bits.len() + bits.len() / 5 + 4096 {
            dropped_bp += 1;
            abr.on_backpressure_drop();
            force_keyframe.store(true, Ordering::Relaxed);
            continue;
        }

        let parity_permille = if settings.adaptive_bitrate {
            abr.fec_parity_permille()
        } else {
            100
        };
        let mut pk = Packetizer::new(PacketizerConfig {
            max_datagram: max_dgram,
            parity_permille: parity_permille as u32,
            min_parity: 1,
        })?;
        let meta = FrameMeta {
            frame_id,
            capture_ts_us: cap_ts,
            stream_gen,
            flags: VideoFlags(if is_kf { VideoFlags::KEYFRAME } else { 0 }),
        };
        pk.packetize(&bits, meta, |d| {
            let now = Instant::now();
            if let Some(sim) = net_sim.as_mut() {
                if sim.should_drop(d.len(), now) {
                    return;
                }
            }
            dgram_buf.clear();
            dgram_buf.extend_from_slice(d);
            let _ = conn.send_datagram(Bytes::copy_from_slice(&dgram_buf));
            sent_bytes += d.len() as u64;
        })?;
        sent_frames += 1;
        gen_frames += 1;
        frame_id = frame_id.wrapping_add(1);

        if last_report.elapsed() >= Duration::from_secs(1) {
            let secs = last_report.elapsed().as_secs_f64();
            let mbps = sent_bytes as f64 * 8.0 / 1e6 / secs;
            let p50 = h_enc.value_at_quantile(0.5) as f64 / 1e3;
            let p99 = h_enc.value_at_quantile(0.99) as f64 / 1e3;
            let sim_tag = net_sim
                .as_ref()
                .map(|s| format!(" | sim-drop {}/{}", s.dropped_loss, s.dropped_cap))
                .unwrap_or_default();
            let line = format!(
                "{codec:?} {cur_w}x{cur_h} ({}) | {sent_frames} fps {mbps:.1} Mbps (target {:.1}M fec {:.0}%) | enc p50 {p50:.2}ms p99 {p99:.2}ms | bp-drops {dropped_bp}{sim_tag}",
                if enc.bgra_direct { "BGRA" } else { "NV12" },
                abr.current_bps() as f64 / 1e6,
                parity_permille as f64 / 10.0,
            );
            reach_log::set_section("Live Host Stream", &line);
            if let Ok(mut g) = shared.lock() {
                g.host_stats_line = line;
            }
            request_repaint(egui_ctx.as_ref());
            sent_frames = 0;
            dropped_bp = 0;
            sent_bytes = 0;
            h_enc.reset();
            last_report = Instant::now();
        }
    }
    Ok(())
}
