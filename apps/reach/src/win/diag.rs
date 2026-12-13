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
