//! Phase 0 spike: DDA capture → AMF encode on the host GPU, measuring per-stage latency.
//!
//! ```text
//! spike-capture-encode --codec hevc --mbps 30            # real desktop (needs on-screen motion)
//! spike-capture-encode --codec av1 --synthetic           # scrolling high-entropy pattern
//! spike-capture-encode --codec hevc --out cap.hevc       # dump bitstream (play with ffplay)
//! ```

#[cfg(windows)]
mod amf;
#[cfg(windows)]
mod dda;
#[cfg(windows)]
mod gpu_priority;

#[cfg(not(windows))]
fn main() {
    eprintln!("spike-capture-encode only runs on Windows");
}

#[cfg(windows)]
#[derive(clap::Parser)]
struct Args {
    #[arg(long, value_enum, default_value_t = amf::Codec::Hevc)]
    codec: amf::Codec,
    #[arg(long, default_value_t = 30)]
    mbps: u64,
    #[arg(long, default_value_t = 60)]
    fps: u32,
    #[arg(long, default_value_t = 10)]
    seconds: u64,
    /// DXGI output index to capture.
    #[arg(long, default_value_t = 0)]
    output: u32,
    /// Feed BGRA straight to the encoder (skip the NV12 converter).
    #[arg(long)]
    bgra_direct: bool,
    /// Instead of the desktop, encode a scrolling high-entropy pattern at exactly --fps.
    #[arg(long)]
    synthetic: bool,
    /// Override encode width (synthetic mode only), e.g. to test odd virtual-display sizes.
    #[arg(long)]
    width: Option<u32>,
    /// Override encode height (synthetic mode only).
    #[arg(long)]
    height: Option<u32>,
    /// Raise GPU scheduling priority (REALTIME needs an elevated/admin terminal).
    #[arg(long)]
    gpu_priority: bool,
    /// Write the elementary stream to this file.
    #[arg(long)]
    out: Option<std::path::PathBuf>,
}

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    use std::io::Write;
    use std::time::{Duration, Instant};

    use anyhow::Context;
    use clap::Parser;
    use hdrhistogram::Histogram;
    use reach_amf_sys::*;

    let args = Args::parse();
    let mut dup = dda::Duplicator::new(args.output, 4, !args.synthetic)?;
    if args.synthetic && (args.width.is_some() || args.height.is_some()) {
        let (w, h) = (args.width.unwrap_or(dup.width), args.height.unwrap_or(dup.height));
        dup.resize_pool(w, h)?;
    }
    let (w, h) = (dup.width, dup.height);
    println!("adapter: {}  output: {}x{}", dup.adapter_name, w, h);
    if args.gpu_priority {
        gpu_priority::raise(&dup.device);
    }

    let rt = amf::Runtime::load()?;
    let ctx = rt.context_dx11(&dup.device)?;
    let conv = if args.bgra_direct { None } else { Some(amf::create_converter(&rt, &ctx, w, h)?) };
    let input_fmt =
        if conv.is_some() { AMF_SURFACE_FORMAT::AMF_SURFACE_NV12 } else { AMF_SURFACE_FORMAT::AMF_SURFACE_BGRA };
    let cfg = amf::EncoderConfig {
        codec: args.codec,
        width: w,
        height: h,
        fps: args.fps,
        bitrate: args.mbps * 1_000_000,
    };
    let enc = amf::create_encoder(&rt, &ctx, &cfg, input_fmt).context("create encoder")?;
    println!(
        "encoder: {:?} {}x{} @{} fps {} Mbps, input {}",
        args.codec,
        w,
        h,
        args.fps,
        args.mbps,
        if conv.is_some() { "NV12 (AMF converter)" } else { "BGRA direct" }
    );

    // Synthetic source: a 2x-wide noise image scrolled horizontally each frame.
    let pattern: Vec<u32> = if args.synthetic {
        let mut s = 0x9e37_79b9_u32;
        (0..(w as usize * 2 * h as usize))
            .map(|i| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                // Mix smooth gradients with noise so it looks a bit like game content.
                let x = (i % (w as usize * 2)) as u32;
                let y = (i / (w as usize * 2)) as u32;
                let g = ((x / 4) & 0xff) | (((y / 4) & 0xff) << 8);
                0xff00_0000 | (g ^ (s & 0x003f_3f3f))
            })
            .collect()
    } else {
        Vec::new()
    };

    let mut out = match &args.out {
        Some(p) => Some(std::io::BufWriter::new(std::fs::File::create(p)?)),
        None => None,
    };

    let mut h_acq = Histogram::<u64>::new_with_bounds(1, 10_000_000, 3)?;
    let mut h_conv = Histogram::<u64>::new_with_bounds(1, 10_000_000, 3)?;
    let mut h_enc = Histogram::<u64>::new_with_bounds(1, 10_000_000, 3)?;
    let mut h_total = Histogram::<u64>::new_with_bounds(1, 10_000_000, 3)?;
    let mut all_total = Histogram::<u64>::new_with_bounds(1, 10_000_000, 3)?;
    let (mut frames, mut bytes, mut keyframes) = (0u64, 0u64, 0u64);
    let mut total_frames = 0u64;
    let mut bits = Vec::with_capacity(1 << 20);
    let interval = Duration::from_secs_f64(1.0 / args.fps as f64);
    let mut next = Instant::now();
    let start = Instant::now();
    let mut last_report = Instant::now();
    let mut pts = 0i64;

    while start.elapsed() < Duration::from_secs(args.seconds) {
        // ---- capture --------------------------------------------------------------------
        let t0 = Instant::now();
        let slot = if args.synthetic {
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            }
            next += interval;
            let slot = (pts as usize) % 4;
            let off = (pts as usize * 16) % w as usize;
            unsafe {
                dup.context.UpdateSubresource(
                    dup.texture(slot),
                    0,
                    None,
                    pattern[off..].as_ptr().cast(),
                    w * 2 * 4,
                    0,
                );
            }
            slot
        } else {
            match dup.acquire(100)? {
                Some(c) => c.slot,
                None => continue,
            }
        };
        let t_acq = Instant::now();

        // ---- convert --------------------------------------------------------------------
        let surface = ctx.wrap_texture(dup.texture(slot))?;
        surface.set_pts(pts);
        if pts == 0 {
            match args.codec {
                amf::Codec::Hevc => surface.set(
                    props::HEVC_FORCE_PICTURE_TYPE,
                    amf::v_i64(AMF_VIDEO_ENCODER_HEVC_PICTURE_TYPE_ENUM::AMF_VIDEO_ENCODER_HEVC_PICTURE_TYPE_IDR.0 as i64),
                )?,
                amf::Codec::Av1 => surface.set(
                    props::AV1_FORCE_FRAME_TYPE,
                    amf::v_i64(AMF_VIDEO_ENCODER_AV1_FORCE_FRAME_TYPE_ENUM::AMF_VIDEO_ENCODER_AV1_FORCE_FRAME_TYPE_KEY.0 as i64),
                )?,
            }
        }
        let enc_in = match &conv {
            Some(c) => {
                let r = c.submit(&surface);
                anyhow::ensure!(r == AMF_RESULT::AMF_OK, "converter submit: {}", r.0);
                let mut d = None;
                for _ in 0..100 {
                    d = c.query()?;
                    if d.is_some() {
                        break;
                    }
                    std::thread::yield_now();
                }
                d.context("converter produced no output")?.into_surface()?
            }
            None => surface,
        };
        let t_conv = Instant::now();

        // ---- encode ---------------------------------------------------------------------
        loop {
            let r = enc.submit(&enc_in);
            if r == AMF_RESULT::AMF_OK {
                break;
            }
            anyhow::ensure!(r == AMF_RESULT::AMF_INPUT_FULL, "encoder submit: {}", r.0);
            // Shouldn't happen with a 1-deep pipeline; drain one output and retry.
            let _ = enc.query()?;
        }
        let mut got = None;
        for _ in 0..20 {
            got = enc.query()?; // blocks up to QUERY_TIMEOUT
            if got.is_some() {
                break;
            }
        }
        let data = got.context("encoder produced no output within timeout")?;
        let t_enc = Instant::now();

        bits.clear();
        data.copy_bitstream(&mut bits)?;
        if amf::is_keyframe(args.codec, &data) {
            keyframes += 1;
        }
        if let Some(o) = out.as_mut() {
            o.write_all(&bits)?;
        }

        let us = |d: Duration| d.as_micros().max(1) as u64;
        h_acq.record(us(t_acq - t0))?;
        h_conv.record(us(t_conv - t_acq))?;
        h_enc.record(us(t_enc - t_conv))?;
        h_total.record(us(t_enc - t_acq))?;
        all_total.record(us(t_enc - t_acq))?;
        frames += 1;
        total_frames += 1;
        bytes += bits.len() as u64;
        pts += 1;

        if last_report.elapsed() >= Duration::from_secs(1) {
            let ms = |h: &Histogram<u64>, q: f64| h.value_at_quantile(q) as f64 / 1e3;
            println!(
                "{frames:>3} fps {:>6.1} Mbps key {keyframes} | {} {:>5.2}/{:>5.2}ms | convert p50 {:>5.2} p99 {:>5.2}ms | encode p50 {:>5.2} p99 {:>5.2}ms | convert+encode p50 {:>5.2} p99 {:>5.2}ms",
                bytes as f64 * 8.0 / 1e6 / last_report.elapsed().as_secs_f64(),
                if args.synthetic { "upload" } else { "acquire-wait" },
                ms(&h_acq, 0.5),
                ms(&h_acq, 0.99),
                ms(&h_conv, 0.5),
                ms(&h_conv, 0.99),
                ms(&h_enc, 0.5),
                ms(&h_enc, 0.99),
                ms(&h_total, 0.5),
                ms(&h_total, 0.99),
            );
            for hh in [&mut h_acq, &mut h_conv, &mut h_enc, &mut h_total] {
                hh.reset();
            }
            frames = 0;
            bytes = 0;
            keyframes = 0;
            last_report = Instant::now();
        }
    }
    println!(
        "TOTAL {total_frames} frames | convert+encode p50 {:.2}ms p95 {:.2}ms p99 {:.2}ms max {:.2}ms",
        all_total.value_at_quantile(0.5) as f64 / 1e3,
        all_total.value_at_quantile(0.95) as f64 / 1e3,
        all_total.value_at_quantile(0.99) as f64 / 1e3,
        all_total.max() as f64 / 1e3,
    );
    if let Some(mut o) = out {
        o.flush()?;
    }
    drop(enc);
    drop(conv);
    drop(ctx);
    Ok(())
}
