//! Pure-Rust low-latency Opus 5 ms audio encoder / decoder & wait-free adaptive jitter buffer.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use opus_pure::{Application, OpusDecoder, OpusEncoder, MAX_PACKET_BYTES, MAX_PACKET_SAMPLES};

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// 5 ms per channel at 48 kHz (`240 * 2 = 480` interleaved stereo samples).
pub const FRAME_SAMPLES: usize = 240;
pub const INTERLEAVED_FRAME: usize = FRAME_SAMPLES * CHANNELS;

pub const MIC_SAMPLE_RATE: u32 = 48_000;
pub const MIC_CHANNELS: usize = 1;
/// 5 ms mono at 48 kHz (`240` mono samples).
pub const MIC_FRAME_SAMPLES: usize = 240;
pub const MIC_BITRATE_BPS: i32 = 48_000;

/// Ring capacity in `f32` samples (power of two: 16384 samples ≈ 170.6 ms stereo @ 48 kHz).
const JITTER_RING_CAP: usize = 16_384;
const JITTER_RING_MASK: usize = JITTER_RING_CAP - 1;
const MIN_TARGET_SAMPLES: usize = INTERLEAVED_FRAME * 2; // 10 ms
const MAX_TARGET_SAMPLES: usize = INTERLEAVED_FRAME * 5; // 25 ms
const TRIM_HEADROOM_SAMPLES: usize = INTERLEAVED_FRAME * 4; // +20 ms over target
const DECAY_CLEAN_SAMPLES: usize = SAMPLE_RATE as usize * CHANNELS * 10; // ~10 s clean playback

/// Wait-free SPSC adaptive jitter buffer shared with real-time audio output callbacks.
pub struct AudioJitterBuffer {
    buf: Box<[UnsafeCell<f32>; JITTER_RING_CAP]>,
    read_pos: AtomicUsize,
    write_pos: AtomicUsize,
    primed: AtomicBool,
    muted: Arc<AtomicBool>,
    underruns: AtomicU64,
    target_samples: AtomicUsize,
    clean_samples: AtomicUsize,
}

// SAFETY: `write_pos` is updated solely by the single producer (`push_samples`),
// `read_pos` solely by the single consumer (`pull_into`), and buffer slots between
// `[read_pos..write_pos)` are handshaken strictly via Acquire/Release atomic indices.
unsafe impl Send for AudioJitterBuffer {}
unsafe impl Sync for AudioJitterBuffer {}

impl AudioJitterBuffer {
    pub fn new(muted: Arc<AtomicBool>) -> Self {
        let mut v = Vec::with_capacity(JITTER_RING_CAP);
        for _ in 0..JITTER_RING_CAP {
            v.push(UnsafeCell::new(0.0f32));
        }
        let boxed = v.into_boxed_slice();
        // SAFETY: `v` has exact length `JITTER_RING_CAP`.
        let buf: Box<[UnsafeCell<f32>; JITTER_RING_CAP]> = unsafe {
            Box::from_raw(Box::into_raw(boxed) as *mut [UnsafeCell<f32>; JITTER_RING_CAP])
        };
        Self {
            buf,
            read_pos: AtomicUsize::new(0),
            write_pos: AtomicUsize::new(0),
            primed: AtomicBool::new(false),
            muted,
            underruns: AtomicU64::new(0),
            target_samples: AtomicUsize::new(MIN_TARGET_SAMPLES),
            clean_samples: AtomicUsize::new(0),
        }
    }

    pub fn push_samples(&self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let mut w = self.write_pos.load(Ordering::Relaxed);
        let r = self.read_pos.load(Ordering::Acquire);
        let used = w.wrapping_sub(r);
        let free = JITTER_RING_CAP.saturating_sub(used + 1);
        let count = samples.len().min(free);
        for &s in &samples[..count] {
            // SAFETY: Single producer owns `[w .. w + count)`.
            unsafe {
                *self.buf[w & JITTER_RING_MASK].get() = s;
            }
            w = w.wrapping_add(1);
        }
        self.write_pos.store(w, Ordering::Release);
    }

