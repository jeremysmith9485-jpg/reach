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
    FrameDecoder, HdrStaticMetadata, HostMonitorInfo, HostMsg, HostWindowInfo, MouseMode,
    MouseModePolicy,
};
use reach_proto::datagram::{
    self, DatagramKind, GamepadStateDatagram, MicAudioHeader, MouseAbs, MouseRel, VideoFlags,
};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};

use crate::identity;
use crate::state::{ActivePairingUi, HostSettings, NetSimPreset, SharedHandle};
use crate::win::amf::EncoderConfig;
use crate::win::encoder::{WinEncoderRuntime, WinVideoEncoder};
use crate::win::capture::{
    focus_host_window, list_capturable_windows, monitor_rect_for_device, resize_host_window,
    window_capture_rect, Capturer,
};
use crate::win::gpu_priority;
use crate::win::input::{CursorTracker, InputInjector};
use crate::win::mic::{HostMicHandle, HostMicRouter};
use crate::win::vdd::{self, SoloGuard};
use windows::Win32::Foundation::RECT;

pub struct HostAuth {
    pub store: TrustedPeerStore,
    pub pairing: Option<PairingSession>,
    pub own_loopback_id: Option<String>,
    pub host_ticket: Option<ConnectionTicket>,
    pub active_peer_id: Option<String>,
    pub active_cancel: Option<Arc<AtomicBool>>,
    pub active_tx: Option<mpsc::UnboundedSender<HostMsg>>,
    pub active_perms: Option<Arc<Mutex<PeerPermissions>>>,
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
            active_perms: None,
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
                g.status_badge = "Hosting (waiting for connection)".into();
            }
        }
        tracing::info!("revoked trusted peer {}", short_id(endpoint_id));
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
            "updated permissions for {}: input={} files={} clip={} mic_gp={}",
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
    tracing::info!(
        "updated permissions (offline) for {}: input={} files={} clip={} mic_gp={}",
        short_id(endpoint_id),
        perms.allow_input,
        perms.allow_files,
        perms.allow_clipboard,
        perms.allow_mic_gamepads
    );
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

/// Enumerate physical Ethernet/Wi-Fi MAC addresses on this Windows host (active interfaces first)
/// so clients can send Wake-on-LAN magic packets when the PC is asleep.
pub fn collect_local_wol_macs() -> Vec<String> {
    use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
    use windows::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::Networking::WinSock::AF_UNSPEC;

    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 16 * 1024;
    let mut buf = vec![0u8; size as usize];
    let rc = unsafe {
        let r = GetAdaptersAddresses(
            AF_UNSPEC.0 as u32,
            flags,
            None,
            Some(buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>()),
            &mut size,
        );
        if r == ERROR_BUFFER_OVERFLOW.0 {
            buf.resize(size as usize, 0);
            GetAdaptersAddresses(
                AF_UNSPEC.0 as u32,
                flags,
                None,
                Some(buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>()),
                &mut size,
            )
        } else {
            r
        }
    };
    if rc != ERROR_SUCCESS.0 {
        return Vec::new();
    }

    let mut candidates: Vec<(bool, String)> = Vec::new();
    let mut cur = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    let mut guard = 0usize;
    while !cur.is_null() && guard < 256 {
        guard += 1;
        unsafe {
            let ad = &*cur;
            let if_type = ad.IfType;
            // 6 = IF_TYPE_ETHERNET_CSMACD, 71 = IF_TYPE_IEEE80211 (Wi-Fi)
            if (if_type == 6 || if_type == 71) && ad.PhysicalAddressLength == 6 {
                let desc = ad.Description.to_string().unwrap_or_default().to_ascii_lowercase();
                let friendly = ad
                    .FriendlyName
                    .to_string()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let skip = [
                    "virtual",
                    "hyper-v",
                    "vmware",
                    "virtualbox",
                    "wsl",
                    "vethernet",
                    "bluetooth",
                    "tailscale",
                    "zerotier",
                    "wireguard",
                    "loopback",
                ]
                .iter()
                .any(|pat| desc.contains(pat) || friendly.contains(pat));
                if !skip {
                    let mut mac = [0u8; 6];
                    mac.copy_from_slice(&ad.PhysicalAddress[..6]);
                    let is_up = ad.OperStatus.0 == 1;
                    candidates.push((is_up, reach_net::wol::format_mac(mac)));
                }
            }
            cur = ad.Next;
        }
    }
    candidates.sort_by_key(|(is_up, _)| !*is_up);
    reach_net::wol::normalize_mac_list(candidates.into_iter().map(|(_, m)| m))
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

/// RAII guard raising Windows multimedia timer resolution to 1 ms while streaming so pacing
/// and short waits don't quantize to the default 15.6 ms system tick.
struct WinTimerResGuard(bool);

#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(uperiod: u32) -> u32;
    fn timeEndPeriod(uperiod: u32) -> u32;
}

impl WinTimerResGuard {
    fn enter() -> Self {
        let ok = unsafe { timeBeginPeriod(1) == 0 };
        Self(ok)
    }
}

impl Drop for WinTimerResGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                let _ = timeEndPeriod(1);
            }
        }
    }
}

fn persist_recent_vdd_mode(shared: &SharedHandle, is_service: bool, w: u32, h: u32) {
    let to_save = shared.lock().ok().and_then(|mut g| {
        if g.host_settings.record_recent_vdd_mode(w, h) {
            Some(g.host_settings.clone())
        } else {
            None
        }
    });
    if let Some(updated) = to_save {
        updated.save(&identity::host_settings_path(is_service));
    }
}

