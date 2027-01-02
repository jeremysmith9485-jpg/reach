use std::time::{Duration, Instant};

use anyhow::Result;
use eframe::egui;
use hdrhistogram::Histogram;
use reach_proto::control::Codec;

use crate::state::{CaptureBackend, SharedHandle};
use crate::win::amf::EncoderConfig;
use crate::win::capture::Capturer;
use crate::win::encoder::{probe_windows_encoders, WinEncoderRuntime, WinVideoEncoder};
use crate::win::gpu_priority;
use crate::win::vdd::{self, SoloGuard};

pub fn refresh_system_sections(shared: &SharedHandle) {
    let elevated = vdd::is_process_elevated();
    let monitors = vdd::list_monitors();
    let vdd_present = vdd::is_vdd_device_present();
    let vdd_legacy_v1 = vdd_present && vdd::is_installed_vdd_legacy_v1();
    let pipe_ok = vdd::pipe_command("PING").map(|r| r.contains("PONG")).unwrap_or(false);
    let enc_probe = probe_windows_encoders(false);
    let amf_ok = enc_probe.amf_ok;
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
    let saved_hosts =
        reach_net::hosts::SavedHostStore::load(crate::identity::saved_hosts_path())
            .map(|s| s.hosts().to_vec())
            .unwrap_or_default();
    let (_rmode, relay_label, custom_relay) = crate::net_cfg::configured_relay_mode(false);
    reach_log::set_section(
        "Device Identity & Trust",
        format!(
            "Device: {dev_name} ({})\nTrusted Clients: {} | Paired Hosts: {} | Saved Launcher Hosts: {}\nRelay Mode: {relay_label}",
            reach_net::trust::short_id(&dev_id),
            trusted_peers.len(),
            trusted_hosts.len(),
            saved_hosts.len()
        ),
    );
    reach_log::set_section("Windows Audio (WASAPI)", crate::win::audio::probe_endpoint());
    let (pref_mic_id, pref_silent_id) = shared
        .lock()
        .ok()
        .map(|g| {
            (
                g.host_settings.virtual_mic_device_id.clone(),
                g.host_settings.silent_audio_device_id.clone(),
            )
        })
        .unwrap_or_default();
    let vmic_probe = crate::win::mic::probe_virtual_mic(&pref_mic_id);
    reach_log::set_section("Windows Virtual Microphone", &vmic_probe.summary);
    let silent_probe = crate::win::audio::probe_silent_sink(&pref_silent_id, &pref_mic_id);
    reach_log::set_section("Windows Silent Speaker Sink", &silent_probe.summary);
    let vigem_probe = crate::win::gamepad::probe_vigem();
    reach_log::set_section("Windows Virtual Gamepad (ViGEmBus)", &vigem_probe.summary);
    let d3d_probe = crate::win::d3d11_presenter::probe_d3d11_presenter();
    reach_log::set_section("Windows D3D11 Flip-Model & D3D11VA", &d3d_probe.summary);
    reach_log::set_section("Windows Hardware Encoder Probe", &enc_probe.full_report);
    reach_log::set_section(
        "Windows Background Service",
        format!("ReachHost Service: {svc_status} (ticket_present={})", svc_ticket.is_some()),
    );

    let mut lines = vec![
        format!("Process Elevated (Admin): {elevated}"),
        format!("ReachVDD Device Present: {vdd_present}"),
        format!(
            "ReachVDD Driver Revision: {}",
            if !vdd_present {
                "Not installed"
            } else if vdd_legacy_v1 {
                "Legacy v1 (UPDATE REQUIRED — live resize blocked by SETMODE_ACCESS_DENIED)"
            } else {
                "v2 (non-admin live resize supported)"
            }
        ),
        format!("ReachVDD Pipe Responsive: {pipe_ok}"),
        format!("AMD AMF Runtime (amfrt64.dll): {amf_ok}"),
        format!("Active Monitors ({}):", monitors.len()),
    ];
    let mut dpi_lines = Vec::new();
    for m in &monitors {
        let (is_hdr, max_nits) = vdd::query_monitor_hdr_info(&m.entry.device_name);
        let hdr_tag = if is_hdr {
            format!(" [HDR10 {max_nits:.0} nits]")
        } else {
            String::new()
        };
        lines.push(format!("  - {}{hdr_tag}", m.entry.display_label()));
        match vdd::query_display_dpi_scale(&m.entry.device_name) {
            Ok(info) => dpi_lines.push(format!(
                "  - {}: {}% (recommended {}%, max {}%)",
                m.entry.device_name, info.current_pct, info.recommended_pct, info.max_pct
            )),
            Err(e) => dpi_lines.push(format!("  - {}: unavailable ({e:#})", m.entry.device_name)),
        }
    }
    let report = lines.join("\n");
    reach_log::set_section("Windows Display & VDD", &report);
    reach_log::set_section("Windows Display DPI", dpi_lines.join("\n"));
    let wol_macs = crate::win::host::collect_local_wol_macs();
    reach_log::set_section(
        "Windows Wake-on-LAN",
        if wol_macs.is_empty() {
            "No physical Ethernet/Wi-Fi MAC addresses detected".into()
        } else {
            format!("Detected LAN MAC(s): {}", wol_macs.join(", "))
        },
    );

    if let Ok(mut g) = shared.lock() {
        g.is_elevated = elevated;
        g.vdd_installed = vdd_present;
        g.vdd_needs_update = vdd_legacy_v1;
        g.vdd_pipe_ok = pipe_ok;
        g.d3d11_presenter_status = d3d_probe.summary;
        g.win_encoder_status = enc_probe.summary_line;
        g.vigem_available = vigem_probe.available;
        g.vigem_status = vigem_probe.summary;
        g.virtual_mic_available = vmic_probe.available;
        g.virtual_mic_status = vmic_probe.summary;
        g.silent_audio_available = silent_probe.available;
        g.silent_audio_status = silent_probe.summary;
        g.audio_render_devices = vmic_probe
            .devices
            .into_iter()
            .map(|d| crate::state::AudioRenderDeviceEntry {
                id: d.id,
                name: d.name,
                is_virtual_cable: d.is_virtual_cable,
            })
            .collect();
        g.service_running = svc_running;
        g.service_status = svc_status;
        g.service_ticket = svc_ticket;
        g.device_id = dev_id;
        g.device_name = dev_name;
        g.trusted_peers = trusted_peers;
        g.trusted_hosts = trusted_hosts;
        g.saved_hosts = saved_hosts;
        g.relay_mode_label = relay_label;
        g.custom_relay_url = custom_relay;
        let first_dev = monitors
            .iter()
            .find(|m| m.entry.is_virtual)
            .or_else(|| monitors.first())
            .map(|m| m.entry.device_name.clone())
            .unwrap_or_default();
        if vdd_present {
            if !g.host_settings.target_device.is_empty()
                && !vdd::is_device_virtual(&g.host_settings.target_device)
                && !monitors.iter().any(|m| m.entry.device_name == g.host_settings.target_device)
            {
                g.host_settings.target_device.clear();
            }
        } else if g.host_settings.target_device.is_empty()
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

pub fn spawn_takeover_test(shared: SharedHandle, ctx: egui::Context) {
    spawn_diag_task(shared, ctx, "Session Takeover & Status Probe Test", move || {
        let rt = tokio::runtime::Runtime::new()?;
        let summary = rt.block_on(run_takeover_end_to_end())?;
        reach_log::set_section("Session Takeover & Status Probe Test", &summary);
        Ok(summary)
    });
}

async fn run_takeover_end_to_end() -> Result<String> {
    use anyhow::Context;
    use iroh::endpoint::presets;
    use iroh::{Endpoint, SecretKey};
    use reach_net::ticket::ConnectionTicket;
    use reach_net::trust::{short_id, TrustedPeerStore};
    use reach_proto::control::{
        encode_frame, ClientCaps, ClientMsg, Codec, DisplayRequest, FrameDecoder, HostMsg,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};

    let tmp_path = std::env::temp_dir().join(format!("reach-takeover-diag-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&tmp_path);

    let host_key = SecretKey::generate();
    let client_a_key = SecretKey::generate();
    let client_b_key = SecretKey::generate();
    let client_a_id = client_a_key.public().to_string();
    let client_b_id = client_b_key.public().to_string();

    let mut store = TrustedPeerStore::load(&tmp_path)?;
    store.trust_peer(client_a_id.clone(), "DiagClientA".into())?;
    store.trust_peer(client_b_id.clone(), "DiagClientB".into())?;
    let auth = Arc::new(Mutex::new(crate::win::host::HostAuth::new(store, None)));

    let host_ep = Endpoint::builder(presets::N0)
        .secret_key(host_key)
        .alpns(vec![reach_proto::ALPN.to_vec()])
        .bind()
        .await
        .context("bind takeover host")?;
    let client_a = Endpoint::builder(presets::N0)
        .secret_key(client_a_key)
        .alpns(vec![reach_proto::ALPN.to_vec()])
        .bind()
        .await
        .context("bind takeover client A")?;
    let client_b = Endpoint::builder(presets::N0)
        .secret_key(client_b_key)
        .alpns(vec![reach_proto::ALPN.to_vec()])
        .bind()
        .await
        .context("bind takeover client B")?;

    let host_addr = host_ep.addr();
    let ticket = ConnectionTicket {
        endpoint_id: host_ep.id().to_string(),
        addrs: host_addr.ip_addrs().copied().collect(),
        relay_url: host_addr.relay_urls().next().map(|u| u.to_string()),
        host_name: "DiagTakeoverHost".into(),
    };

    let stop = Arc::new(AtomicBool::new(false));
    let slot: Arc<AsyncMutex<Option<crate::win::host::ActiveSessionSlot>>> =
        Arc::new(AsyncMutex::new(None));
    let last_display = Arc::new(Mutex::new((0u32, 0u32)));

    let stop_srv = stop.clone();
    let auth_srv = auth.clone();
    let slot_srv = slot.clone();
    let host_ep_srv = host_ep.clone();
    let last_disp_srv = last_display.clone();

    let srv_task = tokio::spawn(async move {
        while !stop_srv.load(Ordering::Relaxed) {
            let inc = tokio::select! {
                r = host_ep_srv.accept() => r,
                _ = tokio::time::sleep(Duration::from_millis(40)) => continue,
            };
            let Some(inc) = inc else { break };
            let Ok(mut acc) = inc.accept() else { continue };
            let _ = acc.alpn().await;
            let Ok(conn) = acc.await else { continue };

            let auth_c = auth_srv.clone();
            let slot_c = slot_srv.clone();
            let disp_c = last_disp_srv.clone();
            tokio::spawn(async move {
                let peer_id = conn.remote_id().to_string();
                let Ok((mut tx, mut rx, mut dec, first)) =
                    crate::win::host::classify_first_msg(&conn).await
                else {
                    return;
                };
                let paired = auth_c.lock().unwrap().store.is_trusted(&peer_id);
                if matches!(first, ClientMsg::StatusProbe) {
                    let busy_with_peer = auth_c.lock().unwrap().active_peer_id.is_some();
                    let mut wire = Vec::new();
                    let _ = encode_frame(
                        &HostMsg::StatusReply {
                            host_name: "DiagTakeoverHost".into(),
                            busy_with_peer,
                            paired,
                        },
                        &mut wire,
                    );
                    let _ = tx.write_all(&wire).await;
                    let _ = tx.finish();
                    return;
                }
                if let ClientMsg::Hello { display, .. } = first {
                    let (sess_stop, msg_tx, mut msg_rx, done_tx, done_rx_slot) = {
                        let mut sg = slot_c.lock().await;
                        if let Some(prev) = sg.take() {
                            let _ = prev.msg_tx.send(HostMsg::TakenOver);
                            prev.stop.store(true, Ordering::Relaxed);
                            let _ = tokio::time::timeout(Duration::from_secs(3), prev.done_rx).await;
                        }
                        let sess_stop = Arc::new(AtomicBool::new(false));
                        let (msg_tx, msg_rx) = mpsc::unbounded_channel::<HostMsg>();
                        let (done_tx, done_rx) = oneshot::channel::<()>();
                        *sg = Some(crate::win::host::ActiveSessionSlot {
                            peer_id: peer_id.clone(),
                            conn: conn.clone(),
                            stop: sess_stop.clone(),
                            taken_over: Arc::new(AtomicBool::new(false)),
                            msg_tx: msg_tx.clone(),
                            done_rx,
                        });
                        if let Ok(mut a) = auth_c.lock() {
                            a.active_peer_id = Some(peer_id);
                        }
                        let _ = &done_tx;
                        (sess_stop, msg_tx, msg_rx, done_tx, ())
                    };
                    let _ = done_rx_slot;
                    *disp_c.lock().unwrap() = (display.width, display.height);
                    let _ = msg_tx.send(HostMsg::Welcome {
                        version: reach_proto::PROTOCOL_VERSION,
                        host_name: "DiagTakeoverHost".into(),
                    });
                    let mut wire = Vec::new();
                    let mut buf = [0u8; 1024];
                    loop {
                        while let Ok(m) = msg_rx.try_recv() {
                            wire.clear();
                            if encode_frame(&m, &mut wire).is_ok() {
                                let _ = tx.write_all(&wire).await;
                            }
                        }
                        if sess_stop.load(Ordering::Relaxed) {
                            break;
                        }
                        tokio::select! {
                            m = msg_rx.recv() => {
                                if let Some(msg) = m {
                                    wire.clear();
                                    if encode_frame(&msg, &mut wire).is_ok() {
                                        let _ = tx.write_all(&wire).await;
                                    }
                                }
                            }
                            r = rx.read(&mut buf) => {
                                match r {
                                    Ok(Some(n)) => {
                                        dec.push(&buf[..n]);
                                        while let Ok(Some(cm)) = dec.next::<ClientMsg>() {
                                            if matches!(cm, ClientMsg::Goodbye) {
                                                sess_stop.store(true, Ordering::Relaxed);
                                            }
                                        }
                                    }
                                    _ => break,
                                }
                            }
                            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
                        }
                    }
                    while let Ok(m) = msg_rx.try_recv() {
                        wire.clear();
                        if encode_frame(&m, &mut wire).is_ok() {
                            let _ = tx.write_all(&wire).await;
                        }
                    }
                    let _ = tx.finish();
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    let mut sg = slot_c.lock().await;
                    if sg.as_ref().is_some_and(|s| Arc::ptr_eq(&s.stop, &sess_stop)) {
                        *sg = None;
                        auth_c.lock().unwrap().active_peer_id = None;
                    }
                    let _ = done_tx.send(());
                }
            });
        }
    });

    async fn open_hello(
        ep: &Endpoint,
        ticket: &ConnectionTicket,
        w: u32,
        h: u32,
    ) -> Result<(iroh::endpoint::SendStream, iroh::endpoint::RecvStream, FrameDecoder)> {
        let addr = crate::pairing::endpoint_addr_from_ticket(ticket)?;
        let conn = ep.connect(addr, reach_proto::ALPN).await?;
        let (mut tx, mut rx) = conn.open_bi().await?;
        let mut wire = Vec::new();
        encode_frame(
            &ClientMsg::Hello {
                version: reach_proto::PROTOCOL_VERSION,
                caps: ClientCaps {
                    codecs: vec![Codec::H264],
                    max_width: 3840,
                    max_height: 2160,
                    cursor_forwarding: false,
                    relative_mouse: false,
                },
                display: DisplayRequest {
                    width: w,
                    height: h,
                    scale_permille: 1000,
                    refresh_mhz: 60_000,
                },
            },
            &mut wire,
        )?;
        tx.write_all(&wire).await?;
        let mut dec = FrameDecoder::new();
        let mut buf = [0u8; 2048];
        let first = loop {
            let n = rx.read(&mut buf).await?.context("closed before Welcome")?;
            dec.push(&buf[..n]);
            if let Some(m) = dec.next::<HostMsg>()? {
                break m;
            }
        };
        anyhow::ensure!(matches!(first, HostMsg::Welcome { .. }), "expected Welcome, got {first:?}");
        Ok((tx, rx, dec))
    }

    // 1. Client A connects (1280x720) -> Welcome
    let (_tx_a, mut rx_a, mut dec_a) = open_hello(&client_a, &ticket, 1280, 720).await?;

    // 2. Client B StatusProbe while A is active -> busy_with_peer = true
    let probe1 = crate::pairing::probe_host_status_with_endpoint(&client_b, &ticket).await?;
    anyhow::ensure!(
        probe1.online && probe1.busy_with_peer && probe1.paired,
        "expected online busy paired status, got {probe1:?}"
    );

    // 3. Client B connects (1920x1080) -> takes over from Client A cleanly
    let (mut tx_b, _rx_b, _dec_b) = open_hello(&client_b, &ticket, 1920, 1080).await?;
    let took_over = tokio::time::timeout(Duration::from_secs(3), async {
        let mut buf = [0u8; 2048];
        loop {
            if let Some(m) = dec_a.next::<HostMsg>()? {
                return anyhow::Ok(m);
            }
            let Some(n) = rx_a.read(&mut buf).await? else {
                anyhow::bail!("A closed without TakenOver");
            };
            dec_a.push(&buf[..n]);
        }
    })
    .await
    .context("waiting for Client A TakenOver timed out")??;
    anyhow::ensure!(
        matches!(took_over, HostMsg::TakenOver),
        "expected Client A to receive TakenOver, got {took_over:?}"
    );
    let new_dim = *last_display.lock().unwrap();
    anyhow::ensure!(new_dim == (1920, 1080), "expected resized takeover 1920x1080, got {new_dim:?}");

    // 4. Client B disconnects -> StatusProbe reports busy_with_peer = false
    let mut bye = Vec::new();
    encode_frame(&ClientMsg::Goodbye, &mut bye)?;
    let _ = tx_b.write_all(&bye).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    let probe2 = crate::pairing::probe_host_status_with_endpoint(&client_b, &ticket).await?;
    anyhow::ensure!(
        probe2.online && !probe2.busy_with_peer,
        "expected idle after Goodbye, got {probe2:?}"
    );

    stop.store(true, Ordering::Relaxed);
    let _ = srv_task.await;
    client_a.close().await;
    client_b.close().await;
    host_ep.close().await;
    let _ = std::fs::remove_file(&tmp_path);

    Ok(format!(
        "4/4 takeover & probe checks PASSED over real iroh QUIC ({} -> {}):\n\
         1. Client A active at 1280x720\n\
         2. StatusProbe while busy -> online=true, busy_with_peer=true (no disruption)\n\
         3. Client B connects at 1920x1080 -> Client A received HostMsg::TakenOver, display resized\n\
         4. Client B Goodbye -> StatusProbe -> online=true, busy_with_peer=false",
        short_id(&client_a_id),
        short_id(&client_b_id)
    ))
}

fn run_bench_phase(
    backend: CaptureBackend,
    target_device: &str,
    codec: Codec,
    use_priority: bool,
    dur: Duration,
) -> Result<String> {
    let mut cap = Capturer::open(backend, target_device, true)?;
    let prio_msg = if use_priority {
        gpu_priority::raise(cap.device())
    } else {
        "default".into()
    };
    let rt = WinEncoderRuntime::new();
    let (mut cur_w, mut cur_h) = cap.size();
    let mut enc = WinVideoEncoder::open(
        &rt,
        cap.device(),
        &EncoderConfig {
            codec,
            width: cur_w & !1,
            height: cur_h & !1,
            fps: 60,
            bitrate: 30_000_000,
            hdr_p010: false,
        },
        true,
        cap.dxgi_format(),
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
            enc = WinVideoEncoder::open(
                &rt,
                cap.device(),
                &EncoderConfig { codec, width: cur_w, height: cur_h, fps: 60, bitrate: 30_000_000, hdr_p010: false },
                true,
                frame.dxgi_format,
            )?;
        }
        let t0 = Instant::now();
        enc.encode_texture(&frame.texture, frames == 0, &mut bits)?;
        if bits.is_empty() {
            continue;
        }
        let _ = h_enc.record(t0.elapsed().as_micros().max(1) as u64);
        frames += 1;
    }
    let elapsed = start.elapsed().as_secs_f64();
    Ok(format!(
        "{} {codec:?}/{} {cur_w}x{cur_h} ({}) prio=[{prio_msg}] | {frames} frames ({:.1} fps) | enc p50 {:.2}ms p95 {:.2}ms p99 {:.2}ms max {:.2}ms",
        backend.label(),
        enc.backend_short_label(),
        enc.format_tag(),
        frames as f64 / elapsed.max(0.1),
        h_enc.value_at_quantile(0.5) as f64 / 1e3,
        h_enc.value_at_quantile(0.95) as f64 / 1e3,
        h_enc.value_at_quantile(0.99) as f64 / 1e3,
        h_enc.max() as f64 / 1e3,
    ))
}

pub fn spawn_relay_nat_test(shared: SharedHandle, ctx: egui::Context) {
    spawn_diag_task(shared, ctx, "Internet Relay & Direct Path Upgrade Test", move || {
        let rt = tokio::runtime::Runtime::new()?;
        let summary = rt.block_on(run_relay_nat_end_to_end())?;
        reach_log::set_section("Internet Relay & Path Test", &summary);
        Ok(summary)
    });
}

async fn run_relay_nat_end_to_end() -> Result<String> {
    use anyhow::Context;
    use iroh::{EndpointAddr, SecretKey, TransportAddr};
    use reach_proto::control::{encode_frame, ClientMsg, FrameDecoder, HostMsg};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let (b_host, relay_label) = crate::net_cfg::endpoint_builder(false);
    let (b_client, _) = crate::net_cfg::endpoint_builder(false);

    let ep_host = b_host
        .secret_key(SecretKey::generate())
        .alpns(vec![reach_proto::ALPN.to_vec()])
        .bind()
        .await
        .context("bind relay test host endpoint")?;
    let ep_client = b_client
        .secret_key(SecretKey::generate())
        .alpns(vec![reach_proto::ALPN.to_vec()])
        .bind()
        .await
        .context("bind relay test client endpoint")?;

    let _ = tokio::time::timeout(Duration::from_secs(5), ep_host.online()).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), ep_client.online()).await;

    let host_addr = ep_host.addr();
    let Some(relay_url) = host_addr.relay_urls().next().cloned() else {
        ep_client.close().await;
        ep_host.close().await;
        anyhow::bail!(
            "Host endpoint did not obtain a relay URL within 5s (Relay Mode: {relay_label}). Check internet access or custom relay URL."
        );
    };

    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = stop.clone();
    let ep_host_srv = ep_host.clone();
    let srv_task = tokio::spawn(async move {
        while !stop_srv.load(Ordering::Relaxed) {
            let inc = tokio::select! {
                r = ep_host_srv.accept() => r,
                _ = tokio::time::sleep(Duration::from_millis(50)) => continue,
            };
            let Some(inc) = inc else { break };
            let Ok(mut acc) = inc.accept() else { continue };
            let _ = acc.alpn().await;
            let Ok(conn) = acc.await else { continue };
            tokio::spawn(async move {
                if let Ok((mut tx, mut rx)) = conn.accept_bi().await {
                    let mut dec = FrameDecoder::new();
                    let mut buf = [0u8; 1024];
                    if let Ok(Some(n)) = rx.read(&mut buf).await {
                        dec.push(&buf[..n]);
                        let _ = dec.next::<ClientMsg>();
                    }
                    let mut wire = Vec::new();
                    let _ = encode_frame(
                        &HostMsg::StatusReply {
                            host_name: "RelayDiagHost".into(),
                            busy_with_peer: false,
                            paired: true,
                        },
                        &mut wire,
                    );
                    let _ = tx.write_all(&wire).await;
                    let _ = tx.finish();
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            });
        }
    });

    async fn probe_via_addr(
        client: &iroh::Endpoint,
        target: EndpointAddr,
        label: &str,
    ) -> Result<crate::net_cfg::PathSummary> {
        let conn = tokio::time::timeout(
            Duration::from_secs(10),
            client.connect(target, reach_proto::ALPN),
        )
        .await
        .with_context(|| format!("{label} connect timed out"))?
        .with_context(|| format!("{label} connect failed"))?;

        let (mut tx, mut rx) = conn.open_bi().await?;
        let mut wire = Vec::new();
        encode_frame(&ClientMsg::StatusProbe, &mut wire)?;
        tx.write_all(&wire).await?;
        let _ = tx.finish();

        let mut dec = FrameDecoder::new();
        let mut buf = [0u8; 1024];
        let reply = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let n = rx.read(&mut buf).await?.context("closed before reply")?;
                dec.push(&buf[..n]);
                if let Some(m) = dec.next::<HostMsg>()? {
                    return anyhow::Ok(m);
                }
            }
        })
        .await
        .with_context(|| format!("{label} reply timed out"))??;

        anyhow::ensure!(
            matches!(reply, HostMsg::StatusReply { .. }),
            "{label}: unexpected reply {reply:?}"
        );
        let summary = crate::net_cfg::describe_connection_path(&conn);
        conn.close(0u32.into(), b"diag done");
        Ok(summary)
    }

    // 1. Forced relay-only fallback (no direct IP addresses shared — simulates CGNAT/blocked UDP)
    let relay_only_target =
        EndpointAddr::from_parts(ep_host.id(), [TransportAddr::Relay(relay_url.clone())]);
    let relay_path = probe_via_addr(&ep_client, relay_only_target, "Forced Relay-Only").await?;

    // 2. Full address dial (direct LAN/UDP path)
    let direct_path = probe_via_addr(&ep_client, host_addr, "Direct/Hole-Punch").await?;

    stop.store(true, Ordering::Relaxed);
    let _ = srv_task.await;
    ep_client.close().await;
    ep_host.close().await;

    Ok(format!(
        "2/2 relay & path checks PASSED ({relay_label}):\n\
         Relay Server: {relay_url}\n\
         1. Forced Relay-Only (CGNAT simulation) -> {}\n\
         2. Direct / Hole-Punch Upgrade -> {}",
        relay_path.label,
        direct_path.label,
    ))
}