    /// Pull interleaved stereo `f32` samples inside the audio callback (zero locks, zero allocations).
    pub fn pull_into(&self, out: &mut [f32]) {
        let w = self.write_pos.load(Ordering::Acquire);
        let mut r = self.read_pos.load(Ordering::Relaxed);
        let mut avail = w.wrapping_sub(r);
        let target = self.target_samples.load(Ordering::Relaxed);

        if !self.primed.load(Ordering::Relaxed) {
            if avail < target {
                out.fill(0.0);
                return;
            }
            self.primed.store(true, Ordering::Relaxed);
        }

        if avail > target + TRIM_HEADROOM_SAMPLES {
            let drop_n = (avail - target) & !1;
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
                *dst = unsafe { *self.buf[r.wrapping_add(idx) & JITTER_RING_MASK].get() };
            }
            if take < out.len() {
                out[take..].fill(0.0);
                self.underruns.fetch_add(1, Ordering::Relaxed);
                self.primed.store(false, Ordering::Relaxed);
                self.clean_samples.store(0, Ordering::Relaxed);
                let next_target = (target + INTERLEAVED_FRAME).min(MAX_TARGET_SAMPLES);
                self.target_samples.store(next_target, Ordering::Relaxed);
            } else if target > MIN_TARGET_SAMPLES {
                let clean = self.clean_samples.load(Ordering::Relaxed).saturating_add(take);
                if clean >= DECAY_CLEAN_SAMPLES {
                    self.clean_samples.store(0, Ordering::Relaxed);
                    self.target_samples
                        .store((target - INTERLEAVED_FRAME).max(MIN_TARGET_SAMPLES), Ordering::Relaxed);
                } else {
                    self.clean_samples.store(clean, Ordering::Relaxed);
                }
            }
        }
        self.read_pos.store(r.wrapping_add(take), Ordering::Release);
    }

    pub fn buffered_ms(&self) -> f64 {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Acquire);
        let samples = w.wrapping_sub(r);
        (samples as f64 / CHANNELS as f64) * 1000.0 / SAMPLE_RATE as f64
    }

    pub fn target_ms(&self) -> f64 {
        let samples = self.target_samples.load(Ordering::Relaxed);
        (samples as f64 / CHANNELS as f64) * 1000.0 / SAMPLE_RATE as f64
    }

    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }
}

/// Compute peak level in dBFS (`[-120.0, 0.0]`) for an interleaved float PCM buffer.
pub fn peak_dbfs(samples: &[f32]) -> f32 {
    let peak = samples
        .iter()
        .fold(0.0f32, |acc, &s| acc.max(s.abs()));
    if peak <= 1e-6 {
        -120.0
    } else {
        (20.0 * peak.log10()).clamp(-120.0, 0.0)
    }
}

pub struct AudioOpusEncoder {
    enc: OpusEncoder,
    pending: Vec<f32>,
    pkt_buf: Vec<u8>,
}

impl AudioOpusEncoder {
    pub fn new(bitrate_bps: i32) -> Result<Self> {
        let mut enc = OpusEncoder::new(SAMPLE_RATE as i32, CHANNELS, Application::RestrictedLowDelay)
            .map_err(|e| anyhow!("OpusEncoder::new: {e:?}"))?;
        enc.bitrate_bps = bitrate_bps;
        Ok(Self {
            enc,
            pending: Vec::with_capacity(INTERLEAVED_FRAME * 8),
            pkt_buf: vec![0u8; MAX_PACKET_BYTES],
        })
    }

    /// Accumulate interleaved stereo 48 kHz `f32` PCM and emit 5 ms Opus packets.
    pub fn push_and_encode<F>(&mut self, interleaved_f32: &[f32], mut on_packet: F) -> Result<usize>
    where
        F: FnMut(&[u8]),
    {
        self.pending.extend_from_slice(interleaved_f32);
        let mut emitted = 0usize;
        while self.pending.len() >= INTERLEAVED_FRAME {
            let chunk: Vec<f32> = self.pending.drain(..INTERLEAVED_FRAME).collect();
            let n = self
                .enc
                .encode(&chunk, FRAME_SAMPLES, &mut self.pkt_buf)
                .map_err(|e| anyhow!("Opus encode failed: {e:?}"))?;
            on_packet(&self.pkt_buf[..n]);
            emitted += 1;
        }
        Ok(emitted)
    }
}

pub struct AudioOpusDecoder {
    dec: OpusDecoder,
    last_seq: Option<u32>,
    scratch: Vec<f32>,
}

