#![allow(unsafe_op_in_unsafe_fn)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use eframe::egui;
use hdrhistogram::Histogram;
use iroh::endpoint::Connection;
use reach_media::audio::{
    peak_dbfs, AudioOpusDecoder, AudioOpusEncoder, CHANNELS, SAMPLE_RATE,
};
use reach_proto::datagram::AudioHeader;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
};

use crate::state::SharedHandle;

const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
/// Cap speaker playback jitter buffer at 40 ms so latency stays bounded.
const MAX_PLAYBACK_SAMPLES: usize = (SAMPLE_RATE as usize * CHANNELS) / 25;

fn make_f32_stereo_format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
        nChannels: CHANNELS as u16,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * CHANNELS as u32 * 4,
        nBlockAlign: (CHANNELS * 4) as u16,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

pub struct WasapiLoopback {
    _client: IAudioClient,
    capture: IAudioCaptureClient,
    pub buffer_frames: u32,
}

impl WasapiLoopback {
    pub fn open() -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .context("CoCreateInstance(MMDeviceEnumerator)")?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .context("GetDefaultAudioEndpoint(eRender)")?;
            let client: IAudioClient =
                device.Activate(CLSCTX_ALL, None).context("Activate IAudioClient")?;

            let fmt = make_f32_stereo_format();
            let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 250_000, 0, &fmt, None)
                .context("IAudioClient::Initialize(loopback)")?;
            let buffer_frames = client.GetBufferSize().unwrap_or(0);
            let capture: IAudioCaptureClient =
                client.GetService().context("GetService(IAudioCaptureClient)")?;
            client.Start().context("IAudioClient::Start")?;
            Ok(Self { _client: client, capture, buffer_frames })
        }
    }

    pub fn read_available(&mut self, out: &mut Vec<f32>) -> Result<usize> {
        let mut total_frames = 0usize;
        unsafe {
            loop {
                let next = self.capture.GetNextPacketSize()?;
                if next == 0 {
                    break;
                }
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                self.capture
                    .GetBuffer(&mut data_ptr, &mut frames, &mut flags, None, None)?;
                let n_samples = frames as usize * CHANNELS;
                if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null() {
                    out.resize(out.len() + n_samples, 0.0);
                } else {
                    let slice = std::slice::from_raw_parts(data_ptr as *const f32, n_samples);
                    out.extend_from_slice(slice);
                }
                total_frames += frames as usize;
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(total_frames)
    }
}

pub struct WasapiPlayer {
    queue: Arc<Mutex<VecDeque<f32>>>,
    muted: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl WasapiPlayer {
    pub fn start(muted_initial: bool) -> Result<Self> {
        let queue = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_PLAYBACK_SAMPLES)));
        let muted = Arc::new(AtomicBool::new(muted_initial));
        let stop = Arc::new(AtomicBool::new(false));

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();
        let q_c = queue.clone();
        let m_c = muted.clone();
        let s_c = stop.clone();

        let thread = std::thread::Builder::new()
            .name("reach-wasapi-render".into())
            .spawn(move || {
                let init = unsafe { init_render_client() };
                let (client, render, buf_frames) = match init {
                    Ok(v) => {
                        let _ = ready_tx.send(Ok(()));
                        v
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let mut scratch = Vec::with_capacity(buf_frames as usize * CHANNELS);
                while !s_c.load(Ordering::Relaxed) {
                    unsafe {
                        let Ok(pad) = client.GetCurrentPadding() else { break };
                        let avail = buf_frames.saturating_sub(pad) as usize;
                        if avail > 0 {
                            let need = avail * CHANNELS;
                            scratch.clear();
                            if m_c.load(Ordering::Relaxed) {
                                scratch.resize(need, 0.0);
                                if let Ok(mut q) = q_c.lock() {
                                    let drop_n = need.min(q.len());
                                    q.drain(..drop_n);
                                }
                            } else if let Ok(mut q) = q_c.lock() {
                                let take = need.min(q.len());
                                scratch.extend(q.drain(..take));
                                if scratch.len() < need {
                                    scratch.resize(need, 0.0);
                                }
                            } else {
                                scratch.resize(need, 0.0);
                            }

                            if let Ok(ptr) = render.GetBuffer(avail as u32) {
                                std::ptr::copy_nonoverlapping(
                                    scratch.as_ptr(),
                                    ptr as *mut f32,
                                    need,
                                );
                                let _ = render.ReleaseBuffer(avail as u32, 0);
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(4));
                }
            })?;

        ready_rx.recv().context("WASAPI render thread exited")??;
        Ok(Self { queue, muted, stop, thread: Some(thread) })
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn push_samples(&self, pcm: &[f32]) {
        if let Ok(mut q) = self.queue.lock() {
            q.extend(pcm.iter().copied());
            if q.len() > MAX_PLAYBACK_SAMPLES {
                let drop_n = q.len() - MAX_PLAYBACK_SAMPLES;
                q.drain(..drop_n);
            }
        }
    }
}

impl Drop for WasapiPlayer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

unsafe fn init_render_client() -> Result<(IAudioClient, IAudioRenderClient, u32)> {
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    let enumerator: IMMDeviceEnumerator =
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .context("CoCreateInstance(MMDeviceEnumerator)")?;
    let device = enumerator
        .GetDefaultAudioEndpoint(eRender, eConsole)
        .context("GetDefaultAudioEndpoint(eRender)")?;
    let client: IAudioClient =
        device.Activate(CLSCTX_ALL, None).context("Activate render IAudioClient")?;
    let fmt = make_f32_stereo_format();
    let flags =
        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    client
        .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 400_000, 0, &fmt, None)
        .context("IAudioClient::Initialize(render)")?;
    let buf_frames = client.GetBufferSize()?;
    let render: IAudioRenderClient =
        client.GetService().context("GetService(IAudioRenderClient)")?;
    client.Start().context("render Start")?;
    Ok((client, render, buf_frames))
}

pub fn probe_endpoint() -> String {
    // Run COM MTA initialization on a worker thread so the main UI thread stays free for OleInitialize (STA).
    std::thread::spawn(|| match WasapiLoopback::open() {
        Ok(lb) => format!(
            "Default Render Loopback (48kHz stereo f32): OK (buffer {} frames)",
            lb.buffer_frames
        ),
        Err(e) => format!("Default Render Loopback: UNAVAILABLE ({e:#})"),
    })
    .join()
    .unwrap_or_else(|_| "Default Render Loopback: probe thread panicked".into())
}

pub fn spawn_host_audio_thread(
    conn: Connection,
    shared: SharedHandle,
    epoch: Instant,
    sess_stop: Arc<AtomicBool>,
    master_stop: Arc<AtomicBool>,
    egui_ctx: Option<egui::Context>,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("reach-host-audio".into())
        .spawn(move || {
            if let Err(e) =
                host_audio_loop(conn, shared, epoch, sess_stop, master_stop, egui_ctx)
            {
                tracing::warn!("host audio stopped: {e:#}");
            }
        })
        .expect("spawn reach-host-audio")
}

fn host_audio_loop(
    conn: Connection,
    shared: SharedHandle,
    epoch: Instant,
    sess_stop: Arc<AtomicBool>,
    master_stop: Arc<AtomicBool>,
    egui_ctx: Option<egui::Context>,
) -> Result<()> {
    let mut loopback = WasapiLoopback::open()?;
    let mut encoder = AudioOpusEncoder::new(96_000)?;
    let mut pcm = Vec::with_capacity(4096);
    let mut dgram = Vec::with_capacity(512);
    let mut seq = 0u32;
    let mut pkts_1s = 0u64;
    let mut bytes_1s = 0u64;
    let mut peak = -120.0f32;
    let mut last_rep = Instant::now();

    tracing::info!("host WASAPI loopback -> Opus 5ms stream active");

    while !sess_stop.load(Ordering::Relaxed) && !master_stop.load(Ordering::Relaxed) {
        pcm.clear();
        let frames = loopback.read_available(&mut pcm)?;
        if frames > 0 {
            peak = peak.max(peak_dbfs(&pcm));
            encoder.push_and_encode(&pcm, |opus_pkt| {
                dgram.clear();
                AudioHeader {
                    seq,
                    capture_ts_us: epoch.elapsed().as_micros() as u64,
                }
                .encode(opus_pkt, &mut dgram);
                let _ = conn.send_datagram(Bytes::copy_from_slice(&dgram));
                seq = seq.wrapping_add(1);
                pkts_1s += 1;
                bytes_1s += dgram.len() as u64;
            })?;
        } else {
            std::thread::sleep(Duration::from_millis(2));
        }

        if last_rep.elapsed() >= Duration::from_secs(1) {
            let kbps = bytes_1s as f64 * 8.0 / 1e3 / last_rep.elapsed().as_secs_f64();
            let line = format!(
                "Opus 5ms 48kHz stereo | {pkts_1s} pkt/s | {kbps:.0} kbps | peak {peak:.1} dBFS"
            );
            reach_log::set_section("Live Host Audio", &line);
            if let Ok(mut g) = shared.lock() {
                g.host_audio_stats = line;
            }
            if let Some(c) = egui_ctx.as_ref() {
                c.request_repaint();
            }
            pkts_1s = 0;
            bytes_1s = 0;
            peak = -120.0;
            last_rep = Instant::now();
        }
    }
    Ok(())
}

/// 3-second local WASAPI playback -> loopback -> Opus 5 ms encode/decode self-test.
pub fn run_audio_diagnostic(dur: Duration) -> Result<String> {
    let player = WasapiPlayer::start(false)?;
    let mut loopback = WasapiLoopback::open()?;
    let mut encoder = AudioOpusEncoder::new(96_000)?;
    let mut decoder = AudioOpusDecoder::new()?;

    // Feed a quiet -26 dBFS chord for 400ms, then ultra-quiet keepalive so WASAPI doesn't sleep.
    let total_samples = (SAMPLE_RATE as f64 * dur.as_secs_f64()) as usize;
    let mut chunk = Vec::with_capacity(480 * CHANNELS);
    let mut pcm = Vec::with_capacity(4096);
    let mut decoded = Vec::with_capacity(2048);
    let mut h_enc = Histogram::<u64>::new_with_bounds(1, 1_000_000, 3)?;
    let mut h_dec = Histogram::<u64>::new_with_bounds(1, 1_000_000, 3)?;
    let mut packets = 0u64;
    let mut packet_bytes = 0u64;
    let mut seq = 0u32;
    let mut peak = -120.0f32;

    let start = Instant::now();
    let mut pushed = 0usize;
    while start.elapsed() < dur {
        while pushed < total_samples && start.elapsed().as_secs_f64() * SAMPLE_RATE as f64 + 1920.0 > pushed as f64 {
            chunk.clear();
            let amp = if pushed < (SAMPLE_RATE as usize * 4 / 10) { 0.05f32 } else { 0.002f32 };
            for i in 0..480 {
                let t = (pushed + i) as f32 / SAMPLE_RATE as f32;
                let s = ((2.0 * std::f32::consts::PI * 440.0 * t).sin()
                    + (2.0 * std::f32::consts::PI * 554.37 * t).sin())
                    * 0.5
                    * amp;
                chunk.push(s);
                chunk.push(s);
            }
            player.push_samples(&chunk);
            pushed += 480;
        }

        pcm.clear();
        if loopback.read_available(&mut pcm)? > 0 {
            let t0 = Instant::now();
            encoder.push_and_encode(&pcm, |pkt| {
                let _ = h_enc.record(t0.elapsed().as_micros().max(1) as u64);
                let t1 = Instant::now();
                decoded.clear();
                if decoder.decode_packet(seq, pkt, &mut decoded).is_ok() {
                    let _ = h_dec.record(t1.elapsed().as_micros().max(1) as u64);
                    peak = peak.max(peak_dbfs(&decoded));
                }
                seq = seq.wrapping_add(1);
                packets += 1;
                packet_bytes += pkt.len() as u64;
            })?;
        } else {
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    let avg_bytes = if packets > 0 { packet_bytes as f64 / packets as f64 } else { 0.0 };
    let line = format!(
        "WASAPI Loopback -> Opus 5ms -> Decode ({:.1}s): {packets} pkts ({:.1} pkt/s), avg {avg_bytes:.0} B/pkt | enc p50 {:.2}ms | dec p50 {:.2}ms | peak {peak:.1} dBFS",
        dur.as_secs_f64(),
        packets as f64 / dur.as_secs_f64().max(0.1),
        h_enc.value_at_quantile(0.5) as f64 / 1e3,
        h_dec.value_at_quantile(0.5) as f64 / 1e3,
    );
    reach_log::set_section("Windows Audio & Opus Diagnostic", &line);
    Ok(line)
}
