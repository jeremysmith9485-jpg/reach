use std::time::{Duration, Instant};

use anyhow::Result;
use eframe::egui;
use hdrhistogram::Histogram;
use reach_proto::control::Codec;

use crate::state::{CaptureBackend, SharedHandle};
use crate::win::amf::{AmfEncoder, EncoderConfig, Runtime};
use crate::win::capture::Capturer;
use crate::win::gpu_priority;
use crate::win::vdd::{self, SoloGuard};

pub fn refresh_system_sections(shared: &SharedHandle) {
    let elevated = vdd::is_process_elevated();
    let monitors = vdd::list_monitors();
    let vdd_present = vdd::is_vdd_device_present();
    let pipe_ok = vdd::pipe_command("PING").map(|r| r.contains("PONG")).unwrap_or(false);
    let amf_ok = Runtime::load().is_ok();
    let (svc_running, svc_status) = crate::win::service::query_service_status();
    let svc_ticket = if svc_running {
        crate::win::service::read_service_ticket()
    } else {
        None
    };
    let dev_id = crate::identity::device_endpoint_id(false);
    let dev_name = crate::identity::device_name();
    let trusted_peers = reach_net::trust::TrustedPeerStore::load(
        crate::identity::trusted_peers_path(false),
    )
    .map(|s| s.peers().to_vec())
    .unwrap_or_default();
    let trusted_hosts =
        reach_net::trust::TrustedPeerStore::load(crate::identity::trusted_hosts_path())
            .map(|s| s.peers().to_vec())
            .unwrap_or_default();
    reach_log::set_section(
        "Device Identity & Trust",
        format!(
            "Device: {dev_name} ({})\nTrusted Clients: {} | Paired Hosts: {}",
            reach_net::trust::short_id(&dev_id),
            trusted_peers.len(),
            trusted_hosts.len()
        ),
    );
    reach_log::set_section("Windows Audio (WASAPI)", crate::win::audio::probe_endpoint());
    reach_log::set_section(
        "Windows Background Service",
        format!("ReachHost Service: {svc_status} (ticket_present={})", svc_ticket.is_some()),
    );

    let mut lines = vec![
        format!("Process Elevated (Admin): {elevated}"),
        format!("ReachVDD Device Present: {vdd_present}"),
        format!("ReachVDD Pipe Responsive: {pipe_ok}"),
        format!("AMD AMF Runtime (amfrt64.dll): {amf_ok}"),
        format!("Active Monitors ({}):", monitors.len()),
    ];
    for m in &monitors {
        lines.push(format!("  - {}", m.entry.display_label()));
    }
    let report = lines.join("\n");
    reach_log::set_section("Windows Display & VDD", &report);

    if let Ok(mut g) = shared.lock() {
        g.is_elevated = elevated;
        g.vdd_installed = vdd_present;
        g.vdd_pipe_ok = pipe_ok;
        g.service_running = svc_running;
        g.service_status = svc_status;
        g.service_ticket = svc_ticket;
        g.device_id = dev_id;
        g.device_name = dev_name;
        g.trusted_peers = trusted_peers;
        g.trusted_hosts = trusted_hosts;
        let first_dev = monitors
            .iter()
            .find(|m| m.entry.is_virtual)
            .or_else(|| monitors.first())
            .map(|m| m.entry.device_name.clone())
            .unwrap_or_default();
        if g.host_settings.target_device.is_empty()
            || !monitors.iter().any(|m| m.entry.device_name == g.host_settings.target_device)
        {
            g.host_settings.target_device = first_dev;
        }
        g.monitors = monitors.into_iter().map(|m| m.entry).collect();
    }
}

pub fn spawn_enable_virtual_display(shared: SharedHandle, ctx: egui::Context) {
    spawn_diag_task(shared.clone(), ctx, "Enable Reach Virtual Display", move || {
        let vd = vdd::ensure_virtual_display_active()?;
        refresh_system_sections(&shared);
        if let Ok(mut g) = shared.lock() {
            g.host_settings.target_device = vd.entry.device_name.clone();
        }
        Ok(format!(
            "Reach Virtual Display enabled: {} ({}x{}@{}Hz)",
            vd.entry.device_name, vd.entry.width, vd.entry.height, vd.entry.refresh_hz
        ))
    });
}

