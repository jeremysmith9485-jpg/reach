//! Linux PipeWire low-latency audio output via runtime-loaded `libpipewire-0.3.so.0`.

use std::cell::UnsafeCell;
use std::ffi::{c_char, c_void, CStr};
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use reach_media::audio::{
    AudioJitterBuffer, AudioOpusDecoder, MicOpusEncoder, CHANNELS, FRAME_SAMPLES,
    MIC_BITRATE_BPS, MIC_CHANNELS, MIC_FRAME_SAMPLES, MIC_SAMPLE_RATE, SAMPLE_RATE,
};
use reach_proto::datagram::MicAudioHeader;

#[repr(C)]
struct ReachPwStream {
    _private: [u8; 0],
}

type PwAudioCb = unsafe extern "C" fn(user_data: *mut c_void, out: *mut f32, frames: u32);
type PwCaptureCb = unsafe extern "C" fn(user_data: *mut c_void, input: *const f32, frames: u32);

unsafe extern "C" {
    fn reach_pw_probe(out_buf: *mut c_char, out_len: usize) -> i32;
    fn reach_pw_stream_open(
        sample_rate: u32,
        channels: u32,
        quantum_frames: u32,
        cb: PwAudioCb,
        user_data: *mut c_void,
        err_buf: *mut c_char,
        err_len: usize,
    ) -> *mut ReachPwStream;
    fn reach_pw_capture_open(
        sample_rate: u32,
        channels: u32,
        quantum_frames: u32,
        cb: PwCaptureCb,
        user_data: *mut c_void,
        err_buf: *mut c_char,
        err_len: usize,
    ) -> *mut ReachPwStream;
    fn reach_pw_stream_close(s: *mut ReachPwStream);
}

pub fn probe_pipewire() -> String {
    let mut buf = [0i8; 256];
    let rc = unsafe { reach_pw_probe(buf.as_mut_ptr().cast::<c_char>(), buf.len()) };
    let msg = unsafe { CStr::from_ptr(buf.as_ptr().cast::<c_char>()) }
        .to_string_lossy()
        .into_owned();

    let remote_name = std::env::var("PIPEWIRE_REMOTE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "pipewire-0".into());
    let sock_status = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) => {
            let p = PathBuf::from(dir).join(&remote_name);
            if p.exists() {
                format!("socket={}", p.display())
            } else {
                format!("socket_missing={} (normal headless)", p.display())
            }
        }
        None => "XDG_RUNTIME_DIR unset (headless)".into(),
    };

    if rc == 0 {
        format!("PipeWire runtime: libpipewire {msg} | {sock_status} | target=48kHz/2ch/5ms")
    } else {
        format!("PipeWire runtime unavailable: {msg} | {sock_status}")
    }
}

unsafe extern "C" fn pw_audio_cb(user_data: *mut c_void, out: *mut f32, frames: u32) {
    if user_data.is_null()
        || out.is_null()
        || frames == 0
        || (out as usize) % std::mem::align_of::<f32>() != 0
    {
        return;
    }
    unsafe {
        let jb = &*(user_data as *const AudioJitterBuffer);
        let len = (frames as usize).saturating_mul(CHANNELS);
        let slice = std::slice::from_raw_parts_mut(out, len);
        jb.pull_into(slice);
    }
}

pub struct PipeWireAudioStats {
    pub active: bool,
    pub muted: bool,
    pub label: String,
    pub buffer_ms: f64,
    pub target_ms: f64,
    pub underruns: u64,
}

pub struct PipeWireAudioOutput {
    enabled: bool,
    decoder: Option<AudioOpusDecoder>,
    pcm_scratch: Vec<f32>,
    ring: Arc<AudioJitterBuffer>,
    ring_ptr: Option<*const AudioJitterBuffer>,
    stream: Option<NonNull<ReachPwStream>>,
    mode_label: String,
}

// SAFETY: Owned exclusively on the Linux client RX path; Drop stops the PipeWire thread loop
// before freeing the stream or reclaiming `ring_ptr`.
unsafe impl Send for PipeWireAudioOutput {}