impl AudioOpusDecoder {
    pub fn new() -> Result<Self> {
        let dec = OpusDecoder::new(SAMPLE_RATE as i32, CHANNELS)
            .map_err(|e| anyhow!("OpusDecoder::new: {e:?}"))?;
        Ok(Self {
            dec,
            last_seq: None,
            scratch: vec![0.0f32; MAX_PACKET_SAMPLES * CHANNELS],
        })
    }

    /// Decode one sequenced Opus packet into interleaved stereo 48 kHz `f32` PCM.
    /// Drops stale/duplicate packets and runs 1 PLC frame on single-packet loss.
    pub fn decode_packet(
        &mut self,
        seq: u32,
        opus_bytes: &[u8],
        out_pcm: &mut Vec<f32>,
    ) -> Result<usize> {
        if let Some(prev) = self.last_seq {
            let delta = seq.wrapping_sub(prev);
            if delta == 0 || delta > u32::MAX / 2 {
                return Ok(0);
            }
            if delta == 2 {
                // Recover a single dropped 5 ms frame using Opus PLC.
                if let Ok(plc_samples) = self.dec.decode(&[], FRAME_SAMPLES, &mut self.scratch) {
                    out_pcm.extend_from_slice(&self.scratch[..plc_samples * CHANNELS]);
                }
            }
        }
        self.last_seq = Some(seq);
        let n = self
            .dec
            .decode(opus_bytes, MAX_PACKET_SAMPLES, &mut self.scratch)
            .map_err(|e| anyhow!("Opus decode failed: {e:?}"))?;
        let total = n * CHANNELS;
        out_pcm.extend_from_slice(&self.scratch[..total]);
        Ok(n)
    }
}

/// Low-latency 5 ms mono 48 kHz Opus encoder (`RestrictedLowDelay`) for client microphone capture.
pub struct MicOpusEncoder {
    enc: OpusEncoder,
    pending: Vec<f32>,
    pkt_buf: Vec<u8>,
}

impl MicOpusEncoder {
    pub fn new(bitrate_bps: i32) -> Result<Self> {
        let mut enc = OpusEncoder::new(
            MIC_SAMPLE_RATE as i32,
            MIC_CHANNELS,
            Application::RestrictedLowDelay,
        )
        .map_err(|e| anyhow!("OpusEncoder::new(mic): {e:?}"))?;
        enc.bitrate_bps = bitrate_bps;
        Ok(Self {
            enc,
            pending: Vec::with_capacity(MIC_FRAME_SAMPLES * 8),
            pkt_buf: vec![0u8; MAX_PACKET_BYTES],
        })
    }

    /// Accumulate mono 48 kHz `f32` PCM and emit 5 ms (240-sample) Opus packets.
    pub fn push_and_encode<F>(&mut self, mono_f32: &[f32], mut on_packet: F) -> Result<usize>
    where
        F: FnMut(&[u8]),
    {
        self.pending.extend_from_slice(mono_f32);
        let mut emitted = 0usize;
        while self.pending.len() >= MIC_FRAME_SAMPLES {
            let chunk: Vec<f32> = self.pending.drain(..MIC_FRAME_SAMPLES).collect();
            let n = self
                .enc
                .encode(&chunk, MIC_FRAME_SAMPLES, &mut self.pkt_buf)
                .map_err(|e| anyhow!("Opus mic encode failed: {e:?}"))?;
            on_packet(&self.pkt_buf[..n]);
            emitted += 1;
        }
        Ok(emitted)
    }
}

/// Low-latency 5 ms mono 48 kHz Opus decoder with PLC and stereo upmix (`[s, s]`).
pub struct MicOpusDecoder {
    dec: OpusDecoder,
    last_seq: Option<u32>,
    scratch: Vec<f32>,
}

impl MicOpusDecoder {
    pub fn new() -> Result<Self> {
        let dec = OpusDecoder::new(MIC_SAMPLE_RATE as i32, MIC_CHANNELS)
            .map_err(|e| anyhow!("OpusDecoder::new(mic): {e:?}"))?;
        Ok(Self {
            dec,
            last_seq: None,
            scratch: vec![0.0f32; MAX_PACKET_SAMPLES],
        })
    }