pub fn spawn_resize_sweep(shared: SharedHandle, ctx: egui::Context) {
    spawn_diag_task(shared.clone(), ctx, "Virtual Display Resize Sweep", move || {
        let _ = vdd::ensure_virtual_display_active()?;
        let sizes = [
            (1920, 1080),
            (1718, 1398),
            (3440, 1440),
            (2560, 1440),
            (1920, 1080),
        ];
        let mut out = Vec::new();
        let mut ok_count = 0usize;
        for (w, h) in sizes {
            match vdd::set_mode(w, h, 60) {
                Ok(d) => {
                    ok_count += 1;
                    let line = format!("{w}x{h}@60 -> OK in {:.0} ms", d.as_secs_f64() * 1e3);
                    tracing::info!("[diag] {line}");
                    out.push(line);
                }
                Err(e) => {
                    let line = format!("{w}x{h}@60 -> FAILED: {e:#}");
                    tracing::error!("[diag] {line}");
                    out.push(line);
                }
            }
            std::thread::sleep(Duration::from_millis(350));
        }
        let summary = format!("Resize Sweep: {ok_count}/{} succeeded\n{}", sizes.len(), out.join("\n"));
        reach_log::set_section("VDD Resize Sweep", &summary);
        refresh_system_sections(&shared);
        Ok(summary)
    });
}

pub fn spawn_solo_test(shared: SharedHandle, ctx: egui::Context) {
    spawn_diag_task(shared.clone(), ctx, "Solo Virtual Display Test (8s)", move || {
        let _ = vdd::ensure_virtual_display_active()?;
        let t0 = Instant::now();
        let mut guard = SoloGuard::enter_virtual_only()?;
        let enter_ms = t0.elapsed().as_secs_f64() * 1e3;
        tracing::info!("[diag] solo virtual display active ({enter_ms:.0}ms); restoring in 8s");
        std::thread::sleep(Duration::from_secs(8));
        let t1 = Instant::now();
        guard.restore()?;
        let restore_ms = t1.elapsed().as_secs_f64() * 1e3;
        let summary = format!(
            "Solo Virtual Display Test: PASS (enter {enter_ms:.0} ms, restore {restore_ms:.0} ms)"
        );
        reach_log::set_section("Solo Virtual Display Test", &summary);
        refresh_system_sections(&shared);
        Ok(summary)
    });
}

pub fn spawn_capture_benchmark(
    shared: SharedHandle,
    ctx: egui::Context,
    backend: CaptureBackend,
    target_device: String,
    codec: Codec,
) {
    spawn_diag_task(shared, ctx, "20s Capture & Encode Benchmark", move || {
        let mut report = Vec::new();
        for (label, use_prio) in [("Normal GPU Priority (10s)", false), ("Realtime GPU Priority (10s)", true)] {
            match run_bench_phase(backend, &target_device, codec, use_prio, Duration::from_secs(10)) {
                Ok(line) => {
                    tracing::info!("[bench] {label}: {line}");
                    report.push(format!("{label}: {line}"));
                }
                Err(e) => {
                    let msg = format!("{label}: ERROR {e:#}");
                    tracing::error!("[bench] {msg}");
                    report.push(msg);
                }
            }
        }
        let full = report.join("\n");
        reach_log::set_section("Capture & Encode Benchmark", &full);
        Ok(full)
    });
}

pub fn spawn_audio_test(shared: SharedHandle, ctx: egui::Context) {
    spawn_diag_task(shared, ctx, "Audio Capture & Opus 5ms Test (3s)", move || {
        crate::win::audio::run_audio_diagnostic(Duration::from_secs(3))
    });
}

