//! Video frame packetization with Reed-Solomon forward error correction.
//!
//! The sender splits each encoded frame into `k` equal data shards (last one zero-padded) and
//! computes `m` parity shards. The receiver can rebuild the frame from **any** `k` of the `k + m`
//! shards, so up to `m` lost datagrams per frame cost zero extra latency.

use std::collections::BTreeMap;

use reach_proto::datagram::{VideoFlags, VideoShardHeader};

/// Shard sizes are kept a multiple of this (required by the SIMD Reed-Solomon backend).
const SHARD_ALIGN: usize = 64;
/// Hard cap on shards per frame (keeps reassembly memory bounded).
const MAX_SHARDS: usize = 4096;

/// Per-frame metadata supplied by the encoder.
#[derive(Debug, Clone, Copy)]
pub struct FrameMeta {
    pub frame_id: u32,
    pub capture_ts_us: u64,
    pub stream_gen: u8,
    pub flags: VideoFlags,
}

#[derive(Debug, Clone)]
pub struct PacketizerConfig {
    /// Largest datagram the transport accepts (e.g. `Connection::max_datagram_size()`).
    pub max_datagram: usize,
    /// Parity shards as a fraction of data shards, in permille (100 = 10 %).
    pub parity_permille: u32,
    /// Minimum parity shards per frame when `parity_permille > 0`.
    pub min_parity: u16,
}

impl Default for PacketizerConfig {
    fn default() -> Self {
        Self { max_datagram: 1200, parity_permille: 100, min_parity: 1 }
    }
}

#[derive(Debug)]
pub enum FecError {
    FrameTooLarge(usize),
    DatagramTooSmall(usize),
    ReedSolomon(String),
}

impl std::fmt::Display for FecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FrameTooLarge(n) => write!(f, "frame of {n} bytes needs too many shards"),
            Self::DatagramTooSmall(n) => write!(f, "max datagram size {n} too small"),
            Self::ReedSolomon(e) => write!(f, "reed-solomon: {e}"),
        }
    }
}

impl std::error::Error for FecError {}

/// Splits frames into FEC-protected video datagrams.
pub struct Packetizer {
    cfg: PacketizerConfig,
    max_shard: usize,
    scratch: Vec<u8>,
}

impl Packetizer {
    pub fn new(cfg: PacketizerConfig) -> Result<Self, FecError> {
        let room = cfg.max_datagram.saturating_sub(VideoShardHeader::LEN);
        let max_shard = room / SHARD_ALIGN * SHARD_ALIGN;
        if max_shard == 0 {
            return Err(FecError::DatagramTooSmall(cfg.max_datagram));
        }
        Ok(Self { cfg, max_shard, scratch: Vec::new() })
    }

    pub fn config(&self) -> &PacketizerConfig {
        &self.cfg
    }

    pub fn set_parity_permille(&mut self, permille: u32) {
        self.cfg.parity_permille = permille;
    }

    /// Compute (data shards, shard length, parity shards) for a frame.
    pub fn layout(&self, frame_len: usize) -> Result<(usize, usize, usize), FecError> {
        let k = frame_len.div_ceil(self.max_shard).max(1);
        // Spread bytes evenly so padding stays below SHARD_ALIGN per shard.
        let shard_len = frame_len.div_ceil(k).div_ceil(SHARD_ALIGN).max(1) * SHARD_ALIGN;
        let m = if self.cfg.parity_permille == 0 {
            0
        } else {
            ((k as u64 * self.cfg.parity_permille as u64).div_ceil(1000) as usize)
                .max(self.cfg.min_parity as usize)
        };
        if k + m > MAX_SHARDS {
            return Err(FecError::FrameTooLarge(frame_len));
        }
        Ok((k, shard_len, m))
    }