fn should_defer_wgc_resize_for_inflight_vdd(
    frame_dims: (u32, u32),
    cur_dims: (u32, u32),
    inflight_target: Option<(u32, u32)>,
) -> bool {
    let Some(target) = inflight_target else {
        return false;
    };
    frame_dims != cur_dims && frame_dims != target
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
    let (builder, relay_label) = crate::net_cfg::endpoint_builder(is_service);
    let ep = builder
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
    tracing::info!(
        "hosting started ({relay_label}); endpoint_id={}, addrs={:?}, relay={:?}",
        ticket.endpoint_id,
        ticket.addrs,
        ticket.relay_url
    );

    if let Ok(mut a) = auth.lock() {
        a.host_ticket = Some(ticket.clone());
    }

    if is_service {
        crate::win::service::write_service_status(Some(&ticket_str), "Hosting (waiting for connection)");
    }

    let _broadcaster = LanBroadcaster::start(ticket);
    if (settings.target_device.is_empty() || vdd::is_device_virtual(&settings.target_device))
        && vdd::is_vdd_device_present()
    {
        match tokio::task::spawn_blocking(vdd::disable_virtual_display).await {
            Ok(Ok(_changed)) => {}
            Ok(Err(e)) => {
                tracing::warn!("could not disable virtual display on host start: {e:#}");
            }
            Err(e) => {
                tracing::warn!("disable_virtual_display task failed: {e}");
            }
        }
    }
    if let Ok(mut g) = shared.lock() {
        g.hosting = true;
        g.host_ticket = Some(ticket_str.clone());
        g.status_badge = "Hosting (waiting for connection)".into();
        g.host_stats_line.clear();
        g.monitors = vdd::list_monitors().into_iter().map(|m| m.entry).collect();
    }
    request_repaint(egui_ctx.as_ref());

    let session_slot: Arc<AsyncMutex<Option<ActiveSessionSlot>>> = Arc::new(AsyncMutex::new(None));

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

        let auth_c = auth.clone();
        let slot_c = session_slot.clone();
        let shared_c = shared.clone();
        let settings_c = settings.clone();
        let stop_master = stop.clone();
        let ctx_c = egui_ctx.clone();
        let svc_ticket = ticket_str.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_incoming_conn(
                conn,
                auth_c,
                slot_c,
                shared_c,
                settings_c,
                stop_master,
                ctx_c,
                is_service,
                svc_ticket,
            )
            .await
            {
                tracing::debug!("incoming peer ended: {e:#}");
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

pub struct ActiveSessionSlot {
    pub peer_id: String,
    pub conn: Connection,
    pub stop: Arc<AtomicBool>,
    pub taken_over: Arc<AtomicBool>,
    pub msg_tx: mpsc::UnboundedSender<HostMsg>,
    pub done_rx: oneshot::Receiver<()>,
}

struct DoneGuard(Option<oneshot::Sender<()>>);

impl Drop for DoneGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

pub async fn classify_first_msg(
    conn: &Connection,
) -> Result<(SendStream, RecvStream, FrameDecoder, ClientMsg)> {
    let (send_stream, mut recv_stream) = tokio::time::timeout(
        Duration::from_secs(10),
        conn.accept_bi(),
    )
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
    auth: HostAuthHandle,
    session_slot: Arc<AsyncMutex<Option<ActiveSessionSlot>>>,
    shared: SharedHandle,
    settings: HostSettings,
    stop_master: Arc<AtomicBool>,
    egui_ctx: Option<egui::Context>,
    is_service: bool,
    svc_ticket: String,
) -> Result<()> {
    let peer_id = conn.remote_id().to_string();
    let (mut send_stream, recv_stream, dec, first) = classify_first_msg(&conn).await?;

    let (authorized, is_loopback) = {
        let mut a = auth.lock().unwrap();
        if is_service {
            if let Ok(fresh) = TrustedPeerStore::load(identity::trusted_peers_path(true)) {
                a.store = fresh;
            }
        }
        let is_trusted = a.store.is_trusted(&peer_id);
        let is_loopback = a.own_loopback_id.as_deref() == Some(peer_id.as_str());
        (is_trusted || is_loopback, is_loopback)
    };

    // Case 1: Lightweight status probe never interrupts an active session.
    if matches!(first, ClientMsg::StatusProbe) {
        let busy_with_peer = auth.lock().unwrap().active_peer_id.is_some();
        let mut wire = Vec::new();
        encode_frame(
            &HostMsg::StatusReply {
                host_name: host_computer_name(),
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

    // Case 2: Untrusted peer (PairRequest or Hello -> AuthRequired) never interrupts active stream.
    if !authorized {
        tracing::warn!("unpaired peer attempted connect: {}", short_id(&peer_id));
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

    // Case 3: Authorized peer sending PairRequest directly gets confirmation without interrupting stream.
    if matches!(first, ClientMsg::PairRequest { .. }) {
        let mut wire = Vec::new();
        encode_frame(
            &HostMsg::PairResult {
                accepted: true,
                host_name: host_computer_name(),
                message: "Device is already paired with this host.".into(),
            },
            &mut wire,
        )?;
        send_stream.write_all(&wire).await?;
        let _ = send_stream.finish();
        tokio::time::sleep(Duration::from_millis(100)).await;
        return Ok(());
    }

    let (caps, initial_display) = match first {
        ClientMsg::Hello { version, caps, display } => {
            let (dw, dh) = (display.width, display.height);
            tracing::info!(
                "Hello v{version} from {}: codecs={:?} display={dw}x{dh}",
                short_id(&peer_id),
                caps.codecs
            );
            (caps, display)
        }
        other => anyhow::bail!("expected Hello/StatusProbe, got {other:?}"),
    };

    if let Ok(mut a) = auth.lock() {
        a.store.touch_last_seen(&peer_id);
    }

    let initial_perms = if is_loopback {
        PeerPermissions::full_access()
    } else {
        auth.lock().unwrap().store.permissions_for(&peer_id)
    };
    let active_perms = Arc::new(Mutex::new(initial_perms));

    // Case 4: Authorized session takeover — hold slot mutex so previous session drains & releases
    // WGC/AMF/WASAPI/SoloGuard completely before new session starts!
    let (sess_stop, taken_over, msg_tx, msg_rx, done_tx) = {
        let mut slot = session_slot.lock().await;
        if let Some(prev) = slot.take() {
            tracing::info!(
                "session takeover: disconnecting {} for {}",
                short_id(&prev.peer_id),
                short_id(&peer_id)
            );
            let _ = prev.msg_tx.send(HostMsg::TakenOver);
            prev.taken_over.store(true, Ordering::Relaxed);
            prev.stop.store(true, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_millis(50)).await;
            prev.conn.close(0u32.into(), b"taken-over");
            let _ = tokio::time::timeout(Duration::from_secs(6), prev.done_rx).await;
        }
        let sess_stop = Arc::new(AtomicBool::new(false));
        let taken_over = Arc::new(AtomicBool::new(false));
        let (msg_tx, msg_rx) = mpsc::unbounded_channel::<HostMsg>();
        let (done_tx, done_rx) = oneshot::channel::<()>();
        *slot = Some(ActiveSessionSlot {
            peer_id: peer_id.clone(),
            conn: conn.clone(),
            stop: sess_stop.clone(),
            taken_over: taken_over.clone(),
            msg_tx: msg_tx.clone(),
            done_rx,
        });
        if let Ok(mut a) = auth.lock() {
            a.active_peer_id = Some(peer_id);
            a.active_cancel = Some(sess_stop.clone());
            a.active_tx = Some(msg_tx.clone());
            a.active_perms = Some(active_perms.clone());
        }
        (sess_stop, taken_over, msg_tx, msg_rx, done_tx)
    };

    let _done_guard = DoneGuard(Some(done_tx));
    let res = handle_session(
        conn,
        send_stream,
        recv_stream,
        dec,
        caps,
        initial_display,
        shared.clone(),
        settings,
        sess_stop.clone(),
        taken_over,
        stop_master,
        msg_tx,
        msg_rx,
        active_perms,
        egui_ctx.clone(),
        is_service,
        is_loopback,
    )
    .await;

    if let Err(e) = res {
        tracing::warn!("session ended with error: {e:#}");
    }

    {
        let mut slot = session_slot.lock().await;
        if slot.as_ref().is_some_and(|s| Arc::ptr_eq(&s.stop, &sess_stop)) {
            *slot = None;
        }
    }
    if let Ok(mut a) = auth.lock() {
        if a.active_cancel
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, &sess_stop))
        {
            a.active_peer_id = None;
            a.active_cancel = None;
            a.active_tx = None;
            a.active_perms = None;
        }
    }
    if is_service {
        crate::win::service::write_service_status(
            Some(&svc_ticket),
            "Hosting (waiting for connection)",
        );
    }
    if let Ok(mut g) = shared.lock() {
        if g.hosting {
            g.host_peer = None;
            g.status_badge = "Hosting (waiting for connection)".into();
        }
    }
    request_repaint(egui_ctx.as_ref());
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
    let (send_stream, _recv_stream, _dec, first) = classify_first_msg(&conn).await?;
    handle_untrusted_first_msg(&peer_id, first, send_stream, &auth, &shared, egui_ctx.as_ref())
        .await
}

async fn handle_untrusted_first_msg(
    peer_id: &str,
    first: ClientMsg,
    mut send_stream: SendStream,
    auth: &HostAuthHandle,
    shared: &SharedHandle,
    egui_ctx: Option<&egui::Context>,
) -> Result<()> {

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
                                g.pairing_feedback =
                                    Some((false, format!("Failed saving trusted peer: {e}")));
                            }
                        }
                    }
                    if let Some(c) = egui_ctx {
                        c.request_repaint();
                    }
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
                        if let Some(c) = egui_ctx {
                            c.request_repaint();
                        }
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
    egui_ctx: Option<egui::Context>,
    is_service: bool,
    is_loopback: bool,
) -> Result<()> {
    let peer = conn.remote_id().to_string();
    tracing::info!("client connected: {peer} (loopback={is_loopback})");
    if let Ok(mut g) = shared.lock() {
        g.host_peer = Some(peer.clone());
        g.status_badge = format!("Streaming to {}...", &peer[..8.min(peer.len())]);
    }
    request_repaint(egui_ctx.as_ref());

    let codec = choose_codec(&settings, &caps.codecs);
    let init_hz = resolve_target_hz(initial_display.refresh_mhz, settings.target_fps);
    let wants_virtual = (settings.target_device.is_empty()
        || vdd::is_device_virtual(&settings.target_device))
        && vdd::is_vdd_device_present();

    let (target_device, is_virtual, mut solo_guard, mut dpi_guard) = if wants_virtual {
        let cached_modes: Vec<(u32, u32)> = shared
            .lock()
            .ok()
            .map(|g| g.host_settings.recent_vdd_modes.clone())
            .unwrap_or_else(|| settings.recent_vdd_modes.clone());
        let apply_init_res =
            should_apply_initial_display_resize(settings.live_resize_virtual, initial_display);
        let init_rw = (initial_display.width & !1).clamp(640, 7680);
        let init_rh = (initial_display.height & !1).clamp(480, 4320);
        let pref_mode = apply_init_res.then_some((init_rw, init_rh));
        let preseed_hz = init_hz.max(60);
        let guard = if settings.solo_virtual_display && !is_loopback {
            match SoloGuard::enter_virtual_only_with_modes(&cached_modes, pref_mode, preseed_hz) {
                Ok(g) => Some(g),
                Err(e) => {
                    tracing::warn!("could not switch to solo virtual display: {e:#}");
                    None
                }
            }
        } else {
            match SoloGuard::enter_virtual_extended_with_modes(&cached_modes, pref_mode, preseed_hz) {
                Ok(g) => Some(g),
                Err(e) => {
                    tracing::warn!("could not enable virtual display: {e:#}");
                    None
                }
            }
        };

        let mut switched_dev = None;
        let mut init_dpi_guard = None;
        if let Some(vd) = vdd::find_virtual_display() {
            if apply_init_res {
                let target_w = init_rw;
                let target_h = init_rh;
                let vdd_hz = preseed_hz;
                if (vd.entry.width, vd.entry.height, vd.entry.refresh_hz)
                    != (target_w, target_h, vdd_hz)
                {
                    if let Err(e) = vdd::set_mode(target_w, target_h, vdd_hz) {
                        tracing::warn!("initial VDD resize failed: {e:#}");
                        if format!("{e:#}").contains("SETMODE_ACCESS_DENIED") {
                            if let Ok(mut g) = shared.lock() {
                                g.vdd_needs_update = true;
                            }
                        }
                    } else {
                        persist_recent_vdd_mode(&shared, is_service, target_w, target_h);
                    }
                } else {
                    persist_recent_vdd_mode(&shared, is_service, target_w, target_h);
                }
            }
            if guard.as_ref().is_some() {
                std::thread::sleep(Duration::from_millis(150));
            }
            if initial_display.scale_permille >= 500 {
                match vdd::VirtualDisplayDpiGuard::enter(
                    &vd.entry.device_name,
                    initial_display.scale_permille,
                ) {
                    Ok(dg) => init_dpi_guard = Some(dg),
                    Err(e) => tracing::warn!("initial VDD DPI scaling skipped: {e:#}"),
                }
            }
            switched_dev = Some((vd.entry.device_name, true));
        }

        if let Ok(mut g) = shared.lock() {
            g.monitors = vdd::list_monitors().into_iter().map(|m| m.entry).collect();
        }
        request_repaint(egui_ctx.as_ref());

        if let Some((dev, is_v)) = switched_dev {
            (dev, is_v, guard, init_dpi_guard)
        } else {
            drop(init_dpi_guard);
            drop(guard);
            let monitors = vdd::list_monitors();
            let fallback = monitors
                .first()
                .map(|m| (m.entry.device_name.clone(), m.entry.is_virtual))
                .unwrap_or_else(|| (r"\\.\DISPLAY1".into(), false));
            (fallback.0, fallback.1, None, None)
        }
    } else {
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
        (dev, is_virt, None, None)
    };

    let initial_perms = *active_perms.lock().unwrap();
    let _ = msg_tx.send(HostMsg::Welcome {
        version: reach_proto::PROTOCOL_VERSION,
        host_name: host_computer_name(),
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
        reach_net::apps::PinnedAppStore::load_or_detect(identity::pinned_apps_path(is_service))
            .map(|s| s.wire_apps())
            .unwrap_or_default();
    let _ = msg_tx.send(HostMsg::PinnedApps { apps: initial_apps });

    // Spawn control writer task — always drains pending TakenOver/Error frames cleanly before closing.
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
    let injector = Arc::new(Mutex::new(InputInjector::default()));
    let mic_router: HostMicHandle = Arc::new(Mutex::new(None));
    let gamepad_router = if settings.enable_gamepads {
        let tx_rumble = msg_tx.clone();
        let backend = crate::win::gamepad::create_default_host_backend();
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
    let text_focus = Arc::new(crate::win::input::TextFocusDetector::spawn(msg_tx.clone()));
    let force_keyframe = Arc::new(AtomicBool::new(true));
    let abr_kf_reqs = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let last_input_at_ms = Arc::new(AtomicU64::new(0));
    let force_resize_now = Arc::new(AtomicBool::new(false));
    let mouse_policy = Arc::new(Mutex::new(MouseModePolicy::Auto));
    let pending_resize: Arc<Mutex<Option<(DisplayRequest, Instant)>>> = Arc::new(Mutex::new(None));
    let last_client_display = Arc::new(Mutex::new(initial_display));
    let client_max_bps = Arc::new(AtomicU64::new(
        (settings.bitrate_mbps as u64 * 1_000_000).max(3_000_000),
    ));
    let apply_init_live_resize =
        should_apply_initial_display_resize(settings.live_resize_virtual, initial_display);
    let client_live_resize = Arc::new(AtomicBool::new(apply_init_live_resize));
    let target_refresh_hz = Arc::new(AtomicU32::new(init_hz));
    let client_hdr_supported = Arc::new(AtomicBool::new(false));
    let client_hdr_enabled = Arc::new(AtomicBool::new(false));
    let active_input_rect = Arc::new(Mutex::new(monitor_rect_for_device(&target_device)));
    let requested_target: Arc<Mutex<Option<CaptureTarget>>> = Arc::new(Mutex::new(None));
    let requested_codec_pref: Arc<Mutex<Option<Option<Codec>>>> = Arc::new(Mutex::new(None));
    let list_sources_now = Arc::new(AtomicBool::new(false));
    let capture_cursor = Arc::new(AtomicBool::new(!caps.cursor_forwarding));
    let session_file_mgr = shared.lock().ok().and_then(|g| g.file_mgr.clone());
    let (file_bridge, dnd_bridge) = match session_file_mgr.clone() {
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
            let dnd = if !is_service {
                crate::win::dnd::HostDndBridge::start(
                    mgr,
                    conn.clone(),
                    msg_tx.clone(),
                    sess_stop.clone(),
                    tokio::runtime::Handle::current(),
                )
                .map(Arc::new)
            } else {
                None
            };
            (Some(bridge), dnd)
        }
        None => (None, None),
    };

    // Spawn datagram reader task (mouse abs/rel + gamepad state + client mic).
    let dgram_task = {
        let conn = conn.clone();
        let injector = injector.clone();
        let gamepad_dgram = gamepad_router.clone();
        let mic_dgram = mic_router.clone();
        let shared_dgram = shared.clone();
        let ctx_dgram = egui_ctx.clone();
        let active_input_rect_dgram = active_input_rect.clone();
        let active_perms_dgram = active_perms.clone();
        let last_input_dgram = last_input_at_ms.clone();
        let sess_stop = sess_stop.clone();
        let master_stop = master_stop.clone();
        tokio::spawn(async move {
            let mut last_desktop_attach = Instant::now();
            let mut last_mic_stats = Instant::now();
            while !sess_stop.load(Ordering::Relaxed) && !master_stop.load(Ordering::Relaxed) {
                let Ok(d) = conn.read_datagram().await else { break };
                let perms = *active_perms_dgram.lock().unwrap();
                if is_service && last_desktop_attach.elapsed() > Duration::from_secs(1) {
                    last_desktop_attach = Instant::now();
                    crate::win::service::attach_to_input_desktop();
                }
                match datagram::kind_of(&d) {
                    Ok(DatagramKind::MouseAbs) => {
                        if perms.allow_input {
                            if let Ok(m) = MouseAbs::decode(&d) {
                                last_input_dgram
                                    .store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
                                let mon_rect = *active_input_rect_dgram.lock().unwrap();
                                injector.lock().unwrap().inject_abs(m, mon_rect);
                            }
                        }
                    }
                    Ok(DatagramKind::MouseRel) => {
                        if perms.allow_input {
                            if let Ok(m) = MouseRel::decode(&d) {
                                last_input_dgram
                                    .store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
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
                    Ok(DatagramKind::MicAudio) => {
                        if perms.allow_mic_gamepads {
                            if let Ok((hdr, opus_bytes)) = MicAudioHeader::decode(&d) {
                                let rep = {
                                    let mut g = mic_dgram.lock().unwrap();
                                    if let Some(router) = g.as_mut() {
                                        router.on_datagram(hdr.seq, opus_bytes);
                                        if last_mic_stats.elapsed() >= Duration::from_secs(1) {
                                            last_mic_stats = Instant::now();
                                            Some(router.status_line())
                                        } else {
                                            None
                                        }
                                    } else {
                                        None
                                    }
                                };
                                if let Some(line) = rep {
                                    reach_log::set_section("Live Host Virtual Mic", &line);
                                    if let Ok(mut sg) = shared_dgram.lock() {
                                        sg.host_mic_stats = line;
                                    }
                                    request_repaint(ctx_dgram.as_ref());
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        })
    };

    let mut keep_awake_guard = (settings.keep_awake_while_streaming && !is_loopback)
        .then(crate::win::power::HostKeepAwakeGuard::enter);
    let reboot_requested = Arc::new(AtomicBool::new(false));

    // Spawn control reader task.
    let ctrl_task = {
        let injector = injector.clone();
        let gamepad_ctrl = gamepad_router.clone();
        let mic_ctrl = mic_router.clone();
        let allow_client_mic = settings.allow_client_mic;
        let preferred_mic_id = settings.virtual_mic_device_id.clone();
        let shared_ctrl = shared.clone();
        let ctx_ctrl = egui_ctx.clone();
        let text_focus = text_focus.clone();
        let force_keyframe = force_keyframe.clone();
        let abr_kf_reqs = abr_kf_reqs.clone();
        let last_input_at_ms = last_input_at_ms.clone();
        let force_resize_now = force_resize_now.clone();
        let mouse_policy = mouse_policy.clone();
        let pending_resize = pending_resize.clone();
        let last_client_display = last_client_display.clone();
        let msg_tx = msg_tx.clone();
        let sess_stop = sess_stop.clone();
        let master_stop = master_stop.clone();
        let client_max_bps = client_max_bps.clone();
        let client_live_resize = client_live_resize.clone();
        let target_refresh_hz = target_refresh_hz.clone();
        let client_hdr_supported = client_hdr_supported.clone();
        let client_hdr_enabled = client_hdr_enabled.clone();
        let active_input_rect = active_input_rect.clone();
        let requested_target = requested_target.clone();
        let list_sources_now = list_sources_now.clone();
        let host_target_fps = settings.target_fps;
        let host_live_resize = settings.live_resize_virtual;
        let active_input_rect_ctrl = active_input_rect.clone();
        let requested_target_ctrl = requested_target.clone();
        let requested_codec_ctrl = requested_codec_pref.clone();
        let list_sources_ctrl = list_sources_now.clone();
        let capture_cursor_ctrl = capture_cursor.clone();
        let active_perms_ctrl = active_perms.clone();
        let last_input_ctrl = last_input_at_ms.clone();
        let dnd_ctrl = dnd_bridge.clone();
        let reboot_ctrl = reboot_requested.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            while !sess_stop.load(Ordering::Relaxed) && !master_stop.load(Ordering::Relaxed) {
                let n = match recv_stream.read(&mut buf).await {
                    Ok(Some(n)) => n,
                    _ => break,
                };
                decoder.push(&buf[..n]);
                while let Ok(Some(msg)) = decoder.next::<ClientMsg>() {
                    let perms = *active_perms_ctrl.lock().unwrap();
                    match msg {
                        ClientMsg::Hello { .. }
                        | ClientMsg::PairRequest { .. }
                        | ClientMsg::StatusProbe => {}
                        ClientMsg::SetStreamPrefs { max_bitrate_mbps, live_resize } => {
                            let bps = (max_bitrate_mbps as u64 * 1_000_000).clamp(3_000_000, 120_000_000);
                            client_max_bps.store(bps, Ordering::Relaxed);
                            client_live_resize.store(host_live_resize && live_resize, Ordering::Relaxed);
                        }
                        ClientMsg::SetVideoColorPrefs {
                            target_refresh_mhz,
                            hdr_p010_supported,
                            hdr_enabled,
                        } => {
                            let hz = resolve_target_hz(target_refresh_mhz, host_target_fps);
                            target_refresh_hz.store(hz, Ordering::Relaxed);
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
                                "Windows host client toggled live cursor forwarding -> {}",
                                if forwarding { "forwarded" } else { "in-video" }
                            );
                        }
                        ClientMsg::ListPinnedApps => {
                            let apps = reach_net::apps::PinnedAppStore::load_or_detect(
                                identity::pinned_apps_path(is_service),
                            )
                            .map(|s| s.wire_apps())
                            .unwrap_or_default();
                            let _ = msg_tx.send(HostMsg::PinnedApps { apps });
                        }
                        ClientMsg::LaunchApp { app_id } => {
                            if !perms.allow_input {
                                let _ = msg_tx.send(HostMsg::AppLaunchResult {
                                    app_id,
                                    launched: false,
                                    message: "Cannot launch apps while in View-Only mode.".into(),
                                });
                                continue;
                            }
                            let store = reach_net::apps::PinnedAppStore::load_or_detect(
                                identity::pinned_apps_path(is_service),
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
                        ClientMsg::LaunchAppSeamless { app_id } => {
                            if !perms.allow_input {
                                let _ = msg_tx.send(HostMsg::AppLaunchResult {
                                    app_id,
                                    launched: false,
                                    message: "Cannot launch apps while in View-Only mode.".into(),
                                });
                                continue;
                            }
                            let store = reach_net::apps::PinnedAppStore::load_or_detect(
                                identity::pinned_apps_path(is_service),
                            );
                            let Some(app) = store.ok().and_then(|s| s.find(&app_id).cloned()) else {
                                let _ = msg_tx.send(HostMsg::AppLaunchResult {
                                    app_id,
                                    launched: false,
                                    message: "Pinned app not found on host.".into(),
                                });
                                continue;
                            };
                            let exe_base = reach_net::apps::executable_basename(&app);
                            let existing = crate::win::capture::find_capturable_window_for_launch(
                                None, &exe_base,
                            );
                            let spawned_pid = if existing.is_some() {
                                None
                            } else {
                                match reach_net::apps::launch_pinned_app_with_pid(&app) {
                                    Ok(pid) => Some(pid),
                                    Err(e) => {
                                        tracing::warn!("failed seamless launch '{}': {e:#}", app.name);
                                        let _ = msg_tx.send(HostMsg::AppLaunchResult {
                                            app_id,
                                            launched: false,
                                            message: format!("Failed to launch {}: {e}", app.name),
                                        });
                                        continue;
                                    }
                                }
                            };
                            let req_t = requested_target_ctrl.clone();
                            let last_disp = last_client_display.clone();
                            let live_r = client_live_resize.clone();
                            let stop_s = sess_stop.clone();
                            let tx_s = msg_tx.clone();
                            let app_name = app.name.clone();
                            tokio::spawn(async move {
                                if let Some((hwnd, title)) = existing {
                                    focus_host_window(hwnd);
                                    if live_r.load(Ordering::Relaxed) {
                                        let req = *last_disp.lock().unwrap();
                                        if req.width >= 640 && req.height >= 480 {
                                            let _ = resize_host_window(hwnd, req.width & !1, req.height & !1);
                                        }
                                    }
                                    *req_t.lock().unwrap() = Some(CaptureTarget::Window(hwnd));
                                    let _ = tx_s.send(HostMsg::AppLaunchResult {
                                        app_id,
                                        launched: true,
                                        message: format!("Seamless window: {title}"),
                                    });
                                    return;
                                }
                                let deadline = Instant::now() + Duration::from_secs(8);
                                while Instant::now() < deadline && !stop_s.load(Ordering::Relaxed) {
                                    tokio::time::sleep(Duration::from_millis(120)).await;
                                    let pid = spawned_pid;
                                    let eb = exe_base.clone();
                                    let found = tokio::task::spawn_blocking(move || {
                                        crate::win::capture::find_capturable_window_for_launch(pid, &eb)
                                    })
                                    .await
                                    .ok()
                                    .flatten();
                                    if let Some((hwnd, title)) = found {
                                        focus_host_window(hwnd);
                                        if live_r.load(Ordering::Relaxed) {
                                            let req = *last_disp.lock().unwrap();
                                            let _ = resize_host_window(
                                                hwnd,
                                                req.width & !1,
                                                req.height & !1,
                                            );
                                        }
                                        *req_t.lock().unwrap() = Some(CaptureTarget::Window(hwnd));
                                        let _ = tx_s.send(HostMsg::AppLaunchResult {
                                            app_id,
                                            launched: true,
                                            message: format!("Seamless window: {title}"),
                                        });
                                        return;
                                    }
                                }
                                let _ = tx_s.send(HostMsg::AppLaunchResult {
                                    app_id,
                                    launched: true,
                                    message: format!("Launched {app_name} (waiting for window)"),
                                });
                            });
                        }
                        ClientMsg::Resize(req) => {
                            *last_client_display.lock().unwrap() = req;
                            if req.refresh_mhz > 0 {
                                target_refresh_hz.store(
                                    resolve_target_hz(req.refresh_mhz, host_target_fps),
                                    Ordering::Relaxed,
                                );
                            }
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
                            if !perms.allow_input {
                                continue;
                            }
                            last_input_ctrl
                                .store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
                            let send_sas = {
                                let mut g = injector.lock().unwrap();
                                let chord = is_service && g.is_ctrl_alt_del_chord(usage, down);
                                g.inject_key(usage, down);
                                chord
                            };
                            if send_sas {
                                let ok = crate::win::input::try_send_windows_sas();
                                tracing::info!(
                                    "Windows service handled Ctrl+Alt+Del via SendSAS -> {ok}"
                                );
                            }
                        }
                        ClientMsg::Button { button, down } => {
                            if !perms.allow_input {
                                continue;
                            }
                            last_input_ctrl
                                .store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
                            let ibeam = if !down && button == reach_proto::control::MouseButton::Left {
                                crate::win::input::is_cursor_ibeam()
                            } else {
                                false
                            };
                            injector.lock().unwrap().inject_button(button, down);
                            if !down && button == reach_proto::control::MouseButton::Left {
                                if let Some(dnd) = &dnd_ctrl {
                                    dnd.clear_drag_out_active();
                                }
                                text_focus.notify_left_click(ibeam);
                            }
                        }
                        ClientMsg::Scroll { dx, dy } => {
                            if !perms.allow_input {
                                continue;
                            }
                            last_input_ctrl
                                .store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
                            injector.lock().unwrap().inject_scroll(dx, dy);
                        }
                        ClientMsg::Text(text) => {
                            if !perms.allow_input {
                                continue;
                            }
                            last_input_ctrl
                                .store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
                            injector.lock().unwrap().inject_text(&text);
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
                                    tracing::warn!("gamepad #{pad_id} connect failed: {e}");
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
                        ClientMsg::MicEnable { enabled, .. } => {
                            if enabled && allow_client_mic && perms.allow_mic_gamepads {
                                let dev_pref = shared_ctrl
                                    .lock()
                                    .ok()
                                    .map(|g| g.host_settings.virtual_mic_device_id.clone())
                                    .unwrap_or_else(|| preferred_mic_id.clone());
                                let sink = crate::win::mic::open_configured_virtual_mic(&dev_pref);
                                let avail = sink.is_available();
                                let dev_name = sink.device_name().to_string();
                                let stats_msg = if avail {
                                    format!("Active -> {dev_name}")
                                } else {
                                    sink.stats_label()
                                };
                                match HostMicRouter::new(sink) {
                                    Ok(mut router) => {
                                        let ui_line = if avail {
                                            router.status_line()
                                        } else {
                                            stats_msg.clone()
                                        };
                                        *mic_ctrl.lock().unwrap() = Some(router);
                                        if let Ok(mut g) = shared_ctrl.lock() {
                                            g.host_mic_stats = ui_line;
                                        }
                                        let _ = msg_tx.send(HostMsg::MicStatus {
                                            active: avail,
                                            device_name: dev_name,
                                            message: stats_msg,
                                        });
                                    }
                                    Err(e) => {
                                        let err_msg = format!("Mic decoder init failed: {e:#}");
                                        let _ = msg_tx.send(HostMsg::MicStatus {
                                            active: false,
                                            device_name: String::new(),
                                            message: err_msg,
                                        });
                                    }
                                }
                            } else {
                                *mic_ctrl.lock().unwrap() = None;
                                if let Ok(mut g) = shared_ctrl.lock() {
                                    g.host_mic_stats.clear();
                                }
                                let msg = if !allow_client_mic && enabled {
                                    "Client microphone disabled in Host Settings"
                                } else if !perms.allow_mic_gamepads && enabled {
                                    "Microphone disabled for this device"
                                } else {
                                    "Mic off"
                                };
                                let _ = msg_tx.send(HostMsg::MicStatus {
                                    active: false,
                                    device_name: String::new(),
                                    message: msg.into(),
                                });
                            }
                            request_repaint(ctx_ctrl.as_ref());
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
                        ClientMsg::DragInEnter { offer_id, files, x_norm, y_norm } => {
                            if perms.allow_input && perms.allow_files {
                                if let Some(dnd) = &dnd_ctrl {
                                    let r = *active_input_rect_ctrl.lock().unwrap();
                                    dnd.on_drag_in_enter(
                                        offer_id,
                                        files,
                                        x_norm,
                                        y_norm,
                                        (r.left, r.top, r.right, r.bottom),
                                    );
                                }
                            }
                        }
                        ClientMsg::DragInMove { x_norm, y_norm } => {
                            if perms.allow_input && perms.allow_files {
                                if let Some(dnd) = &dnd_ctrl {
                                    let r = *active_input_rect_ctrl.lock().unwrap();
                                    dnd.on_drag_in_move(
                                        x_norm,
                                        y_norm,
                                        (r.left, r.top, r.right, r.bottom),
                                    );
                                }
                            }
                        }
                        ClientMsg::DragInDrop { x_norm, y_norm } => {
                            if perms.allow_input && perms.allow_files {
                                if let Some(dnd) = &dnd_ctrl {
                                    let r = *active_input_rect_ctrl.lock().unwrap();
                                    dnd.on_drag_in_drop(
                                        x_norm,
                                        y_norm,
                                        (r.left, r.top, r.right, r.bottom),
                                    );
                                }
                            }
                        }
                        ClientMsg::DragInLeave => {
                            if perms.allow_input && perms.allow_files {
                                if let Some(dnd) = &dnd_ctrl {
                                    dnd.on_drag_in_leave();
                                }
                            }
                        }
                        ClientMsg::DragOutProbe { x_norm, y_norm } => {
                            if perms.allow_input && perms.allow_files {
                                if let Some(dnd) = &dnd_ctrl {
                                    let r = *active_input_rect_ctrl.lock().unwrap();
                                    dnd.on_drag_out_probe(
                                        x_norm,
                                        y_norm,
                                        (r.left, r.top, r.right, r.bottom),
                                    );
                                }
                            }
                        }
                        ClientMsg::DragOutCancel => {
                            if perms.allow_input && perms.allow_files {
                                if let Some(dnd) = &dnd_ctrl {
                                    dnd.on_drag_out_cancel();
                                }
                            }
                        }
                        ClientMsg::RestartHostPc => {
                            if !crate::win::power::can_accept_remote_reboot(
                                is_loopback,
                                perms.allow_input,
                            ) {
                                let msg = if is_loopback {
                                    "Remote restart is disabled in local loopback tests.".into()
                                } else {
                                    "Cannot restart host PC while in View-Only mode.".into()
                                };
                                let _ = msg_tx.send(HostMsg::AppLaunchResult {
                                    app_id: "__restart__".into(),
                                    launched: false,
                                    message: msg,
                                });
                                continue;
                            }
                            tracing::info!(
                                "accepted remote RestartHostPc request; restoring guards and arming 90s reconnect"
                            );
                            let _ = msg_tx.send(HostMsg::HostRebooting {
                                reconnect_window_secs: reach_net::reconnect::REBOOT_RECONNECT_WINDOW
                                    .as_secs() as u16,
                                message: format!(
                                    "Restarting {} — waiting up to 90s for Windows login...",
                                    host_computer_name()
                                ),
                            });
                            reboot_ctrl.store(true, Ordering::Release);
                            sess_stop.store(true, Ordering::Release);
                            break;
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

    // Optional silent speaker sink routing (mute host desk speakers while streaming) + WASAPI Loopback -> Opus 5ms.
    let mut audio_mute_guard = if settings.enable_audio
        && settings.mute_host_speakers
        && !is_loopback
    {
        let silent_pref = settings.silent_audio_device_id.clone();
        let vmic_pref = settings.virtual_mic_device_id.clone();
        match tokio::task::spawn_blocking(move || {
            crate::win::audio::HostAudioMuteGuard::enter(is_service, &silent_pref, &vmic_pref)
        })
        .await
        {
            Ok(Ok(guard)) => guard,
            Ok(Err(e)) => {
                tracing::warn!("could not route host speakers to silent sink: {e:#}");
                None
            }
            Err(e) => {
                tracing::warn!("silent audio sink task failed: {e:#}");
                None
            }
        }
    } else {
        None
    };

    let audio_thread = if settings.enable_audio {
        let capture_device_id = audio_mute_guard
            .as_ref()
            .map(|g| g.capture_device_id().to_string());
        let muted_sink_label = audio_mute_guard
            .as_ref()
            .map(|g| g.sink_name().to_string());
        Some(crate::win::audio::spawn_host_audio_thread(
            conn.clone(),
            shared.clone(),
            epoch,
            sess_stop.clone(),
            master_stop.clone(),
            egui_ctx.clone(),
            capture_device_id,
            muted_sink_label,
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
        let client_max_bps = client_max_bps.clone();
        let client_live_resize = client_live_resize.clone();
        let target_refresh_hz = target_refresh_hz.clone();
        let client_hdr_supported = client_hdr_supported.clone();
        let client_hdr_enabled = client_hdr_enabled.clone();
        let active_input_rect = active_input_rect.clone();
        let requested_target = requested_target.clone();
        let requested_codec_pref = requested_codec_pref.clone();
        let last_client_display = last_client_display.clone();
        let client_codecs = caps.codecs.clone();
        let list_sources_now = list_sources_now.clone();
        let initial_scale_permille = initial_display.scale_permille;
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
                    client_codecs,
                    requested_codec_pref,
                    epoch,
                    sess_stop.clone(),
                    master_stop,
                    msg_tx,
                    force_keyframe,
                    abr_kf_reqs,
                    last_input_at_ms,
                    force_resize_now,
                    mouse_policy,
                    pending_resize,
                    last_client_display,
                    client_max_bps,
                    client_live_resize,
                    target_refresh_hz,
                    initial_scale_permille,
                    client_hdr_supported,
                    client_hdr_enabled,
                    active_input_rect,
                    requested_target,
                    list_sources_now,
                    capture_cursor.clone(),
                    egui_ctx,
                    is_service,
                ) {
                    tracing::error!("capture/encode loop error: {e:#}");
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
                if let Some(dnd) = &dnd_bridge {
                    dnd.on_drag_in_leave();
                    dnd.on_drag_out_cancel();
                }
            }
            if prev_perms.allow_mic_gamepads && !cur_perms.allow_mic_gamepads {
                *mic_router.lock().unwrap() = None;
                if let Some(gp) = &gamepad_router {
                    gp.lock().unwrap().disconnect_all();
                }
                if let Ok(mut g) = shared.lock() {
                    g.host_mic_stats.clear();
                    g.host_gamepad_count = 0;
                }
                let _ = msg_tx.send(HostMsg::MicStatus {
                    active: false,
                    device_name: String::new(),
                    message: "Microphone disabled for this device".into(),
                });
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
                if !cur_perms.allow_files {
                    if let Some(dnd) = &dnd_bridge {
                        dnd.on_drag_in_leave();
                        dnd.on_drag_out_cancel();
                    }
                }
            }
            prev_perms = cur_perms;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    sess_stop.store(true, Ordering::Relaxed);
    injector.lock().unwrap().release_all();
    *mic_router.lock().unwrap() = None;
    if let Some(gp) = gamepad_router {
        gp.lock().unwrap().disconnect_all();
    }
    let master_stopping = master_stop.load(Ordering::Relaxed);
    let _ = tokio::task::spawn_blocking(move || {
        let _ = enc_thread.join();
        if let Some(a) = audio_thread {
            let _ = a.join();
        }
    })
    .await;
    if dpi_guard.is_some()
        || audio_mute_guard.is_some()
        || solo_guard.is_some()
        || keep_awake_guard.is_some()
    {
        let _ = tokio::task::spawn_blocking(move || {
            // Restore virtual display DPI while the virtual path is still active, before SoloGuard restores topology.
            drop(dpi_guard.take());
            drop(audio_mute_guard.take());
            drop(solo_guard.take());
            drop(keep_awake_guard.take());
        })
        .await;
    }
    let do_reboot = reboot_requested.load(Ordering::Acquire);
    if !do_reboot
        && crate::state::should_auto_lock_on_disconnect(
            settings.auto_lock_on_disconnect,
            is_loopback,
            taken_over.load(Ordering::Relaxed),
            master_stopping,
        )
    {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let _ = tokio::task::spawn_blocking(move || {
            if is_service {
                crate::win::service::attach_to_input_desktop();
            }
            match crate::win::audio::lock_workstation() {
                Ok(()) => tracing::info!("auto-locked Windows workstation after remote disconnect"),
                Err(e) => tracing::warn!("auto-lock workstation failed: {e:#}"),
            }
        })
        .await;
    }
    dgram_task.abort();
    ctrl_task.abort();
    let _ = tokio::time::timeout(Duration::from_millis(350), writer_task).await;
    if do_reboot {
        // Give QUIC a brief moment to deliver HostMsg::HostRebooting before closing the connection.
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    conn.close(0u32.into(), b"session ended");
    if let Some(dnd) = dnd_bridge {
        let _ = tokio::task::spawn_blocking(move || dnd.stop()).await;
    }
    if let Some(fb) = file_bridge {
        fb.stop();
    }
    if do_reboot {
        let reboot_res =
            tokio::task::spawn_blocking(crate::win::power::initiate_graceful_system_reboot).await;
        match reboot_res {
            Ok(Ok(())) => tracing::info!("host restart initiated cleanly"),
            Ok(Err(e)) => tracing::error!("failed initiating graceful host restart: {e:#}"),
            Err(e) => tracing::error!("host restart task panicked: {e}"),
        }
    }
    let refreshed_monitors = tokio::task::spawn_blocking(|| {
        vdd::list_monitors()
            .into_iter()
            .map(|m| m.entry)
            .collect::<Vec<_>>()
    })
    .await
    .ok();
    if let Ok(mut g) = shared.lock() {
        g.host_file_tx = None;
        g.host_resize_frozen = false;
        g.host_fullscreen_app = None;
        g.host_audio_stats.clear();
        g.host_mic_stats.clear();
        g.host_gamepad_count = 0;
        g.host_path = Default::default();
        if let Some(mons) = refreshed_monitors {
            g.monitors = mons;
        }
    }
    request_repaint(egui_ctx.as_ref());
    tracing::info!("session with {peer} closed");
    Ok(())
}

pub(crate) fn should_apply_initial_display_resize(
    host_live_resize: bool,
    req: DisplayRequest,
) -> bool {
    host_live_resize && req.width >= 640 && req.height >= 480
}

fn resolve_target_hz(req_mhz: u32, cap_fps: u32) -> u32 {
    if cap_fps > 0 {
        return cap_fps.clamp(15, 144);
    }
    if req_mhz >= 15_000 {
        (req_mhz / 1000).clamp(15, 144)
    } else {
        60
    }
}

fn should_encode_frame(
    last_encoded: Option<Instant>,
    now: Instant,
    target_hz: u32,
    force: bool,
) -> bool {
    if force {
        return true;
    }
    let Some(prev) = last_encoded else {
        return true;
    };
    let hz = target_hz.clamp(15, 144) as f64;
    // 0.88x frame period cleanly halves 60Hz -> 30.0fps and quarters 120Hz -> 30.0fps
    // while never dropping frames on a native 30Hz virtual monitor with small OS jitter.
    let min_interval = Duration::from_secs_f64(0.88 / hz);
    now.saturating_duration_since(prev) >= min_interval
}

fn emit_stream_color_info(
    msg_tx: &mpsc::UnboundedSender<HostMsg>,
    target_device: &str,
    stream_gen: u8,
    is_10bit: bool,
) {
    let hdr_metadata = if is_10bit {
        let (_, max_nits) = vdd::query_monitor_hdr_info(target_device);
        let mut meta = HdrStaticMetadata::default_bt2020_1000nit();
        meta.max_luminance_nits = max_nits as u32;
        meta.max_cll_nits = max_nits as u16;
        Some(meta)
    } else {
        None
    };
    let _ = msg_tx.send(HostMsg::StreamColorInfo {
        stream_gen,
        bit_depth: if is_10bit { 10 } else { 8 },
        transfer: if is_10bit {
            ColorTransfer::Hdr10PqBt2020
        } else {
            ColorTransfer::SdrBt709
        },
        hdr_metadata,
    });
}

fn build_capture_sources_msg(active: &CaptureTarget) -> HostMsg {
    let monitors = vdd::list_monitors()
        .into_iter()
        .map(|m| HostMonitorInfo {
            id: m.entry.device_name,
            name: m.entry.adapter_name,
            width: m.entry.width,
            height: m.entry.height,
            refresh_hz: m.entry.refresh_hz,
            left: m.entry.left,
            top: m.entry.top,
            is_primary: m.entry.left == 0 && m.entry.top == 0,
            is_virtual: m.entry.is_virtual,
        })
        .collect();
    let windows = list_capturable_windows()
        .into_iter()
        .map(|w| HostWindowInfo {
            hwnd: w.hwnd,
            title: w.title,
            app_name: w.app_name,
            width: w.width,
            height: w.height,
        })
        .collect();
    HostMsg::CaptureSources { monitors, windows, active: active.clone() }
}

fn target_rect_for(active: &CaptureTarget, fallback_device: &str) -> RECT {
    match active {
        CaptureTarget::Monitor(dev) => monitor_rect_for_device(dev),
        CaptureTarget::Window(hwnd) => {
            window_capture_rect(*hwnd).unwrap_or_else(|| monitor_rect_for_device(fallback_device))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn capture_encode_loop(
    conn: Connection,
    shared: SharedHandle,
    settings: HostSettings,
    target_device: String,
    is_virtual: bool,
    mut codec: Codec,
    client_codecs: Vec<Codec>,
    requested_codec_pref: Arc<Mutex<Option<Option<Codec>>>>,
    epoch: Instant,
    sess_stop: Arc<AtomicBool>,
    master_stop: Arc<AtomicBool>,
    msg_tx: mpsc::UnboundedSender<HostMsg>,
    force_keyframe: Arc<AtomicBool>,
    abr_kf_reqs: Arc<std::sync::atomic::AtomicU64>,
    last_input_at_ms: Arc<AtomicU64>,
    force_resize_now: Arc<AtomicBool>,
    mouse_policy: Arc<Mutex<MouseModePolicy>>,
    pending_resize: Arc<Mutex<Option<(DisplayRequest, Instant)>>>,
    last_client_display: Arc<Mutex<DisplayRequest>>,
    client_max_bps: Arc<AtomicU64>,
    client_live_resize: Arc<AtomicBool>,
    target_refresh_hz: Arc<AtomicU32>,
    initial_scale_permille: u16,
    client_hdr_supported: Arc<AtomicBool>,
    client_hdr_enabled: Arc<AtomicBool>,
    active_input_rect: Arc<Mutex<RECT>>,
    requested_target: Arc<Mutex<Option<CaptureTarget>>>,
    list_sources_now: Arc<AtomicBool>,
    capture_cursor: Arc<AtomicBool>,
    egui_ctx: Option<egui::Context>,
    is_service: bool,
) -> Result<()> {
    let _timer_guard = WinTimerResGuard::enter();
    if is_service {
        crate::win::service::attach_to_input_desktop();
    }
    let default_device = target_device.clone();
    let mut active_device = target_device.clone();
    let mut active_is_virtual = is_virtual;
    let mut active_target = CaptureTarget::Monitor(active_device.clone());
    let mut cur_capture_cursor = capture_cursor.load(Ordering::Relaxed);
    let mut cur_hz = target_refresh_hz.load(Ordering::Relaxed).clamp(15, 144);
    let mut cur_scale_permille = initial_scale_permille;
    let initial_hdr = (settings.hdr_p010 || client_hdr_enabled.load(Ordering::Relaxed))
        && client_hdr_supported.load(Ordering::Relaxed)
        && codec != Codec::H264;
    let mut want_hdr = initial_hdr;
    let mut cap_res = Err(anyhow::anyhow!("capturer not opened"));
    for attempt in 1..=4 {
        cap_res = Capturer::open_with_hdr(
            settings.capture_backend,
            &active_device,
            cur_capture_cursor,
            settings.hdr_p010,
        );
        if cap_res.is_ok() {
            break;
        }
        if attempt < 4 {
            tracing::warn!(
                "capturer open on {active_device} attempt {attempt} failed ({}); retrying after display settle",
                cap_res.as_ref().err().map(|e| format!("{e:#}")).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    let mut cap = match cap_res {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                "capturer open on {active_device} failed after 4 attempts ({e:#}); falling back to primary active monitor"
            );
            let fallback = Capturer::open_with_hdr(
                settings.capture_backend,
                "",
                cur_capture_cursor,
                settings.hdr_p010,
            )?;
            active_device = fallback.device_name().to_string();
            active_is_virtual = vdd::is_device_virtual(&active_device);
            active_target = CaptureTarget::Monitor(active_device.clone());
            fallback
        }
    };
    let opened_dev = cap.device_name().to_string();
    if !opened_dev.is_empty() && !opened_dev.eq_ignore_ascii_case(&active_device) {
        tracing::warn!(
            "capturer opened actual device {opened_dev} (requested {active_device}); syncing input rect"
        );
        active_device = opened_dev;
        active_is_virtual = vdd::is_device_virtual(&active_device);
        active_target = CaptureTarget::Monitor(active_device.clone());
    }
    *active_input_rect.lock().unwrap() = target_rect_for(&active_target, &active_device);
    tracing::info!("host capturer adapter: {} (device={active_device}, virtual={active_is_virtual})", cap.adapter_name());
    if settings.gpu_priority {
        gpu_priority::raise(cap.device());
    }
    let rt = WinEncoderRuntime::new();
    let mut last_cap_bps = client_max_bps.load(Ordering::Relaxed).max(1_000_000);
    let (init_min_bps, init_max_bps) =
        reach_net::abr::effective_bitrate_bounds(last_cap_bps, cur_hz);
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
    let mut net_sim = settings.net_sim.config().map(NetImpairment::new);
    let mut last_abr_tick = Instant::now();

    let (mut cur_w, mut cur_h) = cap.size();
    let reopen_win_encoder = |slot: &mut Option<WinVideoEncoder>,
                              rt: &WinEncoderRuntime,
                              cap: &Capturer,
                              cfg: &EncoderConfig,
                              fmt: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT|
     -> Result<()> {
        // Release the old hardware encoder and flush D3D11 before creating its replacement so
        // two VCN/AMF encoder sessions never compete on the same device during rapid resizes.
        *slot = None;
        unsafe { cap.context().Flush() };
        *slot = Some(WinVideoEncoder::open(rt, cap.device(), cfg, true, fmt)?);
        Ok(())
    };
    let mut enc: Option<WinVideoEncoder> = Some(WinVideoEncoder::open(
        &rt,
        cap.device(),
        &EncoderConfig {
            codec,
            width: cur_w & !1,
            height: cur_h & !1,
            fps: cur_hz,
            bitrate: abr.current_bps(),
            hdr_p010: want_hdr,
        },
        true,
        cap.dxgi_format(),
    )?);

    let mut stream_gen: u8 = 0;
    let _ = msg_tx.send(HostMsg::StreamStart {
        stream_gen,
        codec,
        width: cur_w & !1,
        height: cur_h & !1,
        refresh_mhz: cur_hz * 1000,
    });
    emit_stream_color_info(
        &msg_tx,
        &active_device,
        stream_gen,
        enc.as_ref().unwrap().is_10bit(),
    );
    let _ = msg_tx.send(build_capture_sources_msg(&active_target));

    let mut frame_id = 0u32;
    let mut gen_frames = 0u64;
    let mut last_encoded_at: Option<Instant> = None;
    let mut pending_bp_kf = false;
    let mut last_bp_kf_at = Instant::now() - Duration::from_secs(1);
    let mut bits = Vec::with_capacity(512 * 1024);
    let mut dgram_buf = Vec::with_capacity(1500);
    let mut cursor = CursorTracker::new();
    let mut cursor_msgs = Vec::new();
    let mut last_cursor_poll = Instant::now();
    let mut last_sent_policy = MouseModePolicy::Auto;

    let mut h_cap = Histogram::<u64>::new_with_bounds(1, 10_000_000, 3)?;
    let mut h_enc = Histogram::<u64>::new_with_bounds(1, 10_000_000, 3)?;
    let mut sent_frames = 0u64;
    let mut dropped_bp = 0u64;
    let mut sent_bytes = 0u64;
    let mut static_refine_count: u8 = 0;
    let mut last_report = Instant::now();
    let mut last_rect = target_rect_for(&active_target, &active_device);
    *active_input_rect.lock().unwrap() = last_rect;
    let mut last_fs_poll = Instant::now() - Duration::from_secs(1);
    let mut last_win_rect_poll = Instant::now();
    let mut last_rect_sync = Instant::now();
    let mut resize_frozen = false;
    let mut deferred_resize: Option<DisplayRequest> = None;

    // Dedicated coalescing worker thread for virtual-display mode/DPI switches so live
    // Hyprland tile moves/swaps never stall video capture or cursor polling.
    struct VddResizeJob {
        device: String,
        target_w: u32,
        target_h: u32,
        target_hz: u32,
        change_mode: bool,
        scale_permille: u16,
        change_dpi: bool,
    }
    struct VddResizeWorker {
        slot: std::sync::Arc<(Mutex<Option<VddResizeJob>>, std::sync::Condvar)>,
        rect_dirty: std::sync::Arc<AtomicBool>,
        settled_mode: std::sync::Arc<Mutex<Option<(u32, u32)>>>,
        in_flight_target: std::sync::Arc<Mutex<Option<(u32, u32)>>>,
        stop: std::sync::Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }
    impl VddResizeWorker {
        fn spawn(
            shared: SharedHandle,
            active_input_rect: Arc<Mutex<RECT>>,
            sess_stop: Arc<AtomicBool>,
            master_stop: Arc<AtomicBool>,
            is_service: bool,
        ) -> Self {
            let slot: Arc<(Mutex<Option<VddResizeJob>>, std::sync::Condvar)> =
                Arc::new((Mutex::new(None), std::sync::Condvar::new()));
            let rect_dirty = Arc::new(AtomicBool::new(false));
            let settled_mode: Arc<Mutex<Option<(u32, u32)>>> = Arc::new(Mutex::new(None));
            let in_flight_target: Arc<Mutex<Option<(u32, u32)>>> = Arc::new(Mutex::new(None));
            let stop = Arc::new(AtomicBool::new(false));
            let slot_t = slot.clone();
            let dirty_t = rect_dirty.clone();
            let settled_t = settled_mode.clone();
            let inflight_t = in_flight_target.clone();
            let stop_t = stop.clone();
            let thread = std::thread::Builder::new()
                .name("reach-host-vdd-resize".into())
                .spawn(move || {
                    loop {
                        let job = {
                            let (lock, cv) = &*slot_t;
                            let mut g = lock.lock().unwrap();
                            loop {
                                if stop_t.load(Ordering::Relaxed)
                                    || sess_stop.load(Ordering::Relaxed)
                                    || master_stop.load(Ordering::Relaxed)
                                {
                                    *inflight_t.lock().unwrap() = None;
                                    return;
                                }
                                if let Some(j) = g.take() {
                                    if j.change_mode {
                                        *inflight_t.lock().unwrap() =
                                            Some((j.target_w & !1, j.target_h & !1));
                                    }
                                    break j;
                                }
                                *inflight_t.lock().unwrap() = None;
                                let (ng, _) = cv.wait_timeout(g, Duration::from_millis(100)).unwrap();
                                g = ng;
                            }
                        };
                        let mut changed = false;
                        if job.change_mode {
                            match vdd::set_mode(job.target_w, job.target_h, job.target_hz) {
                                Ok(elapsed) => {
                                    tracing::info!(
                                        "live resized VDD to {}x{}@{} in {:.0}ms",
                                        job.target_w,
                                        job.target_h,
                                        job.target_hz,
                                        elapsed.as_secs_f64() * 1e3
                                    );
                                    let settled = vdd::current_mode(&job.device)
                                        .map(|m| (m.0 & !1, m.1 & !1))
                                        .unwrap_or((job.target_w & !1, job.target_h & !1));
                                    persist_recent_vdd_mode(&shared, is_service, settled.0, settled.1);
                                    *settled_t.lock().unwrap() = Some(settled);
                                    changed = true;
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        "live resize to {}x{} failed: {e:#}",
                                        job.target_w,
                                        job.target_h
                                    );
                                    if format!("{e:#}").contains("SETMODE_ACCESS_DENIED") {
                                        if let Ok(mut sg) = shared.lock() {
                                            sg.vdd_needs_update = true;
                                        }
                                    }
                                }
                            }
                        }
                        if job.scale_permille >= 500 && (changed || job.change_dpi) {
                            if let Err(e) =
                                vdd::set_display_dpi_scale(&job.device, job.scale_permille)
                            {
                                tracing::warn!("live VDD DPI scale update failed: {e:#}");
                            }
                            changed = true;
                        }
                        if changed {
                            let r = monitor_rect_for_device(&job.device);
                            *active_input_rect.lock().unwrap() = r;
                            dirty_t.store(true, Ordering::Release);
                        }
                        let next_target = slot_t.0.lock().ok().and_then(|g| {
                            g.as_ref()
                                .filter(|j| j.change_mode)
                                .map(|j| (j.target_w & !1, j.target_h & !1))
                        });
                        *inflight_t.lock().unwrap() = next_target;
                    }
                })
                .ok();
            Self { slot, rect_dirty, settled_mode, in_flight_target, stop, thread }
        }
        fn submit(&self, job: VddResizeJob) {
            if job.change_mode {
                *self.in_flight_target.lock().unwrap() =
                    Some((job.target_w & !1, job.target_h & !1));
            }
            let (lock, cv) = &*self.slot;
            if let Ok(mut g) = lock.lock() {
                *g = Some(job);
                cv.notify_one();
            }
        }
        fn in_flight_target(&self) -> Option<(u32, u32)> {
            *self.in_flight_target.lock().unwrap()
        }
        fn take_settled_mode(&self) -> Option<(u32, u32)> {
            self.settled_mode.lock().ok().and_then(|mut g| g.take())
        }
    }
    impl Drop for VddResizeWorker {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            self.slot.1.notify_all();
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }
    let vdd_resize_worker = VddResizeWorker::spawn(
        shared.clone(),
        active_input_rect.clone(),
        sess_stop.clone(),
        master_stop.clone(),
        is_service,
    );
    let mut last_requested_vdd_mode: (u32, u32) = (cur_w & !1, cur_h & !1);
    let mut last_captured_at: Option<Instant> = None;
    let mut post_vdd_resize: Option<((u32, u32), Instant, u8)> = None;
    let mut last_reopen_at = Instant::now() - Duration::from_secs(10);
    let mut kf_pending_since: Option<Instant> = None;
    let mut consecutive_enc_errors: u32 = 0;
    let mut pk_cache: Option<(usize, Packetizer)> = None;

    while !sess_stop.load(Ordering::Relaxed) && !master_stop.load(Ordering::Relaxed) {
        let want_capture_cursor = capture_cursor.load(Ordering::Relaxed);
        if want_capture_cursor != cur_capture_cursor {
            cur_capture_cursor = want_capture_cursor;
            cap.set_capture_cursor(cur_capture_cursor);
            if !cur_capture_cursor {
                cursor.reset_shape_cache();
            }
            tracing::info!(
                "Windows host switched cursor capture -> {}",
                if cur_capture_cursor { "in-video" } else { "forwarded" }
            );
        }

        if list_sources_now.swap(false, Ordering::Relaxed) {
            let _ = msg_tx.send(build_capture_sources_msg(&active_target));
        }

        if let Some(next_target) = requested_target.lock().unwrap().take() {
            if next_target != active_target {
                let open_res = match &next_target {
                    CaptureTarget::Monitor(dev) => Capturer::open_with_hdr(
                        settings.capture_backend,
                        dev,
                        cur_capture_cursor,
                        settings.hdr_p010,
                    ),
                    CaptureTarget::Window(hwnd) => {
                        focus_host_window(*hwnd);
                        if client_live_resize.load(Ordering::Relaxed) {
                            let req = *last_client_display.lock().unwrap();
                            if req.width >= 640 && req.height >= 480 {
                                let _ = resize_host_window(*hwnd, req.width & !1, req.height & !1);
                            }
                        }
                        Capturer::open_window_with_hdr(*hwnd, cur_capture_cursor, settings.hdr_p010)
                    }
                };
                match open_res {
                    Ok(new_cap) => {
                        if let CaptureTarget::Monitor(dev) = &next_target {
                            active_device = dev.clone();
                            active_is_virtual = vdd::list_monitors()
                                .into_iter()
                                .find(|m| m.entry.device_name == *dev)
                                .map(|m| m.entry.is_virtual)
                                .unwrap_or(false);
                        } else {
                            active_is_virtual = false;
                        }
                        active_target = next_target;
                        if !active_is_virtual && resize_frozen {
                            resize_frozen = false;
                            let _ = msg_tx.send(HostMsg::ResizeFrozen(false));
                            if let Ok(mut g) = shared.lock() {
                                g.host_resize_frozen = false;
                                g.host_fullscreen_app = None;
                            }
                            request_repaint(egui_ctx.as_ref());
                        }
                        cap = new_cap;
                        if settings.gpu_priority {
                            gpu_priority::raise(cap.device());
                        }
                        let (nw, nh) = cap.size();
                        cur_w = nw;
                        cur_h = nh;
                        last_rect = target_rect_for(&active_target, &active_device);
                        *active_input_rect.lock().unwrap() = last_rect;
                        stream_gen = stream_gen.wrapping_add(1);
                        gen_frames = 0;
                        last_encoded_at = None;
                        pending_bp_kf = false;
                        abr.on_stream_reset();
                        reopen_win_encoder(
                            &mut enc,
                            &rt,
                            &cap,
                            &EncoderConfig {
                                codec,
                                width: cur_w & !1,
                                height: cur_h & !1,
                                fps: cur_hz,
                                bitrate: abr.current_bps(),
                                hdr_p010: want_hdr,
                            },
                            cap.dxgi_format(),
                        )?;
                        force_keyframe.store(true, Ordering::Relaxed);
                        let _ = msg_tx.send(HostMsg::StreamStart {
                            stream_gen,
                            codec,
                            width: cur_w & !1,
                            height: cur_h & !1,
                            refresh_mhz: cur_hz * 1000,
                        });
                        emit_stream_color_info(
                            &msg_tx,
                            &active_device,
                            stream_gen,
                            enc.as_ref().unwrap().is_10bit(),
                        );
                        let _ = msg_tx.send(build_capture_sources_msg(&active_target));
                    }
                    Err(e) => {
                        tracing::warn!("switch capture target {next_target:?} failed: {e:#}");
                        let _ = msg_tx.send(build_capture_sources_msg(&active_target));
                    }
                }
            }
        }

        if let CaptureTarget::Window(hwnd) = active_target {
            if last_win_rect_poll.elapsed() >= Duration::from_millis(150) {
                last_win_rect_poll = Instant::now();
                if let Some(r) = window_capture_rect(hwnd) {
                    last_rect = r;
                    *active_input_rect.lock().unwrap() = r;
                }
            }
        } else if last_rect_sync.elapsed() >= Duration::from_millis(150) {
            last_rect_sync = Instant::now();
            let rw = last_rect.right - last_rect.left;
            let rh = last_rect.bottom - last_rect.top;
            if (rw - cur_w as i32).abs() > 1 || (rh - cur_h as i32).abs() > 1 {
                let fresh = target_rect_for(&active_target, &active_device);
                if fresh != last_rect {
                    tracing::info!(
                        "Synced drifted monitor input rect ({},{},{},{}) -> ({},{},{},{}) for capture {}x{}",
                        last_rect.left, last_rect.top, last_rect.right, last_rect.bottom,
                        fresh.left, fresh.top, fresh.right, fresh.bottom,
                        cur_w, cur_h
                    );
                    last_rect = fresh;
                    *active_input_rect.lock().unwrap() = fresh;
                }
            }
        }

        let cur_cap_bps = client_max_bps.load(Ordering::Relaxed).max(1_000_000);
        if cur_cap_bps != last_cap_bps {
            last_cap_bps = cur_cap_bps;
            let (min_b, max_b) = reach_net::abr::effective_bitrate_bounds(cur_cap_bps, cur_hz);
            abr.set_bounds(min_b, max_b);
            enc.as_mut().unwrap().set_bitrate(abr.current_bps());
        }
        // Poll fullscreen app freeze state & apply debounced live resize / DPI scale requests.
        if active_is_virtual {
            let allow_res_change = client_live_resize.load(Ordering::Relaxed);
            if allow_res_change && settings.freeze_on_fullscreen && last_fs_poll.elapsed() >= Duration::from_millis(250) {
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

            if let Some((sw, sh)) = vdd_resize_worker.take_settled_mode() {
                last_rect = target_rect_for(&active_target, &active_device);
                *active_input_rect.lock().unwrap() = last_rect;
                post_vdd_resize = Some(((sw, sh), Instant::now(), 0));
            }
            if vdd_resize_worker.rect_dirty.swap(false, Ordering::AcqRel) {
                last_rect = target_rect_for(&active_target, &active_device);
                *active_input_rect.lock().unwrap() = last_rect;
            }
            let forced = force_resize_now.swap(false, Ordering::Relaxed);
            let due = {
                let mut g = pending_resize.lock().unwrap();
                if let Some((req, at)) = *g {
                    if at.elapsed() >= Duration::from_millis(25) || forced {
                        *g = None;
                        Some(req)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            let apply_req = if let Some(req) = due {
                if allow_res_change && resize_frozen && !forced {
                    deferred_resize = Some(req);
                    None
                } else {
                    deferred_resize = None;
                    Some(req)
                }
            } else if (!resize_frozen || forced) && deferred_resize.is_some() {
                deferred_resize.take()
            } else {
                None
            };
            if let Some(req) = apply_req {
                let rw = (req.width & !1).clamp(640, 7680);
                let rh = (req.height & !1).clamp(480, 4320);
                let can_resize_mode =
                    (allow_res_change || (forced && settings.live_resize_virtual))
                        && ((rw, rh) != last_requested_vdd_mode || forced);
                let change_dpi = req.scale_permille >= 500
                    && (can_resize_mode || req.scale_permille != cur_scale_permille);
                if can_resize_mode || change_dpi {
                    let req_hz = target_refresh_hz.load(Ordering::Relaxed).clamp(15, 144);
                    let vdd_hz = req_hz.max(60);
                    if can_resize_mode {
                        last_requested_vdd_mode = (rw, rh);
                    }
                    if req.scale_permille >= 500 {
                        cur_scale_permille = req.scale_permille;
                    }
                    vdd_resize_worker.submit(VddResizeJob {
                        device: active_device.clone(),
                        target_w: rw,
                        target_h: rh,
                        target_hz: vdd_hz,
                        change_mode: can_resize_mode,
                        scale_permille: req.scale_permille,
                        change_dpi,
                    });
                }
            }
        } else if let CaptureTarget::Window(hwnd) = active_target {
            if client_live_resize.load(Ordering::Relaxed) {
                let forced = force_resize_now.swap(false, Ordering::Relaxed);
                let due = {
                    let mut g = pending_resize.lock().unwrap();
                    if let Some((req, at)) = *g {
                        if at.elapsed() >= Duration::from_millis(35) || forced {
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
                    let rw = (req.width & !1).clamp(320, 7680);
                    let rh = (req.height & !1).clamp(240, 4320);
                    if (rw, rh) != (cur_w & !1, cur_h & !1) && resize_host_window(hwnd, rw, rh) {
                        if let Some(r) = window_capture_rect(hwnd) {
                            last_rect = r;
                            *active_input_rect.lock().unwrap() = r;
                        }
                    }
                }
            }
        }

        // Live codec switch requested via Quick Menu (SetVideoCodec).
        if let Some(codec_pref) = requested_codec_pref.lock().unwrap().take() {
            let desired_codec = codec_pref.unwrap_or_else(|| choose_codec(&settings, &client_codecs));
            if desired_codec != codec {
                let prev_codec = codec;
                let prev_hdr = want_hdr;
                let next_hdr = (settings.hdr_p010 || client_hdr_enabled.load(Ordering::Relaxed))
                    && client_hdr_supported.load(Ordering::Relaxed)
                    && desired_codec != Codec::H264;
                match reopen_win_encoder(
                    &mut enc,
                    &rt,
                    &cap,
                    &EncoderConfig {
                        codec: desired_codec,
                        width: cur_w & !1,
                        height: cur_h & !1,
                        fps: cur_hz,
                        bitrate: abr.current_bps(),
                        hdr_p010: next_hdr,
                    },
                    cap.dxgi_format(),
                ) {
                    Ok(()) => {
                        codec = desired_codec;
                        want_hdr = next_hdr;
                        stream_gen = stream_gen.wrapping_add(1);
                        gen_frames = 0;
                        last_encoded_at = None;
                        pending_bp_kf = false;
                        abr.on_stream_reset();
                        force_keyframe.store(true, Ordering::Relaxed);
                        tracing::info!("live switched Windows host codec {prev_codec:?} -> {codec:?}");
                        let _ = msg_tx.send(HostMsg::StreamStart {
                            stream_gen,
                            codec,
                            width: cur_w & !1,
                            height: cur_h & !1,
                            refresh_mhz: cur_hz * 1000,
                        });
                        emit_stream_color_info(
                            &msg_tx,
                            &active_device,
                            stream_gen,
                            enc.as_ref().unwrap().is_10bit(),
                        );
                    }
                    Err(e) => {
                        tracing::warn!(
                            "live codec switch {prev_codec:?} -> {desired_codec:?} failed ({e:#}); restoring {prev_codec:?}"
                        );
                        reopen_win_encoder(
                            &mut enc,
                            &rt,
                            &cap,
                            &EncoderConfig {
                                codec: prev_codec,
                                width: cur_w & !1,
                                height: cur_h & !1,
                                fps: cur_hz,
                                bitrate: abr.current_bps(),
                                hdr_p010: prev_hdr,
                            },
                            cap.dxgi_format(),
                        )?;
                        force_keyframe.store(true, Ordering::Relaxed);
                    }
                }
            }
        }

        // Dynamic refresh-rate or HDR P010 transition requested via SetVideoColorPrefs / Resize.
        let desired_hz = target_refresh_hz.load(Ordering::Relaxed).clamp(15, 144);
        let desired_hdr = (settings.hdr_p010 || client_hdr_enabled.load(Ordering::Relaxed))
            && client_hdr_supported.load(Ordering::Relaxed)
            && codec != Codec::H264;
        if desired_hz != cur_hz || desired_hdr != want_hdr {
            if desired_hz.max(60) != cur_hz.max(60)
                && active_is_virtual
                && settings.live_resize_virtual
                && !resize_frozen
            {
                let _ = vdd::set_mode(cur_w & !1, cur_h & !1, desired_hz.max(60));
            }
            cur_hz = desired_hz;
            want_hdr = desired_hdr;
            let (min_b, max_b) = reach_net::abr::effective_bitrate_bounds(last_cap_bps, cur_hz);
            abr.set_bounds(min_b, max_b);
            stream_gen = stream_gen.wrapping_add(1);
            gen_frames = 0;
            last_encoded_at = None;
            pending_bp_kf = false;
            abr.on_stream_reset();
            reopen_win_encoder(
                &mut enc,
                &rt,
                &cap,
                &EncoderConfig {
                    codec,
                    width: cur_w & !1,
                    height: cur_h & !1,
                    fps: cur_hz,
                    bitrate: abr.current_bps(),
                    hdr_p010: want_hdr,
                },
                cap.dxgi_format(),
            )?;
            force_keyframe.store(true, Ordering::Relaxed);
            let _ = msg_tx.send(HostMsg::StreamStart {
                stream_gen,
                codec,
                width: cur_w & !1,
                height: cur_h & !1,
                refresh_mhz: cur_hz * 1000,
            });
            emit_stream_color_info(
                &msg_tx,
                &active_device,
                stream_gen,
                enc.as_ref().unwrap().is_10bit(),
            );
        }

        // Poll cursor shape & mode even when desktop is static.
        let cursor_interval = if cur_hz >= 100 {
            Duration::from_millis(8)
        } else {
            Duration::from_millis(16)
        };
        if last_cursor_poll.elapsed() >= cursor_interval {
            last_cursor_poll = Instant::now();
            let pol = *mouse_policy.lock().unwrap();
            cursor_msgs.clear();
            cursor.poll(last_rect, &mut cursor_msgs);
            for m in cursor_msgs.drain(..) {
                if cur_capture_cursor
                    && matches!(m, HostMsg::CursorShape { .. } | HostMsg::CursorSet { .. })
                {
                    continue;
                }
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
            let path = crate::net_cfg::describe_connection_path(&conn);
            abr.set_direct_path(
                settings.net_sim == NetSimPreset::Off
                    && path.kind == crate::net_cfg::PathKind::Direct,
            );
            let kfs = abr_kf_reqs.swap(0, Ordering::Relaxed);
            for _ in 0..kfs {
                abr.on_keyframe_request();
            }
            if path.rtt_ms > 0.0 {
                abr.on_rtt_ms(path.rtt_ms);
            }
            if let Some(new_bps) = abr.tick(Instant::now()) {
                enc.as_mut().unwrap().set_bitrate(new_bps);
                tracing::info!(
                    "ABR {} -> {:.1} Mbps (fec {}%)",
                    abr.state_label(),
                    new_bps as f64 / 1e6,
                    abr.fec_parity_permille() as f64 / 10.0
                );
            }
        }

        // Self-heal WGC capture if DWM closed the GraphicsCaptureItem, stalled after a
        // ReachVDD mode switch, or silently stopped delivering frames.
        if matches!(active_target, CaptureTarget::Monitor(_)) {
            if force_keyframe.load(Ordering::Relaxed) {
                if kf_pending_since.is_none() {
                    kf_pending_since = Some(Instant::now());
                }
            } else {
                kf_pending_since = None;
            }
            let item_died = cap.is_closed();
            let resize_stalled = active_is_virtual
                && post_vdd_resize.is_some_and(|((sw, sh), since, tries)| {
                    tries < 6
                        && (((cur_w & !1, cur_h & !1) != (sw, sh))
                            || last_captured_at.is_none_or(|t| t < since))
                        && since.elapsed() >= Duration::from_millis(if tries == 0 { 90 } else { 220 })
                });
            let can_watchdog_reopen = last_reopen_at.elapsed() >= Duration::from_millis(2500);
            let no_frame_while_kf = can_watchdog_reopen
                && kf_pending_since.is_some_and(|t| t.elapsed() >= Duration::from_millis(1500))
                && cap.last_frame().is_none();
            let input_ms = last_input_at_ms.load(Ordering::Relaxed);
            let recent_input = input_ms > 0
                && (epoch.elapsed().as_millis() as u64).saturating_sub(input_ms) <= 2000;
            let active_input_stall = can_watchdog_reopen
                && recent_input
                && last_captured_at.is_some_and(|t| t.elapsed() >= Duration::from_millis(2500));

            if item_died || resize_stalled || no_frame_while_kf || active_input_stall {
                let reason = if item_died {
                    "item closed"
                } else if resize_stalled {
                    "VDD resize settle"
                } else if no_frame_while_kf {
                    "no initial frame for keyframe"
                } else {
                    "active-input capture stall"
                };
                let next_try = post_vdd_resize.map(|(_, _, t)| t + 1).unwrap_or(1);
                last_reopen_at = Instant::now();
                match cap.reopen_monitor(cur_capture_cursor, settings.hdr_p010) {
                    Ok((nw, nh)) => {
                        let resolved_dev = cap.device_name().to_string();
                        if !resolved_dev.is_empty() && !resolved_dev.eq_ignore_ascii_case(&active_device) {
                            active_device = resolved_dev;
                            active_is_virtual = vdd::is_device_virtual(&active_device);
                            active_target = CaptureTarget::Monitor(active_device.clone());
                        }
                        last_rect = target_rect_for(&active_target, &active_device);
                        *active_input_rect.lock().unwrap() = last_rect;
                        force_keyframe.store(true, Ordering::Relaxed);
                        kf_pending_since = Some(Instant::now());
                        if resize_stalled || active_is_virtual {
                            post_vdd_resize = if next_try >= 6 {
                                None
                            } else {
                                Some(((nw & !1, nh & !1), Instant::now(), next_try))
                            };
                        }
                        tracing::info!("WGC reopened ({reason}, try {next_try}) on {active_device} ({nw}x{nh})");
                    }
                    Err(e) => {
                        tracing::warn!("WGC reopen failed ({reason}, try {next_try}): {e:#}");
                        if resize_stalled {
                            post_vdd_resize = if next_try >= 6 {
                                None
                            } else {
                                post_vdd_resize.map(|(dims, _, _)| (dims, Instant::now(), next_try))
                            };
                        }
                    }
                }
            }
        }

        let acq_timeout = if cur_hz >= 100 { 6 } else { 14 };
        let frame = match cap.acquire(acq_timeout) {
            Ok(Some(f)) => {
                last_captured_at = Some(Instant::now());
                static_refine_count = 0;
                if let Some(((sw, sh), _, _)) = post_vdd_resize {
                    if (f.width & !1, f.height & !1) == (sw, sh) {
                        post_vdd_resize = None;
                    }
                }
                f
            }
            Ok(None) => {
                let want_static_kf = force_keyframe.load(Ordering::Relaxed)
                    || (pending_bp_kf
                        && conn.datagram_send_buffer_space() >= 384 * 1024
                        && last_bp_kf_at.elapsed() >= Duration::from_millis(350));
                let refine_delay = if static_refine_count == 0 {
                    Duration::from_millis(180)
                } else {
                    Duration::from_millis(360)
                };
                let want_static_refine = static_refine_count < 2
                    && last_captured_at.is_some_and(|t| t.elapsed() >= refine_delay)
                    && vdd_resize_worker.in_flight_target().is_none()
                    && conn.datagram_send_buffer_space() >= 384 * 1024;
                if want_static_kf || (want_static_refine && post_vdd_resize.is_none()) {
                    if let Some(cached) = cap.last_frame() {
                        if (cached.width & !1, cached.height & !1) == (cur_w & !1, cur_h & !1) {
                            if !want_static_kf && want_static_refine {
                                static_refine_count += 1;
                            }
                            cached
                        } else {
                            continue;
                        }
                    } else {
                        continue;
                    }
                } else {
                    continue;
                }
            }
            Err(e) => {
                if matches!(active_target, CaptureTarget::Window(_)) {
                    tracing::warn!("captured window ended ({e:#}); falling back to monitor {default_device}");
                    cap = Capturer::open_with_hdr(
                        settings.capture_backend,
                        &default_device,
                        cur_capture_cursor,
                        settings.hdr_p010,
                    )?;
                    active_device = default_device.clone();
                    active_is_virtual = is_virtual;
                    active_target = CaptureTarget::Monitor(default_device.clone());
                    let (nw, nh) = cap.size();
                    cur_w = nw;
                    cur_h = nh;
                    last_rect = target_rect_for(&active_target, &active_device);
                    *active_input_rect.lock().unwrap() = last_rect;
                    stream_gen = stream_gen.wrapping_add(1);
                    gen_frames = 0;
                    last_encoded_at = None;
                    pending_bp_kf = false;
                    abr.on_stream_reset();
                    reopen_win_encoder(
                        &mut enc,
                        &rt,
                        &cap,
                        &EncoderConfig {
                            codec,
                            width: cur_w & !1,
                            height: cur_h & !1,
                            fps: cur_hz,
                            bitrate: abr.current_bps(),
                            hdr_p010: want_hdr,
                        },
                        cap.dxgi_format(),
                    )?;
                    force_keyframe.store(true, Ordering::Relaxed);
                    let _ = msg_tx.send(HostMsg::StreamStart {
                        stream_gen,
                        codec,
                        width: cur_w & !1,
                        height: cur_h & !1,
                        refresh_mhz: cur_hz * 1000,
                    });
                    emit_stream_color_info(
                        &msg_tx,
                        &active_device,
                        stream_gen,
                        enc.as_ref().unwrap().is_10bit(),
                    );
                    let _ = msg_tx.send(build_capture_sources_msg(&active_target));
                    continue;
                }
                return Err(e);
            }
        };

        let cap_ts = epoch.elapsed().as_micros() as u64;
        if frame.capture_us > 0 {
            let _ = h_cap.record(frame.capture_us.max(1) as u64);
        }

        let fw = frame.width & !1;
        let fh = frame.height & !1;
        if active_is_virtual
            && should_defer_wgc_resize_for_inflight_vdd(
                (fw, fh),
                (cur_w & !1, cur_h & !1),
                vdd_resize_worker.in_flight_target(),
            )
        {
            continue;
        }
        if ((fw, fh) != (cur_w & !1, cur_h & !1) && fw >= 64 && fh >= 64)
            || frame.dxgi_format != enc.as_ref().unwrap().capture_format()
        {
            cur_w = fw;
            cur_h = fh;
            last_requested_vdd_mode = (fw, fh);
            stream_gen = stream_gen.wrapping_add(1);
            gen_frames = 0;
            last_encoded_at = None;
            pending_bp_kf = false;
            abr.on_stream_reset();
            reopen_win_encoder(
                &mut enc,
                &rt,
                &cap,
                &EncoderConfig {
                    codec,
                    width: cur_w,
                    height: cur_h,
                    fps: cur_hz,
                    bitrate: abr.current_bps(),
                    hdr_p010: want_hdr,
                },
                frame.dxgi_format,
            )?;
            force_keyframe.store(true, Ordering::Relaxed);
            let _ = msg_tx.send(HostMsg::StreamStart {
                stream_gen,
                codec,
                width: cur_w,
                height: cur_h,
                refresh_mhz: cur_hz * 1000,
            });
            emit_stream_color_info(
                &msg_tx,
                &active_device,
                stream_gen,
                enc.as_ref().unwrap().is_10bit(),
            );
            last_rect = target_rect_for(&active_target, &active_device);
            *active_input_rect.lock().unwrap() = last_rect;
        }

        let force_now = force_keyframe.load(Ordering::Relaxed) || gen_frames == 0;
        let now_gate = Instant::now();
        if !should_encode_frame(last_encoded_at, now_gate, cur_hz, force_now) {
            continue;
        }
        last_encoded_at = Some(now_gate);

        let pre_space = conn.datagram_send_buffer_space();
        if pre_space < 128 * 1024 {
            dropped_bp += 1;
            abr.on_backpressure_drop();
            if settings.adaptive_bitrate {
                if let Some(new_bps) = abr.tick(Instant::now()) {
                    enc.as_mut().unwrap().set_bitrate(new_bps);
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

        let t_enc0 = Instant::now();
        // Force IDR on frame 0 or when recovering from backpressure with headroom.
        let req_kf = force_keyframe.swap(false, Ordering::Relaxed) || promote_bp_kf;
        let is_kf = match enc.as_mut().unwrap().encode_texture(&frame.texture, req_kf, &mut bits) {
            Ok(kf) => {
                consecutive_enc_errors = 0;
                kf
            }
            Err(e) => {
                consecutive_enc_errors += 1;
                tracing::warn!(
                    "encode_texture failed (attempt {consecutive_enc_errors}/3): {e:#}; reopening encoder"
                );
                if consecutive_enc_errors >= 3 {
                    return Err(e);
                }
                reopen_win_encoder(
                    &mut enc,
                    &rt,
                    &cap,
                    &EncoderConfig {
                        codec,
                        width: cur_w & !1,
                        height: cur_h & !1,
                        fps: cur_hz,
                        bitrate: abr.current_bps(),
                        hdr_p010: want_hdr,
                    },
                    frame.dxgi_format,
                )?;
                force_keyframe.store(true, Ordering::Relaxed);
                continue;
            }
        };
        if bits.is_empty() {
            if req_kf {
                force_keyframe.store(true, Ordering::Relaxed);
            }
            continue;
        }
        let _ = h_enc.record(t_enc0.elapsed().as_micros().max(1) as u64);

        let base_parity_permille = if settings.adaptive_bitrate {
            abr.fec_parity_permille()
        } else {
            100
        };
        let parity_permille =
            reach_net::fec::effective_frame_parity_permille(base_parity_permille, is_kf);
        let max_dgram = conn.max_datagram_size().unwrap_or(1160);
        let space = conn.datagram_send_buffer_space();
        let needed_space = bits.len()
            + (bits.len() * parity_permille as usize) / 1000
            + (bits.len() / 1000 + 4) * 32
            + 4096;
        // Drop frame rather than building bufferbloat if socket send buffer cannot fit frame + FEC.
        if space < needed_space {
            dropped_bp += 1;
            abr.on_backpressure_drop();
            if settings.adaptive_bitrate {
                if let Some(new_bps) = abr.tick(Instant::now()) {
                    enc.as_mut().unwrap().set_bitrate(new_bps);
                    tracing::info!(
                        "ABR {} -> {:.1} Mbps (fec {}%)",
                        abr.state_label(),
                        new_bps as f64 / 1e6,
                        abr.fec_parity_permille() as f64 / 10.0
                    );
                }
            }
            if req_kf || is_kf {
                force_keyframe.store(true, Ordering::Relaxed);
            }
            pending_bp_kf = true;
            continue;
        }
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
            cur_hz,
            is_kf,
        );
        let mut flag_bits = if is_kf { VideoFlags::KEYFRAME } else { 0 };
        if enc.as_ref().unwrap().is_10bit() {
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
            let sim_tag = net_sim
                .as_ref()
                .map(|s| format!(" | sim-drop {}/{}", s.dropped_loss, s.dropped_cap))
                .unwrap_or_default();
            let fmt_tag = enc.as_ref().unwrap().format_tag();
            let enc_backend = enc.as_ref().unwrap().backend_short_label();
            let line = format!(
                "[{path_badge}] {codec:?}/{enc_backend} {cur_w}x{cur_h}@{cur_hz}Hz ({fmt_tag}) | {sent_frames} fps {mbps:.1} Mbps (target {:.1}M fec {:.0}%) | cap p50 {:.2}ms enc p50 {p50:.2}ms p99 {p99:.2}ms | bp-drops {dropped_bp}{sim_tag}",
                abr.current_bps() as f64 / 1e6,
                parity_permille as f64 / 10.0,
                cap_p50_us as f64 / 1e3,
                path_badge = path.label,
            );
            reach_log::set_section("Live Host Stream", &line);
            if let Ok(mut g) = shared.lock() {
                g.host_stats_line = line;
                g.host_path = path;
            }
            request_repaint(egui_ctx.as_ref());
            sent_frames = 0;
            dropped_bp = 0;
            sent_bytes = 0;
            h_cap.reset();
            h_enc.reset();
            last_report = Instant::now();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_display_resize_respects_client_zero_size_and_host_flag() {
        let valid = DisplayRequest {
            width: 1920,
            height: 1080,
            scale_permille: 1000,
            refresh_mhz: 60_000,
        };
        let keep_native = DisplayRequest {
            width: 0,
            height: 0,
            scale_permille: 0,
            refresh_mhz: 60_000,
        };
        assert!(!should_apply_initial_display_resize(true, keep_native));
        assert!(!should_apply_initial_display_resize(false, valid));
        assert!(!should_apply_initial_display_resize(
            true,
            DisplayRequest {
                width: 320,
                height: 240,
                scale_permille: 1000,
                refresh_mhz: 60_000,
            }
        ));
        assert!(should_apply_initial_display_resize(true, valid));
    }

    #[test]
    fn defers_transient_wgc_dimensions_while_vdd_switch_in_flight() {
        assert!(!should_defer_wgc_resize_for_inflight_vdd(
            (1920, 1080),
            (1280, 720),
            None
        ));
        assert!(!should_defer_wgc_resize_for_inflight_vdd(
            (1280, 720),
            (1280, 720),
            Some((1718, 1398))
        ));
        assert!(!should_defer_wgc_resize_for_inflight_vdd(
            (1718, 1398),
            (1280, 720),
            Some((1718, 1398))
        ));
        assert!(should_defer_wgc_resize_for_inflight_vdd(
            (1024, 768),
            (1280, 720),
            Some((1718, 1398))
        ));
    }

    #[test]
    fn frame_pacer_halves_60hz_cleanly_at_30fps_target() {
        let t0 = Instant::now();
        assert!(should_encode_frame(None, t0, 30, false));
        // Odd 60Hz frame (+16.67ms) should be skipped when targeting 30fps.
        assert!(!should_encode_frame(
            Some(t0),
            t0 + Duration::from_micros(16_667),
            30,
            false
        ));
        // Even 60Hz frame (+33.33ms) should be encoded.
        assert!(should_encode_frame(
            Some(t0),
            t0 + Duration::from_micros(33_333),
            30,
            false
        ));
    }

    #[test]
    fn frame_pacer_tolerates_jitter_on_native_30hz_and_60hz() {
        let t0 = Instant::now();
        // Native 30Hz monitor arriving 3ms early (30.3ms) must still encode.
        assert!(should_encode_frame(
            Some(t0),
            t0 + Duration::from_micros(30_300),
            30,
            false
        ));
        // 60Hz target encodes every 60Hz frame (16.67ms).
        assert!(should_encode_frame(
            Some(t0),
            t0 + Duration::from_micros(16_667),
            60,
            false
        ));
        // Forced keyframe bypasses pacing immediately.
        assert!(should_encode_frame(
            Some(t0),
            t0 + Duration::from_millis(1),
            30,
            true
        ));
    }

    #[test]
    fn frame_pacer_and_resolver_support_15fps_low_bandwidth_mode() {
        assert_eq!(resolve_target_hz(15_000, 0), 15);
        assert_eq!(resolve_target_hz(60_000, 15), 15);
        let t0 = Instant::now();
        assert!(should_encode_frame(None, t0, 15, false));
        assert!(!should_encode_frame(Some(t0), t0 + Duration::from_millis(17), 15, false));
        assert!(!should_encode_frame(Some(t0), t0 + Duration::from_millis(33), 15, false));
        assert!(!should_encode_frame(Some(t0), t0 + Duration::from_millis(50), 15, false));
        assert!(should_encode_frame(Some(t0), t0 + Duration::from_millis(67), 15, false));
    }

    #[test]
    #[ignore = "switches live Windows display topology to solo ReachVDD and runs WGC capture"]
    fn live_solo_vdd_wgc_and_mouse_rect_match() {
        use crate::state::CaptureBackend;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
        };

        let guard = SoloGuard::enter_virtual_only().expect("enter solo Reach Virtual Display");
        let mons0 = vdd::list_monitors();
        println!("RIGHT AFTER enter_virtual_only ({} mons): {:?}", mons0.len(), mons0.iter().map(|m| (&m.entry.device_name, m.entry.width, m.entry.height, m.entry.is_virtual)).collect::<Vec<_>>());
        let vd0 = vdd::find_virtual_display().expect("virtual display must be active in solo mode");
        let dev = vd0.entry.device_name.clone();
        println!("Entered solo mode on {dev} ({}x{}@{})", vd0.entry.width, vd0.entry.height, vd0.entry.refresh_hz);

        for &(w, h, hz) in &[
            (1610, 720, 60),
            (1588, 696, 60),
            (1280, 720, 60),
            (1718, 1398, 60),
            (2222, 2104, 60),
            (3440, 1440, 60),
            (1920, 1080, 60),
        ] {
            let dt = vdd::set_mode(w, h, hz).unwrap_or_else(|e| panic!("set_mode({w}x{h}@{hz}): {e:#}"));
            let mons_imm = vdd::list_monitors();
            println!("IMMEDIATELY AFTER set_mode({w}x{h}@{hz}) ({:.0}ms, {} mons): {:?}", dt.as_secs_f64() * 1e3, mons_imm.len(), mons_imm.iter().map(|m| (&m.entry.device_name, m.entry.width, m.entry.height, m.entry.is_virtual)).collect::<Vec<_>>());
            std::thread::sleep(Duration::from_millis(350));

            let mons = vdd::list_monitors();
            println!("AFTER 350ms ({} mons): {:?}", mons.len(), mons.iter().map(|m| (&m.entry.device_name, m.entry.width, m.entry.height, m.entry.is_virtual)).collect::<Vec<_>>());
            assert_eq!(mons.len(), 1, "expected 1 solo monitor after {w}x{h}@{hz}, got {:?}", mons.iter().map(|m| &m.entry).collect::<Vec<_>>());
            let vd = vdd::find_virtual_display().unwrap_or_else(|| panic!("ReachVDD dropped offline after {w}x{h}@{hz}!"));
            assert_eq!((vd.entry.width, vd.entry.height), (w, h), "VDD mode mismatch after settle for {w}x{h}@{hz}");

            let mut cap = Capturer::open_with_hdr(CaptureBackend::Wgc, &vd.entry.device_name, false, false)
                .unwrap_or_else(|e| panic!("WGC open failed on {} after {w}x{h}@{hz}: {e:#}", vd.entry.device_name));
            assert_eq!(cap.device_name(), vd.entry.device_name);

            let deadline = Instant::now() + Duration::from_millis(1200);
            let mut got = None;
            while Instant::now() < deadline {
                if let Some(f) = cap.acquire(50).expect("WGC acquire") {
                    got = Some((f.width, f.height));
                    if f.width == w && f.height == h {
                        break;
                    }
                }
            }
            let (fw, fh) = got.unwrap_or_else(|| panic!("no WGC frame arrived for {w}x{h}@{hz}"));
            let rect = monitor_rect_for_device(&vd.entry.device_name);
            let (rw, rh) = (rect.right - rect.left, rect.bottom - rect.top);
            let (vw, vh) = unsafe {
                (GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN))
            };
            println!(
                "OK {w}x{h}@{hz} in {:.0}ms | WGC={fw}x{fh} | rect={rw}x{rh} | virtual={vw}x{vh}",
                dt.as_secs_f64() * 1e3
            );
            assert_eq!((fw, fh), (w, h), "WGC frame size mismatch for {w}x{h}@{hz}");
            assert_eq!((rw, rh), (w as i32, h as i32), "monitor rect mismatch for {w}x{h}@{hz}");
            assert_eq!((vw, vh), (w as i32, h as i32), "virtual screen size mismatch for {w}x{h}@{hz}");
        }

        drop(guard);
        std::thread::sleep(Duration::from_millis(400));
        let after = vdd::list_monitors();
        assert!(
            after.iter().any(|m| !m.entry.is_virtual && m.entry.width == 3440 && m.entry.height == 1440),
            "physical DISPLAY1 3440x1440 was not restored after SoloGuard drop: {:?}",
            after.iter().map(|m| &m.entry).collect::<Vec<_>>()
        );
        assert!(
            vdd::find_virtual_display().is_none(),
            "Reach Virtual Display should be detached after SoloGuard drop"
        );
        println!("RESTORED physical display cleanly and detached ReachVDD.");
    }
}
