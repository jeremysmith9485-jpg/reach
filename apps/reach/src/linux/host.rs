//! Linux Wayland / Hyprland remote desktop host (`iroh` QUIC server + capture + NVENC/VA-API/OpenH264 encode + file/clipboard sync).

#![allow(dead_code)]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use eframe::egui;
use hdrhistogram::Histogram;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::QuicTransportConfig;
use reach_net::abr::{AbrConfig, AbrController, NetImpairment};
use reach_net::discovery::LanBroadcaster;
use reach_net::fec::{FrameMeta, Packetizer, PacketizerConfig};
use reach_net::ticket::ConnectionTicket;
use reach_net::trust::{now_unix_secs, short_id, PairingSession, PairingTicket, TrustedPeerStore};
use reach_proto::control::{
    encode_frame, ClientCaps, ClientMsg, Codec, DisplayRequest, FrameDecoder, HostMsg,
};
use reach_proto::datagram::VideoFlags;
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};

use super::capture::{self, WaylandCapturer};
use super::encode::{
    create_linux_encoder, supported_linux_host_codecs, LinuxEncoderConfig,
};
use super::hyprland::{monitors_to_entries, HyprlandIpc, HyprlandVirtualDisplay};
use crate::hyprland_proto::HyprResizePlanner;
use crate::identity;
use crate::state::{ActivePairingUi, HostSettings, SharedHandle};

pub struct LinuxHostAuth {
    pub store: TrustedPeerStore,
    pub pairing: Option<PairingSession>,
    pub host_ticket: Option<ConnectionTicket>,
    pub active_peer_id: Option<String>,
    pub active_tx: Option<mpsc::UnboundedSender<HostMsg>>,
    pub active_cancel: Option<Arc<AtomicBool>>,
}

impl LinuxHostAuth {
    fn new(store: TrustedPeerStore) -> Self {
        Self {
            store,
            pairing: None,
            host_ticket: None,
            active_peer_id: None,
            active_tx: None,
            active_cancel: None,
        }
    }
}

type LinuxHostAuthHandle = Arc<Mutex<LinuxHostAuth>>;

pub struct LinuxHostController {
    stop: Arc<AtomicBool>,
    auth: LinuxHostAuthHandle,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LinuxHostController {
    pub fn start(
        shared: SharedHandle,
        settings: HostSettings,
        egui_ctx: Option<egui::Context>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();

        let store = TrustedPeerStore::load(identity::trusted_peers_path(false)).unwrap_or_else(|e| {
            tracing::warn!("failed loading trusted peers store: {e:#}");
            TrustedPeerStore::load(identity::trusted_peers_path(false)).unwrap()
        });
        if let Ok(mut g) = shared.lock() {
            g.trusted_peers = store.peers().to_vec();
        }
        let auth = Arc::new(Mutex::new(LinuxHostAuth::new(store)));
        let auth_bg = auth.clone();

        let thread = std::thread::Builder::new()
            .name("reach-linux-host".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("tokio runtime");
                rt.block_on(async move {
                    if let Err(e) = run_linux_host(shared, settings, auth_bg, stop_bg, egui_ctx).await {
                        tracing::error!("linux host crashed: {e:#}");
                    }
                });
            })
            .expect("spawn linux host thread");

        Self {
            stop,
            auth,
            thread: Some(thread),
        }
    }

    pub fn start_pairing(&self, shared: &SharedHandle) -> Result<ActivePairingUi> {
        let mut a = self.auth.lock().unwrap();
        let ticket = a
            .host_ticket
            .clone()
            .context("Linux host is still starting up — wait a moment before pairing")?;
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

        let ui = ActivePairingUi {
            pin_display: pin_display.clone(),
            pairing_code,
            expires_at_unix,
            qr_size,
            qr_modules,
        };
        if let Ok(mut g) = shared.lock() {
            g.active_pairing = Some(ui.clone());
            g.pairing_feedback = None;
        }
        tracing::info!("started Linux pairing session (PIN {pin_display}, expires in 5m)");
        Ok(ui)
    }

    pub fn cancel_pairing(&self, shared: &SharedHandle) {
        if let Ok(mut a) = self.auth.lock() {
            a.pairing = None;
        }
        if let Ok(mut g) = shared.lock() {
            g.active_pairing = None;
        }
    }

