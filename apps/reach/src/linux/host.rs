//! Linux Wayland / Hyprland remote desktop host (`iroh` QUIC server + capture + NVENC/VA-API/OpenH264 encode + file/clipboard sync).

#![allow(dead_code)]

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use eframe::egui;
use hdrhistogram::Histogram;
use iroh::endpoint::{Connection, QuicTransportConfig, RecvStream, SendStream};
use reach_input::gamepad::{GamepadReport, GamepadSessionRouter};
use reach_net::abr::{AbrConfig, AbrController, NetImpairment};
use reach_net::discovery::LanBroadcaster;
use reach_net::fec::{FrameMeta, Packetizer, PacketizerConfig};
use reach_net::ticket::ConnectionTicket;
use reach_net::trust::{
    now_unix_secs, short_id, PairingSession, PairingTicket, PeerPermissions, TrustedPeerStore,
};
use reach_proto::control::{
    encode_frame, CaptureTarget, ClientCaps, ClientMsg, Codec, ColorTransfer, DisplayRequest,
    FrameDecoder, HdrStaticMetadata, HostMonitorInfo, HostMsg, MouseModePolicy,
};
use reach_proto::datagram::{
    self, DatagramKind, GamepadStateDatagram, MouseAbs, MouseRel, VideoFlags,
};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};

use super::capture::{self, WaylandCapturer};
use super::cursor::LinuxCursorTracker;
use super::encode::{
    create_linux_encoder, supported_linux_host_codecs, LinuxEncoderConfig,
};
use super::hyprland::{monitors_to_entries, HyprlandIpc, HyprlandVirtualDisplay};
use super::uinput::{create_linux_gamepad_backend, LinuxInputInjector};
use crate::hyprland_proto::HyprResizePlanner;
use crate::identity;
use crate::state::{ActivePairingUi, HostSettings, NetSimPreset, SharedHandle};

pub struct LinuxHostAuth {
    pub store: TrustedPeerStore,
    pub pairing: Option<PairingSession>,
    pub host_ticket: Option<ConnectionTicket>,
    pub active_peer_id: Option<String>,
    pub active_tx: Option<mpsc::UnboundedSender<HostMsg>>,
    pub active_cancel: Option<Arc<AtomicBool>>,
    pub active_perms: Option<Arc<Mutex<PeerPermissions>>>,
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
            active_perms: None,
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
            a.active_perms = None;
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

    pub fn update_peer_permissions(
        &self,
        endpoint_id: &str,
        perms: PeerPermissions,
        shared: &SharedHandle,
    ) -> Result<()> {
        let mut a = self.auth.lock().unwrap();
        let _ = a.store.set_permissions(endpoint_id, perms)?;
        let peers = a.store.peers().to_vec();
        let live_tx = if a.active_peer_id.as_deref() == Some(endpoint_id) {
            if let Some(ap) = &a.active_perms {
                *ap.lock().unwrap() = perms;
            }
            a.active_tx.clone()
        } else {
            None
        };
        drop(a);

        if let Some(tx) = live_tx {
            let _ = tx.send(HostMsg::SessionPermissions {
                allow_input: perms.allow_input,
                allow_files: perms.allow_files,
                allow_clipboard: perms.allow_clipboard,
                allow_mic_gamepads: perms.allow_mic_gamepads,
            });
        }
        if let Ok(mut g) = shared.lock() {
            g.trusted_peers = peers;
        }
        tracing::info!(
            "updated Linux peer permissions for {}: input={} files={} clip={} mic_gp={}",
            short_id(endpoint_id),
            perms.allow_input,
            perms.allow_files,
            perms.allow_clipboard,
            perms.allow_mic_gamepads
        );
        Ok(())
    }

    pub fn notify_pinned_apps_changed(&self, apps: Vec<reach_proto::control::PinnedAppInfo>) {
        let tx = self.auth.lock().ok().and_then(|a| a.active_tx.clone());
        if let Some(tx) = tx {
            let _ = tx.send(HostMsg::PinnedApps { apps });
        }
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

pub fn update_peer_permissions_offline(
    endpoint_id: &str,
    perms: PeerPermissions,
    shared: &SharedHandle,
) -> Result<()> {
    let mut store = TrustedPeerStore::load(identity::trusted_peers_path(false))?;
    let _ = store.set_permissions(endpoint_id, perms)?;
    let peers = store.peers().to_vec();
    if let Ok(mut g) = shared.lock() {
        g.trusted_peers = peers;
    }
    Ok(())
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

/// Enumerate physical Ethernet/Wi-Fi MAC addresses via `/sys/class/net` (active interfaces first).
pub fn collect_local_wol_macs() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
        return Vec::new();
    };
    let mut candidates: Vec<(bool, String)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name == "lo"
            || [
                "docker",
                "veth",
                "br-",
                "virbr",
                "tailscale",
                "wg",
                "zt",
                "tun",
                "tap",
                "cni",
                "flannel",
                "podman",
            ]
            .iter()
            .any(|p| name.starts_with(p))
        {
            continue;
        }
        let base = entry.path();
        let if_type = std::fs::read_to_string(base.join("type")).unwrap_or_default();
        if if_type.trim() != "1" {
            continue;
        }
        let addr = std::fs::read_to_string(base.join("address")).unwrap_or_default();
        let oper = std::fs::read_to_string(base.join("operstate")).unwrap_or_default();
        let is_up = oper.trim().eq_ignore_ascii_case("up");
        if let Some(mac) = reach_net::wol::parse_mac(&addr) {
            candidates.push((is_up, reach_net::wol::format_mac(mac)));
        }
    }
    candidates.sort_by_key(|(is_up, _)| !*is_up);
    reach_net::wol::normalize_mac_list(candidates.into_iter().map(|(_, m)| m))
}