    pub fn decode_packet_stereo(
        &mut self,
        seq: u32,
        opus_bytes: &[u8],
        out_stereo: &mut Vec<f32>,
    ) -> Result<usize> {
        if let Some(prev) = self.last_seq {
            let delta = seq.wrapping_sub(prev);
            if delta == 0 || delta > u32::MAX / 2 {
                return Ok(0);
            }
            if delta == 2 {
                if let Ok(plc_samples) = self.dec.decode(&[], MIC_FRAME_SAMPLES, &mut self.scratch) {
                    for &s in &self.scratch[..plc_samples] {
                        out_stereo.push(s);
                        out_stereo.push(s);
                    }
                }
            }
        }
        self.last_seq = Some(seq);
        let n = self
            .dec
            .decode(opus_bytes, MAX_PACKET_SAMPLES, &mut self.scratch)
            .map_err(|e| anyhow!("Opus mic decode failed: {e:?}"))?;
        for &s in &self.scratch[..n] {
            out_stereo.push(s);
            out_stereo.push(s);
        }
        Ok(n)
    }
}

/// Map a peak level in dBFS (`-55.0..=0.0`) onto a normalized `0.0..=1.0` mic level meter value.
pub fn dbfs_to_meter_level(dbfs: f32) -> f32 {
    if !dbfs.is_finite() || dbfs <= -55.0 {
        return 0.0;
    }
    ((dbfs + 55.0) / 55.0).clamp(0.0, 1.0)
}

/// Smoothly update an atomic permille (`0..=1000`) mic meter from a newly drained PCM chunk.
pub fn smooth_meter_permille(prev_permille: u32, samples: &[f32]) -> u32 {
    let prev = prev_permille.min(1000);
    if samples.is_empty() {
        return decay_meter_permille(prev);
    }
    let inst = (dbfs_to_meter_level(peak_dbfs(samples)) * 1000.0).round() as u32;
    if inst >= prev {
        (prev + ((inst - prev) * 3) / 4).min(1000)
    } else {
        prev.saturating_sub(((prev - inst) / 10).max(6))
    }
}