impl PipeWireAudioOutput {
    pub fn open(enabled: bool, muted: Arc<AtomicBool>) -> Self {
        let ring = Arc::new(AudioJitterBuffer::new(muted));
        if !enabled {
            return Self {
                enabled: false,
                decoder: None,
                pcm_scratch: Vec::new(),
                ring,
                ring_ptr: None,
                stream: None,
                mode_label: "Off".into(),
            };
        }

        let decoder = match AudioOpusDecoder::new() {
            Ok(d) => Some(d),
            Err(e) => {
                tracing::warn!("Linux Opus decoder init failed: {e:#}");
                None
            }
        };

        let mut err = [0i8; 256];
        let ring_ptr = Arc::into_raw(Arc::clone(&ring));
        let raw_stream = unsafe {
            reach_pw_stream_open(
                SAMPLE_RATE,
                CHANNELS as u32,
                FRAME_SAMPLES as u32,
                pw_audio_cb,
                ring_ptr as *mut c_void,
                err.as_mut_ptr().cast::<c_char>(),
                err.len(),
            )
        };

        if let Some(stream) = NonNull::new(raw_stream) {
            tracing::info!("Linux PipeWire low-latency 48kHz/2ch (5ms quantum) audio output active");
            Self {
                enabled: true,
                decoder,
                pcm_scratch: Vec::with_capacity(FRAME_SAMPLES * CHANNELS * 4),
                ring,
                ring_ptr: Some(ring_ptr),
                stream: Some(stream),
                mode_label: "PipeWire 48kHz".into(),
            }
        } else {
            // Stream never started, so callback was never armed: reclaim raw Arc safely now.
            unsafe { drop(Arc::from_raw(ring_ptr)) };
            let err_str = unsafe { CStr::from_ptr(err.as_ptr().cast::<c_char>()) }
                .to_string_lossy()
                .into_owned();
            tracing::warn!("PipeWire audio open failed: {err_str}");
            Self {
                enabled: true,
                decoder,
                pcm_scratch: Vec::new(),
                ring,
                ring_ptr: None,
                stream: None,
                mode_label: format!("PipeWire err ({err_str})"),
            }
        }
    }

    pub fn push_opus(&mut self, seq: u32, opus_bytes: &[u8]) {
        if !self.enabled {
            return;
        }
        let Some(dec) = self.decoder.as_mut() else {
            return;
        };
        self.pcm_scratch.clear();
        if dec.decode_packet(seq, opus_bytes, &mut self.pcm_scratch).is_ok()
            && !self.pcm_scratch.is_empty()
        {
            self.ring.push_samples(&self.pcm_scratch);
        }
    }

    pub fn stats(&self) -> PipeWireAudioStats {
        let active = self.enabled && self.stream.is_some();
        let buf_ms = self.ring.buffered_ms();
        let tgt_ms = self.ring.target_ms();
        let xruns = self.ring.underruns();
        let muted = self.ring.is_muted();

        let label = if !self.enabled {
            "Off".into()
        } else if !active {
            self.mode_label.clone()
        } else if muted {
            format!("PipeWire 48kHz [MUTED] | buf={buf_ms:.1}ms tgt={tgt_ms:.0}ms xrun={xruns}")
        } else {
            format!("PipeWire 48kHz | buf={buf_ms:.1}ms tgt={tgt_ms:.0}ms xrun={xruns}")
        };

        PipeWireAudioStats {
            active,
            muted,
            label,
            buffer_ms: buf_ms,
            target_ms: tgt_ms,
            underruns: xruns,
        }
    }

    pub fn summary_label(&self) -> String {
        self.stats().label
    }
}

