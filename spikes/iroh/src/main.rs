//! Phase 0 spike: can iroh carry a 60 fps video-shaped datagram stream with low latency?
//!
//! `host` streams synthetic "encoded frames" (sized like a real encoder at the given bitrate)
//! packetized with Reach's FEC. `client` reassembles them and immediately acks every completed
//! frame with a tiny datagram. The host measures *send-start → ack-received* per frame; subtracting
//! half the path RTT gives an estimate of one-way frame delivery latency.
//!
//! ```text
//! # on the host
//! cargo run -p spike-iroh --release -- host --mbps 30
//! # on the client (prints of the host tell you the id and addresses)
//! cargo run -p spike-iroh --release -- client <ENDPOINT_ID> --addr 192.168.1.10:12345
//! # force relay to measure the worst case
//! cargo run -p spike-iroh --release -- client <ENDPOINT_ID> --relay-only
//! ```

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use clap::{Parser, Subcommand};
use hdrhistogram::Histogram;
use iroh::endpoint::{presets, Connection, QuicTransportConfig};
use iroh::{Endpoint, EndpointAddr, EndpointId, TransportAddr};
use reach_net::fec::{FrameMeta, Packetizer, PacketizerConfig, Reassembler};
use reach_proto::datagram::{self, DatagramKind, VideoFlags};

const ALPN: &[u8] = b"reach/spike-iroh/0";
/// Spike-only datagram tag for frame acks (client → host).
const ACK: u8 = 0xF0;
const RING: usize = 4096;

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Wait for a client and stream synthetic video to it.
    Host {
        #[arg(long, default_value_t = 60)]
        fps: u32,
        /// Target video bitrate.
        #[arg(long, default_value_t = 30)]
        mbps: u32,
        /// FEC parity shards per data shard, in permille.
        #[arg(long, default_value_t = 100)]
        parity_permille: u32,
        /// Seconds to stream before closing.
        #[arg(long, default_value_t = 20)]
        seconds: u64,
        /// Send a 4x-size keyframe every N frames (0 = only the first frame).
        #[arg(long, default_value_t = 0)]
        keyframe_interval: u32,
        /// Spread a frame's shards over this many microseconds instead of bursting them.
        #[arg(long, default_value_t = 0)]
        pace_us: u64,
        /// Disable relay transports (direct UDP only).
        #[arg(long)]
        no_relay: bool,
    },
    /// Connect to a host and receive its stream.
    Client {
        endpoint_id: EndpointId,
        /// Direct UDP address(es) of the host (optional – discovery/relay used otherwise).
        #[arg(long)]
        addr: Vec<SocketAddr>,
        /// Only use the relay (measures worst case).
        #[arg(long)]
        relay_only: bool,
        /// Disable relay transports (direct UDP only).
        #[arg(long)]
        no_relay: bool,
    },
}

fn transport_config() -> QuicTransportConfig {
    QuicTransportConfig::builder()
        .datagram_receive_buffer_size(Some(16 << 20))
        .datagram_send_buffer_size(16 << 20)
        .build()
}

async fn bind(no_relay: bool, relay_only: bool) -> Result<Endpoint> {
    let mut b = Endpoint::builder(presets::N0)
        .alpns(vec![ALPN.to_vec()])
        .transport_config(transport_config());
    if no_relay {
        b = b.clear_relay_transports();
    }
    if relay_only {
        b = b.clear_ip_transports();
    }
    let ep = b.bind().await.context("bind endpoint")?;
    if !no_relay {
        // Wait (bounded) for a home relay so the printed address is complete.
        let _ = tokio::time::timeout(Duration::from_secs(5), ep.online()).await;
    }
    Ok(ep)
}

fn describe_paths(conn: &Connection) -> String {
    let paths = conn.paths();
    let mut out = Vec::new();
    for p in &paths {
        let kind = if p.is_relay() { "relay" } else { "direct" };
        let sel = if p.is_selected() { "*" } else { "" };
        out.push(format!("{sel}{kind} {:?} rtt={:.1}ms", p.remote_addr(), p.rtt().as_secs_f64() * 1e3));
    }
    out.join(", ")
}

fn selected_rtt(conn: &Connection) -> Option<Duration> {
    let paths = conn.paths();
    let rtt = paths.iter().find(|p| p.is_selected()).map(|p| p.rtt());
    rtt
}

fn now_us(epoch: Instant) -> u64 {
    epoch.elapsed().as_micros() as u64
}

