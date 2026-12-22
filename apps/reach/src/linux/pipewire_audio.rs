//! Linux PipeWire low-latency audio output via runtime-loaded `libpipewire-0.3.so.0`.

use std::cell::UnsafeCell;
use std::ffi::{c_char, c_void, CStr};
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use reach_media::audio::{
    decay_meter_permille, peak_dbfs, smooth_meter_permille, AudioJitterBuffer, AudioOpusDecoder,
    AudioOpusEncoder, MicOpusEncoder, CHANNELS, FRAME_SAMPLES, MIC_BITRATE_BPS, MIC_CHANNELS,
    MIC_FRAME_SAMPLES, MIC_SAMPLE_RATE, SAMPLE_RATE,
};
use reach_proto::datagram::{AudioHeader, MicAudioHeader};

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
    fn reach_pw_monitor_open(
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
    fn pactl_parsers_extract_module_and_sink_input_ids() {
        assert_eq!(parse_pactl_module_id("42\n"), Some(42));
        assert_eq!(parse_pactl_module_id("  128 \r\n"), Some(128));
        assert_eq!(parse_pactl_module_id("Failure: No such entity"), None);

        let inputs = "17\t0\t12\tPipeWire\tfloat32le 2ch 48000Hz\n\n23\t1\t15\tPipeWire\ts16le\nbad line\n";
        assert_eq!(parse_pactl_sink_input_ids(inputs), vec!["17", "23"]);
    }

    #[test]
    fn linux_audio_restore_state_roundtrip() {
        let dir = std::env::temp_dir().join(format!("reach-linux-audio-restore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("audio_restore.json");

        assert_eq!(LinuxAudioRestoreState::load(&path), None);
        let st = LinuxAudioRestoreState {
            prev_default_sink: "alsa_output.pci-0000_00_1f.3.analog-stereo".into(),
            module_id: Some(77),
        };
        st.save(&path);
        assert_eq!(LinuxAudioRestoreState::load(&path), Some(st));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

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

    #[test]
    fn stereo_monitor_ring_and_opus_roundtrip() {
        let ring = CapturePcmRing::<16_384>::new();
        let mut pcm = Vec::with_capacity(FRAME_SAMPLES * CHANNELS);
        for i in 0..FRAME_SAMPLES {
            let s = ((i as f32) * 0.05).sin() * 0.2;
            pcm.push(s);
            pcm.push(-s);
        }
        ring.push(&pcm);

        let mut drained = Vec::new();
        ring.drain_into(&mut drained);
        assert_eq!(drained.len(), FRAME_SAMPLES * CHANNELS);

        let mut enc = AudioOpusEncoder::new(96_000).expect("AudioOpusEncoder::new");
        let mut dec = AudioOpusDecoder::new().expect("AudioOpusDecoder::new");
        let mut wire = Vec::new();
        let mut decoded = Vec::new();

        let n_pkts = enc
            .push_and_encode(&drained, |opus| {
                wire.clear();
                AudioHeader {
                    seq: 0,
                    capture_ts_us: 1234,
                }
                .encode(opus, &mut wire);
            })
            .expect("push_and_encode");
        assert_eq!(n_pkts, 1);

        let (hdr, payload) = AudioHeader::decode(&wire).expect("AudioHeader::decode");
        assert_eq!(hdr.seq, 0);
        let frames = dec
            .decode_packet(hdr.seq, payload, &mut decoded)
            .expect("decode_packet");
        assert_eq!(frames, FRAME_SAMPLES);
        assert_eq!(decoded.len(), FRAME_SAMPLES * CHANNELS);
    }
}

type MicPcmRing = CapturePcmRing<8_192>;
type StereoPcmRing = CapturePcmRing<16_384>;

struct CapturePcmRing<const CAP: usize> {
    buf: Box<[UnsafeCell<f32>; CAP]>,
    read_pos: AtomicUsize,
    write_pos: AtomicUsize,
}

unsafe impl<const CAP: usize> Send for CapturePcmRing<CAP> {}
unsafe impl<const CAP: usize> Sync for CapturePcmRing<CAP> {}

impl<const CAP: usize> CapturePcmRing<CAP> {
    fn new() -> Self {
        let mut v = Vec::with_capacity(CAP);
        for _ in 0..CAP {
            v.push(UnsafeCell::new(0.0f32));
        }
        let boxed = v.into_boxed_slice();
        let buf: Box<[UnsafeCell<f32>; CAP]> =
            unsafe { Box::from_raw(Box::into_raw(boxed) as *mut [UnsafeCell<f32>; CAP]) };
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
        let mask = CAP - 1;
        let mut w = self.write_pos.load(Ordering::Relaxed);
        let r = self.read_pos.load(Ordering::Acquire);
        let used = w.wrapping_sub(r);
        let free = CAP.saturating_sub(used + 1);
        let count = samples.len().min(free);
        for &s in &samples[..count] {
            unsafe {
                *self.buf[w & mask].get() = s;
            }
            w = w.wrapping_add(1);
        }
        self.write_pos.store(w, Ordering::Release);
    }

    fn drain_into(&self, out: &mut Vec<f32>) {
        out.clear();
        let mask = CAP - 1;
        let w = self.write_pos.load(Ordering::Acquire);
        let mut r = self.read_pos.load(Ordering::Relaxed);
        let avail = w.wrapping_sub(r);
        if avail == 0 {
            return;
        }
        out.reserve(avail);
        for _ in 0..avail {
            let s = unsafe { *self.buf[r & mask].get() };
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

unsafe extern "C" fn pw_monitor_cb(user_data: *mut c_void, input: *const f32, frames: u32) {
    if user_data.is_null()
        || input.is_null()
        || frames == 0
        || (input as usize) % std::mem::align_of::<f32>() != 0
    {
        return;
    }
    unsafe {
        let ring = &*(user_data as *const StereoPcmRing);
        let slice = std::slice::from_raw_parts(input, (frames as usize) * CHANNELS);
        ring.push(slice);
    }
}

struct ActiveMonitorStream {
    stream: NonNull<ReachPwStream>,
    ring_ptr: *const StereoPcmRing,
}

impl ActiveMonitorStream {
    fn open(ring: &Arc<StereoPcmRing>) -> Result<Self, String> {
        let mut err = [0i8; 256];
        let ring_ptr = Arc::into_raw(Arc::clone(ring));
        let raw = unsafe {
            reach_pw_monitor_open(
                SAMPLE_RATE,
                CHANNELS as u32,
                FRAME_SAMPLES as u32,
                pw_monitor_cb,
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

impl Drop for ActiveMonitorStream {
    fn drop(&mut self) {
        unsafe {
            reach_pw_stream_close(self.stream.as_ptr());
            drop(Arc::from_raw(self.ring_ptr));
        }
    }
}

const REACH_SILENT_SINK_NAME: &str = "reach_silent_sink";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LinuxAudioRestoreState {
    pub prev_default_sink: String,
    pub module_id: Option<u32>,
}

impl LinuxAudioRestoreState {
    pub fn save(&self, path: &std::path::Path) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let Ok(bytes) = serde_json::to_vec_pretty(self) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &bytes).is_ok() {
            if std::fs::rename(&tmp, path).is_ok() {
                return;
            }
            let _ = std::fs::remove_file(&tmp);
        }
        let _ = std::fs::write(path, bytes);
    }

    pub fn load(path: &std::path::Path) -> Option<Self> {
        let raw = std::fs::read(path).ok()?;
        serde_json::from_slice(&raw).ok()
    }
}

pub fn parse_pactl_module_id(stdout: &str) -> Option<u32> {
    stdout.trim().parse::<u32>().ok()
}

pub fn parse_pactl_sink_input_ids(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter_map(|line| {
            let first = line.split_whitespace().next()?;
            first.parse::<u64>().ok()?;
            Some(first.to_string())
        })
        .collect()
}

fn run_pactl(args: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new("pactl")
        .args(args)
        .output()
        .map_err(|e| format!("spawn pactl failed: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("pactl {args:?} failed: {}", stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// RAII guard that routes Linux PipeWire audio to a temporary null sink while streaming so the
/// host desk speakers stay quiet, then restores the previous default sink and unloads the module.
pub struct LinuxAudioMuteGuard {
    restore_path: PathBuf,
    state: LinuxAudioRestoreState,
}

impl LinuxAudioMuteGuard {
    pub fn enter(restore_path: PathBuf) -> Option<Self> {
        let prev_default_sink = match run_pactl(&["get-default-sink"]) {
            Ok(s) => s.trim().to_string(),
            Err(e) => {
                tracing::warn!("could not query default PipeWire sink (speakers stay unmuted): {e}");
                return None;
            }
        };
        if prev_default_sink.is_empty() || prev_default_sink == REACH_SILENT_SINK_NAME {
            tracing::info!("Linux default sink is already '{prev_default_sink}'; skipping mute switch");
            return None;
        }
        let sink_arg = format!("sink_name={REACH_SILENT_SINK_NAME}");
        let mod_stdout = match run_pactl(&[
            "load-module",
            "module-null-sink",
            &sink_arg,
            "sink_properties=device.description=Reach-Silent-Audio",
        ]) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("could not create silent PipeWire null sink: {e}");
                return None;
            }
        };
        let module_id = parse_pactl_module_id(&mod_stdout);
        let state = LinuxAudioRestoreState {
            prev_default_sink: prev_default_sink.clone(),
            module_id,
        };
        state.save(&restore_path);
        if let Err(e) = run_pactl(&["set-default-sink", REACH_SILENT_SINK_NAME]) {
            tracing::warn!("could not switch default sink to silent null sink: {e}");
            if let Some(mid) = module_id {
                let _ = run_pactl(&["unload-module", &mid.to_string()]);
            }
            let _ = std::fs::remove_file(&restore_path);
            return None;
        }
        if let Ok(inputs) = run_pactl(&["list", "short", "sink-inputs"]) {
            for id in parse_pactl_sink_input_ids(&inputs) {
                let _ = run_pactl(&["move-sink-input", &id, REACH_SILENT_SINK_NAME]);
            }
        }
        std::thread::sleep(Duration::from_millis(60));
        tracing::info!("Linux host speakers muted -> routed audio to silent null sink (prev={prev_default_sink})");
        Some(Self { restore_path, state })
    }
}

impl Drop for LinuxAudioMuteGuard {
    fn drop(&mut self) {
        let _ = run_pactl(&["set-default-sink", &self.state.prev_default_sink]);
        if let Ok(inputs) = run_pactl(&["list", "short", "sink-inputs"]) {
            for id in parse_pactl_sink_input_ids(&inputs) {
                let _ = run_pactl(&["move-sink-input", &id, &self.state.prev_default_sink]);
            }
        }
        if let Some(mid) = self.state.module_id {
            let _ = run_pactl(&["unload-module", &mid.to_string()]);
        }
        let _ = std::fs::remove_file(&self.restore_path);
        tracing::info!("restored Linux default audio sink to '{}'", self.state.prev_default_sink);
    }
}

pub fn restore_pending_linux_audio_if_needed() {
    let path = crate::identity::audio_restore_path(false);
    if !path.exists() {
        return;
    }
    if let Some(state) = LinuxAudioRestoreState::load(&path) {
        let _ = run_pactl(&["set-default-sink", &state.prev_default_sink]);
        if let Some(mid) = state.module_id {
            let _ = run_pactl(&["unload-module", &mid.to_string()]);
        }
        tracing::info!(
            "recovered Linux default audio sink '{}' from interrupted session",
            state.prev_default_sink
        );
    }
    let _ = std::fs::remove_file(&path);
}

pub fn lock_linux_session() -> anyhow::Result<()> {
    let status = std::process::Command::new("loginctl")
        .arg("lock-session")
        .status()?;
    if !status.success() {
        anyhow::bail!("loginctl lock-session exited with {status}");
    }
    Ok(())
}

/// Spawn a Linux host PipeWire sink-monitor -> 5 ms stereo Opus QUIC audio sender.
/// Degrades cleanly (updates `host_audio_stats` and exits) when PipeWire is unavailable.
pub fn spawn_host_monitor_audio_thread(
    conn: iroh::endpoint::Connection,
    shared: crate::state::SharedHandle,
    epoch: Instant,
    sess_stop: Arc<AtomicBool>,
    master_stop: Arc<AtomicBool>,
    egui_ctx: Option<eframe::egui::Context>,
    host_speakers_muted: bool,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("reach-linux-host-audio".into())
        .spawn(move || {
            let ring = Arc::new(StereoPcmRing::new());
            let _stream = match ActiveMonitorStream::open(&ring) {
                Ok(s) => s,
                Err(e) => {
                    let msg = format!("PipeWire monitor unavailable ({e})");
                    tracing::warn!("{msg}");
                    reach_log::set_section("Live Linux Host Audio", &msg);
                    if let Ok(mut g) = shared.lock() {
                        g.host_audio_stats = msg;
                    }
                    if let Some(c) = egui_ctx.as_ref() {
                        c.request_repaint();
                    }
                    return;
                }
            };
            let mut encoder = match AudioOpusEncoder::new(96_000) {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!("AudioOpusEncoder init failed: {e:#}");
                    return;
                }
            };

            let mut pcm = Vec::with_capacity(FRAME_SAMPLES * CHANNELS * 8);
            let mut dgram = Vec::with_capacity(512);
            let mut seq = 0u32;
            let mut pkts_1s = 0u64;
            let mut bytes_1s = 0u64;
            let mut peak = -120.0f32;
            let mut last_rep = Instant::now();

            tracing::info!("Linux PipeWire monitor loopback -> Opus 5ms 48kHz stereo active");

            while !sess_stop.load(Ordering::Relaxed) && !master_stop.load(Ordering::Relaxed) {
                ring.drain_into(&mut pcm);
                if !pcm.is_empty() {
                    peak = peak.max(peak_dbfs(&pcm));
                    let _ = encoder.push_and_encode(&pcm, |opus_pkt| {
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
                    });
                } else {
                    std::thread::sleep(Duration::from_millis(2));
                }

                if last_rep.elapsed() >= Duration::from_secs(1) {
                    let kbps = bytes_1s as f64 * 8.0 / 1e3 / last_rep.elapsed().as_secs_f64();
                    let line = if host_speakers_muted {
                        format!(
                            "PipeWire Opus 5ms 48kHz stereo | {pkts_1s} pkt/s | {kbps:.0} kbps | peak {peak:.1} dBFS | Host Speakers Muted"
                        )
                    } else {
                        format!(
                            "PipeWire Opus 5ms 48kHz stereo | {pkts_1s} pkt/s | {kbps:.0} kbps | peak {peak:.1} dBFS"
                        )
                    };
                    reach_log::set_section("Live Linux Host Audio", &line);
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
        })
        .expect("spawn reach-linux-host-audio")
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
        capture_armed: Arc<AtomicBool>,
        transmitting: Arc<AtomicBool>,
        level_permille: Arc<AtomicU32>,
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
                    let want = capture_armed.load(Ordering::Acquire);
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
                                level_permille.store(0, Ordering::Relaxed);
                                std::thread::sleep(Duration::from_millis(250));
                                continue;
                            }
                        }
                    } else if !want && stream.is_some() {
                        drop(stream.take());
                        ring.clear();
                        level_permille.store(0, Ordering::Relaxed);
                        *status_bg.lock().unwrap() = "Mic: OFF".into();
                        tracing::info!("Linux PipeWire mic capture stopped");
                    }

                    if stream.is_some() {
                        ring.drain_into(&mut pcm);
                        if !pcm.is_empty() {
                            let prev_lvl = level_permille.load(Ordering::Relaxed);
                            level_permille.store(
                                smooth_meter_permille(prev_lvl, &pcm),
                                Ordering::Relaxed,
                            );
                            if transmitting.load(Ordering::Acquire) {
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
                            }
                        } else {
                            let prev_lvl = level_permille.load(Ordering::Relaxed);
                            if prev_lvl > 0 {
                                level_permille
                                    .store(decay_meter_permille(prev_lvl), Ordering::Relaxed);
                            }
                            std::thread::sleep(Duration::from_millis(2));
                        }
                    } else {
                        level_permille.store(0, Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
                level_permille.store(0, Ordering::Relaxed);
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