pub fn spawn_abr_fec_test(shared: SharedHandle, ctx: egui::Context) {
    spawn_diag_task(shared, ctx, "Adaptive Bitrate & 2% Loss FEC Test (6s)", move || {
        use reach_net::abr::{AbrConfig, AbrController, ImpairmentConfig, NetImpairment};
        use reach_net::fec::{FrameMeta, Packetizer, PacketizerConfig, Reassembler};
        use reach_proto::datagram::VideoFlags;

        let mut abr = AbrController::new(AbrConfig {
            min_bps: 3_000_000,
            max_bps: 30_000_000,
            initial_bps: 30_000_000,
        });
        let mut sim = NetImpairment::new(ImpairmentConfig {
            loss_permille: 20, // 2% packet loss
            extra_latency_ms: 20,
            bandwidth_cap_kbps: 14_000,
        });
        let mut reasm = Reassembler::new();
        let mut min_bps = abr.current_bps();
        let mut max_fec = abr.fec_parity_permille();
        let start = Instant::now();
        let mut frames_ok = 0u64;
        let mut last_lost = 0u64;
        let mut last_tick = Instant::now();

        for frame_id in 0..360u32 {
            // 0..120 clean, 120..240 impaired (2% loss + 25ms queueing delay), 240..360 recovery
            let impaired = (120..240).contains(&frame_id);
            abr.on_rtt_ms(if impaired { 28.0 } else { 2.0 });

            let target = abr.current_bps();
            let frame_bytes = ((target / 8) / 60).clamp(4_000, 90_000) as usize;
            let payload = vec![((frame_id & 0xFF) as u8).wrapping_add(1); frame_bytes];
            let mut pk = Packetizer::new(PacketizerConfig {
                max_datagram: 1160,
                parity_permille: abr.fec_parity_permille() as u32,
                min_parity: 1,
            })?;
            let meta = FrameMeta {
                frame_id,
                capture_ts_us: frame_id as u64 * 16_667,
                stream_gen: 0,
                flags: VideoFlags(if frame_id % 60 == 0 { VideoFlags::KEYFRAME } else { 0 }),
            };
            let now = start + Duration::from_millis(frame_id as u64 * 16);
            pk.packetize(&payload, meta, |d| {
                if impaired && sim.should_drop(d.len(), now) {
                    return;
                }
                if let Some(reassembled) = reasm.push(d) {
                    if reassembled.data.len() == payload.len() {
                        frames_ok += 1;
                    }
                }
            })?;
            let st = reasm.stats();
            if st.frames_lost > last_lost {
                last_lost = st.frames_lost;
                abr.on_keyframe_request();
            }
            if now.duration_since(last_tick) >= Duration::from_millis(250) {
                last_tick = now;
                let _ = abr.tick(now);
                min_bps = min_bps.min(abr.current_bps());
                max_fec = max_fec.max(abr.fec_parity_permille());
            }
        }

        let st = reasm.stats();
        let summary = format!(
            "360 synthetic 60fps frames (2s clean -> 2s 2% loss + 14Mbps cap + 26ms delay -> 2s recovery):\n\
             Frames OK: {frames_ok}/360 | FEC recovered: {} | Frames lost: {} | Sim dropped {} pkts (loss) + {} (cap)\n\
             ABR bitrate: start 30.0M -> min {:.1}M -> recovered {:.1}M | max FEC parity {:.0}% -> final {:.0}%",
            st.frames_recovered,
            st.frames_lost,
            sim.dropped_loss,
            sim.dropped_cap,
            min_bps as f64 / 1e6,
            abr.current_bps() as f64 / 1e6,
            max_fec as f64 / 10.0,
            abr.fec_parity_permille() as f64 / 10.0,
        );
        reach_log::set_section("Network Impairment, ABR & FEC Test", &summary);
        Ok(summary)
    });
}

pub fn spawn_pairing_test(shared: SharedHandle, ctx: egui::Context) {
    spawn_diag_task(shared.clone(), ctx, "PIN Pairing, Reconnect & Revoke Test", move || {
        let rt = tokio::runtime::Runtime::new()?;
        let summary = rt.block_on(run_pairing_end_to_end(shared))?;
        reach_log::set_section("PIN Pairing & Trust Test", &summary);
        Ok(summary)
    });
}