    pub fn revoke_peer(&self, endpoint_id: &str, shared: &SharedHandle) -> Result<()> {
        let mut a = self.auth.lock().unwrap();
        a.store.revoke(endpoint_id)?;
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
                g.status_badge = "Hosting Linux (waiting for connection)".into();
            }
        }
        Ok(())
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for LinuxHostController {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn revoke_peer_offline(endpoint_id: &str, shared: &SharedHandle) -> Result<()> {
    let mut store = TrustedPeerStore::load(identity::trusted_peers_path(false))?;
    store.revoke(endpoint_id)?;
    let peers = store.peers().to_vec();
    if let Ok(mut g) = shared.lock() {
        g.trusted_peers = peers;
    }
    Ok(())
}

fn transport_config() -> QuicTransportConfig {
    QuicTransportConfig::builder()
        .datagram_receive_buffer_size(Some(4 << 20))
        .datagram_send_buffer_size(1 << 20)
        .keep_alive_interval(Duration::from_secs(5))
        .build()
}

pub fn choose_linux_codec(
    settings: &HostSettings,
    client_codecs: &[Codec],
    host_codecs: &[Codec],
) -> Codec {
    if let Some(forced) = settings.codec.forced() {
        if host_codecs.contains(&forced) {
            return forced;
        }
    }
    for pref in [Codec::Av1, Codec::Hevc, Codec::H264] {
        if client_codecs.contains(&pref) && host_codecs.contains(&pref) {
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

struct ActiveSessionSlot {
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

async fn run_linux_host(
    shared: SharedHandle,
    settings: HostSettings,
    auth: LinuxHostAuthHandle,
    stop: Arc<AtomicBool>,
    egui_ctx: Option<egui::Context>,
) -> Result<()> {
    let secret = identity::device_secret_key(false);
    let (builder, relay_label) = crate::net_cfg::endpoint_builder(false);
    let ep = builder
        .secret_key(secret)
        .alpns(vec![reach_proto::ALPN.to_vec()])
        .transport_config(transport_config())
        .bind()
        .await
        .context("bind iroh linux host endpoint")?;
    let _ = tokio::time::timeout(Duration::from_secs(4), ep.online()).await;

    let addr = ep.addr();
    let ticket = ConnectionTicket {
        endpoint_id: ep.id().to_string(),
        addrs: addr.ip_addrs().copied().collect(),
        relay_url: addr.relay_urls().next().map(|u| u.to_string()),
        host_name: identity::device_name(),
    };
    let ticket_str = ticket.encode()?;
    tracing::info!(
        "Linux host started ({relay_label}); endpoint_id={}, addrs={:?}",
        ticket.endpoint_id,
        ticket.addrs
    );

    if let Ok(mut a) = auth.lock() {
        a.host_ticket = Some(ticket.clone());
    }
    let _broadcaster = LanBroadcaster::start(ticket);
    if let Ok(mut g) = shared.lock() {
        g.hosting = true;
        g.host_ticket = Some(ticket_str);
        g.status_badge = "Hosting Linux (waiting for connection)".into();
        g.host_stats_line.clear();
    }
    request_repaint(egui_ctx.as_ref());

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
        if accepting.alpn().await.is_err() {
            continue;
        }
        let Ok(conn) = accepting.await else {
            continue;
        };

        let auth_c = auth.clone();
        let slot_c = session_slot.clone();
        let shared_c = shared.clone();
        let settings_c = settings.clone();
        let stop_master = stop.clone();
        let ctx_c = egui_ctx.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_incoming_conn(
                conn,
                auth_c,
                slot_c,
                shared_c,
                settings_c,
                stop_master,
                ctx_c,
            )
            .await
            {
                tracing::debug!("incoming Linux peer ended: {e:#}");
            }
        });
    }

    let prev_slot = session_slot.lock().await.take();
    if let Some(prev) = prev_slot {
        let _ = prev.msg_tx.send(HostMsg::Error {
            message: "Host stopped.".into(),
        });
        prev.stop.store(true, Ordering::Relaxed);
        let _ = tokio::time::timeout(Duration::from_secs(2), prev.done_rx).await;
    }
    if let Ok(mut a) = auth.lock() {
        a.pairing = None;
        a.host_ticket = None;
        a.active_peer_id = None;
        a.active_tx = None;
        a.active_cancel = None;
    }
    ep.close().await;
    if let Ok(mut g) = shared.lock() {
        g.hosting = false;
        g.host_ticket = None;
        g.host_peer = None;
        g.active_pairing = None;
        g.status_badge = "Idle".into();
    }
    request_repaint(egui_ctx.as_ref());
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
    auth: LinuxHostAuthHandle,
    session_slot: Arc<AsyncMutex<Option<ActiveSessionSlot>>>,
    shared: SharedHandle,
    settings: HostSettings,
    stop_master: Arc<AtomicBool>,
    egui_ctx: Option<egui::Context>,
) -> Result<()> {
    let peer_id = conn.remote_id().to_string();
    let (mut send_stream, recv_stream, dec, first) = classify_first_msg(&conn).await?;

    let authorized = {
        let a = auth.lock().unwrap();
        a.store.is_trusted(&peer_id)
    };

    if matches!(first, ClientMsg::StatusProbe) {
        let busy_with_peer = auth.lock().unwrap().active_peer_id.is_some();
        let mut wire = Vec::new();
        encode_frame(
            &HostMsg::StatusReply {
                host_name: identity::device_name(),
                busy_with_peer,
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
        return handle_untrusted_first_msg(
            &peer_id,
            first,
            send_stream,
            &auth,
            &shared,
            egui_ctx.as_ref(),
        )
        .await;
    }

    let ClientMsg::Hello {
        caps,
        initial_display,
        ..
    } = first
    else {
        anyhow::bail!("unexpected first message from trusted peer: {first:?}");
    };

    if let Ok(mut a) = auth.lock() {
        let _ = a.store.touch_seen(&peer_id);
    }

    let mut slot = session_slot.lock().await;
    if let Some(prev) = slot.take() {
        tracing::info!(
            "takeover: ending previous Linux session with {} for new connection {}",
            short_id(&prev.peer_id),
            short_id(&peer_id)
        );
        let _ = prev.msg_tx.send(HostMsg::TakenOver);
        prev.stop.store(true, Ordering::Relaxed);
        let _ = tokio::time::timeout(Duration::from_secs(2), prev.done_rx).await;
    }

    let sess_stop = Arc::new(AtomicBool::new(false));
    let (msg_tx, msg_rx) = mpsc::unbounded_channel();
    let (done_tx, done_rx) = oneshot::channel();
    *slot = Some(ActiveSessionSlot {
        peer_id: peer_id.clone(),
        stop: sess_stop.clone(),
        msg_tx: msg_tx.clone(),
        done_rx,
    });
    drop(slot);
    let _done_guard = DoneGuard(Some(done_tx));

    {
        let mut a = auth.lock().unwrap();
        a.active_peer_id = Some(peer_id.clone());
        a.active_tx = Some(msg_tx.clone());
        a.active_cancel = Some(sess_stop.clone());
    }

    let res = handle_session(
        conn,
        send_stream,
        recv_stream,
        dec,
        caps,
        initial_display,
        shared.clone(),
        settings,
        sess_stop,
        stop_master,
        msg_tx,
        msg_rx,
        egui_ctx.clone(),
    )
    .await;

    {
        let mut a = auth.lock().unwrap();
        if a.active_peer_id.as_deref() == Some(peer_id.as_str()) {
            a.active_peer_id = None;
            a.active_tx = None;
            a.active_cancel = None;
        }
    }
    if let Ok(mut g) = shared.lock() {
        if g.hosting {
            g.host_peer = None;
            g.status_badge = "Hosting Linux (waiting for connection)".into();
        }
    }
    request_repaint(egui_ctx.as_ref());
    res
}

async fn handle_untrusted_first_msg(
    peer_id: &str,
    first: ClientMsg,
    mut send_stream: SendStream,
    auth: &LinuxHostAuthHandle,
    shared: &SharedHandle,
    egui_ctx: Option<&egui::Context>,
) -> Result<()> {
    let host_name = identity::device_name();
    let reply = match first {
        ClientMsg::PairRequest { pin, device_name } => {
            let mut a = auth.lock().unwrap();
            let now = now_unix_secs();
            let result = match a.pairing.as_mut() {
                None => Err("Pairing is not currently open on the host. Click 'Pair New Device' first."),
                Some(sess) => sess.verify_and_consume(&pin, now),
            };
            match result {
                Ok(()) => {
                    a.pairing = None;
                    let added = a.store.trust_peer(peer_id.to_string(), device_name);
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
                                g.pairing_feedback = Some((false, format!("Failed saving peer: {e}")));
                            }
                        }
                    }
                    request_repaint(egui_ctx);
                    match added {
                        Ok(_) => HostMsg::PairResult {
                            accepted: true,
                            host_name: host_name.clone(),
                            message: format!("Paired with {host_name}"),
                        },
                        Err(e) => HostMsg::PairResult {
                            accepted: false,
                            host_name,
                            message: format!("Failed saving trusted peer: {e}"),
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
                        request_repaint(egui_ctx);
                    }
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
    mut send_stream: SendStream,
    mut recv_stream: RecvStream,
    mut decoder: FrameDecoder,
    caps: ClientCaps,
    initial_display: DisplayRequest,
    shared: SharedHandle,
    settings: HostSettings,
    sess_stop: Arc<AtomicBool>,
    master_stop: Arc<AtomicBool>,
    msg_tx: mpsc::UnboundedSender<HostMsg>,
    mut msg_rx: mpsc::UnboundedReceiver<HostMsg>,
    egui_ctx: Option<egui::Context>,
) -> Result<()> {
    let peer = conn.remote_id().to_string();
    if let Ok(mut g) = shared.lock() {
        g.host_peer = Some(peer.clone());
        g.status_badge = format!("Streaming Linux to {}...", &peer[..8.min(peer.len())]);
    }
    request_repaint(egui_ctx.as_ref());

    let host_codecs = supported_linux_host_codecs();
    let requested_codec = choose_linux_codec(&settings, &caps.codecs, &host_codecs);

    let _ = msg_tx.send(HostMsg::Welcome {
        version: reach_proto::PROTOCOL_VERSION,
        host_name: identity::device_name(),
    });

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

    let epoch = Instant::now();
    let force_keyframe = Arc::new(AtomicBool::new(true));
    let abr_kf_reqs = Arc::new(AtomicU64::new(0));
    let force_resize_now = Arc::new(AtomicBool::new(false));
    let resize_planner = Arc::new(Mutex::new(HyprResizePlanner::new(Duration::from_millis(250))));
    let client_max_bps = Arc::new(AtomicU64::new(
        (settings.bitrate_mbps as u64 * 1_000_000).max(3_000_000),
    ));
    let client_live_resize = Arc::new(AtomicBool::new(settings.live_resize_virtual));

    let file_bridge = match shared.lock().ok().and_then(|g| g.file_mgr.clone()) {
        Some(mgr) => {
            mgr.clipboard().set_enabled(settings.allow_clipboard);
            let (tx, bridge) = crate::net_cfg::FileSessionBridge::start(
                Arc::clone(&mgr),
                conn.clone(),
                sess_stop.clone(),
                egui_ctx.clone(),
                true,
            );
            if let Ok(mut g) = shared.lock() {
                g.host_file_tx = Some(tx);
            }
            Some(bridge)
        }
        None => None,
    };

    // Drain incoming datagrams (mouse/gamepad/mic events; full Linux input injection follows in later phases).
    let dgram_task = {
        let conn = conn.clone();
        let sess_stop = sess_stop.clone();
        let master_stop = master_stop.clone();
        tokio::spawn(async move {
            while !sess_stop.load(Ordering::Relaxed) && !master_stop.load(Ordering::Relaxed) {
                if conn.read_datagram().await.is_err() {
                    break;
                }
            }
        })
    };

    // Control reader task
    let ctrl_task = {
        let force_keyframe = force_keyframe.clone();
        let abr_kf_reqs = abr_kf_reqs.clone();
        let force_resize_now = force_resize_now.clone();
        let resize_planner = resize_planner.clone();
        let msg_tx = msg_tx.clone();
        let sess_stop = sess_stop.clone();
        let master_stop = master_stop.clone();
        let client_max_bps = client_max_bps.clone();
        let client_live_resize = client_live_resize.clone();
        let host_live_resize = settings.live_resize_virtual;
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
                        ClientMsg::SetStreamPrefs {
                            max_bitrate_mbps,
                            live_resize,
                        } => {
                            let bps =
                                (max_bitrate_mbps as u64 * 1_000_000).clamp(3_000_000, 80_000_000);
                            client_max_bps.store(bps, Ordering::Relaxed);
                            client_live_resize
                                .store(host_live_resize && live_resize, Ordering::Relaxed);
                        }
                        ClientMsg::Resize(req) => {
                            resize_planner.lock().unwrap().queue(req, Instant::now());
                        }
                        ClientMsg::ForceResize => {
                            force_resize_now.store(true, Ordering::Relaxed);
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
                        _ => {}
                    }
                }
            }
            sess_stop.store(true, Ordering::Relaxed);
        })
    };

    let enc_thread = {
        let conn = conn.clone();
        let shared = shared.clone();
        let settings = settings.clone();
        let sess_stop = sess_stop.clone();
        let master_stop = master_stop.clone();
        let msg_tx = msg_tx.clone();
        let ctx = egui_ctx.clone();
        std::thread::Builder::new()
            .name("reach-linux-host-enc".into())
            .spawn(move || {
                if let Err(e) = capture_encode_loop(
                    conn,
                    shared.clone(),
                    settings,
                    initial_display,
                    requested_codec,
                    epoch,
                    sess_stop.clone(),
                    master_stop,
                    msg_tx.clone(),
                    force_keyframe,
                    abr_kf_reqs,
                    force_resize_now,
                    resize_planner,
                    client_max_bps,
                    client_live_resize,
                    ctx,
                ) {
                    tracing::error!("Linux capture+encode loop ended with error: {e:#}");
                    let _ = msg_tx.send(HostMsg::Error {
                        message: format!("Linux host capture/encode failed: {e:#}"),
                    });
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
    let _ = tokio::task::spawn_blocking(move || {
        let _ = enc_thread.join();
    })
    .await;
    dgram_task.abort();
    ctrl_task.abort();
    let _ = tokio::time::timeout(Duration::from_millis(350), writer_task).await;
    conn.close(0u32.into(), b"session ended");
    if let Some(fb) = file_bridge {
        fb.stop();
    }
    if let Ok(mut g) = shared.lock() {
        g.host_file_tx = None;
        g.host_resize_frozen = false;
        g.host_fullscreen_app = None;
        g.hyprland_virtual_output = None;
        g.host_path = Default::default();
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn capture_encode_loop(
    conn: Connection,
    shared: SharedHandle,
    settings: HostSettings,
    initial_display: DisplayRequest,
    requested_codec: Codec,
    epoch: Instant,
    sess_stop: Arc<AtomicBool>,
    master_stop: Arc<AtomicBool>,
    msg_tx: mpsc::UnboundedSender<HostMsg>,
    force_keyframe: Arc<AtomicBool>,
    abr_kf_reqs: Arc<AtomicU64>,
    force_resize_now: Arc<AtomicBool>,
    resize_planner: Arc<Mutex<HyprResizePlanner>>,
    client_max_bps: Arc<AtomicU64>,
    client_live_resize: Arc<AtomicBool>,
    egui_ctx: Option<egui::Context>,
) -> Result<()> {
    // Optionally spin up a Hyprland virtual display sized cleanly to the client window.
    let mut hypr_vdd = if settings.target_device.is_empty() || settings.target_device == "AUTO_VIRTUAL" {
        if let Ok(ipc) = HyprlandIpc::discover() {
            match HyprlandVirtualDisplay::create(ipc, "HEADLESS-REACH") {
                Ok(mut vdd) => {
                    let _ = vdd.apply_display_request(initial_display);
                    let out_name = vdd.output_name().to_string();
                    if let Ok(mut g) = shared.lock() {
                        g.hyprland_virtual_output = Some(out_name.clone());
                        if let Ok(mons) = HyprlandIpc::discover().and_then(|i| i.list_monitors()) {
                            g.monitors = monitors_to_entries(&mons);
                        }
                    }
                    request_repaint(egui_ctx.as_ref());
                    Some(vdd)
                }
                Err(e) => {
                    tracing::warn!("Hyprland virtual display unavailable, using active output: {e:#}");
                    None
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    let target_output = hypr_vdd
        .as_ref()
        .map(|v| v.output_name().to_string())
        .or_else(|| (!settings.target_device.is_empty()).then(|| settings.target_device.clone()));

    let mut capturer = WaylandCapturer::open(target_output.as_deref(), true, true)
        .context("open Wayland zwlr_screencopy_manager_v1 capturer")?;
    let first_frame = capturer.capture_frame()?;

    let mut cur_w = (first_frame.width & !1).max(64);
    let mut cur_h = (first_frame.height & !1).max(64);
    let mut last_cap_bps = client_max_bps.load(Ordering::Relaxed).max(3_000_000);
    let mut abr = AbrController::new(AbrConfig {
        min_bps: 3_000_000,
        max_bps: last_cap_bps,
        initial_bps: last_cap_bps,
    });
    let mut net_sim = settings.net_sim.config().map(NetImpairment::new);
    let mut last_abr_tick = Instant::now();

    let mut enc = create_linux_encoder(LinuxEncoderConfig {
        codec: requested_codec,
        width: cur_w,
        height: cur_h,
        fps: 60,
        bitrate_bps: abr.current_bps(),
    })?;
    let actual_codec = enc.codec();

    let mut stream_gen: u8 = 0;
    let _ = msg_tx.send(HostMsg::StreamStart {
        stream_gen,
        codec: actual_codec,
        width: cur_w,
        height: cur_h,
        refresh_mhz: 60_000,
    });

    let mut pending_first = Some(first_frame);
    let mut frame_id = 0u32;
    let mut gen_frames = 0u64;
    let mut bits = Vec::with_capacity(512 * 1024);
    let mut dgram_buf = Vec::with_capacity(1500);
    let mut h_enc = Histogram::<u64>::new_with_bounds(1, 10_000_000, 3)?;
    let mut sent_frames = 0u64;
    let mut dropped_bp = 0u64;
    let mut sent_bytes = 0u64;
    let mut last_report = Instant::now();
    let mut last_fs_poll = Instant::now() - Duration::from_secs(1);
    let mut resize_frozen = false;

    while !sess_stop.load(Ordering::Relaxed) && !master_stop.load(Ordering::Relaxed) {
        let loop_start = Instant::now();
        let cur_cap_bps = client_max_bps.load(Ordering::Relaxed).max(3_000_000);
        if cur_cap_bps != last_cap_bps {
            last_cap_bps = cur_cap_bps;
            abr.set_max_bps(cur_cap_bps);
            enc.set_bitrate(abr.current_bps());
        }

        if let Some(vdd) = hypr_vdd.as_mut() {
            if client_live_resize.load(Ordering::Relaxed) {
                if settings.freeze_on_fullscreen && last_fs_poll.elapsed() >= Duration::from_millis(250) {
                    last_fs_poll = Instant::now();
                    let fs_app = vdd.fullscreen_app_on_virtual();
                    let now_frozen = fs_app.is_some();
                    if now_frozen != resize_frozen {
                        resize_frozen = now_frozen;
                        let _ = msg_tx.send(HostMsg::ResizeFrozen(resize_frozen));
                        if let Ok(mut g) = shared.lock() {
                            g.host_resize_frozen = resize_frozen;
                            g.host_fullscreen_app = fs_app;
                        }
                        request_repaint(egui_ctx.as_ref());
                    }
                }
                let due = if force_resize_now.swap(false, Ordering::Relaxed) {
                    resize_planner.lock().unwrap().force_now()
                } else {
                    resize_planner.lock().unwrap().poll_ready(Instant::now(), resize_frozen)
                };
                if let Some(req) = due {
                    let _ = vdd.apply_display_request(req);
                }
            }
        }

        if last_abr_tick.elapsed() >= Duration::from_millis(120) {
            last_abr_tick = Instant::now();
            if settings.adaptive_bitrate {
                let path = crate::net_cfg::describe_connection_path(&conn);
                if path.rtt_ms > 0.0 {
                    abr.on_rtt_ms(path.rtt_ms);
                }
                let kf_delta = abr_kf_reqs.swap(0, Ordering::Relaxed);
                for _ in 0..kf_delta {
                    abr.on_keyframe_request();
                }
                if let Some(new_bps) = abr.tick(Instant::now()) {
                    enc.set_bitrate(new_bps);
                }
            }
        }

        let frame = if let Some(f) = pending_first.take() {
            f
        } else {
            capturer.capture_frame()?
        };

        let fw = (frame.width & !1).max(64);
        let fh = (frame.height & !1).max(64);
        if (fw, fh) != (cur_w, cur_h) {
            cur_w = fw;
            cur_h = fh;
            stream_gen = stream_gen.wrapping_add(1);
            gen_frames = 0;
            force_keyframe.store(true, Ordering::Relaxed);
            let _ = msg_tx.send(HostMsg::StreamStart {
                stream_gen,
                codec: actual_codec,
                width: cur_w,
                height: cur_h,
                refresh_mhz: 60_000,
            });
        }

        let cap_ts = epoch.elapsed().as_micros() as u64;
        let t_enc0 = Instant::now();
        let req_kf = force_keyframe.swap(false, Ordering::Relaxed) || gen_frames == 4;
        let is_kf = enc.encode_frame(&frame, req_kf, &mut bits)?;
        let _ = h_enc.record(t_enc0.elapsed().as_micros().max(1) as u64);

        let max_dgram = conn.max_datagram_size().unwrap_or(1160);
        let space = conn.datagram_send_buffer_space();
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
            let path = crate::net_cfg::describe_connection_path(&conn);
            let line = format!(
                "[{}] {:?} {cur_w}x{cur_h} ({} -> {}) | {sent_frames} fps {mbps:.1} Mbps (target {:.1}M fec {:.0}%) | enc p50 {p50:.2}ms p99 {p99:.2}ms | bp-drops {dropped_bp}",
                path.short_badge,
                actual_codec,
                frame.capture_path,
                enc.backend_name(),
                abr.current_bps() as f64 / 1e6,
                parity_permille as f64 / 10.0,
            );
            reach_log::set_section("Live Linux Host Stream", &line);
            if let Ok(mut g) = shared.lock() {
                g.host_stats_line = line;
                g.host_path = path;
            }
            request_repaint(egui_ctx.as_ref());
            sent_frames = 0;
            sent_bytes = 0;
            dropped_bp = 0;
            h_enc.reset();
            last_report = Instant::now();
        }

        // Cap capture/encode loop to ~60Hz cleanly.
        let elapsed = loop_start.elapsed();
        if elapsed < Duration::from_millis(16) {
            std::thread::sleep(Duration::from_millis(16) - elapsed);
        }
    }

    if let Some(mut vdd) = hypr_vdd {
        let _ = vdd.remove();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::encode::{LinuxEncoder, SwOpenH264LinuxEncoder};
    use iroh::{endpoint::presets, Endpoint, RelayMode};
    use reach_media::h264_sw::OpenH264Decoder;
    use reach_media::VideoDecoder;
    use reach_net::fec::Reassembler;

    #[test]
    fn linux_host_quic_video_stream_e2e_roundtrip() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio rt");

        rt.block_on(async {
            let host_ep = Endpoint::builder(presets::N0)
                .relay_mode(RelayMode::Disabled)
                .alpns(vec![reach_proto::ALPN.to_vec()])
                .transport_config(transport_config())
                .bind()
                .await
                .expect("bind host endpoint");

            let client_ep = Endpoint::builder(presets::N0)
                .relay_mode(RelayMode::Disabled)
                .alpns(vec![reach_proto::ALPN.to_vec()])
                .transport_config(transport_config())
                .bind()
                .await
                .expect("bind client endpoint");

            let host_addr = host_ep.addr();
            let host_task = tokio::spawn(async move {
                let inc = host_ep.accept().await.expect("incoming");
                let conn = inc.accept().unwrap().await.expect("accept conn");
                let (mut send, mut recv, mut dec, first) = classify_first_msg(&conn).await.unwrap();
                assert!(matches!(first, ClientMsg::Hello { .. }));

                let mut wire = Vec::new();
                encode_frame(
                    &HostMsg::Welcome {
                        version: reach_proto::PROTOCOL_VERSION,
                        host_name: "linux-test-host".into(),
                    },
                    &mut wire,
                )
                .unwrap();
                encode_frame(
                    &HostMsg::StreamStart {
                        stream_gen: 0,
                        codec: Codec::H264,
                        width: 320,
                        height: 240,
                        refresh_mhz: 60_000,
                    },
                    &mut wire,
                )
                .unwrap();
                send.write_all(&wire).await.unwrap();

                let mut enc = SwOpenH264LinuxEncoder::new(LinuxEncoderConfig {
                    codec: Codec::H264,
                    width: 320,
                    height: 240,
                    fps: 60,
                    bitrate_bps: 4_000_000,
                })
                .unwrap();
                let mut bits = Vec::new();
                let mut pk = Packetizer::new(PacketizerConfig {
                    max_datagram: conn.max_datagram_size().unwrap_or(1160),
                    parity_permille: 100,
                    min_parity: 1,
                })
                .unwrap();

                for i in 0..8u32 {
                    let frame = capture::synthesize_test_frame(320, 240, i);
                    let kf = enc.encode_frame(&frame, i == 0 || i == 4, &mut bits).unwrap();
                    let meta = FrameMeta {
                        frame_id: i,
                        capture_ts_us: (i as u64) * 16_666,
                        stream_gen: 0,
                        flags: VideoFlags(if kf { VideoFlags::KEYFRAME } else { 0 }),
                    };
                    pk.packetize(&bits, meta, |d| {
                        let _ = conn.send_datagram(Bytes::copy_from_slice(d));
                    })
                    .unwrap();
                    tokio::time::sleep(Duration::from_millis(8)).await;
                }

                // Wait briefly for client Ping -> Pong so connection stays open through delivery.
                let mut buf = [0u8; 1024];
                if let Ok(Ok(Some(n))) =
                    tokio::time::timeout(Duration::from_secs(2), recv.read(&mut buf)).await
                {
                    dec.push(&buf[..n]);
                }
                conn.close(0u32.into(), b"done");
            });

            let conn = client_ep
                .connect(host_addr, reach_proto::ALPN)
                .await
                .expect("connect to host");
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            let mut wire = Vec::new();
            encode_frame(
                &ClientMsg::Hello {
                    version: reach_proto::PROTOCOL_VERSION,
                    client_name: "linux-test-client".into(),
                    caps: ClientCaps {
                        codecs: vec![Codec::H264],
                        max_width: 1920,
                        max_height: 1080,
                        cursor_forwarding: true,
                        relative_mouse: true,
                    },
                    initial_display: DisplayRequest {
                        width: 320,
                        height: 240,
                        scale_permille: 1000,
                        refresh_mhz: 60_000,
                    },
                },
                &mut wire,
            )
            .unwrap();
            send.write_all(&wire).await.unwrap();

            let mut dec_ctrl = FrameDecoder::new();
            let mut ctrl_buf = [0u8; 4096];
            let mut got_welcome = false;
            let mut got_stream_start = false;
            while !got_welcome || !got_stream_start {
                let n = recv.read(&mut ctrl_buf).await.unwrap().unwrap();
                dec_ctrl.push(&ctrl_buf[..n]);
                while let Some(msg) = dec_ctrl.next::<HostMsg>().unwrap() {
                    match msg {
                        HostMsg::Welcome { .. } => got_welcome = true,
                        HostMsg::StreamStart {
                            codec: Codec::H264,
                            width: 320,
                            height: 240,
                            ..
                        } => got_stream_start = true,
                        _ => {}
                    }
                }
            }

            let mut reasm = Reassembler::new();
            let mut vid_dec = OpenH264Decoder::new().unwrap();
            let mut decoded_ok = 0usize;
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && decoded_ok < 5 {
                let Ok(Ok(d)) =
                    tokio::time::timeout(Duration::from_millis(200), conn.read_datagram()).await
                else {
                    break;
                };
                if let Some(cf) = reasm.push(&d) {
                    if let Some(bgra) = vid_dec.decode(&cf.data, cf.capture_ts_us).unwrap() {
                        assert_eq!(bgra.width, 320);
                        assert_eq!(bgra.height, 240);
                        decoded_ok += 1;
                    }
                }
            }
            assert!(
                decoded_ok >= 3,
                "expected >= 3 decoded frames over QUIC datagrams, got {decoded_ok}"
            );

            wire.clear();
            encode_frame(&ClientMsg::Ping { client_ts_us: 1 }, &mut wire).unwrap();
            let _ = send.write_all(&wire).await;
            let _ = host_task.await;
        });
    }
}
