//! Low-latency Opus 5 ms audio decoder + wait-free SPSC jitter ring + Android NDK AAudio output.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use opus_pure::{OpusDecoder, MAX_PACKET_SAMPLES};

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// 5 ms per channel at 48 kHz (`240 * 2 = 480` interleaved stereo samples).
pub const FRAME_SAMPLES: usize = 240;
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub const INTERLEAVED_FRAME: usize = FRAME_SAMPLES * CHANNELS;

/// Ring capacity in `f32` samples (power of two: 16384 samples = ~170.6 ms stereo).
const RING_CAP: usize = 16_384;
const RING_MASK: usize = RING_CAP - 1;
/// Prime audio output for 10 ms (2 x 5 ms Opus packets = 960 stereo f32 samples).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const PRIME_SAMPLES: usize = INTERLEAVED_FRAME * 2;
/// Cap queue latency at 30 ms (6 x 5 ms = 2880 stereo f32 samples); trim excess down to 10 ms.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const MAX_QUEUED_SAMPLES: usize = INTERLEAVED_FRAME * 6;

/// Wait-free single-producer single-consumer float jitter ring shared with AAudio's RT thread.
pub struct AudioRing {
    buf: Box<[std::cell::UnsafeCell<f32>; RING_CAP]>,
    read_pos: AtomicUsize,
    write_pos: AtomicUsize,
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    primed: AtomicBool,
    muted: Arc<AtomicBool>,
    underruns: AtomicU64,
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    needs_restart: AtomicBool,
}

// SAFETY: `read_pos` is only mutated by the single AAudio callback thread (`pull_into`),
// `write_pos` is only mutated by the single session RX thread (`push_samples`), and every cell in
// `buf` is strictly disjointly owned between `read_pos` and `write_pos` via Acquire/Release ordering.
unsafe impl Send for AudioRing {}
unsafe impl Sync for AudioRing {}

impl AudioRing {
    pub fn new(muted: Arc<AtomicBool>) -> Self {
        let mut v = Vec::with_capacity(RING_CAP);
        for _ in 0..RING_CAP {
            v.push(std::cell::UnsafeCell::new(0.0f32));
        }
        let boxed_slice = v.into_boxed_slice();
        // SAFETY: `v` has exact length `RING_CAP`.
        let buf: Box<[std::cell::UnsafeCell<f32>; RING_CAP]> = unsafe {
            Box::from_raw(Box::into_raw(boxed_slice) as *mut [std::cell::UnsafeCell<f32>; RING_CAP])
        };
        Self {
            buf,
            read_pos: AtomicUsize::new(0),
            write_pos: AtomicUsize::new(0),
            primed: AtomicBool::new(false),
            muted,
            underruns: AtomicU64::new(0),
            needs_restart: AtomicBool::new(false),
        }
    }

    /// Push interleaved stereo `f32` samples from the network/Opus decoder thread.
    pub fn push_samples(&self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let mut w = self.write_pos.load(Ordering::Relaxed);
        let r = self.read_pos.load(Ordering::Acquire);
        let used = w.wrapping_sub(r);
        let free = RING_CAP.saturating_sub(used + 1);
        let count = samples.len().min(free);
        for &s in &samples[..count] {
            // SAFETY: Single producer owns `[w .. w + count)`.
            unsafe {
                *self.buf[w & RING_MASK].get() = s;
            }
            w = w.wrapping_add(1);
        }
        self.write_pos.store(w, Ordering::Release);
    }

    /// Pull interleaved stereo `f32` samples inside AAudio's real-time audio callback (lock-free).
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn pull_into(&self, out: &mut [f32]) {
        let w = self.write_pos.load(Ordering::Acquire);
        let mut r = self.read_pos.load(Ordering::Relaxed);
        let mut avail = w.wrapping_sub(r);

        if !self.primed.load(Ordering::Relaxed) {
            if avail < PRIME_SAMPLES {
                out.fill(0.0);
                return;
            }
            self.primed.store(true, Ordering::Relaxed);
        }

        // Trim oldest audio if network jitter builds > 30 ms of backlog.
        if avail > MAX_QUEUED_SAMPLES {
            let mut drop_n = avail - PRIME_SAMPLES;
            // Keep stereo L/R alignment on even sample boundary.
            drop_n &= !1;
            r = r.wrapping_add(drop_n);
            avail = w.wrapping_sub(r);
        }

        let is_muted = self.muted.load(Ordering::Relaxed);
        let take = avail.min(out.len());
        if is_muted {
            out.fill(0.0);
        } else {
            for (dst, idx) in out[..take].iter_mut().zip(0..take) {
                // SAFETY: Single consumer owns `[r .. r + take)`.
                *dst = unsafe { *self.buf[r.wrapping_add(idx) & RING_MASK].get() };
            }
            if take < out.len() {
                out[take..].fill(0.0);
                self.underruns.fetch_add(1, Ordering::Relaxed);
                self.primed.store(false, Ordering::Relaxed);
            }
        }
        self.read_pos.store(r.wrapping_add(take), Ordering::Release);
    }