async fn run_pairing_end_to_end(shared: SharedHandle) -> Result<String> {
    use anyhow::Context;
    use iroh::endpoint::presets;
    use iroh::{Endpoint, SecretKey};
    use reach_net::ticket::ConnectionTicket;
    use reach_net::trust::{short_id, PairingSession, TrustedPeerStore};
    use reach_proto::control::{
        encode_frame, ClientCaps, ClientMsg, DisplayRequest, FrameDecoder, HostMsg,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    let tmp_path = std::env::temp_dir().join(format!("reach-pair-diag-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&tmp_path);

    let host_key = SecretKey::generate();
    let client_key = SecretKey::generate();
    let client_id = client_key.public().to_string();

    let host_ep = Endpoint::builder(presets::N0)
        .secret_key(host_key)
        .alpns(vec![reach_proto::ALPN.to_vec()])
        .bind()
        .await
        .context("bind test host endpoint")?;
    let client_ep = Endpoint::builder(presets::N0)
        .secret_key(client_key)
        .alpns(vec![reach_proto::ALPN.to_vec()])
        .bind()
        .await
        .context("bind test client endpoint")?;

    let host_addr = host_ep.addr();
    let ticket = ConnectionTicket {
        endpoint_id: host_ep.id().to_string(),
        addrs: host_addr.ip_addrs().copied().collect(),
        relay_url: host_addr.relay_urls().next().map(|u| u.to_string()),
        host_name: "DiagTestHost".into(),
    };

    let sess = PairingSession::new_random(120);
    let pin = sess.pin.clone();
    let store = TrustedPeerStore::load(&tmp_path)?;
    let auth = Arc::new(Mutex::new(crate::win::host::HostAuth::new(store, None)));
    auth.lock().unwrap().pairing = Some(sess);

    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = stop.clone();
    let auth_srv = auth.clone();
    let shared_srv = shared.clone();
    let host_ep_srv = host_ep.clone();
    let srv_task = tokio::spawn(async move {
        while !stop_srv.load(Ordering::Relaxed) {
            let inc = tokio::select! {
                r = host_ep_srv.accept() => r,
                _ = tokio::time::sleep(Duration::from_millis(50)) => continue,
            };
            let Some(inc) = inc else { break };
            let Ok(mut acc) = inc.accept() else { continue };
            let _ = acc.alpn().await;
            let Ok(conn) = acc.await else { continue };
            let peer_id = conn.remote_id().to_string();
            let trusted = auth_srv.lock().unwrap().store.is_trusted(&peer_id);
            if !trusted {
                let _ = crate::win::host::handle_untrusted_peer(
                    conn,
                    auth_srv.clone(),
                    shared_srv.clone(),
                    None,
                )
                .await;
            } else {
                if let Ok((mut tx, mut rx)) = conn.accept_bi().await {
                    let mut dec = FrameDecoder::new();
                    let mut buf = [0u8; 2048];
                    if let Ok(Some(n)) = rx.read(&mut buf).await {
                        dec.push(&buf[..n]);
                        let _ = dec.next::<ClientMsg>();
                    }
                    let mut wire = Vec::new();
                    let _ = encode_frame(
                        &HostMsg::Welcome {
                            version: reach_proto::PROTOCOL_VERSION,
                            host_name: "DiagTestHost".into(),
                        },
                        &mut wire,
                    );
                    let _ = tx.write_all(&wire).await;
                    let _ = tx.finish();
                }
            }
        }
    });

    async fn send_hello(ep: &Endpoint, ticket: &ConnectionTicket) -> Result<HostMsg> {
        let addr = crate::pairing::endpoint_addr_from_ticket(ticket)?;
        let conn = ep.connect(addr, reach_proto::ALPN).await?;
        let (mut tx, mut rx) = conn.open_bi().await?;
        let hello = ClientMsg::Hello {
            version: reach_proto::PROTOCOL_VERSION,
            caps: ClientCaps {
                codecs: vec![Codec::H264],
                max_width: 1920,
                max_height: 1080,
                cursor_forwarding: false,
                relative_mouse: false,
            },
            display: DisplayRequest {
                width: 1280,
                height: 720,
                scale_permille: 1000,
                refresh_mhz: 60_000,
            },
        };
        let mut wire = Vec::new();
        encode_frame(&hello, &mut wire)?;
        tx.write_all(&wire).await?;
        let mut dec = FrameDecoder::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = rx.read(&mut buf).await?.context("closed before reply")?;
            dec.push(&buf[..n]);
            if let Some(m) = dec.next::<HostMsg>()? {
                return Ok(m);
            }
        }
    }

    // 1. Unpaired Hello -> AuthRequired
    let r1 = send_hello(&client_ep, &ticket).await?;
    anyhow::ensure!(
        matches!(r1, HostMsg::AuthRequired { pairing_open: true, .. }),
        "expected AuthRequired, got {r1:?}"
    );

    // 2. Wrong PIN -> rejected
    let wrong_pin = if pin == "000000" { "111111" } else { "000000" };
    let r2 = crate::pairing::send_pair_request_with_endpoint(
        &client_ep,
        &ticket,
        wrong_pin.into(),
        "DiagClient".into(),
    )
    .await?;
    anyhow::ensure!(!r2.accepted, "expected wrong PIN rejection");

    // 3. Correct PIN -> accepted & persisted
    let r3 = crate::pairing::send_pair_request_with_endpoint(
        &client_ep,
        &ticket,
        pin.clone(),
        "DiagClient".into(),
    )
    .await?;
    anyhow::ensure!(r3.accepted, "expected valid PIN acceptance: {}", r3.message);

    // 4. Paired reconnect without PIN -> Welcome
    let r4 = send_hello(&client_ep, &ticket).await?;
    anyhow::ensure!(
        matches!(r4, HostMsg::Welcome { .. }),
        "expected Welcome for paired peer, got {r4:?}"
    );

    // 5. Revoke peer -> rejected again with AuthRequired
    let revoked = auth.lock().unwrap().store.revoke(&client_id)?;
    anyhow::ensure!(revoked, "expected revoke to remove peer");
    let r5 = send_hello(&client_ep, &ticket).await?;
    anyhow::ensure!(
        matches!(r5, HostMsg::AuthRequired { .. }),
        "expected AuthRequired after revoke, got {r5:?}"
    );

    stop.store(true, Ordering::Relaxed);
    let _ = srv_task.await;
    client_ep.close().await;
    host_ep.close().await;
    let _ = std::fs::remove_file(&tmp_path);

    // Restore clean shared state lists from real store in case handle_untrusted_peer updated preview
    if let Ok(real_store) = TrustedPeerStore::load(crate::identity::trusted_peers_path(false)) {
        if let Ok(mut g) = shared.lock() {
            g.trusted_peers = real_store.peers().to_vec();
            g.pairing_feedback = None;
        }
    }

    Ok(format!(
        "5/5 pairing checks PASSED over real iroh QUIC ({}):\n\
         1. Unpaired Hello -> AuthRequired (blocked)\n\
         2. Wrong PIN -> rejected ({})\n\
         3. Valid PIN -> accepted & saved to TrustedPeerStore\n\
         4. Reconnect without PIN -> Welcome (authorized)\n\
         5. Revoke device -> AuthRequired (blocked again)",
        short_id(&client_id),
        r2.message
    ))
}

fn run_bench_phase(
    backend: CaptureBackend,
    target_device: &str,
    codec: Codec,
    use_priority: bool,
    dur: Duration,
) -> Result<String> {
    let mut cap = Capturer::open(backend, target_device)?;
    let prio_msg = if use_priority {
        gpu_priority::raise(cap.device())
    } else {
        "default".into()
    };
    let rt = Runtime::load()?;
    let (mut cur_w, mut cur_h) = cap.size();
    let mut enc = AmfEncoder::new(
        &rt,
        cap.device(),
        &EncoderConfig {
            codec,
            width: cur_w & !1,
            height: cur_h & !1,
            fps: 60,
            bitrate: 30_000_000,
        },
        true,
    )?;

    let mut h_enc = Histogram::<u64>::new_with_bounds(1, 10_000_000, 3)?;
    let mut bits = Vec::with_capacity(512 * 1024);
    let start = Instant::now();
    let mut frames = 0u64;
    while start.elapsed() < dur {
        let Some(frame) = cap.acquire(32)? else {
            continue;
        };
        let fw = frame.width & !1;
        let fh = frame.height & !1;
        if (fw, fh) != (cur_w & !1, cur_h & !1) && fw >= 64 && fh >= 64 {
            cur_w = fw;
            cur_h = fh;
            enc = AmfEncoder::new(
                &rt,
                cap.device(),
                &EncoderConfig { codec, width: cur_w, height: cur_h, fps: 60, bitrate: 30_000_000 },
                true,
            )?;
        }
        let t0 = Instant::now();
        enc.encode_texture(&frame.texture, frames == 0, &mut bits)?;
        let _ = h_enc.record(t0.elapsed().as_micros().max(1) as u64);
        frames += 1;
    }
    let elapsed = start.elapsed().as_secs_f64();
    Ok(format!(
        "{} {codec:?} {cur_w}x{cur_h} ({}) prio=[{prio_msg}] | {frames} frames ({:.1} fps) | enc p50 {:.2}ms p95 {:.2}ms p99 {:.2}ms max {:.2}ms",
        backend.label(),
        if enc.bgra_direct { "BGRA" } else { "NV12" },
        frames as f64 / elapsed.max(0.1),
        h_enc.value_at_quantile(0.5) as f64 / 1e3,
        h_enc.value_at_quantile(0.95) as f64 / 1e3,
        h_enc.value_at_quantile(0.99) as f64 / 1e3,
        h_enc.max() as f64 / 1e3,
    ))
}

fn spawn_diag_task<F>(shared: SharedHandle, ctx: egui::Context, label: &'static str, f: F)
where
    F: FnOnce() -> Result<String> + Send + 'static,
{
    if let Ok(mut g) = shared.lock() {
        if g.busy_task.is_some() {
            return;
        }
        g.busy_task = Some(label.to_string());
    }
    ctx.request_repaint();
    std::thread::spawn(move || {
        let res = f();
        if let Ok(mut g) = shared.lock() {
            g.busy_task = None;
            g.last_diag_summary = match res {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!("[diag] {label} failed: {e:#}");
                    format!("{label} FAILED:\n{e:#}")
                }
            };
        }
        ctx.request_repaint();
    });
}
