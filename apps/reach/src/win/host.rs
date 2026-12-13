use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use eframe::egui;
use hdrhistogram::Histogram;
use iroh::endpoint::{presets, Connection, QuicTransportConfig};
use iroh::{Endpoint, SecretKey};
use reach_net::abr::{AbrConfig, AbrController, NetImpairment};
use reach_net::discovery::LanBroadcaster;
use reach_net::fec::{FrameMeta, Packetizer, PacketizerConfig};
use reach_net::ticket::ConnectionTicket;
use reach_proto::control::{
    encode_frame, ClientMsg, Codec, DisplayRequest, FrameDecoder, HostMsg, MouseMode,
    MouseModePolicy,
};
use reach_proto::datagram::{self, DatagramKind, MouseAbs, MouseRel, VideoFlags};
use tokio::sync::mpsc;

use crate::state::{HostSettings, SharedHandle};
use crate::win::amf::{AmfEncoder, EncoderConfig, Runtime};
use crate::win::capture::{monitor_rect_for_device, Capturer};
use crate::win::gpu_priority;
use crate::win::input::{CursorTracker, InputInjector};
use crate::win::vdd::{self, SoloGuard};

pub struct HostController {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl HostController {
    pub fn start(shared: SharedHandle, settings: HostSettings, ctx: egui::Context) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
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
                if let Err(e) =
                    rt.block_on(run_host(shared.clone(), settings, stop_bg, Some(ctx.clone()), false))
                {
                    tracing::error!("host stopped with error: {e:#}");
                    if let Ok(mut g) = shared.lock() {
                        g.status_badge = format!("Host error: {e}");
                        g.hosting = false;
                        g.host_ticket = None;
                        g.host_peer = None;
                    }
                    ctx.request_repaint();
                }
            })
            .ok();
        Self { stop, thread }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for HostController {
    fn drop(&mut self) {
        self.stop();
    }
}

fn secret_key_path(is_service: bool) -> PathBuf {
    if is_service {
        return PathBuf::from(crate::win::service::PROGRAM_DATA_DIR).join("secret.key");
    }
    if let Some(base) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(base).join("Reach").join("secret.key");
    }
    std::env::temp_dir().join("reach-secret.key")
}

fn load_or_create_secret_key(is_service: bool) -> SecretKey {
    let path = secret_key_path(is_service);
    if let Ok(bytes) = std::fs::read(&path) {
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
    let _ = std::fs::write(&path, key.to_bytes());
    key
}

fn host_computer_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows-PC".into())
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
    run_host(shared, settings, stop, None, is_service).await
}

async fn run_host(
    shared: SharedHandle,
    settings: HostSettings,
    stop: Arc<AtomicBool>,
    egui_ctx: Option<egui::Context>,
    is_service: bool,
) -> Result<()> {
    let secret = load_or_create_secret_key(is_service);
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

    let mut active_cancel: Option<Arc<AtomicBool>> = None;
    let mut active_tx: Option<mpsc::UnboundedSender<HostMsg>> = None;

    while !stop.load(Ordering::Relaxed) {
        let incoming = tokio::select! {
            inc = ep.accept() => inc,
            _ = tokio::time::sleep(Duration::from_millis(200)) => continue,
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

        // Takeover: stop any active session cleanly.
        if let Some(tx) = active_tx.take() {
            let _ = tx.send(HostMsg::TakenOver);
        }
        if let Some(prev) = active_cancel.take() {
            prev.store(true, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let sess_stop = Arc::new(AtomicBool::new(false));
        active_cancel = Some(sess_stop.clone());
        let (msg_tx, msg_rx) = mpsc::unbounded_channel::<HostMsg>();
        active_tx = Some(msg_tx.clone());

        let shared_c = shared.clone();
        let settings_c = settings.clone();
        let stop_master = stop.clone();
        let ctx_c = egui_ctx.clone();
        let svc_ticket = ticket_str.clone();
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

    if let Some(prev) = active_cancel.take() {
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
        g.status_badge = "Idle".into();
    }
    request_repaint(egui_ctx.as_ref());
    tracing::info!("hosting stopped");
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
                        ClientMsg::Hello { .. } => {}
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