    pub fn buffered_ms(&self) -> f64 {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Acquire);
        let samples = w.wrapping_sub(r);
        let frames = samples as f64 / CHANNELS as f64;
        frames * 1000.0 / SAMPLE_RATE as f64
    }

    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }
}

pub struct OpusAudioDecoder {
    dec: OpusDecoder,
    last_seq: Option<u32>,
    scratch: Vec<f32>,
}

impl OpusAudioDecoder {
    pub fn new() -> Result<Self, String> {
        let dec = OpusDecoder::new(SAMPLE_RATE as i32, CHANNELS)
            .map_err(|e| format!("OpusDecoder::new: {e:?}"))?;
        Ok(Self {
            dec,
            last_seq: None,
            scratch: vec![0.0f32; MAX_PACKET_SAMPLES * CHANNELS],
        })
    }

    pub fn decode_into_ring(&mut self, seq: u32, opus_bytes: &[u8], ring: &AudioRing) -> usize {
        if let Some(prev) = self.last_seq {
            let delta = seq.wrapping_sub(prev);
            if delta == 0 || delta > u32::MAX / 2 {
                return 0;
            }
            if delta == 2 {
                if let Ok(plc_frames) = self.dec.decode(&[], FRAME_SAMPLES, &mut self.scratch) {
                    ring.push_samples(&self.scratch[..plc_frames * CHANNELS]);
                }
            }
        }
        self.last_seq = Some(seq);
        if let Ok(frames) = self.dec.decode(opus_bytes, MAX_PACKET_SAMPLES, &mut self.scratch) {
            let n_samples = frames * CHANNELS;
            ring.push_samples(&self.scratch[..n_samples]);
            frames
        } else {
            0
        }
    }
}

#[derive(Debug, Clone)]
pub struct AudioOutputStats {
    pub active: bool,
    pub muted: bool,
    pub mode: String,
    pub buffer_ms: f64,
    pub underruns: u64,
}

#[cfg(target_os = "android")]
mod ndk_aaudio {
    use std::ffi::c_void;
    use std::ptr::NonNull;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    use super::{AudioRing, CHANNELS, SAMPLE_RATE};

    #[repr(C)]
    pub struct AAudioStream {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct AAudioStreamBuilder {
        _private: [u8; 0],
    }

    const AAUDIO_OK: i32 = 0;
    const AAUDIO_DIRECTION_OUTPUT: i32 = 0;
    const AAUDIO_FORMAT_PCM_FLOAT: i32 = 2;
    const AAUDIO_SHARING_MODE_EXCLUSIVE: i32 = 0;
    const AAUDIO_SHARING_MODE_SHARED: i32 = 1;
    const AAUDIO_PERFORMANCE_MODE_NONE: i32 = 10;
    const AAUDIO_PERFORMANCE_MODE_LOW_LATENCY: i32 = 12;
    const AAUDIO_USAGE_GAME: i32 = 14;
    const AAUDIO_CONTENT_TYPE_MUSIC: i32 = 2;
    const AAUDIO_CALLBACK_RESULT_CONTINUE: i32 = 0;

    type DataCallback = unsafe extern "C" fn(
        stream: *mut AAudioStream,
        user_data: *mut c_void,
        audio_data: *mut c_void,
        num_frames: i32,
    ) -> i32;

    type ErrorCallback =
        unsafe extern "C" fn(stream: *mut AAudioStream, user_data: *mut c_void, error: i32);