impl Drop for PipeWireAudioOutput {
    fn drop(&mut self) {
        if let Some(stream) = self.stream.take() {
            unsafe {
                // Blocks until pw_thread_loop_stop finishes, so pw_audio_cb can never fire after.
                reach_pw_stream_close(stream.as_ptr());
            }
        }
        if let Some(ptr) = self.ring_ptr.take() {
            unsafe {
                drop(Arc::from_raw(ptr));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipewire_probe_and_open_do_not_crash() {
        let probe = probe_pipewire();
        assert!(!probe.is_empty());

        let muted = Arc::new(AtomicBool::new(false));
        let mut out = PipeWireAudioOutput::open(true, muted);
        let _ = out.summary_label();
        out.push_opus(0, &[]);
        drop(out);
    }
}

const MIC_RING_CAP: usize = 8_192;
const MIC_RING_MASK: usize = MIC_RING_CAP - 1;

struct MicPcmRing {
    buf: Box<[UnsafeCell<f32>; MIC_RING_CAP]>,
    read_pos: AtomicUsize,
    write_pos: AtomicUsize,
}

unsafe impl Send for MicPcmRing {}
unsafe impl Sync for MicPcmRing {}

impl MicPcmRing {
    fn new() -> Self {
        let mut v = Vec::with_capacity(MIC_RING_CAP);
        for _ in 0..MIC_RING_CAP {
            v.push(UnsafeCell::new(0.0f32));
        }
        let boxed = v.into_boxed_slice();
        let buf: Box<[UnsafeCell<f32>; MIC_RING_CAP]> = unsafe {
            Box::from_raw(Box::into_raw(boxed) as *mut [UnsafeCell<f32>; MIC_RING_CAP])
        };
        Self {
            buf,
            read_pos: AtomicUsize::new(0),
            write_pos: AtomicUsize::new(0),
        }
    }

    fn push(&self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let mut w = self.write_pos.load(Ordering::Relaxed);
        let r = self.read_pos.load(Ordering::Acquire);
        let used = w.wrapping_sub(r);
        let free = MIC_RING_CAP.saturating_sub(used + 1);
        let count = samples.len().min(free);
        for &s in &samples[..count] {
            unsafe {
                *self.buf[w & MIC_RING_MASK].get() = s;
            }
            w = w.wrapping_add(1);
        }
        self.write_pos.store(w, Ordering::Release);
    }

    fn drain_into(&self, out: &mut Vec<f32>) {
        out.clear();
        let w = self.write_pos.load(Ordering::Acquire);
        let mut r = self.read_pos.load(Ordering::Relaxed);
        let avail = w.wrapping_sub(r);
        if avail == 0 {
            return;
        }
        out.reserve(avail);
        for _ in 0..avail {
            let s = unsafe { *self.buf[r & MIC_RING_MASK].get() };
            out.push(s);
            r = r.wrapping_add(1);
        }
        self.read_pos.store(r, Ordering::Release);
    }

    fn clear(&self) {
        let w = self.write_pos.load(Ordering::Acquire);
        self.read_pos.store(w, Ordering::Release);
    }
}

unsafe extern "C" fn pw_capture_cb(user_data: *mut c_void, input: *const f32, frames: u32) {
    if user_data.is_null()
        || input.is_null()
        || frames == 0
        || (input as usize) % std::mem::align_of::<f32>() != 0
    {
        return;
    }
    unsafe {
        let ring = &*(user_data as *const MicPcmRing);
        let slice = std::slice::from_raw_parts(input, frames as usize);
        ring.push(slice);
    }
}

struct ActiveCaptureStream {
    stream: NonNull<ReachPwStream>,
    ring_ptr: *const MicPcmRing,
}

impl ActiveCaptureStream {
    fn open(ring: &Arc<MicPcmRing>) -> Result<Self, String> {
        let mut err = [0i8; 256];
        let ring_ptr = Arc::into_raw(Arc::clone(ring));
        let raw = unsafe {
            reach_pw_capture_open(
                MIC_SAMPLE_RATE,
                MIC_CHANNELS as u32,
                MIC_FRAME_SAMPLES as u32,
                pw_capture_cb,
                ring_ptr as *mut c_void,
                err.as_mut_ptr().cast::<c_char>(),
                err.len(),
            )
        };
        if let Some(stream) = NonNull::new(raw) {
            Ok(Self { stream, ring_ptr })
        } else {
            unsafe { drop(Arc::from_raw(ring_ptr)) };
            let msg = unsafe { CStr::from_ptr(err.as_ptr().cast::<c_char>()) }
                .to_string_lossy()
                .into_owned();
            Err(msg)
        }
    }
}

impl Drop for ActiveCaptureStream {
    fn drop(&mut self) {
        unsafe {
            reach_pw_stream_close(self.stream.as_ptr());
            drop(Arc::from_raw(self.ring_ptr));
        }
    }
}

/// On-demand Linux PipeWire 48 kHz mono microphone -> 5 ms Opus QUIC sender.
pub struct PipeWireMicInput {
    status: Arc<Mutex<String>>,
    thread: Option<std::thread::JoinHandle<()>>,
    local_stop: Arc<AtomicBool>,
}

impl PipeWireMicInput {
    pub fn start(
        conn: iroh::endpoint::Connection,
        epoch: Instant,
        enabled: Arc<AtomicBool>,
        session_stop: Arc<AtomicBool>,
    ) -> Self {
        let local_stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new("Mic: OFF".to_string()));
        let status_bg = Arc::clone(&status);
        let stop_bg = Arc::clone(&local_stop);

        let thread = std::thread::Builder::new()
            .name("reach-linux-mic-tx".into())
            .spawn(move || {
                let ring = Arc::new(MicPcmRing::new());
                let mut stream: Option<ActiveCaptureStream> = None;
                let mut encoder = match MicOpusEncoder::new(MIC_BITRATE_BPS) {
                    Ok(e) => e,
                    Err(e) => {
                        *status_bg.lock().unwrap() = format!("Mic err: {e}");
                        return;
                    }
                };
                let mut pcm = Vec::with_capacity(MIC_FRAME_SAMPLES * 8);
                let mut dgram = Vec::with_capacity(256);
                let mut seq = 0u32;

                while !stop_bg.load(Ordering::Relaxed) && !session_stop.load(Ordering::Relaxed) {
                    let want = enabled.load(Ordering::Acquire);
                    if want && stream.is_none() {
                        ring.clear();
                        match ActiveCaptureStream::open(&ring) {
                            Ok(s) => {
                                tracing::info!("Linux PipeWire 48kHz mono mic capture started");
                                *status_bg.lock().unwrap() = "Mic: ON (PipeWire 48kHz)".into();
                                stream = Some(s);
                            }
                            Err(e) => {
                                tracing::warn!("PipeWire mic open failed: {e}");
                                *status_bg.lock().unwrap() = format!("Mic err ({e})");
                                std::thread::sleep(Duration::from_millis(250));
                                continue;
                            }
                        }
                    } else if !want && stream.is_some() {
                        drop(stream.take());
                        ring.clear();
                        *status_bg.lock().unwrap() = "Mic: OFF".into();
                        tracing::info!("Linux PipeWire mic capture stopped");
                    }

                    if stream.is_some() {
                        ring.drain_into(&mut pcm);
                        if !pcm.is_empty() {
                            let _ = encoder.push_and_encode(&pcm, |opus_pkt| {
                                dgram.clear();
                                MicAudioHeader {
                                    seq,
                                    capture_ts_us: epoch.elapsed().as_micros() as u64,
                                }
                                .encode(opus_pkt, &mut dgram);
                                let _ = conn.send_datagram(Bytes::copy_from_slice(&dgram));
                                seq = seq.wrapping_add(1);
                            });
                        } else {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                    } else {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
                drop(stream);
            })
            .ok();

        Self {
            status,
            thread,
            local_stop,
        }
    }

    pub fn status_label(&self) -> String {
        self.status
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "Mic: OFF".into())
    }
}

impl Drop for PipeWireMicInput {
    fn drop(&mut self) {
        self.local_stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