    /// Packetize one frame, calling `emit` for every datagram (data shards first, then parity).
    pub fn packetize(
        &mut self,
        frame: &[u8],
        meta: FrameMeta,
        mut emit: impl FnMut(&[u8]),
    ) -> Result<(), FecError> {
        let (k, shard_len, m) = self.layout(frame.len())?;

        // Zero-padded copy of the frame laid out as k contiguous shards.
        let mut padded = vec![0u8; k * shard_len];
        padded[..frame.len()].copy_from_slice(frame);

        let header = |index: usize| VideoShardHeader {
            frame_id: meta.frame_id,
            capture_ts_us: meta.capture_ts_us,
            stream_gen: meta.stream_gen,
            flags: meta.flags,
            shard_index: index as u16,
            data_shards: k as u16,
            parity_shards: m as u16,
            shard_len: shard_len as u16,
            frame_len: frame.len() as u32,
        };

        for (i, shard) in padded.chunks_exact(shard_len).enumerate() {
            self.scratch.clear();
            header(i).encode(shard, &mut self.scratch);
            emit(&self.scratch);
        }

        if m > 0 {
            let parity = reed_solomon_simd::encode(k, m, padded.chunks_exact(shard_len))
                .map_err(|e| FecError::ReedSolomon(e.to_string()))?;
            for (j, shard) in parity.iter().enumerate() {
                self.scratch.clear();
                header(k + j).encode(shard, &mut self.scratch);
                emit(&self.scratch);
            }
        }
        Ok(())
    }
}

/// A fully reassembled frame.
#[derive(Debug, Clone)]
pub struct CompleteFrame {
    pub frame_id: u32,
    pub capture_ts_us: u64,
    pub stream_gen: u8,
    pub flags: VideoFlags,
    pub data: Vec<u8>,
    /// Frame needed FEC recovery (some data shards were lost).
    pub recovered: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReassemblyStats {
    pub frames_complete: u64,
    pub frames_recovered: u64,
    /// Frames skipped because too few shards arrived before a newer frame completed.
    pub frames_lost: u64,
    pub shards_received: u64,
    pub shards_late_or_dup: u64,
    pub malformed: u64,
}

struct Partial {
    header: VideoShardHeader,
    shards: Vec<Option<Vec<u8>>>,
    received: usize,
}

/// Collects video shards and yields complete frames in order of completion.
///
/// Frames are never waited for: as soon as frame `n` completes, any incomplete frame `< n` is
/// abandoned (counted as lost) – a late frame is worse than a dropped one.
pub struct Reassembler {
    partial: BTreeMap<u32, Partial>,
    stream_gen: Option<u8>,
    /// Newest frame delivered; anything at or before it is stale.
    last_delivered: Option<u32>,
    stats: ReassemblyStats,
}

impl Default for Reassembler {
    fn default() -> Self {
        Self::new()
    }
}

/// `a` is newer than `b`, with u32 wrap-around.
fn newer(a: u32, b: u32) -> bool {
    a != b && a.wrapping_sub(b) < u32::MAX / 2
}

impl Reassembler {
    pub fn new() -> Self {
        Self { partial: BTreeMap::new(), stream_gen: None, last_delivered: None, stats: Default::default() }
    }

    pub fn stats(&self) -> ReassemblyStats {
        self.stats
    }