struct ActiveSessionSlot {
    peer_id: String,
    stop: Arc<AtomicBool>,
    taken_over: Arc<AtomicBool>,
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
    let idle_hypr_vdd: Arc<Mutex<Option<HyprlandVirtualDisplay>>> =
        Arc::new(Mutex::new(None));
    if settings.target_device.is_empty() || settings.target_device == "AUTO_VIRTUAL" {
        if let Ok(ipc) = HyprlandIpc::discover() {
            match HyprlandVirtualDisplay::create_disabled(ipc, "HEADLESS-REACH") {
                Ok(vdd) => {
                    let out_name = vdd.output_name().to_string();
                    *idle_hypr_vdd.lock().unwrap() = Some(vdd);
                    if let Ok(mut g) = shared.lock() {
                        g.hyprland_virtual_output = Some(out_name);
                        if let Ok(mons) = HyprlandIpc::discover().and_then(|i| i.list_monitors()) {
                            g.monitors = monitors_to_entries(&mons);
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "could not pre-create disabled Hyprland virtual display on host start: {e:#}"
                    );
                }
            }
        }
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
        let idle_vdd_c = idle_hypr_vdd.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_incoming_conn(
                conn,
                auth_c,
                slot_c,
                shared_c,
                settings_c,
                stop_master,
                idle_vdd_c,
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
        a.active_perms = None;
    }
    ep.close().await;
    drop(idle_hypr_vdd.lock().unwrap().take());
    if let Ok(mut g) = shared.lock() {
        g.hosting = false;
        g.host_ticket = None;
        g.host_peer = None;
        g.active_pairing = None;
        g.hyprland_virtual_output = None;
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
    idle_hypr_vdd: Arc<Mutex<Option<HyprlandVirtualDisplay>>>,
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
        display: initial_display,
        ..
    } = first
    else {
        anyhow::bail!("unexpected first message from trusted peer: {first:?}");
    };

    if let Ok(mut a) = auth.lock() {
        let _ = a.store.touch_last_seen(&peer_id);
    }

    let mut slot = session_slot.lock().await;
    if let Some(prev) = slot.take() {
        tracing::info!(
            "takeover: ending previous Linux session with {} for new connection {}",
            short_id(&prev.peer_id),
            short_id(&peer_id)
        );
        let _ = prev.msg_tx.send(HostMsg::TakenOver);
        prev.taken_over.store(true, Ordering::Relaxed);
        prev.stop.store(true, Ordering::Relaxed);
        let _ = tokio::time::timeout(Duration::from_secs(2), prev.done_rx).await;
    }

    let sess_stop = Arc::new(AtomicBool::new(false));
    let taken_over = Arc::new(AtomicBool::new(false));
    let (msg_tx, msg_rx) = mpsc::unbounded_channel();
    let (done_tx, done_rx) = oneshot::channel();
    *slot = Some(ActiveSessionSlot {
        peer_id: peer_id.clone(),
        stop: sess_stop.clone(),
        taken_over: taken_over.clone(),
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
        taken_over,
        stop_master,
        msg_tx,
        msg_rx,
        active_perms,
        idle_hypr_vdd,
        egui_ctx.clone(),
    )
    .await;

    {
        let mut a = auth.lock().unwrap();
        if a.active_peer_id.as_deref() == Some(peer_id.as_str()) {
            a.active_peer_id = None;
            a.active_tx = None;
            a.active_cancel = None;
            a.active_perms = None;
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
    taken_over: Arc<AtomicBool>,
    master_stop: Arc<AtomicBool>,
    msg_tx: mpsc::UnboundedSender<HostMsg>,
    mut msg_rx: mpsc::UnboundedReceiver<HostMsg>,
    active_perms: Arc<Mutex<PeerPermissions>>,
    idle_hypr_vdd: Arc<Mutex<Option<HyprlandVirtualDisplay>>>,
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

    let initial_perms = *active_perms.lock().unwrap();
    let _ = msg_tx.send(HostMsg::Welcome {
        version: reach_proto::PROTOCOL_VERSION,
        host_name: identity::device_name(),
    });
    let _ = msg_tx.send(HostMsg::SessionPermissions {
        allow_input: initial_perms.allow_input,
        allow_files: initial_perms.allow_files,
        allow_clipboard: initial_perms.allow_clipboard,
        allow_mic_gamepads: initial_perms.allow_mic_gamepads,
    });
    let wol_macs = collect_local_wol_macs();
    if !wol_macs.is_empty() {
        let _ = msg_tx.send(HostMsg::HostNetworkInfo { wol_macs });
    }
    let initial_apps =
        reach_net::apps::PinnedAppStore::load_or_detect(identity::pinned_apps_path(false))
            .map(|s| s.wire_apps())
            .unwrap_or_default();
    let _ = msg_tx.send(HostMsg::PinnedApps { apps: initial_apps });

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
    let injector = Arc::new(Mutex::new(LinuxInputInjector::open(HyprlandIpc::discover().ok())));
    tracing::info!("Linux host input injector: {}", injector.lock().unwrap().backend_label());
    let gamepad_router = if settings.enable_gamepads {
        let tx_rumble = msg_tx.clone();
        let backend = create_linux_gamepad_backend();
        Some(Arc::new(Mutex::new(GamepadSessionRouter::new(
            backend,
            Arc::new(move |fb| {
                let _ = tx_rumble.send(HostMsg::GamepadRumble {
                    pad_id: fb.pad_id,
                    large_motor: fb.large_motor,
                    small_motor: fb.small_motor,
                });
            }),
        ))))
    } else {
        None
    };

    let force_keyframe = Arc::new(AtomicBool::new(true));
    let abr_kf_reqs = Arc::new(AtomicU64::new(0));
    let force_resize_now = Arc::new(AtomicBool::new(false));
    let resize_planner = Arc::new(Mutex::new(HyprResizePlanner::new(Duration::from_millis(250))));
    let mouse_policy = Arc::new(Mutex::new(MouseModePolicy::Auto));
    let target_mon_rect: Arc<Mutex<Option<(i32, i32, u32, u32)>>> = Arc::new(Mutex::new(None));
    let client_max_bps = Arc::new(AtomicU64::new(
        (settings.bitrate_mbps as u64 * 1_000_000).max(3_000_000),
    ));
    let client_live_resize = Arc::new(AtomicBool::new(
        settings.live_resize_virtual && initial_display.width >= 640 && initial_display.height >= 480,
    ));
    let initial_fps = if settings.target_fps > 0 {
        settings.target_fps.clamp(15, 144)
    } else {
        (initial_display.refresh_mhz / 1000).clamp(15, 144)
    };
    let target_fps = Arc::new(AtomicU32::new(initial_fps));
    let client_hdr_supported = Arc::new(AtomicBool::new(false));
    let client_hdr_enabled = Arc::new(AtomicBool::new(false));
    let requested_target: Arc<Mutex<Option<CaptureTarget>>> = Arc::new(Mutex::new(None));
    let requested_codec_pref: Arc<Mutex<Option<Option<Codec>>>> = Arc::new(Mutex::new(None));
    let list_sources_now = Arc::new(AtomicBool::new(false));
    let capture_cursor = Arc::new(AtomicBool::new(!caps.cursor_forwarding));

    let session_file_mgr = shared.lock().ok().and_then(|g| g.file_mgr.clone());
    let file_bridge = match session_file_mgr.clone() {
        Some(mgr) => {
            mgr.set_allow_incoming(initial_perms.allow_files);
            mgr.clipboard()
                .set_enabled(settings.allow_clipboard && initial_perms.allow_clipboard);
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

    // Receive mouse abs/rel & gamepad state datagrams and inject via /dev/uinput (+ Hyprland movecursor).
    let dgram_task = {
        let conn = conn.clone();
        let injector = injector.clone();
        let gamepad_dgram = gamepad_router.clone();
        let mon_rect_dgram = target_mon_rect.clone();
        let active_perms_dgram = active_perms.clone();
        let sess_stop = sess_stop.clone();
        let master_stop = master_stop.clone();
        tokio::spawn(async move {
            while !sess_stop.load(Ordering::Relaxed) && !master_stop.load(Ordering::Relaxed) {
                let Ok(d) = conn.read_datagram().await else { break };
                let perms = *active_perms_dgram.lock().unwrap();
                match datagram::kind_of(&d) {
                    Ok(DatagramKind::MouseAbs) => {
                        if perms.allow_input {
                            if let Ok(m) = MouseAbs::decode(&d) {
                                let rect = *mon_rect_dgram.lock().unwrap();
                                injector.lock().unwrap().inject_abs(m, rect);
                            }
                        }
                    }
                    Ok(DatagramKind::MouseRel) => {
                        if perms.allow_input {
                            if let Ok(m) = MouseRel::decode(&d) {
                                injector.lock().unwrap().inject_rel(&m);
                            }
                        }
                    }
                    Ok(DatagramKind::GamepadState) => {
                        if perms.allow_mic_gamepads {
                            if let Some(gp) = &gamepad_dgram {
                                if let Ok(m) = GamepadStateDatagram::decode(&d) {
                                    let report = GamepadReport {
                                        buttons: m.buttons,
                                        left_trigger: m.left_trigger,
                                        right_trigger: m.right_trigger,
                                        thumb_lx: m.thumb_lx,
                                        thumb_ly: m.thumb_ly,
                                        thumb_rx: m.thumb_rx,
                                        thumb_ry: m.thumb_ry,
                                    };
                                    let _ = gp
                                        .lock()
                                        .unwrap()
                                        .submit_datagram(m.pad_id, m.seq, report);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        })
    };

    // Control reader task
    let ctrl_task = {
        let injector = injector.clone();
        let gamepad_ctrl = gamepad_router.clone();
        let shared_ctrl = shared.clone();
        let ctx_ctrl = egui_ctx.clone();
        let force_keyframe = force_keyframe.clone();
        let abr_kf_reqs = abr_kf_reqs.clone();
        let force_resize_now = force_resize_now.clone();
        let mouse_policy = mouse_policy.clone();
        let resize_planner = resize_planner.clone();
        let msg_tx = msg_tx.clone();
        let sess_stop = sess_stop.clone();
        let master_stop = master_stop.clone();
        let client_max_bps = client_max_bps.clone();
        let client_live_resize = client_live_resize.clone();
        let host_live_resize = settings.live_resize_virtual;
        let target_fps = target_fps.clone();
        let host_target_fps = settings.target_fps;
        let client_hdr_supported = client_hdr_supported.clone();
        let client_hdr_enabled = client_hdr_enabled.clone();
        let requested_target_ctrl = requested_target.clone();
        let requested_codec_ctrl = requested_codec_pref.clone();
        let list_sources_ctrl = list_sources_now.clone();
        let capture_cursor_ctrl = capture_cursor.clone();
        let active_perms_ctrl = active_perms.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            while !sess_stop.load(Ordering::Relaxed) && !master_stop.load(Ordering::Relaxed) {
                while let Ok(Some(msg)) = decoder.next::<ClientMsg>() {
                    let perms = *active_perms_ctrl.lock().unwrap();
                    match msg {
                        ClientMsg::SetStreamPrefs {
                            max_bitrate_mbps,
                            live_resize,
                        } => {
                            let bps =
                                (max_bitrate_mbps as u64 * 1_000_000).clamp(3_000_000, 120_000_000);
                            client_max_bps.store(bps, Ordering::Relaxed);
                            client_live_resize
                                .store(host_live_resize && live_resize, Ordering::Relaxed);
                        }
                        ClientMsg::SetVideoColorPrefs {
                            target_refresh_mhz,
                            hdr_p010_supported,
                            hdr_enabled,
                        } => {
                            if host_target_fps == 0 {
                                target_fps.store(
                                    (target_refresh_mhz / 1000).clamp(15, 144),
                                    Ordering::Relaxed,
                                );
                            }
                            client_hdr_supported.store(hdr_p010_supported, Ordering::Relaxed);
                            client_hdr_enabled.store(hdr_enabled, Ordering::Relaxed);
                        }
                        ClientMsg::SetVideoCodec { codec } => {
                            *requested_codec_ctrl.lock().unwrap() = Some(codec);
                        }
                        ClientMsg::ListCaptureSources => {
                            list_sources_ctrl.store(true, Ordering::Relaxed);
                        }
                        ClientMsg::SelectCaptureTarget(target) => {
                            *requested_target_ctrl.lock().unwrap() = Some(target);
                        }
                        ClientMsg::SetCursorForwarding(forwarding) => {
                            capture_cursor_ctrl.store(!forwarding, Ordering::Relaxed);
                            tracing::info!(
                                "Linux host client toggled live cursor forwarding -> {}",
                                if forwarding { "forwarded" } else { "in-video" }
                            );
                        }
                        ClientMsg::ListPinnedApps => {
                            let apps = reach_net::apps::PinnedAppStore::load_or_detect(
                                identity::pinned_apps_path(false),
                            )
                            .map(|s| s.wire_apps())
                            .unwrap_or_default();
                            let _ = msg_tx.send(HostMsg::PinnedApps { apps });
                        }
                        ClientMsg::LaunchApp { app_id }
                        | ClientMsg::LaunchAppSeamless { app_id } => {
                            if !perms.allow_input {
                                let _ = msg_tx.send(HostMsg::AppLaunchResult {
                                    app_id,
                                    launched: false,
                                    message: "Cannot launch apps while in View-Only mode.".into(),
                                });
                                continue;
                            }
                            let store = reach_net::apps::PinnedAppStore::load_or_detect(
                                identity::pinned_apps_path(false),
                            );
                            let (launched, message) = match store.ok().and_then(|s| s.find(&app_id).cloned()) {
                                Some(app) => match reach_net::apps::launch_pinned_app(&app) {
                                    Ok(()) => (true, format!("Launched {}", app.name)),
                                    Err(e) => {
                                        tracing::warn!("failed launching pinned app '{}': {e:#}", app.name);
                                        (false, format!("Failed to launch {}: {e}", app.name))
                                    }
                                },
                                None => (false, "Pinned app not found on host.".into()),
                            };
                            let _ = msg_tx.send(HostMsg::AppLaunchResult {
                                app_id,
                                launched,
                                message,
                            });
                        }
                        ClientMsg::Resize(req) => {
                            resize_planner.lock().unwrap().queue(req, Instant::now());
                        }
                        ClientMsg::ForceResize => {
                            force_resize_now.store(true, Ordering::Relaxed);
                        }
                        ClientMsg::Key { usage, down } => {
                            if perms.allow_input {
                                injector.lock().unwrap().inject_key(usage, down);
                            }
                        }
                        ClientMsg::Button { button, down } => {
                            if perms.allow_input {
                                injector.lock().unwrap().inject_button(button, down);
                            }
                        }
                        ClientMsg::Scroll { dx, dy } => {
                            if perms.allow_input {
                                injector.lock().unwrap().inject_scroll(dx, dy);
                            }
                        }
                        ClientMsg::Text(text) => {
                            if perms.allow_input {
                                injector.lock().unwrap().inject_text(&text);
                            }
                        }
                        ClientMsg::ReleaseAll => {
                            injector.lock().unwrap().release_all();
                            if let Some(gp) = &gamepad_ctrl {
                                gp.lock().unwrap().neutralize_all();
                            }
                        }
                        ClientMsg::GamepadConnect { pad_id, name } => {
                            if !perms.allow_mic_gamepads {
                                let _ = msg_tx.send(HostMsg::GamepadStatus {
                                    pad_id,
                                    connected: false,
                                    backend: "Disabled for this device".into(),
                                });
                                continue;
                            }
                            if let Some(gp) = &gamepad_ctrl {
                                let mut router = gp.lock().unwrap();
                                let res = router.connect(pad_id, &name);
                                let backend = router.backend_name().to_string();
                                let active = router.active_count();
                                drop(router);
                                if let Err(e) = &res {
                                    tracing::warn!("Linux gamepad #{pad_id} connect failed: {e}");
                                }
                                let _ = msg_tx.send(HostMsg::GamepadStatus {
                                    pad_id,
                                    connected: res.is_ok(),
                                    backend,
                                });
                                if let Ok(mut g) = shared_ctrl.lock() {
                                    g.host_gamepad_count = active;
                                }
                                request_repaint(ctx_ctrl.as_ref());
                            } else {
                                let _ = msg_tx.send(HostMsg::GamepadStatus {
                                    pad_id,
                                    connected: false,
                                    backend: "Disabled on host".into(),
                                });
                            }
                        }
                        ClientMsg::GamepadDisconnect { pad_id } => {
                            if let Some(gp) = &gamepad_ctrl {
                                let mut router = gp.lock().unwrap();
                                router.disconnect(pad_id);
                                let backend = router.backend_name().to_string();
                                let active = router.active_count();
                                drop(router);
                                let _ = msg_tx.send(HostMsg::GamepadStatus {
                                    pad_id,
                                    connected: false,
                                    backend,
                                });
                                if let Ok(mut g) = shared_ctrl.lock() {
                                    g.host_gamepad_count = active;
                                }
                                request_repaint(ctx_ctrl.as_ref());
                            }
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
                        ClientMsg::RestartHostPc => {
                            let _ = msg_tx.send(HostMsg::AppLaunchResult {
                                app_id: "__restart__".into(),
                                launched: false,
                                message: "Remote PC restart is only supported on Windows hosts.".into(),
                            });
                        }
                        _ => {}
                    }
                }
                if sess_stop.load(Ordering::Relaxed) || master_stop.load(Ordering::Relaxed) {
                    break;
                }
                let n = match recv_stream.read(&mut buf).await {
                    Ok(Some(n)) => n,
                    _ => break,
                };
                decoder.push(&buf[..n]);
            }
            sess_stop.store(true, Ordering::Relaxed);
        })
    };

    let mut audio_mute_guard = if settings.enable_audio && settings.mute_host_speakers {
        let restore_path = crate::identity::audio_restore_path(false);
        tokio::task::spawn_blocking(move || {
            super::pipewire_audio::LinuxAudioMuteGuard::enter(restore_path)
        })
        .await
        .ok()
        .flatten()
    } else {
        None
    };

    let audio_thread = if settings.enable_audio {
        Some(super::pipewire_audio::spawn_host_monitor_audio_thread(
            conn.clone(),
            shared.clone(),
            epoch,
            sess_stop.clone(),
            master_stop.clone(),
            egui_ctx.clone(),
            audio_mute_guard.is_some(),
        ))
    } else {
        None
    };

    let enc_thread = {
        let conn = conn.clone();
        let shared = shared.clone();
        let settings = settings.clone();
        let sess_stop = sess_stop.clone();
        let master_stop = master_stop.clone();
        let msg_tx = msg_tx.clone();
        let ctx = egui_ctx.clone();
        let mouse_policy = mouse_policy.clone();
        let target_mon_rect = target_mon_rect.clone();
        let capture_cursor = capture_cursor.clone();
        let client_codecs = caps.codecs.clone();
        std::thread::Builder::new()
            .name("reach-linux-host-enc".into())
            .spawn(move || {
                if let Err(e) = capture_encode_loop(
                    conn,
                    shared.clone(),
                    settings,
                    initial_display,
                    requested_codec,
                    host_codecs,
                    client_codecs,
                    requested_codec_pref,
                    epoch,
                    sess_stop.clone(),
                    master_stop,
                    msg_tx.clone(),
                    force_keyframe,
                    abr_kf_reqs,
                    force_resize_now,
                    resize_planner,
                    mouse_policy,
                    target_mon_rect,
                    capture_cursor,
                    client_max_bps,
                    client_live_resize,
                    target_fps,
                    client_hdr_supported,
                    client_hdr_enabled,
                    requested_target,
                    list_sources_now,
                    idle_hypr_vdd,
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

    let mut prev_perms = initial_perms;
    while !sess_stop.load(Ordering::Relaxed) && !master_stop.load(Ordering::Relaxed) {
        if conn.close_reason().is_some() {
            break;
        }
        let cur_perms = *active_perms.lock().unwrap();
        if cur_perms != prev_perms {
            if prev_perms.allow_input && !cur_perms.allow_input {
                injector.lock().unwrap().release_all();
            }
            if prev_perms.allow_mic_gamepads && !cur_perms.allow_mic_gamepads {
                if let Some(gp) = &gamepad_router {
                    gp.lock().unwrap().disconnect_all();
                }
                if let Ok(mut g) = shared.lock() {
                    g.host_gamepad_count = 0;
                }
                request_repaint(egui_ctx.as_ref());
            }
            if cur_perms.allow_files != prev_perms.allow_files
                || cur_perms.allow_clipboard != prev_perms.allow_clipboard
            {
                if let Some(mgr) = &session_file_mgr {
                    mgr.set_allow_incoming(cur_perms.allow_files);
                    mgr.clipboard()
                        .set_enabled(settings.allow_clipboard && cur_perms.allow_clipboard);
                }
            }
            prev_perms = cur_perms;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    sess_stop.store(true, Ordering::Relaxed);
    injector.lock().unwrap().release_all();
    if let Some(gp) = gamepad_router {
        gp.lock().unwrap().disconnect_all();
    }
    let master_stopping = master_stop.load(Ordering::Relaxed);
    let _ = tokio::task::spawn_blocking(move || {
        let _ = enc_thread.join();
        if let Some(a) = audio_thread {
            let _ = a.join();
        }
        drop(audio_mute_guard.take());
    })
    .await;
    if crate::state::should_auto_lock_on_disconnect(
        settings.auto_lock_on_disconnect,
        false,
        taken_over.load(Ordering::Relaxed),
        master_stopping,
    ) {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let _ = tokio::task::spawn_blocking(|| {
            if let Err(e) = super::pipewire_audio::lock_linux_session() {
                tracing::warn!("Linux auto-lock session failed: {e:#}");
            } else {
                tracing::info!("auto-locked Linux session after remote disconnect");
            }
        })
        .await;
    }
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
        g.host_audio_stats.clear();
        g.host_gamepad_count = 0;
        g.host_path = Default::default();
    }
    Ok(())
}

fn monitor_rect_for_output(output_name: Option<&str>) -> Option<(i32, i32, u32, u32)> {
    let ipc = HyprlandIpc::discover().ok()?;
    let mons = ipc.list_monitors().ok()?;
    let m = if let Some(name) = output_name.filter(|s| !s.is_empty()) {
        mons.iter().find(|m| m.name == name)
    } else {
        mons.first()
    }?;
    let lw = ((m.width as f64 / m.scale.max(0.5)).round() as u32).max(1);
    let lh = ((m.height as f64 / m.scale.max(0.5)).round() as u32).max(1);
    Some((m.x, m.y, lw, lh))
}

fn build_linux_capture_sources(
    active: &CaptureTarget,
    fallback_output: &str,
    w: u32,
    h: u32,
    hz: u32,
) -> HostMsg {
    let mut monitors: Vec<HostMonitorInfo> = HyprlandIpc::discover()
        .and_then(|i| i.list_monitors())
        .map(|mons| {
            monitors_to_entries(&mons)
                .into_iter()
                .map(|m| HostMonitorInfo {
                    id: m.device_name,
                    name: m.adapter_name,
                    width: m.width,
                    height: m.height,
                    refresh_hz: m.refresh_hz,
                    left: m.left,
                    top: m.top,
                    is_primary: m.left == 0 && m.top == 0,
                    is_virtual: m.is_virtual,
                })
                .collect()
        })
        .unwrap_or_default();
    if monitors.is_empty() {
        monitors.push(HostMonitorInfo {
            id: fallback_output.to_string(),
            name: fallback_output.to_string(),
            width: w,
            height: h,
            refresh_hz: hz,
            left: 0,
            top: 0,
            is_primary: true,
            is_virtual: fallback_output.starts_with("HEADLESS-"),
        });
    }
    HostMsg::CaptureSources {
        monitors,
        windows: Vec::new(),
        active: active.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
fn capture_encode_loop(
    conn: Connection,
    shared: SharedHandle,
    settings: HostSettings,
    initial_display: DisplayRequest,
    mut requested_codec: Codec,
    host_codecs: Vec<Codec>,
    client_codecs: Vec<Codec>,
    requested_codec_pref: Arc<Mutex<Option<Option<Codec>>>>,
    epoch: Instant,
    sess_stop: Arc<AtomicBool>,
    master_stop: Arc<AtomicBool>,
    msg_tx: mpsc::UnboundedSender<HostMsg>,
    force_keyframe: Arc<AtomicBool>,
    abr_kf_reqs: Arc<AtomicU64>,
    force_resize_now: Arc<AtomicBool>,
    resize_planner: Arc<Mutex<HyprResizePlanner>>,
    mouse_policy: Arc<Mutex<MouseModePolicy>>,
    target_mon_rect: Arc<Mutex<Option<(i32, i32, u32, u32)>>>,
    capture_cursor: Arc<AtomicBool>,
    client_max_bps: Arc<AtomicU64>,
    client_live_resize: Arc<AtomicBool>,
    target_fps: Arc<AtomicU32>,
    client_hdr_supported: Arc<AtomicBool>,
    client_hdr_enabled: Arc<AtomicBool>,
    requested_target: Arc<Mutex<Option<CaptureTarget>>>,
    list_sources_now: Arc<AtomicBool>,
    idle_hypr_vdd: Arc<Mutex<Option<HyprlandVirtualDisplay>>>,
    egui_ctx: Option<egui::Context>,
) -> Result<()> {
    struct HyprSessionGuard {
        vdd: Option<HyprlandVirtualDisplay>,
        saved_physical: Vec<crate::hyprland_proto::HyprMonitor>,
        idle_slot: Arc<Mutex<Option<HyprlandVirtualDisplay>>>,
        shared: SharedHandle,
        egui_ctx: Option<egui::Context>,
    }
    impl Drop for HyprSessionGuard {
        fn drop(&mut self) {
            if let Some(mut vdd) = self.vdd.take() {
                vdd.deactivate_after_session(&self.saved_physical);
                *self.idle_slot.lock().unwrap() = Some(vdd);
                if let Ok(mut g) = self.shared.lock() {
                    if let Ok(mons) = HyprlandIpc::discover().and_then(|i| i.list_monitors()) {
                        g.monitors = monitors_to_entries(&mons);
                    }
                }
                request_repaint(self.egui_ctx.as_ref());
            }
        }
    }

    // Acquire pre-created disabled Hyprland virtual display (or create one), enable & switch displays.
    let mut hypr_guard = if settings.target_device.is_empty()
        || settings.target_device == "AUTO_VIRTUAL"
    {
        let existing = idle_hypr_vdd.lock().unwrap().take();
        let vdd_opt = match existing {
            Some(v) => Some(v),
            None => HyprlandIpc::discover()
                .ok()
                .and_then(|ipc| HyprlandVirtualDisplay::create_disabled(ipc, "HEADLESS-REACH").ok()),
        };
        if let Some(mut vdd) = vdd_opt {
            let saved_physical = vdd
                .activate_for_session(initial_display, settings.solo_virtual_display)
                .unwrap_or_default();
            let out_name = vdd.output_name().to_string();
            if let Ok(mut g) = shared.lock() {
                g.hyprland_virtual_output = Some(out_name);
                if let Ok(mons) = HyprlandIpc::discover().and_then(|i| i.list_monitors()) {
                    g.monitors = monitors_to_entries(&mons);
                }
            }
            request_repaint(egui_ctx.as_ref());
            Some(HyprSessionGuard {
                vdd: Some(vdd),
                saved_physical,
                idle_slot: idle_hypr_vdd.clone(),
                shared: shared.clone(),
                egui_ctx: egui_ctx.clone(),
            })
        } else {
            None
        }
    } else {
        None
    };

    let target_output = hypr_guard
        .as_ref()
        .and_then(|g| g.vdd.as_ref())
        .map(|v| v.output_name().to_string())
        .or_else(|| (!settings.target_device.is_empty()).then(|| settings.target_device.clone()));

    let mut cur_capture_cursor = capture_cursor.load(Ordering::Relaxed);
    let mut capturer = WaylandCapturer::open(target_output.as_deref(), cur_capture_cursor, true)
        .context("open Wayland zwlr_screencopy_manager_v1 capturer")?;
    *target_mon_rect.lock().unwrap() = monitor_rect_for_output(Some(capturer.output_name()));
    let first_frame = capturer.capture_frame()?;

    let mut cur_w = (first_frame.width & !1).max(64);
    let mut cur_h = (first_frame.height & !1).max(64);
    let mut cur_fps = target_fps.load(Ordering::Relaxed).clamp(15, 144);
    let mut last_cap_bps = client_max_bps.load(Ordering::Relaxed).max(1_000_000);
    let (init_min_bps, init_max_bps) =
        reach_net::abr::effective_bitrate_bounds(last_cap_bps, cur_fps);
    let init_path = crate::net_cfg::describe_connection_path(&conn);
    let init_is_lan = settings.net_sim == NetSimPreset::Off
        && init_path.kind == crate::net_cfg::PathKind::Direct
        && init_path.rtt_ms > 0.0
        && init_path.rtt_ms < 8.0;
    let mut abr = AbrController::new(AbrConfig {
        min_bps: init_min_bps,
        max_bps: init_max_bps,
        initial_bps: reach_net::abr::initial_bitrate_for_bounds(
            init_min_bps,
            init_max_bps,
            init_is_lan,
        ),
    });
    abr.set_direct_path(init_is_lan);
    let mut pk_cache: Option<(usize, Packetizer)> = None;
    let mut net_sim = settings.net_sim.config().map(NetImpairment::new);
    let mut last_abr_tick = Instant::now();

    let mut hdr_init_failed = false;
    let build_linux_enc = |codec: Codec, w: u32, h: u32, fps: u32, bps: u64, want_hdr: bool|
        -> Result<(Box<dyn super::encode::LinuxEncoder>, bool)>
    {
        if want_hdr && codec != Codec::H264 {
            match create_linux_encoder(LinuxEncoderConfig {
                codec,
                width: w,
                height: h,
                fps,
                bitrate_bps: bps,
                hdr_p010: true,
            }) {
                Ok(enc) => {
                    let is_10b = enc.codec() != Codec::H264 && enc.is_hardware();
                    return Ok((enc, is_10b));
                }
                Err(e) => {
                    tracing::warn!("Linux 10-bit P010 encoder init failed, falling back to 8-bit SDR: {e:#}");
                }
            }
        }
        let enc = create_linux_encoder(LinuxEncoderConfig {
            codec,
            width: w,
            height: h,
            fps,
            bitrate_bps: bps,
            hdr_p010: false,
        })?;
        Ok((enc, false))
    };
    let want_hdr_now = settings.hdr_p010
        && client_hdr_supported.load(Ordering::Relaxed)
        && client_hdr_enabled.load(Ordering::Relaxed)
        && requested_codec != Codec::H264;
    let (mut enc, mut active_hdr_p010) =
        build_linux_enc(requested_codec, cur_w, cur_h, cur_fps, abr.current_bps(), want_hdr_now)?;
    if want_hdr_now && !active_hdr_p010 {
        hdr_init_failed = true;
    }
    let mut actual_codec = enc.codec();

    let send_color_info = |tx: &mpsc::UnboundedSender<HostMsg>, sgen: u8, hdr: bool| {
        let _ = tx.send(HostMsg::StreamColorInfo {
            stream_gen: sgen,
            bit_depth: if hdr { 10 } else { 8 },
            transfer: if hdr {
                ColorTransfer::Hdr10PqBt2020
            } else {
                ColorTransfer::SdrBt709
            },
            hdr_metadata: hdr.then(HdrStaticMetadata::default_bt2020_1000nit),
        });
    };

    let mut active_target = CaptureTarget::Monitor(capturer.output_name().to_string());
    let mut stream_gen: u8 = 0;
    let _ = msg_tx.send(HostMsg::StreamStart {
        stream_gen,
        codec: actual_codec,
        width: cur_w,
        height: cur_h,
        refresh_mhz: cur_fps * 1000,
    });
    send_color_info(&msg_tx, stream_gen, active_hdr_p010);
    let _ = msg_tx.send(build_linux_capture_sources(
        &active_target,
        capturer.output_name(),
        cur_w,
        cur_h,
        cur_fps,
    ));

    let mut pending_first = Some(first_frame);
    let mut frame_id = 0u32;
    let mut gen_frames = 0u64;
    let mut pending_bp_kf = false;
    let mut last_bp_kf_at = Instant::now() - Duration::from_secs(1);
    let mut bits = Vec::with_capacity(512 * 1024);
    let mut dgram_buf = Vec::with_capacity(1500);
    let mut h_cap = Histogram::<u64>::new_with_bounds(1, 10_000_000, 3)?;
    let mut h_enc = Histogram::<u64>::new_with_bounds(1, 10_000_000, 3)?;
    let mut sent_frames = 0u64;
    let mut dropped_bp = 0u64;
    let mut sent_bytes = 0u64;
    let mut last_report = Instant::now();
    let mut last_fs_poll = Instant::now() - Duration::from_secs(1);
    let mut last_cursor_poll = Instant::now() - Duration::from_secs(1);
    let mut cursor_tracker = LinuxCursorTracker::new();
    let mut cursor_msgs = Vec::with_capacity(4);
    let mut resize_frozen = false;

    while !sess_stop.load(Ordering::Relaxed) && !master_stop.load(Ordering::Relaxed) {
        let loop_start = Instant::now();
        let want_capture_cursor = capture_cursor.load(Ordering::Relaxed);
        if want_capture_cursor != cur_capture_cursor {
            cur_capture_cursor = want_capture_cursor;
            capturer.set_overlay_cursor(cur_capture_cursor);
            if !cur_capture_cursor {
                cursor_tracker.reset_shape_cache();
            }
            tracing::info!(
                "Linux host switched cursor capture -> {}",
                if cur_capture_cursor { "in-video" } else { "forwarded" }
            );
        }
        if list_sources_now.swap(false, Ordering::Relaxed) {
            let _ = msg_tx.send(build_linux_capture_sources(
                &active_target,
                capturer.output_name(),
                cur_w,
                cur_h,
                cur_fps,
            ));
        }
        if let Some(next_target) = requested_target.lock().unwrap().take() {
            if next_target != active_target {
                match &next_target {
                    CaptureTarget::Monitor(out_name) => {
                        match WaylandCapturer::open(Some(out_name), cur_capture_cursor, true) {
                            Ok(mut new_cap) => {
                                match new_cap.capture_frame() {
                                    Ok(f) => {
                                        let nw = (f.width & !1).max(64);
                                        let nh = (f.height & !1).max(64);
                                        capturer = new_cap;
                                        *target_mon_rect.lock().unwrap() =
                                            monitor_rect_for_output(Some(capturer.output_name()));
                                        active_target =
                                            CaptureTarget::Monitor(capturer.output_name().to_string());
                                        if (nw, nh) != (cur_w, cur_h) {
                                            cur_w = nw;
                                            cur_h = nh;
                                            if let Ok((new_enc, hdr_ok)) = build_linux_enc(
                                                requested_codec,
                                                cur_w,
                                                cur_h,
                                                cur_fps,
                                                abr.current_bps(),
                                                active_hdr_p010,
                                            ) {
                                                enc = new_enc;
                                                active_hdr_p010 = hdr_ok;
                                                actual_codec = enc.codec();
                                            }
                                        }
                                        pending_first = Some(f);
                                        stream_gen = stream_gen.wrapping_add(1);
                                        gen_frames = 0;
                                        pending_bp_kf = false;
                                        abr.on_stream_reset();
                                        force_keyframe.store(true, Ordering::Relaxed);
                                        let _ = msg_tx.send(HostMsg::StreamStart {
                                            stream_gen,
                                            codec: actual_codec,
                                            width: cur_w,
                                            height: cur_h,
                                            refresh_mhz: cur_fps * 1000,
                                        });
                                        send_color_info(&msg_tx, stream_gen, active_hdr_p010);
                                        let _ = msg_tx.send(build_linux_capture_sources(
                                            &active_target,
                                            capturer.output_name(),
                                            cur_w,
                                            cur_h,
                                            cur_fps,
                                        ));
                                    }
                                    Err(e) => {
                                        tracing::warn!("capture_frame on switched output {out_name} failed: {e:#}");
                                        let _ = msg_tx.send(build_linux_capture_sources(
                                            &active_target,
                                            capturer.output_name(),
                                            cur_w,
                                            cur_h,
                                            cur_fps,
                                        ));
                                    }
                                }
                            }
                            Err(e) => {
                                tracing::warn!("switch Linux monitor {out_name} failed: {e:#}");
                                let _ = msg_tx.send(build_linux_capture_sources(
                                    &active_target,
                                    capturer.output_name(),
                                    cur_w,
                                    cur_h,
                                    cur_fps,
                                ));
                            }
                        }
                    }
                    CaptureTarget::Window(hwnd) => {
                        tracing::debug!("Linux host ignoring Windows per-window target 0x{hwnd:x}");
                        let _ = msg_tx.send(build_linux_capture_sources(
                            &active_target,
                            capturer.output_name(),
                            cur_w,
                            cur_h,
                            cur_fps,
                        ));
                    }
                }
            }
        }
        if last_cursor_poll.elapsed() >= Duration::from_millis(50) {
            last_cursor_poll = Instant::now();
            let pol = *mouse_policy.lock().unwrap();
            cursor_msgs.clear();
            cursor_tracker.poll(pol, resize_frozen, &mut cursor_msgs);
            for msg in cursor_msgs.drain(..) {
                if cur_capture_cursor
                    && matches!(msg, HostMsg::CursorShape { .. } | HostMsg::CursorSet { .. })
                {
                    continue;
                }
                let _ = msg_tx.send(msg);
            }
        }
        let cur_cap_bps = client_max_bps.load(Ordering::Relaxed).max(1_000_000);
        if cur_cap_bps != last_cap_bps {
            last_cap_bps = cur_cap_bps;
            let (min_b, max_b) = reach_net::abr::effective_bitrate_bounds(cur_cap_bps, cur_fps);
            abr.set_bounds(min_b, max_b);
            enc.set_bitrate(abr.current_bps());
        }

        if let Some(vdd) = hypr_guard.as_mut().and_then(|g| g.vdd.as_mut()) {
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
                    *target_mon_rect.lock().unwrap() =
                        monitor_rect_for_output(Some(capturer.output_name()));
                }
            }
        }

        if let Some(codec_pref) = requested_codec_pref.lock().unwrap().take() {
            let next_codec = match codec_pref {
                Some(c) if host_codecs.contains(&c) => c,
                Some(c) => {
                    tracing::warn!("Linux host does not support requested codec {c:?}; keeping {actual_codec:?}");
                    requested_codec
                }
                None => choose_linux_codec(&settings, &client_codecs, &host_codecs),
            };
            if next_codec != requested_codec {
                let next_hdr = settings.hdr_p010
                    && client_hdr_supported.load(Ordering::Relaxed)
                    && client_hdr_enabled.load(Ordering::Relaxed)
                    && next_codec != Codec::H264
                    && !hdr_init_failed;
                match build_linux_enc(
                    next_codec,
                    cur_w,
                    cur_h,
                    cur_fps,
                    abr.current_bps(),
                    next_hdr,
                ) {
                    Ok((new_enc, hdr_ok)) => {
                        let prev = actual_codec;
                        enc = new_enc;
                        requested_codec = next_codec;
                        active_hdr_p010 = hdr_ok;
                        actual_codec = enc.codec();
                        stream_gen = stream_gen.wrapping_add(1);
                        gen_frames = 0;
                        pending_bp_kf = false;
                        abr.on_stream_reset();
                        force_keyframe.store(true, Ordering::Relaxed);
                        tracing::info!("live switched Linux host codec {prev:?} -> {actual_codec:?}");
                        let _ = msg_tx.send(HostMsg::StreamStart {
                            stream_gen,
                            codec: actual_codec,
                            width: cur_w,
                            height: cur_h,
                            refresh_mhz: cur_fps * 1000,
                        });
                        send_color_info(&msg_tx, stream_gen, active_hdr_p010);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "live Linux codec switch {actual_codec:?} -> {next_codec:?} failed ({e:#}); keeping {actual_codec:?}"
                        );
                    }
                }
            }
        }

        if last_abr_tick.elapsed() >= Duration::from_millis(120) {
            last_abr_tick = Instant::now();
            if settings.adaptive_bitrate {
                let path = crate::net_cfg::describe_connection_path(&conn);
                abr.set_direct_path(
                    settings.net_sim == NetSimPreset::Off
                        && path.kind == crate::net_cfg::PathKind::Direct,
                );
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
            let t_cap0 = Instant::now();
            let f = capturer.capture_frame()?;
            let _ = h_cap.record(t_cap0.elapsed().as_micros().max(1) as u64);
            f
        };

        let fw = (frame.width & !1).max(64);
        let fh = (frame.height & !1).max(64);
        let next_fps = target_fps.load(Ordering::Relaxed).clamp(15, 144);
        let next_hdr = settings.hdr_p010
            && client_hdr_supported.load(Ordering::Relaxed)
            && client_hdr_enabled.load(Ordering::Relaxed)
            && requested_codec != Codec::H264
            && !hdr_init_failed;
        if (fw, fh) != (cur_w, cur_h) || next_fps != cur_fps || next_hdr != active_hdr_p010 {
            let need_rebuild = next_fps != cur_fps || next_hdr != active_hdr_p010;
            cur_w = fw;
            cur_h = fh;
            cur_fps = next_fps;
            let (min_b, max_b) = reach_net::abr::effective_bitrate_bounds(last_cap_bps, cur_fps);
            abr.set_bounds(min_b, max_b);
            if need_rebuild {
                if let Ok((new_enc, hdr_ok)) = build_linux_enc(
                    requested_codec,
                    cur_w,
                    cur_h,
                    cur_fps,
                    abr.current_bps(),
                    next_hdr,
                ) {
                    enc = new_enc;
                    active_hdr_p010 = hdr_ok;
                    if next_hdr && !hdr_ok {
                        hdr_init_failed = true;
                    }
                    actual_codec = enc.codec();
                }
            }
            stream_gen = stream_gen.wrapping_add(1);
            gen_frames = 0;
            pending_bp_kf = false;
            abr.on_stream_reset();
            force_keyframe.store(true, Ordering::Relaxed);
            let _ = msg_tx.send(HostMsg::StreamStart {
                stream_gen,
                codec: actual_codec,
                width: cur_w,
                height: cur_h,
                refresh_mhz: cur_fps * 1000,
            });
            send_color_info(&msg_tx, stream_gen, active_hdr_p010);
        }

        let pre_space = conn.datagram_send_buffer_space();
        if pre_space < 128 * 1024 {
            dropped_bp += 1;
            abr.on_backpressure_drop();
            if settings.adaptive_bitrate {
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
            pending_bp_kf = true;
            continue;
        }
        let promote_bp_kf = pending_bp_kf
            && pre_space >= 384 * 1024
            && last_bp_kf_at.elapsed() >= Duration::from_millis(350);
        if promote_bp_kf {
            pending_bp_kf = false;
            last_bp_kf_at = Instant::now();
        }

        let cap_ts = epoch.elapsed().as_micros() as u64;
        let t_enc0 = Instant::now();
        let req_kf = force_keyframe.swap(false, Ordering::Relaxed) || promote_bp_kf;
        let is_kf = enc.encode_frame(&frame, req_kf, &mut bits)?;
        let _ = h_enc.record(t_enc0.elapsed().as_micros().max(1) as u64);

        let parity_permille = if settings.adaptive_bitrate {
            abr.fec_parity_permille()
        } else {
            100
        };
        let max_dgram = conn.max_datagram_size().unwrap_or(1160);
        let space = conn.datagram_send_buffer_space();
        let needed_space = bits.len()
            + (bits.len() * parity_permille as usize) / 1000
            + (bits.len() / 1000 + 4) * 32
            + 4096;
        if space < needed_space {
            dropped_bp += 1;
            abr.on_backpressure_drop();
            if settings.adaptive_bitrate {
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
            pending_bp_kf = true;
            continue;
        }
        let parity_permille =
            reach_net::fec::effective_frame_parity_permille(parity_permille, is_kf);
        let need_new_pk = pk_cache
            .as_ref()
            .is_none_or(|(cached_max, _)| *cached_max != max_dgram);
        if need_new_pk {
            let new_pk = Packetizer::new(PacketizerConfig {
                max_datagram: max_dgram,
                parity_permille,
                min_parity: 1,
            })?;
            pk_cache = Some((max_dgram, new_pk));
        }
        let pk = &mut pk_cache.as_mut().unwrap().1;
        pk.set_parity_permille(parity_permille);
        let (k_shards, _, m_shards) = pk.layout(bits.len())?;
        let mut pacer = reach_net::fec::DatagramPacer::for_frame(
            k_shards + m_shards,
            abr.current_bps(),
            cur_fps,
            is_kf,
        );
        let mut flag_bits = if is_kf { VideoFlags::KEYFRAME } else { 0 };
        if active_hdr_p010 {
            flag_bits |= VideoFlags::HDR_10BIT;
        }
        let meta = FrameMeta {
            frame_id,
            capture_ts_us: cap_ts,
            stream_gen,
            flags: VideoFlags(flag_bits),
        };
        let mut send_failed = false;
        pk.packetize(&bits, meta, |d| {
            if sess_stop.load(Ordering::Relaxed) {
                return;
            }
            let now = Instant::now();
            if let Some(sim) = net_sim.as_mut() {
                if sim.should_drop(d.len(), now) {
                    return;
                }
            }
            dgram_buf.clear();
            dgram_buf.extend_from_slice(d);
            if conn.send_datagram(Bytes::copy_from_slice(&dgram_buf)).is_err() {
                send_failed = true;
            }
            sent_bytes += d.len() as u64;
            if let Some(delay) = pacer.next_delay() {
                std::thread::sleep(delay);
            }
        })?;
        if send_failed {
            dropped_bp += 1;
            abr.on_backpressure_drop();
            pending_bp_kf = true;
        }

        sent_frames += 1;
        gen_frames += 1;
        frame_id = frame_id.wrapping_add(1);

        if last_report.elapsed() >= Duration::from_secs(1) {
            let secs = last_report.elapsed().as_secs_f64();
            let mbps = sent_bytes as f64 * 8.0 / 1e6 / secs;
            let cap_p50_us = h_cap.value_at_quantile(0.5).min(u32::MAX as u64) as u32;
            let enc_p50_us = h_enc.value_at_quantile(0.5).min(u32::MAX as u64) as u32;
            let enc_p99_us = h_enc.value_at_quantile(0.99).min(u32::MAX as u64) as u32;
            let p50 = enc_p50_us as f64 / 1e3;
            let p99 = enc_p99_us as f64 / 1e3;
            let _ = msg_tx.send(HostMsg::HostPipelineStats {
                capture_p50_us: cap_p50_us,
                encode_p50_us: enc_p50_us,
                encode_p99_us: enc_p99_us,
                target_kbps: (abr.current_bps() / 1000).min(u32::MAX as u64) as u32,
                sent_kbps: (mbps * 1000.0).max(0.0).min(u32::MAX as f64) as u32,
            });
            let path = crate::net_cfg::describe_connection_path(&conn);
            let line = format!(
                "[{}] {:?} {cur_w}x{cur_h}@{cur_fps}Hz ({} -> {}) | {sent_frames} fps {mbps:.1} Mbps (target {:.1}M fec {:.0}%) | cap p50 {:.2}ms enc p50 {p50:.2}ms p99 {p99:.2}ms | bp-drops {dropped_bp}",
                path.short_badge,
                actual_codec,
                frame.capture_path,
                enc.backend_name(),
                abr.current_bps() as f64 / 1e6,
                parity_permille as f64 / 10.0,
                cap_p50_us as f64 / 1e3,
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
            h_cap.reset();
            h_enc.reset();
            last_report = Instant::now();
        }

        // Pace capture/encode loop to the negotiated target FPS (15..=144 Hz).
        let frame_budget = Duration::from_micros(1_000_000 / cur_fps.clamp(15, 144) as u64);
        let elapsed = loop_start.elapsed();
        if elapsed < frame_budget {
            std::thread::sleep(frame_budget - elapsed);
        }
    }

    drop(hypr_guard);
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
                    hdr_p010: false,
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
                    caps: ClientCaps {
                        codecs: vec![Codec::H264],
                        max_width: 1920,
                        max_height: 1080,
                        cursor_forwarding: true,
                        relative_mouse: true,
                    },
                    display: DisplayRequest {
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
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let d = match tokio::time::timeout(
                    rem.min(Duration::from_millis(500)),
                    conn.read_datagram(),
                )
                .await
                {
                    Ok(Ok(d)) => d,
                    Ok(Err(_)) => break,
                    Err(_) => continue,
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

    #[test]
    fn linux_host_quic_audio_and_input_e2e_roundtrip() {
        use reach_input::gamepad::{buttons, MockGamepadBackend, RumbleFeedback};
        use reach_media::audio::{AudioOpusDecoder, AudioOpusEncoder, CHANNELS, FRAME_SAMPLES};
        use reach_proto::datagram::{AudioHeader, DatagramKind};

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
            let mock_gp = Arc::new(MockGamepadBackend::new());
            let mock_gp_host = Arc::clone(&mock_gp);

            let host_task = tokio::spawn(async move {
                let inc = host_ep.accept().await.expect("incoming");
                let conn = inc.accept().unwrap().await.expect("accept conn");
                let (mut send, mut recv, mut dec, first) = classify_first_msg(&conn).await.unwrap();
                assert!(matches!(first, ClientMsg::Hello { .. }));

                let (tx, mut rx) = mpsc::unbounded_channel::<HostMsg>();
                let _ = tx.send(HostMsg::Welcome {
                    version: reach_proto::PROTOCOL_VERSION,
                    host_name: "linux-audio-input-test".into(),
                });

                let mut cursor = LinuxCursorTracker::new();
                let mut cmsgs = Vec::new();
                cursor.poll(MouseModePolicy::Auto, false, &mut cmsgs);
                for m in cmsgs {
                    let _ = tx.send(m);
                }

                let mut router = GamepadSessionRouter::new(
                    Arc::clone(&mock_gp_host) as Arc<dyn reach_input::gamepad::VirtualGamepadBackend>,
                    Arc::new({
                        let tx_r = tx.clone();
                        move |fb| {
                            let _ = tx_r.send(HostMsg::GamepadRumble {
                                pad_id: fb.pad_id,
                                large_motor: fb.large_motor,
                                small_motor: fb.small_motor,
                            });
                        }
                    }),
                );

                // Flush Welcome + Cursor messages first.
                while let Ok(hm) = rx.try_recv() {
                    let mut w = Vec::new();
                    encode_frame(&hm, &mut w).unwrap();
                    let _ = send.write_all(&w).await;
                }

                // Stream 4 Opus 5ms audio datagrams to client.
                let mut aenc = AudioOpusEncoder::new(96_000).unwrap();
                let mut pcm = vec![0.15f32; FRAME_SAMPLES * CHANNELS];
                for s in 0..pcm.len() {
                    pcm[s] = ((s as f32) * 0.03).sin() * 0.15;
                }
                let mut dgram = Vec::new();
                for seq in 0..4u32 {
                    aenc.push_and_encode(&pcm, |pkt| {
                        dgram.clear();
                        AudioHeader {
                            seq,
                            capture_ts_us: (seq as u64) * 5_000,
                        }
                        .encode(pkt, &mut dgram);
                        let _ = conn.send_datagram(Bytes::copy_from_slice(&dgram));
                    })
                    .unwrap();
                }

                let mut saw_key = false;
                let mut saw_gp_connect = false;
                let mut saw_gp_report = false;
                let deadline = Instant::now() + Duration::from_secs(4);
                let mut ctrl_buf = [0u8; 2048];
                while Instant::now() < deadline && (!saw_key || !saw_gp_connect || !saw_gp_report) {
                    while let Ok(Some(cm)) = dec.next::<ClientMsg>() {
                        match cm {
                            ClientMsg::Key { .. } => saw_key = true,
                            ClientMsg::GamepadConnect { pad_id, name } => {
                                let ok = router.connect(pad_id, &name).is_ok();
                                let _ = tx.send(HostMsg::GamepadStatus {
                                    pad_id,
                                    connected: ok,
                                    backend: "MockGamepad".into(),
                                });
                                saw_gp_connect = true;
                            }
                            _ => {}
                        }
                    }
                    while let Ok(hm) = rx.try_recv() {
                        let mut w = Vec::new();
                        encode_frame(&hm, &mut w).unwrap();
                        let _ = send.write_all(&w).await;
                    }
                    if saw_key && saw_gp_connect && saw_gp_report {
                        break;
                    }
                    tokio::select! {
                        Ok(d) = conn.read_datagram() => {
                            if let Ok(DatagramKind::GamepadState) = datagram::kind_of(&d) {
                                if let Ok(gs) = GamepadStateDatagram::decode(&d) {
                                    if router.submit_datagram(gs.pad_id, gs.seq, GamepadReport {
                                        buttons: gs.buttons,
                                        left_trigger: gs.left_trigger,
                                        right_trigger: gs.right_trigger,
                                        thumb_lx: gs.thumb_lx,
                                        thumb_ly: gs.thumb_ly,
                                        thumb_rx: gs.thumb_rx,
                                        thumb_ry: gs.thumb_ry,
                                    }) {
                                        saw_gp_report = true;
                                    }
                                }
                            }
                        }
                        Ok(Some(n)) = recv.read(&mut ctrl_buf) => {
                            dec.push(&ctrl_buf[..n]);
                        }
                        _ = tokio::time::sleep(Duration::from_millis(20)) => {}
                    }
                }

                assert!(mock_gp_host.emit_rumble(RumbleFeedback {
                    pad_id: 0,
                    large_motor: 180,
                    small_motor: 90,
                }));
                while let Ok(hm) = rx.try_recv() {
                    let mut w = Vec::new();
                    encode_frame(&hm, &mut w).unwrap();
                    let _ = send.write_all(&w).await;
                }
                tokio::time::sleep(Duration::from_millis(80)).await;
                assert!(saw_key && saw_gp_connect && saw_gp_report);
            });

            let conn = client_ep.connect(host_addr, reach_proto::ALPN).await.unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            let mut wire = Vec::new();
            encode_frame(
                &ClientMsg::Hello {
                    version: reach_proto::PROTOCOL_VERSION,
                    caps: ClientCaps {
                        codecs: vec![Codec::H264],
                        max_width: 1280,
                        max_height: 720,
                        cursor_forwarding: true,
                        relative_mouse: true,
                    },
                    display: DisplayRequest {
                        width: 1280,
                        height: 720,
                        scale_permille: 1000,
                        refresh_mhz: 60_000,
                    },
                },
                &mut wire,
            )
            .unwrap();
            encode_frame(&ClientMsg::Key { usage: 0x1A, down: true }, &mut wire).unwrap();
            encode_frame(
                &ClientMsg::GamepadConnect {
                    pad_id: 0,
                    name: "TestPad".into(),
                },
                &mut wire,
            )
            .unwrap();
            send.write_all(&wire).await.unwrap();

            let mut adec = AudioOpusDecoder::new().unwrap();
            let mut decoded_pcm = Vec::new();
            let mut ctrl_dec = FrameDecoder::new();
            let mut ctrl_buf = [0u8; 4096];
            let mut got_cursor = false;
            let mut got_gp_status = false;
            let mut got_rumble = false;
            let mut audio_frames = 0usize;
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline && (!got_cursor || !got_rumble || audio_frames < 2) {
                tokio::select! {
                    Ok(d) = conn.read_datagram() => {
                        if let Ok(DatagramKind::Audio) = datagram::kind_of(&d) {
                            if let Ok((hdr, opus)) = AudioHeader::decode(&d) {
                                decoded_pcm.clear();
                                if let Ok(n) = adec.decode_packet(hdr.seq, opus, &mut decoded_pcm) {
                                    if n == FRAME_SAMPLES {
                                        audio_frames += 1;
                                    }
                                }
                            }
                        }
                    }
                    Ok(Some(n)) = recv.read(&mut ctrl_buf) => {
                        ctrl_dec.push(&ctrl_buf[..n]);
                        while let Ok(Some(hm)) = ctrl_dec.next::<HostMsg>() {
                            match hm {
                                HostMsg::CursorShape { .. } => got_cursor = true,
                                HostMsg::GamepadStatus { pad_id: 0, connected: true, .. } => {
                                    if !got_gp_status {
                                        got_gp_status = true;
                                        let mut gp_bytes = Vec::new();
                                        GamepadStateDatagram {
                                            pad_id: 0,
                                            seq: 1,
                                            buttons: buttons::A | buttons::START,
                                            left_trigger: 128,
                                            right_trigger: 255,
                                            thumb_lx: 12000,
                                            thumb_ly: -8000,
                                            thumb_rx: 0,
                                            thumb_ry: 0,
                                        }
                                        .encode(&mut gp_bytes);
                                        let _ = conn.send_datagram(Bytes::from(gp_bytes));
                                    }
                                }
                                HostMsg::GamepadRumble { large_motor: 180, small_motor: 90, .. } => got_rumble = true,
                                _ => {}
                            }
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
            }

            assert!(audio_frames >= 2, "expected >=2 Opus audio frames, got {audio_frames}");
            assert!(got_cursor, "expected CursorShape forwarding");
            assert!(got_gp_status, "expected GamepadStatus connected");
            assert!(got_rumble, "expected GamepadRumble feedback");
            let reports = mock_gp.reports_for(0);
            assert!(!reports.is_empty());
            assert_eq!(reports[0].right_trigger, 255);
            let _ = host_task.await;
        });
    }
}