/// Decay an atomic permille (`0..=1000`) mic meter smoothly when no new audio chunk arrived.
pub fn decay_meter_permille(prev_permille: u32) -> u32 {
    let prev = prev_permille.min(1000);
    if prev == 0 {
        0
    } else {
        prev.saturating_sub((prev / 12).max(5))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_5ms_stereo_sine_roundtrip() {
        let mut enc = AudioOpusEncoder::new(96_000).unwrap();
        let mut dec = AudioOpusDecoder::new().unwrap();

        let total_frames = 4_800; // 100 ms @ 48 kHz
        let mut input = Vec::with_capacity(total_frames * CHANNELS);
        for i in 0..total_frames {
            let s = (2.0 * std::f32::consts::PI * 440.0 * (i as f32 / SAMPLE_RATE as f32)).sin() * 0.5;
            input.push(s);
            input.push(s);
        }

        let mut packets = Vec::new();
        let count = enc
            .push_and_encode(&input, |pkt| packets.push(pkt.to_vec()))
            .unwrap();
        assert_eq!(count, 20);
        assert_eq!(packets.len(), 20);

        let mut decoded = Vec::new();
        for (idx, pkt) in packets.iter().enumerate() {
            dec.decode_packet(idx as u32, pkt, &mut decoded).unwrap();
        }
        assert_eq!(decoded.len(), total_frames * CHANNELS);
        assert!(
            peak_dbfs(&decoded) > -10.0,
            "expected audible decoded sine peak, got {} dBFS",
            peak_dbfs(&decoded)
        );
    }

    #[test]
    fn jitter_buffer_primes_plays_and_trims_excess() {
        let jb = AudioJitterBuffer::new(Arc::new(AtomicBool::new(false)));
        jb.push_samples(&vec![0.25f32; INTERLEAVED_FRAME]); // 5 ms < 10 ms target
        let mut out = vec![9.0f32; INTERLEAVED_FRAME];
        jb.pull_into(&mut out);
        assert!(out.iter().all(|&s| s == 0.0));
        assert_eq!(jb.underruns(), 0);

        jb.push_samples(&vec![0.5f32; INTERLEAVED_FRAME]); // now 10 ms buffered
        jb.pull_into(&mut out);
        assert!((out[0] - 0.25).abs() < 1e-6);
        assert_eq!(jb.underruns(), 0);

        // Push 40 ms (> 10 + 20 ms trim threshold) -> trims down to target (10 ms)
        for _ in 0..8 {
            jb.push_samples(&vec![0.75f32; INTERLEAVED_FRAME]);
        }
        jb.pull_into(&mut out);
        assert!(jb.buffered_ms() <= 10.5, "buf={}ms", jb.buffered_ms());
        assert_eq!(jb.underruns(), 0);
    }

    #[test]
    fn jitter_buffer_adapts_target_on_underrun_and_mute_stays_silent() {
        let muted = Arc::new(AtomicBool::new(false));
        let jb = AudioJitterBuffer::new(muted.clone());
        assert!((jb.target_ms() - 10.0).abs() < 0.1);

        jb.push_samples(&vec![0.4f32; MIN_TARGET_SAMPLES]);
        let mut out = vec![0.0f32; MIN_TARGET_SAMPLES];
        jb.pull_into(&mut out); // drains completely cleanly
        assert_eq!(jb.underruns(), 0);

        // Next pull with 0 samples buffered -> underrun bumps target 10 ms -> 15 ms
        jb.pull_into(&mut out);
        assert_eq!(jb.underruns(), 1);
        assert!((jb.target_ms() - 15.0).abs() < 0.1);

        // Muted pulls drain buffered audio silently without underruns
        muted.store(true, Ordering::Release);
        jb.push_samples(&vec![0.9f32; INTERLEAVED_FRAME * 3]); // 15 ms primes again
        let mut mute_out = vec![1.0f32; INTERLEAVED_FRAME];
        jb.pull_into(&mut mute_out);
        assert!(mute_out.iter().all(|&s| s == 0.0));
        assert_eq!(jb.underruns(), 1);
        assert!(jb.buffered_ms() < 11.0);
    }

    #[test]
    fn mic_opus_5ms_mono_roundtrip_and_stereo_upmix() {
        let mut enc = MicOpusEncoder::new(MIC_BITRATE_BPS).unwrap();
        let mut dec = MicOpusDecoder::new().unwrap();

        let total_frames = 4_800; // 100 ms @ 48 kHz mono
        let mut input = Vec::with_capacity(total_frames);
        for i in 0..total_frames {
            let s = (2.0 * std::f32::consts::PI * 440.0 * (i as f32 / MIC_SAMPLE_RATE as f32)).sin() * 0.5;
            input.push(s);
        }

        let mut packets = Vec::new();
        let count = enc
            .push_and_encode(&input, |pkt| packets.push(pkt.to_vec()))
            .unwrap();
        assert_eq!(count, 20);

        let mut decoded_stereo = Vec::new();
        for (idx, pkt) in packets.iter().enumerate() {
            // Simulate single dropped packet (seq == 10) to verify PLC recovery.
            if idx == 10 {
                continue;
            }
            dec.decode_packet_stereo(idx as u32, pkt, &mut decoded_stereo)
                .unwrap();
        }
        assert_eq!(decoded_stereo.len(), total_frames * CHANNELS);
        assert!(
            peak_dbfs(&decoded_stereo) > -12.0,
            "expected audible mic stereo peak, got {} dBFS",
            peak_dbfs(&decoded_stereo)
        );
    }

    #[test]
    fn mic_meter_dbfs_mapping_and_smoothing() {
        assert_eq!(dbfs_to_meter_level(-120.0), 0.0);
        assert_eq!(dbfs_to_meter_level(-55.0), 0.0);
        assert_eq!(dbfs_to_meter_level(f32::NEG_INFINITY), 0.0);
        assert_eq!(dbfs_to_meter_level(f32::NAN), 0.0);
        assert!((dbfs_to_meter_level(-27.5) - 0.5).abs() < 1e-4);
        assert_eq!(dbfs_to_meter_level(0.0), 1.0);
        assert_eq!(dbfs_to_meter_level(6.0), 1.0);

        let loud = vec![0.5f32; 240];
        let attacked = smooth_meter_permille(0, &loud);
        assert!(attacked > 600, "expected fast attack on loud speech, got {attacked}");

        let silent = vec![0.0f32; 240];
        let decayed = smooth_meter_permille(attacked, &silent);
        assert!(decayed < attacked && decayed > 0, "expected smooth decay, got {decayed}");

        let mut cur = decayed;
        for _ in 0..40 {
            cur = decay_meter_permille(cur);
        }
        assert_eq!(cur, 0);
    }
}