    /// Feed one video datagram. Returns a frame if this shard completed one.
    pub fn push(&mut self, datagram: &[u8]) -> Option<CompleteFrame> {
        let (h, payload) = match VideoShardHeader::decode(datagram) {
            Ok(v) => v,
            Err(_) => {
                self.stats.malformed += 1;
                return None;
            }
        };
        self.stats.shards_received += 1;

        // New encoder generation: drop everything from the old stream.
        if self.stream_gen != Some(h.stream_gen) {
            if let Some(_old) = self.stream_gen {
                self.stats.frames_lost += self.partial.len() as u64;
            }
            self.partial.clear();
            self.stream_gen = Some(h.stream_gen);
            self.last_delivered = None;
        }

        if let Some(last) = self.last_delivered {
            if !newer(h.frame_id, last) {
                self.stats.shards_late_or_dup += 1;
                return None;
            }
        }

        let total = h.total_shards() as usize;
        let entry = self.partial.entry(h.frame_id).or_insert_with(|| Partial {
            header: h,
            shards: vec![None; total],
            received: 0,
        });
        // Header fields that define the layout must agree across shards.
        let e = &entry.header;
        if e.data_shards != h.data_shards
            || e.parity_shards != h.parity_shards
            || e.shard_len != h.shard_len
            || e.frame_len != h.frame_len
        {
            self.stats.malformed += 1;
            return None;
        }
        let slot = &mut entry.shards[h.shard_index as usize];
        if slot.is_some() {
            self.stats.shards_late_or_dup += 1;
            return None;
        }
        *slot = Some(payload.to_vec());
        entry.received += 1;
        let received = entry.received;

        if received < h.data_shards as usize {
            while self.partial.len() > 8 {
                let Some(&oldest) = self
                    .partial
                    .keys()
                    .max_by_key(|&&id| h.frame_id.wrapping_sub(id))
                else {
                    break;
                };
                if oldest == h.frame_id {
                    break;
                }
                self.partial.remove(&oldest);
                self.stats.frames_lost += 1;
            }
            return None;
        }

        let partial = self.partial.remove(&h.frame_id).expect("present");
        let frame = match Self::assemble(partial) {
            Ok(f) => f,
            Err(_) => {
                self.stats.frames_lost += 1;
                return None;
            }
        };

        // Abandon older incomplete frames.
        let stale: Vec<u32> =
            self.partial.keys().copied().filter(|&id| newer(frame.frame_id, id)).collect();
        for id in &stale {
            self.partial.remove(id);
        }
        match self.last_delivered {
            // Every frame id between the previous delivery and this one was lost, whether some of
            // its shards arrived (stale partial) or none did.
            Some(last) => {
                let gap = frame.frame_id.wrapping_sub(last).saturating_sub(1) as u64;
                self.stats.frames_lost += gap.min(1_000);
            }
            None => self.stats.frames_lost += stale.len() as u64,
        }
        self.last_delivered = Some(frame.frame_id);
        self.stats.frames_complete += 1;
        if frame.recovered {
            self.stats.frames_recovered += 1;
        }
        Some(frame)
    }