    #[link(name = "aaudio")]
    extern "C" {
        fn AAudio_createStreamBuilder(builder: *mut *mut AAudioStreamBuilder) -> i32;
        fn AAudioStreamBuilder_setDirection(builder: *mut AAudioStreamBuilder, direction: i32);
        fn AAudioStreamBuilder_setSampleRate(builder: *mut AAudioStreamBuilder, sample_rate: i32);
        fn AAudioStreamBuilder_setChannelCount(builder: *mut AAudioStreamBuilder, channel_count: i32);
        fn AAudioStreamBuilder_setFormat(builder: *mut AAudioStreamBuilder, format: i32);
        fn AAudioStreamBuilder_setSharingMode(builder: *mut AAudioStreamBuilder, sharing_mode: i32);
        fn AAudioStreamBuilder_setPerformanceMode(builder: *mut AAudioStreamBuilder, mode: i32);
        fn AAudioStreamBuilder_setUsage(builder: *mut AAudioStreamBuilder, usage: i32);
        fn AAudioStreamBuilder_setContentType(builder: *mut AAudioStreamBuilder, content_type: i32);
        fn AAudioStreamBuilder_setDataCallback(
            builder: *mut AAudioStreamBuilder,
            callback: Option<DataCallback>,
            user_data: *mut c_void,
        );
        fn AAudioStreamBuilder_setErrorCallback(
            builder: *mut AAudioStreamBuilder,
            callback: Option<ErrorCallback>,
            user_data: *mut c_void,
        );
        fn AAudioStreamBuilder_openStream(
            builder: *mut AAudioStreamBuilder,
            stream: *mut *mut AAudioStream,
        ) -> i32;
        fn AAudioStreamBuilder_delete(builder: *mut AAudioStreamBuilder) -> i32;

        fn AAudioStream_requestStart(stream: *mut AAudioStream) -> i32;
        fn AAudioStream_requestStop(stream: *mut AAudioStream) -> i32;
        fn AAudioStream_close(stream: *mut AAudioStream) -> i32;
        fn AAudioStream_setBufferSizeInFrames(stream: *mut AAudioStream, num_frames: i32) -> i32;
        fn AAudioStream_getFramesPerBurst(stream: *mut AAudioStream) -> i32;
        fn AAudioStream_getSharingMode(stream: *mut AAudioStream) -> i32;
        fn AAudioStream_getPerformanceMode(stream: *mut AAudioStream) -> i32;
    }

    unsafe extern "C" fn data_cb(
        _stream: *mut AAudioStream,
        user_data: *mut c_void,
        audio_data: *mut c_void,
        num_frames: i32,
    ) -> i32 {
        if user_data.is_null() || audio_data.is_null() || num_frames <= 0 {
            return AAUDIO_CALLBACK_RESULT_CONTINUE;
        }
        unsafe {
            let ring = &*(user_data as *const AudioRing);
            let len = (num_frames as usize).saturating_mul(CHANNELS);
            let slice = std::slice::from_raw_parts_mut(audio_data as *mut f32, len);
            ring.pull_into(slice);
        }
        AAUDIO_CALLBACK_RESULT_CONTINUE
    }

    unsafe extern "C" fn error_cb(
        _stream: *mut AAudioStream,
        user_data: *mut c_void,
        _error: i32,
    ) {
        if !user_data.is_null() {
            unsafe {
                let ring = &*(user_data as *const AudioRing);
                ring.needs_restart.store(true, Ordering::Release);
            }
        }
    }

    pub struct NativeStream {
        stream: NonNull<AAudioStream>,
        ring_ptr: *const AudioRing,
        pub mode_label: String,
    }

    // SAFETY: NativeStream is exclusively owned on the Android session task and closed before Drop.
    unsafe impl Send for NativeStream {}

    impl NativeStream {
        pub fn open(ring: &Arc<AudioRing>) -> Result<Self, String> {
            let attempts = [
                (AAUDIO_PERFORMANCE_MODE_LOW_LATENCY, AAUDIO_SHARING_MODE_EXCLUSIVE, "LowLat+Excl"),
                (AAUDIO_PERFORMANCE_MODE_LOW_LATENCY, AAUDIO_SHARING_MODE_SHARED, "LowLat+Shared"),
                (AAUDIO_PERFORMANCE_MODE_NONE, AAUDIO_SHARING_MODE_SHARED, "Standard+Shared"),
            ];

            let mut last_err = String::from("no AAudio configuration succeeded");
            for (perf, share, _tag) in attempts {
                match Self::try_open(ring, perf, share) {
                    Ok(s) => return Ok(s),
                    Err(e) => last_err = e,
                }
            }
            Err(last_err)
        }