pub fn spawn_file_transfer_test(shared: SharedHandle, ctx: egui::Context) {
    spawn_diag_task(shared, ctx, "File Transfer, Resume & Non-Starvation Test", move || {
        let rt = tokio::runtime::Runtime::new()?;
        let summary = rt.block_on(run_file_transfer_diag())?;
        reach_log::set_section("File Transfer & Resume Test", &summary);
        Ok(summary)
    });
}

async fn run_file_transfer_diag() -> Result<String> {
    use anyhow::Context;
    use bytes::Bytes;
    use iroh::{Endpoint, EndpointAddr, RelayMode, TransportAddr};
    use reach_files::{
        format_speed, protocol::*, sanitize_filename, FileTransferManager, TransferStatus,
    };
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;

    const DIAG_ALPN: &[u8] = b"reach-files-diag/1";
    const TOTAL_BYTES: usize = 8 * 1024 * 1024; // 8 MiB = 16 x 512 KiB chunks

    let sanitized = sanitize_filename("../../evil.txt");
    anyhow::ensure!(sanitized == "evil.txt", "sanitize failed: {sanitized}");

    let root = std::env::temp_dir().join(format!(
        "reach-diag-files-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let src_dir = root.join("src");
    let inbox = root.join("inbox");
    let partial = inbox.join(".partial");
    std::fs::create_dir_all(&src_dir)?;
    std::fs::create_dir_all(&partial)?;

    let mut payload = vec![0u8; TOTAL_BYTES];
    let mut rng: u32 = 0xCAFE_BABEu32;
    for (i, b) in payload.iter_mut().enumerate() {
        rng = rng.wrapping_mul(1664525).wrapping_add(1013904223 ^ i as u32);
        *b = (rng >> 24) as u8;
    }
    let src_path = src_dir.join("diag_8mb.bin");
    std::fs::write(&src_path, &payload)?;

    // Pre-seed first 50% (8/16 chunks) in .partial to verify BLAKE3-matched resume.
    let expected_hash = *blake3::hash(&payload).as_bytes();
    let hex = blake3_hex(&expected_hash);
    let total_chunks = (TOTAL_BYTES / CHUNK_SIZE) as u32;
    let half_chunks = total_chunks / 2;
    let mut part_bytes = vec![0u8; TOTAL_BYTES];
    let seeded_bytes = half_chunks as usize * CHUNK_SIZE;
    part_bytes[..seeded_bytes].copy_from_slice(&payload[..seeded_bytes]);
    std::fs::write(partial.join(format!("{hex}.reachpart")), &part_bytes)?;
    let mut bm = vec![0u8; bitmap_len(total_chunks)];
    for c in 0..half_chunks {
        bitmap_set(&mut bm, c);
    }
    let meta_json = serde_json::json!({
        "file_name": "diag_8mb.bin",
        "total_size": TOTAL_BYTES as u64,
        "chunk_size": CHUNK_SIZE as u32,
        "total_chunks": total_chunks,
        "blake3_hash": expected_hash.to_vec(),
        "received_bitmap": bm,
    });
    std::fs::write(
        partial.join(format!("{hex}.reachmeta.json")),
        serde_json::to_vec(&meta_json)?,
    )?;

    let ep_srv = Endpoint::builder(iroh::endpoint::presets::N0)
        .relay_mode(RelayMode::Disabled)
        .alpns(vec![DIAG_ALPN.to_vec()])
        .bind()
        .await
        .context("bind diag host")?;
    let ep_cli = Endpoint::builder(iroh::endpoint::presets::N0)
        .relay_mode(RelayMode::Disabled)
        .alpns(vec![DIAG_ALPN.to_vec()])
        .bind()
        .await
        .context("bind diag client")?;

    let addr = EndpointAddr::from_parts(
        ep_srv.id(),
        ep_srv.addr().ip_addrs().copied().map(TransportAddr::Ip),
    );
    let (srv_conn, cli_conn) = tokio::join!(
        async { ep_srv.accept().await.unwrap().await.unwrap() },
        async { ep_cli.connect(addr, DIAG_ALPN).await.unwrap() }
    );

    let stop = Arc::new(AtomicBool::new(false));
    let rx_mgr = Arc::new(FileTransferManager::new(inbox.clone()));
    let tx_mgr = Arc::new(FileTransferManager::new(root.join("tx_inbox")));
    let accept_task = rx_mgr.spawn_accept_loop(srv_conn.clone(), stop.clone());

    // Drive synthetic 60fps video-sized datagrams concurrently to prove priority=-100 non-starvation.
    let dgram_stop = Arc::new(AtomicBool::new(false));
    let rx_dgrams = Arc::new(AtomicU64::new(0));
    let d_stop_r = dgram_stop.clone();
    let d_rx_c = rx_dgrams.clone();
    let cli_dgram_conn = cli_conn.clone();
    let cli_dgram_task = tokio::spawn(async move {
        while !d_stop_r.load(Ordering::Relaxed) {
            match tokio::time::timeout(Duration::from_millis(50), cli_dgram_conn.read_datagram())
                .await
            {
                Ok(Ok(_)) => {
                    d_rx_c.fetch_add(1, Ordering::Relaxed);
                }
                Ok(Err(_)) => break,
                Err(_) => {}
            }
        }
    });
    let d_stop_s = dgram_stop.clone();
    let sent_dgrams = Arc::new(AtomicU64::new(0));
    let d_tx_c = sent_dgrams.clone();
    let srv_dgram_conn = srv_conn.clone();
    let srv_dgram_task = tokio::spawn(async move {
        let pkt = Bytes::from(vec![0xAAu8; 1100]);
        let mut tick = tokio::time::interval(Duration::from_millis(16));
        while !d_stop_s.load(Ordering::Relaxed) {
            tick.tick().await;
            if srv_dgram_conn.send_datagram(pkt.clone()).is_ok() {
                d_tx_c.fetch_add(1, Ordering::Relaxed);
            }
        }
    });

    let t0 = Instant::now();
    let snap = tx_mgr.send_file(&cli_conn, src_path).await?;
    let elapsed = t0.elapsed();
    // Keep datagram stream alive at least ~150 ms if transfer completed faster on loopback.
    if elapsed < Duration::from_millis(150) {
        tokio::time::sleep(Duration::from_millis(150) - elapsed).await;
    }

    dgram_stop.store(true, Ordering::Relaxed);
    stop.store(true, Ordering::Relaxed);
    let _ = cli_dgram_task.await;
    let _ = srv_dgram_task.await;
    let _ = accept_task.await;

    anyhow::ensure!(
        snap.status == TransferStatus::Completed,
        "expected Completed, got {:?}",
        snap.status
    );
    anyhow::ensure!(
        snap.resumed_bytes == seeded_bytes as u64,
        "expected resumed_bytes={seeded_bytes}, got {}",
        snap.resumed_bytes
    );

    let saved = inbox.join("diag_8mb.bin");
    anyhow::ensure!(saved.exists(), "missing saved file in Inbox");
    let got_hash = *blake3::hash(&std::fs::read(&saved)?).as_bytes();
    anyhow::ensure!(got_hash == expected_hash, "saved Inbox BLAKE3 mismatch");

    let tx_cnt = sent_dgrams.load(Ordering::Relaxed);
    let rx_cnt = rx_dgrams.load(Ordering::Relaxed);
    anyhow::ensure!(rx_cnt > 0, "video datagrams received = 0 (starved!)");

    ep_cli.close().await;
    ep_srv.close().await;
    let _ = std::fs::remove_dir_all(&root);

    let wire_bytes = (TOTAL_BYTES as u64).saturating_sub(snap.resumed_bytes);
    let mbps_eff = ((TOTAL_BYTES as f64) / elapsed.as_secs_f64().max(1e-4)) as u64;
    Ok(format!(
        "3/3 file transfer checks PASSED over real iroh QUIC (priority=-100):\n\
         1. Parallel 4-stream transfer + BLAKE3 verify: {} in {:.1}ms (eff {})\n\
         2. Partial resume from Inbox/.partial: resumed {} / {} (sent {} wire)\n\
         3. Non-starvation + Sandbox: 60Hz datagrams rx={rx_cnt}/{tx_cnt} | sanitize(\"../../evil.txt\") -> \"{sanitized}\"",
        reach_files::format_bytes(TOTAL_BYTES as u64),
        elapsed.as_secs_f64() * 1e3,
        format_speed(mbps_eff),
        reach_files::format_bytes(snap.resumed_bytes),
        reach_files::format_bytes(TOTAL_BYTES as u64),
        reach_files::format_bytes(wire_bytes),
    ))
}

pub fn spawn_clipboard_sync_test(shared: SharedHandle, ctx: egui::Context) {
    spawn_diag_task(shared, ctx, "Bidirectional Clipboard Sync Test", move || {
        let rt = tokio::runtime::Runtime::new()?;
        let summary = rt.block_on(run_clipboard_sync_diag())?;
        reach_log::set_section("Clipboard Sync Test", &summary);
        Ok(summary)
    });
}

async fn run_clipboard_sync_diag() -> Result<String> {
    use anyhow::Context;
    use iroh::{Endpoint, EndpointAddr, RelayMode, TransportAddr};
    use reach_files::{
        decode_png_to_rgba, encode_rgba_to_png, hash_clipboard_png, hash_clipboard_rgba,
        hash_clipboard_text, ClipboardPayload, FileTransferManager,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    const CLIP_DIAG_ALPN: &[u8] = b"reach-clip-diag/1";
    let root = std::env::temp_dir().join(format!(
        "reach-diag-clip-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root)?;

    let ep_srv = Endpoint::builder(iroh::endpoint::presets::N0)
        .relay_mode(RelayMode::Disabled)
        .alpns(vec![CLIP_DIAG_ALPN.to_vec()])
        .bind()
        .await
        .context("bind clip diag host")?;
    let ep_cli = Endpoint::builder(iroh::endpoint::presets::N0)
        .relay_mode(RelayMode::Disabled)
        .alpns(vec![CLIP_DIAG_ALPN.to_vec()])
        .bind()
        .await
        .context("bind clip diag client")?;

    let addr = EndpointAddr::from_parts(
        ep_srv.id(),
        ep_srv.addr().ip_addrs().copied().map(TransportAddr::Ip),
    );
    let (srv_conn, cli_conn) = tokio::join!(
        async { ep_srv.accept().await.unwrap().await.unwrap() },
        async { ep_cli.connect(addr, CLIP_DIAG_ALPN).await.unwrap() }
    );

    let stop = Arc::new(AtomicBool::new(false));
    let srv_mgr = Arc::new(FileTransferManager::new(root.join("srv")));
    let cli_mgr = Arc::new(FileTransferManager::new(root.join("cli")));
    let t_srv = srv_mgr.spawn_accept_loop(srv_conn.clone(), stop.clone());
    let t_cli = cli_mgr.spawn_accept_loop(cli_conn.clone(), stop.clone());

    // 1. Client -> Host UTF-8 text + echo guard
    let sample_txt = "Reach Clipboard Diag UTF-8 ✓";
    let th = hash_clipboard_text(sample_txt);
    anyhow::ensure!(
        cli_mgr
            .clipboard()
            .send_payload(&cli_conn, th, None, ClipboardPayload::Text(sample_txt.into()))
            .await?
    );
    let mut got_txt = None;
    for _ in 0..40 {
        if let Some(ev) = srv_mgr.clipboard().take_incoming() {
            got_txt = Some(ev);
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let got_txt = got_txt.context("server did not receive clipboard text")?;
    anyhow::ensure!(got_txt.payload == ClipboardPayload::Text(sample_txt.into()));
    anyhow::ensure!(
        !srv_mgr.clipboard().mark_local_and_check_send(th, None),
        "echo suppression failed for text"
    );

    // 2. Host -> Client 128x96 PNG image
    let (w, h) = (128u32, 96u32);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for i in 0..(w * h) {
        rgba.extend_from_slice(&[(i % 251) as u8, ((i * 5) % 251) as u8, 0x33, 0xff]);
    }
    let rgba_hash = hash_clipboard_rgba(w, h, &rgba);
    let png = encode_rgba_to_png(w, h, &rgba)?;
    let png_len = png.len();
    let png_hash = hash_clipboard_png(&png);
    anyhow::ensure!(
        srv_mgr
            .clipboard()
            .send_payload(
                &srv_conn,
                rgba_hash,
                Some(png_hash),
                ClipboardPayload::ImagePng { width: w, height: h, png },
            )
            .await?
    );
    let mut got_img = None;
    for _ in 0..40 {
        if let Some(ev) = cli_mgr.clipboard().take_incoming() {
            got_img = Some(ev);
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let got_img = got_img.context("client did not receive clipboard PNG")?;
    match got_img.payload {
        ClipboardPayload::ImagePng { width, height, png: rx_png } => {
            anyhow::ensure!((width, height) == (w, h));
            let (dw, dh, decoded) = decode_png_to_rgba(&rx_png)?;
            anyhow::ensure!((dw, dh) == (w, h) && decoded == rgba);
        }
        other => anyhow::bail!("unexpected payload: {other:?}"),
    }

    // 3. Per-peer disable test
    cli_mgr.clipboard().set_enabled(false);
    anyhow::ensure!(
        srv_mgr
            .clipboard()
            .send_payload(
                &srv_conn,
                hash_clipboard_text("disabled-check"),
                None,
                ClipboardPayload::Text("disabled-check".into()),
            )
            .await?
    );
    tokio::time::sleep(Duration::from_millis(60)).await;
    anyhow::ensure!(
        cli_mgr.clipboard().take_incoming().is_none(),
        "disabled clipboard peer should drop incoming updates"
    );

    stop.store(true, Ordering::Relaxed);
    let _ = tokio::join!(t_srv, t_cli);
    cli_conn.close(0u32.into(), b"done");
    srv_conn.close(0u32.into(), b"done");
    ep_cli.close().await;
    ep_srv.close().await;
    let _ = std::fs::remove_dir_all(&root);

    Ok(format!(
        "3/3 clipboard sync checks PASSED over real iroh QUIC (RCLP, priority=-50):\n\
         1. Client -> Host UTF-8 text verified + BLAKE3 echo suppression OK\n\
         2. Host -> Client {w}x{h} PNG ({png_len} B) lossless RGBA roundtrip verified\n\
         3. Per-peer toggle (allow_clipboard=false) cleanly dropped incoming update"
    ))
}

pub fn spawn_lazy_clip_drop_test(shared: SharedHandle, ctx: egui::Context) {
    spawn_diag_task(
        shared,
        ctx,
        "13. Drop-to-Window & Lazy Clipboard File Test",
        || tokio::runtime::Runtime::new()?.block_on(run_lazy_clip_drop_diag()),
    );
}

async fn run_lazy_clip_drop_diag() -> Result<String> {
    use std::sync::{atomic::{AtomicBool, Ordering}, Arc};
    use anyhow::Context;
    use iroh::{Endpoint, EndpointAddr, RelayMode, TransportAddr};
    use reach_files::{
        format_uri_list, parse_uri_list, ClipboardPayload, FileTransferManager, FileTransferPurpose,
    };

    const DIAG_ALPN: &[u8] = b"reach-lazy-clip-diag/1";
    let root = std::env::temp_dir().join(format!(
        "reach-lazy-clip-diag-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let src_dir = root.join("src");
    std::fs::create_dir_all(&src_dir)?;
    let lazy_src = src_dir.join("lazy sample #1.bin");
    let lazy_bytes = vec![0x5Cu8; 256 * 1024 + 7];
    std::fs::write(&lazy_src, &lazy_bytes)?;

    let drop_src = src_dir.join("drop_to_window.txt");
    std::fs::write(&drop_src, b"window drop -> inbox + CF_HDROP")?;

    let ep_srv = Endpoint::builder(iroh::endpoint::presets::N0)
        .relay_mode(RelayMode::Disabled)
        .alpns(vec![DIAG_ALPN.to_vec()])
        .bind()
        .await?;
    let ep_cli = Endpoint::builder(iroh::endpoint::presets::N0)
        .relay_mode(RelayMode::Disabled)
        .alpns(vec![DIAG_ALPN.to_vec()])
        .bind()
        .await?;

    let addr = EndpointAddr::from_parts(
        ep_srv.id(),
        ep_srv.addr().ip_addrs().copied().map(TransportAddr::Ip),
    );
    let (srv_conn, cli_conn) = tokio::join!(
        async { ep_srv.accept().await.unwrap().await.unwrap() },
        async { ep_cli.connect(addr, DIAG_ALPN).await.unwrap() }
    );

    let stop = Arc::new(AtomicBool::new(false));
    let srv_mgr = Arc::new(FileTransferManager::new(root.join("srv_inbox")));
    let cli_mgr = Arc::new(FileTransferManager::new(root.join("cli_inbox")));
    let t_srv = srv_mgr.spawn_accept_loop(srv_conn.clone(), stop.clone());
    let t_cli = cli_mgr.spawn_accept_loop(cli_conn.clone(), stop.clone());

    // 1. Lazy FileList offer (0 B payload until pull) + on-demand RCFL pull + BLAKE3 + unauthorized reject
    let (canon_hash, offer_id, entries) = srv_mgr
        .clipboard()
        .prepare_local_file_offer(std::slice::from_ref(&lazy_src))
        .context("prepare_local_file_offer")?;
    anyhow::ensure!(
        srv_mgr
            .clipboard()
            .send_payload(
                &srv_conn,
                canon_hash,
                None,
                ClipboardPayload::FileList {
                    offer_id,
                    files: entries.clone(),
                },
            )
            .await?
    );
    let mut got_offer = None;
    for _ in 0..40 {
        if let Some(ev) = cli_mgr.clipboard().take_incoming() {
            got_offer = Some(ev);
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let _ = got_offer.context("client did not receive FileList offer")?;
    anyhow::ensure!(cli_mgr.clipboard().status().lazy_pulls_completed == 0);
    anyhow::ensure!(cli_mgr
        .clipboard()
        .fetch_remote_file_to_cache(
            &cli_conn,
            offer_id + 100,
            1,
            "lazy sample #1.bin",
            &cli_mgr.clip_cache_dir(),
        )
        .await
        .is_err());
    let pulled = cli_mgr
        .clipboard()
        .fetch_remote_file_to_cache(
            &cli_conn,
            offer_id,
            entries[0].id,
            &entries[0].name,
            &cli_mgr.clip_cache_dir(),
        )
        .await?;
    anyhow::ensure!(std::fs::read(&pulled)? == lazy_bytes);
    anyhow::ensure!(cli_mgr.clipboard().status().lazy_pulls_completed == 1);

    // 2. FILEGROUPDESCRIPTORW binary layout check
    let fgd = crate::win::clip_files::build_file_group_descriptor_bytes(&entries);
    anyhow::ensure!(fgd.len() > 4 && u32::from_le_bytes(fgd[0..4].try_into().unwrap()) == 1);

    // 3. WindowDrop transfer -> Inbox + take_completed_drops()
    let drop_snap = cli_mgr
        .send_file_with_purpose(&cli_conn, drop_src, FileTransferPurpose::WindowDrop)
        .await?;
    anyhow::ensure!(drop_snap.transferred_bytes > 0);
    let drops = srv_mgr.take_completed_drops();
    anyhow::ensure!(drops.len() == 1 && drops[0].is_file());

    // 4. text/uri-list roundtrip
    let uri_txt = format_uri_list(&drops);
    anyhow::ensure!(parse_uri_list(&uri_txt) == drops);

    stop.store(true, Ordering::Relaxed);
    let _ = tokio::join!(t_srv, t_cli);
    cli_conn.close(0u32.into(), b"done");
    srv_conn.close(0u32.into(), b"done");
    ep_cli.close().await;
    ep_srv.close().await;
    let _ = std::fs::remove_dir_all(&root);

    Ok(format!(
        "4/4 drop-to-window & lazy file clipboard checks PASSED over real iroh QUIC:\n\
         1. Lazy FileList (0 B until pull) -> RCFL pull ({} B) + BLAKE3 + spoof guard OK\n\
         2. FILEGROUPDESCRIPTORW binary layout ({} B) valid for Explorer delayed paste\n\
         3. WindowDrop landed in Inbox and staged cleanly for CF_HDROP\n\
         4. RFC 2483 text/uri-list format/parse roundtrip verified",
        lazy_bytes.len(),
        fgd.len()
    ))
}

pub fn spawn_ole_dnd_test(shared: SharedHandle, ctx: egui::Context) {
    spawn_diag_task(
        shared,
        ctx,
        "14. Drag-Out Catcher & Remote OLE Drop Test",
        run_ole_dnd_diag,
    );
}

fn run_ole_dnd_diag() -> Result<String> {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use anyhow::Context;
    use iroh::{Endpoint, EndpointAddr, RelayMode, TransportAddr};
    use reach_files::FileTransferManager;
    use windows::Win32::Foundation::{
        DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DV_E_FORMATETC, S_OK,
    };
    use windows::Win32::System::Com::{
        DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL, TYMED_ISTREAM,
    };
    use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
    use windows::Win32::System::Ole::{
        OleInitialize, OleUninitialize, ReleaseStgMedium, RevokeDragDrop, CF_HDROP, DROPEFFECT,
        DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl,
    };
    use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
    use windows::Win32::UI::Shell::{CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, HDROP};
    use windows::Win32::UI::WindowsAndMessaging::DestroyWindow;

    use crate::win::clip_files::extract_paths_from_hdrop;
    use crate::win::dnd::{
        build_remote_drag_data_object, create_and_register_catcher_window, DragInState,
    };

    #[windows_core::implement(IDropTarget)]
    struct DummyCatcher;
    #[allow(non_snake_case)]
    impl IDropTarget_Impl for DummyCatcher_Impl {
        fn DragEnter(
            &self,
            _: windows_core::Ref<windows::Win32::System::Com::IDataObject>,
            _: MODIFIERKEYS_FLAGS,
            _: &windows::Win32::Foundation::POINTL,
            pdweffect: *mut DROPEFFECT,
        ) -> windows_core::Result<()> {
            if !pdweffect.is_null() {
                unsafe { *pdweffect = DROPEFFECT_NONE };
            }
            Ok(())
        }
        fn DragOver(
            &self,
            _: MODIFIERKEYS_FLAGS,
            _: &windows::Win32::Foundation::POINTL,
            pdweffect: *mut DROPEFFECT,
        ) -> windows_core::Result<()> {
            if !pdweffect.is_null() {
                unsafe { *pdweffect = DROPEFFECT_NONE };
            }
            Ok(())
        }
        fn DragLeave(&self) -> windows_core::Result<()> {
            Ok(())
        }
        fn Drop(
            &self,
            _: windows_core::Ref<windows::Win32::System::Com::IDataObject>,
            _: MODIFIERKEYS_FLAGS,
            _: &windows::Win32::Foundation::POINTL,
            pdweffect: *mut DROPEFFECT,
        ) -> windows_core::Result<()> {
            if !pdweffect.is_null() {
                unsafe { *pdweffect = DROPEFFECT_NONE };
            }
            Ok(())
        }
    }

    // 1. Verify RemoteDropSource state machine
    let st = Arc::new(DragInState::new());
    st.begin();
    anyhow::ensure!(st.eval_continue(false, false) == S_OK);
    st.request_drop();
    anyhow::ensure!(st.eval_continue(false, false) == DRAGDROP_S_DROP);
    st.begin();
    anyhow::ensure!(st.eval_continue(true, false) == DRAGDROP_S_CANCEL);

    // 2. Verify STA catcher window creation + RegisterDragDrop + RevokeDragDrop lifecycle
    let ole_ok = unsafe { OleInitialize(None).is_ok() };
    anyhow::ensure!(ole_ok, "OleInitialize failed in diag STA");
    let res = (|| -> Result<String> {
        let dummy: IDropTarget = DummyCatcher.into();
        let hwnd = create_and_register_catcher_window(&dummy)?;
        unsafe {
            let _ = RevokeDragDrop(hwnd);
            let _ = DestroyWindow(hwnd);
        }

        // 3. Verify RemoteDragDataObject lazy RCFL pull over real iroh QUIC (FileDescriptorW, FileContents IStream, CF_HDROP)
        let rt = tokio::runtime::Runtime::new()?;
        let root = std::env::temp_dir().join(format!(
            "reach-ole-dnd-diag-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let src_dir = root.join("src");
        std::fs::create_dir_all(&src_dir)?;
        let src_file = src_dir.join("remote_app_drop.bin");
        let payload = vec![0x7Eu8; 192 * 1024 + 5];
        std::fs::write(&src_file, &payload)?;

        let (srv_mgr, _cli_mgr, srv_conn, cli_conn, ep_srv, ep_cli, stop, t_srv, t_cli, offer_id, entries) =
            rt.block_on(async {
                const ALPN: &[u8] = b"reach-ole-dnd-diag/1";
                let ep_srv = Endpoint::builder(iroh::endpoint::presets::N0)
                    .relay_mode(RelayMode::Disabled)
                    .alpns(vec![ALPN.to_vec()])
                    .bind()
                    .await?;
                let ep_cli = Endpoint::builder(iroh::endpoint::presets::N0)
                    .relay_mode(RelayMode::Disabled)
                    .alpns(vec![ALPN.to_vec()])
                    .bind()
                    .await?;
                let addr = EndpointAddr::from_parts(
                    ep_srv.id(),
                    ep_srv.addr().ip_addrs().copied().map(TransportAddr::Ip),
                );
                let (srv_conn, cli_conn) = tokio::join!(
                    async { ep_srv.accept().await.unwrap().await.unwrap() },
                    async { ep_cli.connect(addr, ALPN).await.unwrap() }
                );
                let stop = Arc::new(AtomicBool::new(false));
                let srv_mgr = Arc::new(FileTransferManager::new(root.join("srv_inbox")));
                let cli_mgr = Arc::new(FileTransferManager::new(root.join("cli_inbox")));
                let t_srv = srv_mgr.spawn_accept_loop(srv_conn.clone(), stop.clone());
                let t_cli = cli_mgr.spawn_accept_loop(cli_conn.clone(), stop.clone());
                let (offer_id, entries) = cli_mgr
                    .clipboard()
                    .register_local_file_offer(std::slice::from_ref(&src_file))
                    .context("register_local_file_offer")?;
                anyhow::Ok((
                    srv_mgr, cli_mgr, srv_conn, cli_conn, ep_srv, ep_cli, stop, t_srv, t_cli,
                    offer_id, entries,
                ))
            })?;

        let data_obj = build_remote_drag_data_object(
            offer_id,
            entries,
            Arc::clone(&srv_mgr),
            srv_conn.clone(),
            Arc::clone(&st),
            rt.handle().clone(),
        );
        let cf_desc = unsafe { RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW) } as u16;
        let cf_cont = unsafe { RegisterClipboardFormatW(CFSTR_FILECONTENTS) } as u16;
        let fmt_desc = FORMATETC {
            cfFormat: cf_desc,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        let fmt_cont = FORMATETC {
            cfFormat: cf_cont,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: 0,
            tymed: TYMED_ISTREAM.0 as u32,
        };
        let fmt_hdrop = FORMATETC {
            cfFormat: CF_HDROP.0 as u16,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        let fmt_bad = FORMATETC {
            cfFormat: 1,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };

        unsafe {
            anyhow::ensure!(data_obj.QueryGetData(&fmt_desc) == S_OK);
            anyhow::ensure!(data_obj.QueryGetData(&fmt_cont) == S_OK);
            anyhow::ensure!(data_obj.QueryGetData(&fmt_hdrop) == S_OK);
            anyhow::ensure!(data_obj.QueryGetData(&fmt_bad) == DV_E_FORMATETC);

            // Descriptor first: 0 payload bytes pulled yet
            let mut m_desc = data_obj.GetData(&fmt_desc)?;
            ReleaseStgMedium(&mut m_desc);
            anyhow::ensure!(srv_mgr.clipboard().status().lazy_pulls_completed == 0);

            // FileContents IStream pull over RCFL
            let mut m_cont = data_obj.GetData(&fmt_cont)?;
            anyhow::ensure!((m_cont.tymed & (TYMED_ISTREAM.0 as u32)) != 0);
            ReleaseStgMedium(&mut m_cont);
            anyhow::ensure!(srv_mgr.clipboard().status().lazy_pulls_completed == 1);

            // CF_HDROP cache hit + valid DROPFILES path
            let mut m_drop = data_obj.GetData(&fmt_hdrop)?;
            let paths = extract_paths_from_hdrop(
                HDROP(m_drop.u.hGlobal.0),
                &srv_mgr.clip_cache_dir(),
            );
            ReleaseStgMedium(&mut m_drop);
            anyhow::ensure!(paths.len() == 1 && std::fs::read(&paths[0])? == payload);
        }

        rt.block_on(async {
            stop.store(true, Ordering::Relaxed);
            let _ = tokio::join!(t_srv, t_cli);
            cli_conn.close(0u32.into(), b"done");
            srv_conn.close(0u32.into(), b"done");
            ep_cli.close().await;
            ep_srv.close().await;
        });
        let _ = std::fs::remove_dir_all(&root);

        Ok(format!(
            "3/3 OLE Drag-and-Drop & Catcher checks PASSED:\n\
             1. RemoteDropSource state machine (S_OK / DRAGDROP_S_DROP / DRAGDROP_S_CANCEL) OK\n\
             2. Topmost invisible layered IDropTarget catcher RegisterDragDrop/RevokeDragDrop OK\n\
             3. RemoteDragDataObject lazy RCFL pull ({} B) via CFSTR_FILECONTENTS + CF_HDROP cache hit OK",
            payload.len()
        ))
    })();
    unsafe {
        OleUninitialize();
    }
    res
}

pub fn spawn_gamepad_pipeline_test(shared: SharedHandle, ctx: egui::Context) {
    spawn_diag_task(
        shared.clone(),
        ctx,
        "Virtual Gamepad & Rumble Pipeline Test (4s)",
        move || {
            let summary = run_gamepad_pipeline_diag()?;
            reach_log::set_section("Virtual Gamepad & Rumble Test", &summary);
            refresh_system_sections(&shared);
            Ok(summary)
        },
    );
}

fn run_gamepad_pipeline_diag() -> Result<String> {
    use anyhow::Context;
    use bytes::Bytes;
    use iroh::{Endpoint, EndpointAddr, RelayMode, TransportAddr};
    use reach_input::gamepad::{
        buttons, GamepadReport, GamepadSessionRouter, MockGamepadBackend, RumbleFeedback,
    };
    use reach_proto::control::{encode_frame, ClientMsg, FrameDecoder, HostMsg};
    use reach_proto::datagram::{self, DatagramKind, GamepadStateDatagram};
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    let vigem_probe = crate::win::gamepad::probe_vigem();
    let mock = Arc::new(MockGamepadBackend::new());
    let rt = tokio::runtime::Runtime::new()?;

    let (reports_seen, rumbles_rx) = rt.block_on(async {
        const ALPN: &[u8] = b"reach-gamepad-diag/1";
        let ep_host = Endpoint::builder(iroh::endpoint::presets::N0)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .context("bind diag host endpoint")?;
        let ep_cli = Endpoint::builder(iroh::endpoint::presets::N0)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .context("bind diag client endpoint")?;

        let addr = EndpointAddr::from_parts(
            ep_host.id(),
            ep_host.addr().ip_addrs().copied().map(TransportAddr::Ip),
        );
        let (host_conn, cli_conn) = tokio::join!(
            async { ep_host.accept().await.unwrap().await.unwrap() },
            async { ep_cli.connect(addr, ALPN).await.unwrap() }
        );
        let ((mut h_tx, mut h_rx), (mut c_tx, mut c_rx)) =
            tokio::try_join!(host_conn.accept_bi(), cli_conn.open_bi())?;

        let (rumble_tx, mut rumble_rx) = mpsc::unbounded_channel::<HostMsg>();
        let router = Arc::new(Mutex::new(GamepadSessionRouter::new(
            mock.clone(),
            Arc::new(move |fb| {
                let _ = rumble_tx.send(HostMsg::GamepadRumble {
                    pad_id: fb.pad_id,
                    large_motor: fb.large_motor,
                    small_motor: fb.small_motor,
                });
            }),
        )));

        let router_srv = Arc::clone(&router);
        let host_conn_srv = host_conn.clone();
        let host_task = tokio::spawn(async move {
            let mut dec = FrameDecoder::new();
            let mut buf = [0u8; 4096];
            let mut wire = Vec::new();
            loop {
                tokio::select! {
                    r = h_rx.read(&mut buf) => {
                        match r {
                            Ok(Some(n)) => {
                                dec.push(&buf[..n]);
                                while let Ok(Some(msg)) = dec.next::<ClientMsg>() {
                                    match msg {
                                        ClientMsg::GamepadConnect { pad_id, name } => {
                                            let (ok, backend) = {
                                                let mut g = router_srv.lock().unwrap();
                                                let ok = g.connect(pad_id, &name).is_ok();
                                                let backend = g.backend_name().to_string();
                                                (ok, backend)
                                            };
                                            wire.clear();
                                            let _ = encode_frame(&HostMsg::GamepadStatus { pad_id, connected: ok, backend }, &mut wire);
                                            let _ = h_tx.write_all(&wire).await;
                                        }
                                        ClientMsg::GamepadDisconnect { pad_id } => {
                                            let backend = {
                                                let mut g = router_srv.lock().unwrap();
                                                g.disconnect(pad_id);
                                                g.backend_name().to_string()
                                            };
                                            wire.clear();
                                            let _ = encode_frame(&HostMsg::GamepadStatus { pad_id, connected: false, backend }, &mut wire);
                                            let _ = h_tx.write_all(&wire).await;
                                            return;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            _ => break,
                        }
                    }
                    d = host_conn_srv.read_datagram() => {
                        let Ok(d) = d else { break };
                        if matches!(datagram::kind_of(&d), Ok(DatagramKind::GamepadState)) {
                            if let Ok(m) = GamepadStateDatagram::decode(&d) {
                                let rep = GamepadReport {
                                    buttons: m.buttons,
                                    left_trigger: m.left_trigger,
                                    right_trigger: m.right_trigger,
                                    thumb_lx: m.thumb_lx,
                                    thumb_ly: m.thumb_ly,
                                    thumb_rx: m.thumb_rx,
                                    thumb_ry: m.thumb_ry,
                                };
                                let _ = router_srv.lock().unwrap().submit_datagram(m.pad_id, m.seq, rep);
                            }
                        }
                    }
                    Some(msg) = rumble_rx.recv() => {
                        wire.clear();
                        let _ = encode_frame(&msg, &mut wire);
                        let _ = h_tx.write_all(&wire).await;
                    }
                }
            }
        });

        let mut wire = Vec::new();
        encode_frame(
            &ClientMsg::GamepadConnect {
                pad_id: 0,
                name: "Diag Xbox Controller".into(),
            },
            &mut wire,
        )?;
        c_tx.write_all(&wire).await?;

        let mut cdec = FrameDecoder::new();
        let mut cbuf = [0u8; 4096];
        let mut got_connected = false;
        while !got_connected {
            let Some(n) = c_rx.read(&mut cbuf).await? else { break };
            cdec.push(&cbuf[..n]);
            while let Some(m) = cdec.next::<HostMsg>()? {
                if let HostMsg::GamepadStatus { pad_id: 0, connected: true, .. } = m {
                    got_connected = true;
                }
            }
        }
        anyhow::ensure!(got_connected, "missing HostMsg::GamepadStatus connected=true");

        let mut dg = Vec::with_capacity(GamepadStateDatagram::FIXED);
        for seq in 1u32..=20 {
            dg.clear();
            GamepadStateDatagram {
                pad_id: 0,
                seq,
                buttons: if seq == 20 { buttons::A | buttons::RIGHT_SHOULDER } else { 0 },
                left_trigger: if seq == 20 { 64 } else { 0 },
                right_trigger: if seq == 20 { 240 } else { 0 },
                thumb_lx: (seq as i16) * 1000,
                thumb_ly: 16384,
                thumb_rx: -8192,
                thumb_ry: 0,
            }
            .encode(&mut dg);
            cli_conn.send_datagram(Bytes::copy_from_slice(&dg))?;
            tokio::time::sleep(Duration::from_millis(8)).await;
        }
        // Send an intentionally stale seq=5 packet that must be dropped.
        dg.clear();
        GamepadStateDatagram {
            pad_id: 0,
            seq: 5,
            buttons: buttons::B,
            ..Default::default()
        }
        .encode(&mut dg);
        cli_conn.send_datagram(Bytes::copy_from_slice(&dg))?;
        tokio::time::sleep(Duration::from_millis(80)).await;

        let reports = mock.reports_for(0);
        anyhow::ensure!(!reports.is_empty(), "host received zero gamepad datagrams");
        let last = *reports.last().unwrap();
        anyhow::ensure!(
            last.buttons == (buttons::A | buttons::RIGHT_SHOULDER) && last.right_trigger == 240,
            "stale seq leaked or final report mismatch: {last:?}"
        );

        // Emit dual-motor rumble and verify stop-rumble delivery.
        anyhow::ensure!(mock.emit_rumble(RumbleFeedback {
            pad_id: 0,
            large_motor: 200,
            small_motor: 90,
        }));
        anyhow::ensure!(mock.emit_rumble(RumbleFeedback {
            pad_id: 0,
            large_motor: 0,
            small_motor: 0,
        }));

        let mut rumbles = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while rumbles.len() < 2 && Instant::now() < deadline {
            let n = tokio::time::timeout(Duration::from_millis(500), c_rx.read(&mut cbuf))
                .await
                .context("rumble read timeout")??
                .context("control stream eof")?;
            cdec.push(&cbuf[..n]);
            while let Some(m) = cdec.next::<HostMsg>()? {
                if let HostMsg::GamepadRumble { pad_id, large_motor, small_motor } = m {
                    rumbles.push((pad_id, large_motor, small_motor));
                }
            }
        }
        anyhow::ensure!(
            rumbles == vec![(0, 200, 90), (0, 0, 0)],
            "unexpected rumble sequence: {rumbles:?}"
        );

        wire.clear();
        encode_frame(&ClientMsg::GamepadDisconnect { pad_id: 0 }, &mut wire)?;
        c_tx.write_all(&wire).await?;
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
        anyhow::ensure!(router.lock().unwrap().active_count() == 0);

        cli_conn.close(0u32.into(), b"done");
        host_conn.close(0u32.into(), b"done");
        ep_cli.close().await;
        ep_host.close().await;
        anyhow::Ok((reports.len(), rumbles.len()))
    })?;

    Ok(format!(
        "Virtual Gamepad & Rumble Pipeline: PASS\n\
         - Local QUIC E2E: GamepadConnect -> {reports_seen} monotonic datagrams (stale rejected) -> {rumbles_rx} HostMsg::GamepadRumble -> Disconnect\n\
         - {}",
        vigem_probe.summary
    ))
}

pub fn spawn_mic_pipeline_test(shared: SharedHandle, ctx: egui::Context) {
    spawn_diag_task(
        shared.clone(),
        ctx,
        "Client Mic -> Host Virtual Mic Pipeline Test (4s)",
        move || {
            let summary = run_mic_pipeline_diag(&shared)?;
            reach_log::set_section("Virtual Microphone Pipeline Test", &summary);
            refresh_system_sections(&shared);
            Ok(summary)
        },
    );
}

fn run_mic_pipeline_diag(shared: &SharedHandle) -> Result<String> {
    use anyhow::Context;
    use bytes::Bytes;
    use iroh::{Endpoint, EndpointAddr, RelayMode, TransportAddr};
    use reach_media::audio::{MicOpusEncoder, MIC_BITRATE_BPS, MIC_SAMPLE_RATE};
    use reach_proto::control::{encode_frame, ClientMsg, FrameDecoder, HostMsg};
    use reach_proto::datagram::{self, DatagramKind, MicAudioHeader};
    use std::sync::{Arc, Mutex};

    let pref_id = shared
        .lock()
        .ok()
        .map(|g| g.host_settings.virtual_mic_device_id.clone())
        .unwrap_or_default();
    let vmic_probe = crate::win::mic::probe_virtual_mic(&pref_id);
    let mock_sink = Arc::new(crate::win::mic::MockVirtualMicSink::new());
    let router = Arc::new(Mutex::new(Option::<crate::win::mic::HostMicRouter>::None));
    let rt = tokio::runtime::Runtime::new()?;

    let (pkts_sent, frames_rx, peak) = rt.block_on(async {
        const ALPN: &[u8] = b"reach-mic-diag/1";
        let ep_host = Endpoint::builder(iroh::endpoint::presets::N0)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .context("bind diag host endpoint")?;
        let ep_cli = Endpoint::builder(iroh::endpoint::presets::N0)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .context("bind diag client endpoint")?;

        let addr = EndpointAddr::from_parts(
            ep_host.id(),
            ep_host.addr().ip_addrs().copied().map(TransportAddr::Ip),
        );
        let (host_conn, cli_conn) = tokio::join!(
            async { ep_host.accept().await.unwrap().await.unwrap() },
            async { ep_cli.connect(addr, ALPN).await.unwrap() }
        );
        let ((mut h_tx, mut h_rx), (mut c_tx, mut c_rx)) =
            tokio::try_join!(host_conn.accept_bi(), cli_conn.open_bi())?;

        let router_srv = Arc::clone(&router);
        let mock_srv = Arc::clone(&mock_sink);
        let host_conn_srv = host_conn.clone();
        let host_task = tokio::spawn(async move {
            let mut dec = FrameDecoder::new();
            let mut buf = [0u8; 4096];
            let mut wire = Vec::new();
            loop {
                tokio::select! {
                    r = h_rx.read(&mut buf) => {
                        match r {
                            Ok(Some(n)) => {
                                dec.push(&buf[..n]);
                                while let Ok(Some(msg)) = dec.next::<ClientMsg>() {
                                    if let ClientMsg::MicEnable { enabled, .. } = msg {
                                        if enabled {
                                            let r = crate::win::mic::HostMicRouter::new(mock_srv.clone()).ok();
                                            let ok = r.is_some();
                                            *router_srv.lock().unwrap() = r;
                                            wire.clear();
                                            let _ = encode_frame(&HostMsg::MicStatus {
                                                active: ok,
                                                device_name: crate::win::mic::VirtualMicSink::device_name(&*mock_srv).to_string(),
                                                message: "Active".into(),
                                            }, &mut wire);
                                            let _ = h_tx.write_all(&wire).await;
                                        } else {
                                            *router_srv.lock().unwrap() = None;
                                            wire.clear();
                                            let _ = encode_frame(&HostMsg::MicStatus {
                                                active: false,
                                                device_name: String::new(),
                                                message: "Off".into(),
                                            }, &mut wire);
                                            let _ = h_tx.write_all(&wire).await;
                                            return;
                                        }
                                    }
                                }
                            }
                            _ => break,
                        }
                    }
                    d = host_conn_srv.read_datagram() => {
                        let Ok(d) = d else { break };
                        if matches!(datagram::kind_of(&d), Ok(DatagramKind::MicAudio)) {
                            if let Ok((hdr, opus_bytes)) = MicAudioHeader::decode(&d) {
                                if let Some(rt_guard) = router_srv.lock().unwrap().as_mut() {
                                    rt_guard.on_datagram(hdr.seq, opus_bytes);
                                }
                            }
                        }
                    }
                }
            }
        });

        let mut wire = Vec::new();
        encode_frame(
            &ClientMsg::MicEnable {
                enabled: true,
                sample_rate: MIC_SAMPLE_RATE,
                channels: 1,
            },
            &mut wire,
        )?;
        c_tx.write_all(&wire).await?;

        let mut cdec = FrameDecoder::new();
        let mut cbuf = [0u8; 4096];
        let mut got_active = false;
        while !got_active {
            let Some(n) = c_rx.read(&mut cbuf).await? else { break };
            cdec.push(&cbuf[..n]);
            while let Some(m) = cdec.next::<HostMsg>()? {
                if let HostMsg::MicStatus { active: true, .. } = m {
                    got_active = true;
                }
            }
        }
        anyhow::ensure!(got_active, "missing HostMsg::MicStatus active=true");

        let mut enc = MicOpusEncoder::new(MIC_BITRATE_BPS)?;
        let mono: Vec<f32> = (0..9600)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * (i as f32 / MIC_SAMPLE_RATE as f32)).sin() * 0.45)
            .collect();
        let mut packets = Vec::new();
        enc.push_and_encode(&mono, |pkt| packets.push(pkt.to_vec()))?;

        let mut dg = Vec::with_capacity(256);
        let mut sent = 0u64;
        for (idx, pkt) in packets.iter().enumerate() {
            // Simulate a dropped packet at seq == 10 to exercise PLC.
            if idx == 10 {
                continue;
            }
            dg.clear();
            MicAudioHeader {
                seq: idx as u32,
                capture_ts_us: (idx as u64) * 5_000,
            }
            .encode(pkt, &mut dg);
            cli_conn.send_datagram(Bytes::copy_from_slice(&dg))?;
            sent += 1;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;

        let frames = mock_sink.frames_received();
        let peak = mock_sink.peak_dbfs();
        anyhow::ensure!(frames >= 7_000, "too few mic frames received: {frames}");
        anyhow::ensure!(peak > -12.0, "expected audible mic peak, got {peak:.1} dBFS");

        wire.clear();
        encode_frame(
            &ClientMsg::MicEnable {
                enabled: false,
                sample_rate: MIC_SAMPLE_RATE,
                channels: 1,
            },
            &mut wire,
        )?;
        c_tx.write_all(&wire).await?;
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;

        cli_conn.close(0u32.into(), b"done");
        host_conn.close(0u32.into(), b"done");
        ep_cli.close().await;
        ep_host.close().await;
        anyhow::Ok((sent, frames, peak))
    })?;

    Ok(format!(
        "Virtual Microphone Pipeline: PASS\n\
         - Local QUIC E2E: MicEnable -> {pkts_sent}x 5ms mono Opus datagrams (1 drop PLC) -> {frames_rx} stereo frames @ peak {peak:.1} dBFS\n\
         - {}",
        vmic_probe.summary
    ))
}

pub fn spawn_d3d11_presenter_test(shared: SharedHandle, ctx: egui::Context) {
    spawn_diag_task(
        shared.clone(),
        ctx,
        "17. Test D3D11 Flip-Model Presenter & Hardware Decode (4s)",
        move || {
            let summary = run_d3d11_presenter_diag()?;
            reach_log::set_section("D3D11 Flip-Model Presenter Test", &summary);
            refresh_system_sections(&shared);
            Ok(summary)
        },
    );
}

pub(crate) fn run_d3d11_presenter_diag() -> Result<String> {
    use anyhow::Context;
    use reach_media::presenter_assets::{render_stats_overlay, StatsOverlayData};
    use reach_media::{create_decoder_with_d3d11, DecodedFrame, Nv12Frame};
    use reach_net::hosts::PresentationMode;
    use windows::core::w;
    use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, PeekMessageW,
        RegisterClassExW, TranslateMessage, MSG, PM_REMOVE, WINDOW_EX_STYLE, WNDCLASSEXW,
        WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };

    unsafe extern "system" fn diag_wnd_proc(
        hwnd: windows::Win32::Foundation::HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    let probe = crate::win::d3d11_presenter::probe_d3d11_presenter();
    let hinst = unsafe { HINSTANCE(GetModuleHandleW(None)?.0) };
    let cls = w!("ReachD3D11DiagWindow");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(diag_wnd_proc),
        hInstance: hinst,
        lpszClassName: cls,
        ..Default::default()
    };
    unsafe {
        RegisterClassExW(&wc);
    }
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            cls,
            w!("Reach D3D11 Flip-Model Diagnostic (Auto-Closing)"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            32,
            32,
            640,
            360,
            None,
            None,
            Some(hinst),
            None,
        )
        .context("CreateWindowExW diag window")?
    };

    let res = (|| -> Result<String> {
        let mut presenter =
            crate::win::d3d11_presenter::D3D11Presenter::new(hwnd, 640, 360, PresentationMode::LowestLatency)?;
        let dev = presenter.device();
        let (w, h) = (1280u32, 720u32);

        // Build animated BGRA test texture on presenter.device() and run AMF encode -> hardware decode if available.
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                let bar = ((x / 80) + (y / 80)) & 1 == 0;
                bgra[idx] = if bar { 210 } else { 45 };
                bgra[idx + 1] = ((y * 255) / h) as u8;
                bgra[idx + 2] = ((x * 255) / w) as u8;
                bgra[idx + 3] = 255;
            }
        }
        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let sub = D3D11_SUBRESOURCE_DATA {
            pSysMem: bgra.as_ptr().cast(),
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let mut src_tex = None;
        unsafe {
            dev.CreateTexture2D(&tex_desc, Some(&sub), Some(&mut src_tex))
                .context("CreateTexture2D synthetic pattern")?;
        }
        let src_tex = src_tex.context("null src_tex")?;

        let mut dec_hist = Histogram::<u64>::new_with_bounds(1, 10_000_000, 3)?;
        let mut pres_hist = Histogram::<u64>::new_with_bounds(1, 10_000_000, 3)?;
        let mut dec_name = String::from("Synthetic NV12");
        let mut codec_label = String::from("NV12");
        let mut color_path = String::new();
        let mut bits = Vec::new();
        let mut decoded_count = 0u32;

        let enc_rt = WinEncoderRuntime::new();
        let mut enc_dec = {
            let mut found = None;
            for codec in [Codec::Hevc, Codec::H264] {
                if let Ok(enc) = WinVideoEncoder::open(
                    &enc_rt,
                    &dev,
                    &EncoderConfig {
                        codec,
                        width: w,
                        height: h,
                        fps: 60,
                        bitrate: 15_000_000,
                        hdr_p010: false,
                    },
                    true,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                ) {
                    if let Ok(dec) = create_decoder_with_d3d11(codec, w, h, Some(dev.clone())) {
                        found = Some((codec, enc, dec));
                        break;
                    }
                }
            }
            found
        };

        let ov = render_stats_overlay(&StatsOverlayData {
            path_label: "DIRECT".into(),
            is_direct: true,
            presenter_label: "D3D11".into(),
            present_mode_label: presenter.present_mode_label().into(),
            low_latency_mode: true,
            color_path_label: "NV12 D3D11".into(),
            decoder_name: enc_dec
                .as_ref()
                .map(|(_, _, d)| d.name())
                .unwrap_or("Synthetic")
                .into(),
            codec_label: enc_dec
                .as_ref()
                .map(|(c, _, _)| format!("{c:?}").to_uppercase())
                .unwrap_or_else(|| "NV12".into()),
            width: w,
            height: h,
            fps: 60,
            dec_p50_ms: 0.4,
            dec_p99_ms: 0.9,
            rtt_ms: 0.3,
            audio_label: "48kHz Opus 5ms".into(),
            mouse_mode_label: "Abs".into(),
            ..Default::default()
        });
        presenter.update_overlay(&ov)?;

        let synthetic_nv12 = Nv12Frame {
            width: w,
            height: h,
            y_stride: w,
            uv_stride: w,
            y: vec![120u8; (w * h) as usize],
            uv: vec![128u8; (w * h / 2) as usize],
        };

        for i in 0..70u32 {
            if i == 60 {
                presenter.set_presentation_mode(PresentationMode::Smooth);
            }
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, Some(hwnd), 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            let raw_frame = if let Some((c, enc, dec)) = enc_dec.as_mut() {
                dec_name = dec.name().to_string();
                codec_label = format!("{c:?}");
                enc.encode_texture(&src_tex, i == 0, &mut bits)?;
                if bits.is_empty() {
                    continue;
                }
                let td0 = Instant::now();
                if let Some(rf) = dec.decode_raw(&bits, (i as u64) * 16_667)? {
                    let _ = dec_hist.record(td0.elapsed().as_micros().max(1) as u64);
                    decoded_count += 1;
                    rf
                } else {
                    continue;
                }
            } else {
                DecodedFrame::Nv12(synthetic_nv12.clone())
            };

            presenter.upload_frame(&raw_frame)?;
            color_path = presenter.color_path_label().to_string();
            let pres_ms = presenter.present(true, true)?;
            let _ = pres_hist.record((pres_ms * 1000.0).max(1.0) as u64);
        }

        presenter.resize(960, 540)?;
        let _ = presenter.present(true, true)?;

        let dp50 = dec_hist.value_at_quantile(0.5) as f64 / 1e3;
        let dp99 = dec_hist.value_at_quantile(0.99) as f64 / 1e3;
        let pp50 = pres_hist.value_at_quantile(0.5) as f64 / 1e3;
        let pp99 = pres_hist.value_at_quantile(0.99) as f64 / 1e3;

        Ok(format!(
            "D3D11 Flip-Model Presenter & Hardware Decode: PASS\n\
             - {}\n\
             - Pipeline: {codec_label} -> {dec_name} ({color_path}), {decoded_count} HW frames decoded\n\
             - Decode p50/p99: {dp50:.2}/{dp99:.2} ms | Flip Present (60 Tearing + 10 VSync + Resize) p50/p99: {pp50:.2}/{pp99:.2} ms",
            probe.summary
        ))
    })();

    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    res
}

pub fn spawn_win_client_input_dnd_test(shared: SharedHandle, ctx: egui::Context) {
    spawn_diag_task(
        shared.clone(),
        ctx,
        "18. Test Windows Native Input, Cursor, Raw Mouse & OLE DnD (4s)",
        move || {
            let summary = run_win_client_input_dnd_diag()?;
            reach_log::set_section("Windows Client Native Input & OLE DnD Test", &summary);
            refresh_system_sections(&shared);
            Ok(summary)
        },
    );
}

pub(crate) fn run_win_client_input_dnd_diag() -> Result<String> {
    use std::sync::{atomic::AtomicBool, mpsc, Arc};
    use anyhow::Context;
    use reach_proto::control::MouseMode;
    use windows::core::w;
    use windows::Win32::Foundation::{
        DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, HINSTANCE, LPARAM, LRESULT, RECT, S_OK, WPARAM,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Ole::{
        OleInitialize, OleUninitialize, RegisterDragDrop, RevokeDragDrop, IDropTarget,
    };
    use windows::Win32::System::Com::CoGetCurrentProcess;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetClipCursor, RegisterClassExW,
        WM_APP, WINDOW_EX_STYLE, WNDCLASSEXW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };

    unsafe extern "system" fn input_diag_proc(
        hwnd: windows::Win32::Foundation::HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    let ole_ok = unsafe { OleInitialize(None).is_ok() };
    anyhow::ensure!(ole_ok, "OleInitialize failed on STA diag thread");
    let _ = unsafe { CoGetCurrentProcess() };

    let hinst = unsafe { HINSTANCE(GetModuleHandleW(None)?.0) };
    let cls = w!("ReachWinInputDndDiag");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(input_diag_proc),
        hInstance: hinst,
        lpszClassName: cls,
        ..Default::default()
    };
    unsafe {
        RegisterClassExW(&wc);
    }
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            cls,
            w!("Reach Native Input & OLE DnD Diag"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            40,
            40,
            320,
            240,
            None,
            None,
            Some(hinst),
            None,
        )
        .context("CreateWindowExW input diag")?
    };

    let res = (|| -> Result<String> {
        // 1. Raw Input relative mouse registration
        crate::win::client_input::register_raw_mouse(hwnd)?;

        // 2. Client IDropTarget RegisterDragDrop + RevokeDragDrop
        let (_tx, _rx) = mpsc::channel();
        let accepted = Arc::new(AtomicBool::new(true));
        let cb: Arc<dyn Fn(crate::win::client_dnd::DropTargetEvent) + Send + Sync> =
            Arc::new(move |ev| {
                let _ = _tx.send(ev);
            });
        let target: IDropTarget = crate::win::client_dnd::ViewerDropTarget::new(
            hwnd,
            std::env::temp_dir(),
            accepted,
            cb,
        )
        .into();
        unsafe {
            RegisterDragDrop(hwnd, &target).context("RegisterDragDrop on client HWND")?;
        }
        let revoke_res = unsafe { RevokeDragDrop(hwnd) };
        anyhow::ensure!(revoke_res.is_ok(), "RevokeDragDrop failed: {revoke_res:?}");

        // 3. Forwarded RGBA cursor -> HCURSOR cache
        let mut cursor_cache = crate::win::client_input::CursorShapeCache::new();
        let rgba = vec![0xD0u8; 24 * 24 * 4];
        cursor_cache.insert_shape(42, 24, 24, 4, 4, &rgba);
        cursor_cache.set_current(Some(42));
        anyhow::ensure!(
            cursor_cache.active_cursor(false, true).is_some(),
            "CursorShapeCache did not yield HCURSOR"
        );
        cursor_cache.apply_now(false, true);

        // 4. ClipCursor engage + guaranteed unlock restore + MouseRel redundancy
        let mut lock = crate::win::client_input::PointerLockController::new();
        lock.host_mode = MouseMode::Relative;
        lock.sync_lock(hwnd, true, true);
        anyhow::ensure!(lock.locked, "PointerLockController failed to lock");
        let mut clipped_rc = RECT::default();
        unsafe {
            GetClipCursor(&mut clipped_rc).context("GetClipCursor while locked")?;
        }
        anyhow::ensure!(
            (clipped_rc.right - clipped_rc.left) <= 325
                && (clipped_rc.bottom - clipped_rc.top) <= 245,
            "ClipCursor bounds unexpected: {clipped_rc:?}"
        );
        lock.release();
        anyhow::ensure!(!lock.locked, "PointerLockController failed to release");

        let mut rel_hist = crate::win::client_input::MouseRelHistory::new();
        let _ = rel_hist.push_delta(10, -4).context("delta 1")?;
        let d2 = rel_hist.push_delta(-3, 8).context("delta 2")?;
        let unseen: Vec<_> = d2.unseen_since(0).collect();
        anyhow::ensure!(unseen == vec![(10, -4), (-3, 8)], "MouseRel unseen_since mismatch");

        // 5. WH_KEYBOARD_LL Forward-All install & clean uninstall
        let (ktx, _krx) = mpsc::channel();
        let mut ll_hook = crate::win::client_input::LlKeyboardHook::new();
        ll_hook.install(hwnd, WM_APP + 6, ktx)?;
        anyhow::ensure!(ll_hook.is_installed(), "WH_KEYBOARD_LL not installed");
        ll_hook.uninstall();
        anyhow::ensure!(!ll_hook.is_installed(), "WH_KEYBOARD_LL failed to uninstall");

        // 6. ClientDropSource state checks
        anyhow::ensure!(
            crate::win::client_dnd::eval_client_drop_source_continue(false, false, 0x0001) == S_OK
                && crate::win::client_dnd::eval_client_drop_source_continue(false, false, 0)
                    == DRAGDROP_S_DROP
                && crate::win::client_dnd::eval_client_drop_source_continue(true, false, 0x0001)
                    == DRAGDROP_S_CANCEL
        );

        Ok(format!(
            "Windows Native Input & OLE DnD: PASS\n\
             - RegisterRawInputDevices (HID Mouse) + MouseRel redundancy (16-delta ring) OK\n\
             - RegisterDragDrop / RevokeDragDrop (ViewerDropTarget) + ClientDropSource OK\n\
             - CursorShapeCache CreateIconIndirect (24x24 RGBA HCURSOR) + DestroyIcon OK\n\
             - ClipCursor locked/restored ({}x{} clip verified) + WH_KEYBOARD_LL install/uninstall OK",
            clipped_rc.right - clipped_rc.left,
            clipped_rc.bottom - clipped_rc.top
        ))
    })();

    unsafe {
        let _ = DestroyWindow(hwnd);
        OleUninitialize();
    }
    res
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
