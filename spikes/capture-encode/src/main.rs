//! Phase 0 spike: DDA capture → AMF encode on the host GPU, measuring per-stage latency.

#[cfg(windows)]
mod dda;

#[cfg(not(windows))]
fn main() {
    eprintln!("spike-capture-encode only runs on Windows");
}

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    use std::time::{Duration, Instant};

    let mut dup = dda::Duplicator::new(0, 4)?;
    println!("adapter: {}  output: {}x{}", dup.adapter_name, dup.width, dup.height);
    println!("capturing for 10 s – move windows around / run a game to generate frames");

    let mut hist = hdrhistogram::Histogram::<u64>::new_with_bounds(1, 10_000_000, 3)?;
    let mut frames = 0u64;
    let mut last = Instant::now();
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        let t0 = Instant::now();
        if let Some(_c) = dup.acquire(100)? {
            let _ = hist.record(t0.elapsed().as_micros().max(1) as u64);
            frames += 1;
        }
        if last.elapsed() >= Duration::from_secs(1) {
            println!(
                "{frames:>3} fps | acquire+copy wait p50 {:.2}ms p99 {:.2}ms",
                hist.value_at_quantile(0.5) as f64 / 1e3,
                hist.value_at_quantile(0.99) as f64 / 1e3
            );
            frames = 0;
            hist.reset();
            last = Instant::now();
        }
    }
    Ok(())
}