        fn try_open(ring: &Arc<AudioRing>, perf: i32, share: i32) -> Result<Self, String> {
            unsafe {
                let mut builder: *mut AAudioStreamBuilder = std::ptr::null_mut();
                let rc = AAudio_createStreamBuilder(&mut builder);
                if rc != AAUDIO_OK || builder.is_null() {
                    return Err(format!("AAudio_createStreamBuilder failed ({rc})"));
                }

                let ring_ptr = Arc::into_raw(Arc::clone(ring));

                AAudioStreamBuilder_setDirection(builder, AAUDIO_DIRECTION_OUTPUT);
                AAudioStreamBuilder_setSampleRate(builder, SAMPLE_RATE as i32);
                AAudioStreamBuilder_setChannelCount(builder, CHANNELS as i32);
                AAudioStreamBuilder_setFormat(builder, AAUDIO_FORMAT_PCM_FLOAT);
                AAudioStreamBuilder_setSharingMode(builder, share);
                AAudioStreamBuilder_setPerformanceMode(builder, perf);
                AAudioStreamBuilder_setUsage(builder, AAUDIO_USAGE_GAME);
                AAudioStreamBuilder_setContentType(builder, AAUDIO_CONTENT_TYPE_MUSIC);
                AAudioStreamBuilder_setDataCallback(
                    builder,
                    Some(data_cb),
                    ring_ptr as *mut c_void,
                );
                AAudioStreamBuilder_setErrorCallback(
                    builder,
                    Some(error_cb),
                    ring_ptr as *mut c_void,
                );

                let mut stream: *mut AAudioStream = std::ptr::null_mut();
                let open_rc = AAudioStreamBuilder_openStream(builder, &mut stream);
                AAudioStreamBuilder_delete(builder);

                if open_rc != AAUDIO_OK || stream.is_null() {
                    drop(Arc::from_raw(ring_ptr));
                    return Err(format!("AAudioStreamBuilder_openStream failed ({open_rc})"));
                }

                let burst = AAudioStream_getFramesPerBurst(stream).max(96);
                let _ = AAudioStream_setBufferSizeInFrames(stream, burst * 2);

                let actual_perf = match AAudioStream_getPerformanceMode(stream) {
                    AAUDIO_PERFORMANCE_MODE_LOW_LATENCY => "LowLat",
                    _ => "Std",
                };
                let actual_share = match AAudioStream_getSharingMode(stream) {
                    AAUDIO_SHARING_MODE_EXCLUSIVE => "Excl",
                    _ => "Shared",
                };

                let start_rc = AAudioStream_requestStart(stream);
                if start_rc != AAUDIO_OK {
                    let _ = AAudioStream_close(stream);
                    drop(Arc::from_raw(ring_ptr));
                    return Err(format!("AAudioStream_requestStart failed ({start_rc})"));
                }

                Ok(Self {
                    stream: NonNull::new_unchecked(stream),
                    ring_ptr,
                    mode_label: format!("AAudio {actual_perf}/{actual_share}"),
                })
            }
        }
    }

    impl Drop for NativeStream {
        fn drop(&mut self) {
            unsafe {
                let _ = AAudioStream_requestStop(self.stream.as_ptr());
                let _ = AAudioStream_close(self.stream.as_ptr());
                // Reclaim callback Arc AFTER close guarantees callbacks have stopped.
                drop(Arc::from_raw(self.ring_ptr));
            }
        }
    }
}

pub struct AAudioOutput {
    enabled: bool,
    decoder: Option<OpusAudioDecoder>,
    ring: Arc<AudioRing>,
    mode_label: String,
    #[cfg(target_os = "android")]
    stream: Option<ndk_aaudio::NativeStream>,
}

impl AAudioOutput {
    pub fn new(enabled: bool, muted: Arc<AtomicBool>) -> Self {
        let ring = Arc::new(AudioRing::new(muted));
        if !enabled {
            return Self {
                enabled: false,
                decoder: None,
                ring,
                mode_label: "Off".into(),
                #[cfg(target_os = "android")]
                stream: None,
            };
        }

        let decoder = match OpusAudioDecoder::new() {
            Ok(d) => Some(d),
            Err(e) => {
                tracing::warn!("Opus decoder init failed: {e}");
                None
            }
        };

        #[cfg(target_os = "android")]
        let (stream, mode_label) = match ndk_aaudio::NativeStream::open(&ring) {
            Ok(s) => {
                let label = s.mode_label.clone();
                tracing::info!("AAudio output active ({label})");
                (Some(s), label)
            }
            Err(e) => {
                tracing::warn!("AAudio open failed: {e}");
                (None, format!("AAudio err: {e}"))
            }
        };

        #[cfg(not(target_os = "android"))]
        let mode_label = "Host-Sim".to_string();

        Self {
            enabled,
            decoder,
            ring,
            mode_label,
            #[cfg(target_os = "android")]
            stream,
        }
    }