// ---------------------------------------------------------------------------------------------
// Host
// ---------------------------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
async fn host(
    fps: u32,
    mbps: u32,
    parity_permille: u32,
    seconds: u64,
    keyframe_interval: u32,
    pace_us: u64,
    no_relay: bool,
) -> Result<()> {
    let ep = bind(no_relay, false).await?;
    let addr = ep.addr();
    println!("endpoint id : {}", ep.id());
    for a in addr.ip_addrs() {
        println!("direct addr : {a}");
    }
    for r in addr.relay_urls() {
        println!("relay       : {r}");
    }
    let addrs: Vec<String> = addr.ip_addrs().map(|a| format!("--addr {a}")).collect();
    println!("\nclient command:\n  spike-iroh client {} {}\n", ep.id(), addrs.join(" "));

    let incoming = ep.accept().await.context("endpoint closed")?;
    let conn = incoming.accept()?.await?;
    println!("client connected: {}", conn.remote_id());
    println!("max datagram size: {:?}", conn.max_datagram_size());
    tokio::time::sleep(Duration::from_millis(300)).await;
    println!("paths: {}", describe_paths(&conn));

    let max_dgram = conn.max_datagram_size().context("peer does not support datagrams")?;
    let epoch = Instant::now();
    let sent_at: Arc<Mutex<Vec<Option<(u32, u64)>>>> = Arc::new(Mutex::new(vec![None; RING]));
    let hist = Arc::new(Mutex::new(Histogram::<u64>::new_with_bounds(1, 10_000_000, 3)?));
    let done = Arc::new(AtomicBool::new(false));
    let bytes_sent = Arc::new(AtomicU64::new(0));
    let frames_sent = Arc::new(AtomicU64::new(0));
    let send_errors = Arc::new(AtomicU64::new(0));

    // Ack reader.
    {
        let conn = conn.clone();
        let sent_at = sent_at.clone();
        let hist = hist.clone();
        tokio::spawn(async move {
            while let Ok(d) = conn.read_datagram().await {
                if d.len() >= 5 && d[0] == ACK {
                    let id = u32::from_le_bytes(d[1..5].try_into().unwrap());
                    let entry = sent_at.lock().unwrap()[id as usize % RING];
                    if let Some((fid, t0)) = entry {
                        if fid == id {
                            let dt = now_us(epoch).saturating_sub(t0).max(1);
                            let _ = hist.lock().unwrap().record(dt);
                        }
                    }
                }
            }
        });
    }

    // Sender on a dedicated OS thread: std::thread::sleep uses high-resolution timers on
    // Windows 10+, while tokio's timer is coarse there.
    let sender = {
        let conn = conn.clone();
        let sent_at = sent_at.clone();
        let done = done.clone();
        let bytes_sent = bytes_sent.clone();
        let frames_sent = frames_sent.clone();
        let send_errors = send_errors.clone();
        std::thread::spawn(move || -> Result<()> {
            let mut pk = Packetizer::new(PacketizerConfig {
                max_datagram: max_dgram,
                parity_permille,
                min_parity: if parity_permille > 0 { 1 } else { 0 },
            })?;
            let interval = Duration::from_secs_f64(1.0 / fps as f64);
            let avg_frame = (mbps as u64 * 1_000_000 / 8 / fps as u64) as usize;
            let mut rng_state = 0x1234_5678_u32;
            let mut next = Instant::now();
            let mut frame_id = 0u32;
            let mut dgrams: Vec<Bytes> = Vec::with_capacity(512);
            let deadline = Instant::now() + Duration::from_secs(seconds);
            while Instant::now() < deadline {
                // xorshift for ±25 % frame size variation
                rng_state ^= rng_state << 13;
                rng_state ^= rng_state >> 17;
                rng_state ^= rng_state << 5;
                let key = frame_id == 0 || (keyframe_interval > 0 && frame_id % keyframe_interval == 0);
                let jitter = 0.75 + (rng_state % 1000) as f64 / 2000.0;
                let size = ((avg_frame as f64 * jitter) as usize * if key { 4 } else { 1 }).max(64);
                let frame = vec![(frame_id & 0xff) as u8; size];
                let t0 = now_us(epoch);
                let meta = FrameMeta {
                    frame_id,
                    capture_ts_us: t0,
                    stream_gen: 0,
                    flags: VideoFlags(if key { VideoFlags::KEYFRAME } else { 0 }),
                };
                dgrams.clear();
                pk.packetize(&frame, meta, |d| dgrams.push(Bytes::copy_from_slice(d)))?;
                sent_at.lock().unwrap()[frame_id as usize % RING] = Some((frame_id, t0));

                let gap = if pace_us > 0 && dgrams.len() > 1 {
                    Some(Duration::from_micros(pace_us / dgrams.len() as u64))
                } else {
                    None
                };
                for d in dgrams.drain(..) {
                    let n = d.len() as u64;
                    match conn.send_datagram(d) {
                        Ok(()) => {
                            bytes_sent.fetch_add(n, Ordering::Relaxed);
                        }
                        Err(_) => {
                            send_errors.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    if let Some(g) = gap {
                        std::thread::sleep(g);
                    }
                }
                frames_sent.fetch_add(1, Ordering::Relaxed);
                frame_id = frame_id.wrapping_add(1);

                next += interval;
                let now = Instant::now();
                if next > now {
                    std::thread::sleep(next - now);
                } else {
                    next = now; // fell behind; don't try to catch up
                }
            }
            done.store(true, Ordering::Relaxed);
            Ok(())
        })
    };

    // Reporter.
    let mut last_bytes = 0u64;
    let mut last_frames = 0u64;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.tick().await;
    while !done.load(Ordering::Relaxed) {
        tick.tick().await;
        let b = bytes_sent.load(Ordering::Relaxed);
        let f = frames_sent.load(Ordering::Relaxed);
        let rtt = selected_rtt(&conn).unwrap_or_default();
        let h = {
            let mut h = hist.lock().unwrap();
            let s = (h.value_at_quantile(0.5), h.value_at_quantile(0.95), h.value_at_quantile(0.99), h.len());
            h.reset();
            s
        };
        let half_rtt = rtt.as_micros() as u64 / 2;
        println!(
            "sent {:>3} fps {:>6.1} Mbps | ack-latency p50 {:>6.2}ms p95 {:>6.2}ms p99 {:>6.2}ms (n={}) | est one-way p50 {:>5.2}ms | rtt {:>5.2}ms | send errs {}",
            f - last_frames,
            (b - last_bytes) as f64 * 8.0 / 1e6,
            h.0 as f64 / 1e3,
            h.1 as f64 / 1e3,
            h.2 as f64 / 1e3,
            h.3,
            h.0.saturating_sub(half_rtt) as f64 / 1e3,
            rtt.as_secs_f64() * 1e3,
            send_errors.load(Ordering::Relaxed),
        );
        last_bytes = b;
        last_frames = f;
    }
    sender.join().expect("sender thread panicked")?;
    println!("final paths: {}", describe_paths(&conn));
    let stats = conn.stats();
    println!("udp tx: {:?}", stats.udp_tx);
    conn.close(0u32.into(), b"done");
    tokio::time::sleep(Duration::from_millis(200)).await;
    ep.close().await;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------------------------

async fn client(id: EndpointId, addrs: Vec<SocketAddr>, relay_only: bool, no_relay: bool) -> Result<()> {
    let ep = bind(no_relay, relay_only).await?;
    let target = if addrs.is_empty() {
        EndpointAddr::from(id)
    } else {
        EndpointAddr::from_parts(id, addrs.into_iter().map(TransportAddr::Ip))
    };
    let t = Instant::now();
    let conn = ep.connect(target, ALPN).await.context("connect")?;
    println!("connected in {:.0} ms", t.elapsed().as_secs_f64() * 1e3);
    println!("paths: {}", describe_paths(&conn));

    let mut reasm = Reassembler::new();
    let mut frames = 0u64;
    let mut last_report = Instant::now();
    let mut last_frame_at: Option<Instant> = None;
    let mut interarrival = Histogram::<u64>::new_with_bounds(1, 10_000_000, 3)?;
    let mut ack = Vec::with_capacity(8);

    loop {
        let d = match conn.read_datagram().await {
            Ok(d) => d,
            Err(e) => {
                println!("connection ended: {e}");
                break;
            }
        };
        if datagram::kind_of(&d) == Ok(DatagramKind::Video) {
            if let Some(f) = reasm.push(&d) {
                ack.clear();
                ack.push(ACK);
                ack.extend_from_slice(&f.frame_id.to_le_bytes());
                let _ = conn.send_datagram(Bytes::copy_from_slice(&ack));
                frames += 1;
                let now = Instant::now();
                if let Some(prev) = last_frame_at {
                    let _ = interarrival.record((now - prev).as_micros().max(1) as u64);
                }
                last_frame_at = Some(now);
            }
        }
        if last_report.elapsed() >= Duration::from_secs(1) {
            let s = reasm.stats();
            println!(
                "recv {:>3} fps | frame interval p50 {:>5.2}ms p99 {:>6.2}ms max {:>6.2}ms | complete {} recovered {} lost {} | path {}",
                frames,
                interarrival.value_at_quantile(0.5) as f64 / 1e3,
                interarrival.value_at_quantile(0.99) as f64 / 1e3,
                interarrival.max() as f64 / 1e3,
                s.frames_complete,
                s.frames_recovered,
                s.frames_lost,
                describe_paths(&conn),
            );
            frames = 0;
            interarrival.reset();
            last_report = Instant::now();
        }
    }
    let s = reasm.stats();
    println!("TOTAL: {s:?}");
    ep.close().await;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();
    match Cli::parse().cmd {
        Cmd::Host { fps, mbps, parity_permille, seconds, keyframe_interval, pace_us, no_relay } => {
            host(fps, mbps, parity_permille, seconds, keyframe_interval, pace_us, no_relay).await
        }
        Cmd::Client { endpoint_id, addr, relay_only, no_relay } => {
            client(endpoint_id, addr, relay_only, no_relay).await
        }
    }
}