    fn assemble(p: Partial) -> Result<CompleteFrame, FecError> {
        let h = p.header;
        let k = h.data_shards as usize;
        let m = h.parity_shards as usize;
        let shard_len = h.shard_len as usize;
        let have_all_data = p.shards[..k].iter().all(Option::is_some);

        let mut data = Vec::with_capacity(k * shard_len);
        let recovered = !have_all_data;
        if have_all_data {
            for s in &p.shards[..k] {
                data.extend_from_slice(s.as_ref().unwrap());
            }
        } else {
            let originals = p.shards[..k]
                .iter()
                .enumerate()
                .filter_map(|(i, s)| s.as_ref().map(|s| (i, s.as_slice())));
            let recovery = p.shards[k..]
                .iter()
                .enumerate()
                .filter_map(|(i, s)| s.as_ref().map(|s| (i, s.as_slice())));
            let restored = reed_solomon_simd::decode(k, m, originals, recovery)
                .map_err(|e| FecError::ReedSolomon(e.to_string()))?;
            for i in 0..k {
                match &p.shards[i] {
                    Some(s) => data.extend_from_slice(s),
                    None => data.extend_from_slice(
                        restored.get(&i).ok_or_else(|| FecError::ReedSolomon("missing".into()))?,
                    ),
                }
            }
        }
        data.truncate(h.frame_len as usize);
        Ok(CompleteFrame {
            frame_id: h.frame_id,
            capture_ts_us: h.capture_ts_us,
            stream_gen: h.stream_gen,
            flags: h.flags,
            data,
            recovered,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(id: u32) -> FrameMeta {
        FrameMeta { frame_id: id, capture_ts_us: id as u64 * 16_667, stream_gen: 0, flags: VideoFlags::default() }
    }

    fn frame(len: usize, seed: u8) -> Vec<u8> {
        (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
    }

    fn packets(p: &mut Packetizer, data: &[u8], id: u32) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        p.packetize(data, meta(id), |d| out.push(d.to_vec())).unwrap();
        out
    }

    #[test]
    fn layout_respects_datagram_size() {
        let p = Packetizer::new(PacketizerConfig::default()).unwrap();
        for len in [1, 63, 64, 1000, 1088, 1089, 50_000, 300_000] {
            let (k, shard_len, m) = p.layout(len).unwrap();
            assert!(k * shard_len >= len);
            assert!(VideoShardHeader::LEN + shard_len <= 1200, "len={len}");
            assert_eq!(shard_len % SHARD_ALIGN, 0);
            assert!(m >= 1);
        }
    }

    #[test]
    fn lossless_roundtrip() {
        let mut p = Packetizer::new(PacketizerConfig::default()).unwrap();
        let mut r = Reassembler::new();
        for id in 0..5 {
            let f = frame(20_000 + id as usize * 777, id as u8);
            let mut got = None;
            for d in packets(&mut p, &f, id) {
                if let Some(c) = r.push(&d) {
                    got = Some(c);
                }
            }
            let c = got.expect("frame completes");
            assert_eq!(c.data, f);
            assert!(!c.recovered);
        }
        assert_eq!(r.stats().frames_complete, 5);
        assert_eq!(r.stats().frames_lost, 0);
    }

    #[test]
    fn recovers_lost_data_shards() {
        let mut p = Packetizer::new(PacketizerConfig { parity_permille: 250, ..Default::default() }).unwrap();
        let mut r = Reassembler::new();
        let f = frame(40_000, 7);
        let pk = packets(&mut p, &f, 0);
        let (k, _, m) = p.layout(f.len()).unwrap();
        assert!(m >= 2);
        // Drop the first `m` data shards, deliver the rest out of order.
        let mut delivered: Vec<_> = pk.into_iter().skip(m).collect();
        delivered.reverse();
        let mut got = None;
        for d in delivered {
            if let Some(c) = r.push(&d) {
                got = Some(c);
            }
        }
        let c = got.expect("recovered");
        assert!(c.recovered);
        assert_eq!(c.data, f);
        assert_eq!(k + m - m, k);
    }

    #[test]
    fn too_much_loss_drops_frame_and_moves_on() {
        let mut p = Packetizer::new(PacketizerConfig::default()).unwrap();
        let mut r = Reassembler::new();
        let f0 = frame(30_000, 1);
        let f1 = frame(30_000, 2);
        let p0 = packets(&mut p, &f0, 0);
        // Deliver only half of frame 0.
        for d in &p0[..p0.len() / 2] {
            assert!(r.push(d).is_none());
        }
        // Frame 1 arrives fully and is delivered; frame 0 is abandoned.
        let mut got = None;
        for d in packets(&mut p, &f1, 1) {
            if let Some(c) = r.push(&d) {
                got = Some(c);
            }
        }
        assert_eq!(got.unwrap().data, f1);
        assert_eq!(r.stats().frames_lost, 1);
        // Late shards of frame 0 are ignored.
        assert!(r.push(&p0[p0.len() - 1]).is_none());
    }

    #[test]
    fn new_stream_generation_resets() {
        let mut p = Packetizer::new(PacketizerConfig::default()).unwrap();
        let mut r = Reassembler::new();
        let f = frame(5_000, 3);
        for d in packets(&mut p, &f, 100) {
            r.push(&d);
        }
        // Encoder restarts at frame 0 with a new generation.
        let mut out = Vec::new();
        let m = FrameMeta { stream_gen: 1, ..meta(0) };
        p.packetize(&f, m, |d| out.push(d.to_vec())).unwrap();
        let mut got = None;
        for d in out {
            if let Some(c) = r.push(&d) {
                got = Some(c);
            }
        }
        let c = got.expect("frame from new generation accepted");
        assert_eq!(c.stream_gen, 1);
    }

    #[test]
    fn duplicate_shards_ignored() {
        let mut p = Packetizer::new(PacketizerConfig::default()).unwrap();
        let mut r = Reassembler::new();
        let f = frame(10_000, 9);
        let pk = packets(&mut p, &f, 0);
        r.push(&pk[0]);
        r.push(&pk[0]);
        assert_eq!(r.stats().shards_late_or_dup, 1);
    }

    #[test]
    fn partial_map_is_bounded_and_evicts_oldest() {
        let mut p = Packetizer::new(PacketizerConfig::default()).unwrap();
        let mut r = Reassembler::new();
        let f = frame(10_000, 4);
        for id in 0..15u32 {
            let pk = packets(&mut p, &f, id);
            assert!(r.push(&pk[0]).is_none());
        }
        assert!(r.partial.len() <= 8, "partial len={}", r.partial.len());
        assert!(r.stats().frames_lost >= 7, "lost={}", r.stats().frames_lost);
    }
}