    pub fn push_opus(&mut self, seq: u32, opus_bytes: &[u8]) {
        if !self.enabled {
            return;
        }
        if let Some(dec) = self.decoder.as_mut() {
            let _ = dec.decode_into_ring(seq, opus_bytes, &self.ring);
        }
    }

    pub fn check_restart(&mut self) {
        if !self.enabled {
            return;
        }
        if self.ring.needs_restart.swap(false, Ordering::AcqRel) {
            #[cfg(target_os = "android")]
            {
                self.stream = None;
                match ndk_aaudio::NativeStream::open(&self.ring) {
                    Ok(s) => {
                        self.mode_label = s.mode_label.clone();
                        self.stream = Some(s);
                        tracing::info!("AAudio output restarted ({})", self.mode_label);
                    }
                    Err(e) => {
                        self.mode_label = format!("AAudio err: {e}");
                        tracing::warn!("AAudio restart failed: {e}");
                    }
                }
            }
        }
    }

    pub fn stats(&self) -> AudioOutputStats {
        #[cfg(target_os = "android")]
        let active = self.enabled && self.stream.is_some();
        #[cfg(not(target_os = "android"))]
        let active = self.enabled && self.decoder.is_some();

        AudioOutputStats {
            active,
            muted: self.ring.is_muted(),
            mode: self.mode_label.clone(),
            buffer_ms: self.ring.buffered_ms(),
            underruns: self.ring.underruns(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opus_pure::{Application, OpusEncoder, MAX_PACKET_BYTES};

    #[test]
    fn spsc_ring_primes_drains_and_trims_excess_latency() {
        let muted = Arc::new(AtomicBool::new(false));
        let ring = AudioRing::new(muted);

        // Below 10 ms priming threshold -> callback receives silence without counting underrun.
        ring.push_samples(&vec![0.25f32; INTERLEAVED_FRAME]);
        let mut out = vec![9.0f32; INTERLEAVED_FRAME];
        ring.pull_into(&mut out);
        assert!(out.iter().all(|&s| s == 0.0));
        assert_eq!(ring.underruns(), 0);

        // Push another frame to satisfy 10 ms priming -> reads real PCM.
        ring.push_samples(&vec![0.5f32; INTERLEAVED_FRAME]);
        ring.pull_into(&mut out);
        assert!((out[0] - 0.25).abs() < 1e-6);
        assert_eq!(ring.underruns(), 0);

        // Push > 30 ms -> callback trims oldest down to 10 ms.
        for tag in 1..=8u32 {
            ring.push_samples(&vec![tag as f32; INTERLEAVED_FRAME]);
        }
        ring.pull_into(&mut out);
        assert!(ring.buffered_ms() <= 15.0);
        assert_eq!(ring.underruns(), 0);
    }

    #[test]
    fn spsc_ring_mute_drains_silently_without_underrun() {
        let muted = Arc::new(AtomicBool::new(true));
        let ring = AudioRing::new(muted);
        ring.push_samples(&vec![0.75f32; PRIME_SAMPLES]);

        let mut out = vec![1.0f32; INTERLEAVED_FRAME];
        ring.pull_into(&mut out);
        assert!(out.iter().all(|&s| s == 0.0));
        assert_eq!(ring.underruns(), 0);
        assert!(ring.buffered_ms() < 6.0);
    }

    #[test]
    fn opus_audio_engine_decodes_5ms_stereo_packet() {
        let mut enc = OpusEncoder::new(SAMPLE_RATE as i32, CHANNELS, Application::RestrictedLowDelay)
            .unwrap();
        enc.bitrate_bps = 96_000;
        let mut pcm = Vec::with_capacity(INTERLEAVED_FRAME);
        for i in 0..FRAME_SAMPLES {
            let s = (2.0 * std::f32::consts::PI * 440.0 * (i as f32 / SAMPLE_RATE as f32)).sin() * 0.4;
            pcm.push(s);
            pcm.push(s);
        }
        let mut pkt = vec![0u8; MAX_PACKET_BYTES];
        let pkt_len = enc.encode(&pcm, FRAME_SAMPLES, &mut pkt).unwrap();

        let mut out = AAudioOutput::new(true, Arc::new(AtomicBool::new(false)));
        out.push_opus(1, &pkt[..pkt_len]);
        out.push_opus(2, &pkt[..pkt_len]);
        let st = out.stats();
        assert!(st.active);
        assert!(st.buffer_ms > 9.0 && st.buffer_ms < 11.0);
    }
}
