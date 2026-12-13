//! Pure-Rust low-latency Opus 5 ms audio encoder / decoder for Reach.

use anyhow::{anyhow, Result};
use opus_pure::{Application, OpusDecoder, OpusEncoder, MAX_PACKET_BYTES, MAX_PACKET_SAMPLES};

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// 5 ms per channel at 48 kHz (`240 * 2 = 480` interleaved stereo samples).
pub const FRAME_SAMPLES: usize = 240;
pub const INTERLEAVED_FRAME: usize = FRAME_SAMPLES * CHANNELS;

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
}
