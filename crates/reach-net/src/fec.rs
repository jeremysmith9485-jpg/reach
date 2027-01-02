//! Video frame packetization with Reed-Solomon forward error correction.
//!
//! The sender splits each encoded frame into `k` equal data shards (last one zero-padded) and
//! computes `m` parity shards. The receiver can rebuild the frame from **any** `k` of the `k + m`
//! shards, so up to `m` lost datagrams per frame cost zero extra latency.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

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

/// Effective FEC parity permille for a frame: boosts IDR keyframes to 25-35% parity so a burst
/// of shards survives Wi-Fi/NAT tail-drop without triggering a keyframe-loss death spiral.
pub fn effective_frame_parity_permille(base_permille: u16, is_keyframe: bool) -> u32 {
    if is_keyframe {
        base_permille.clamp(250, 350) as u32
    } else {
        base_permille as u32
    }
}

/// Lightweight inter-burst datagram pacer that spreads large frames (especially keyframes) over
/// a few milliseconds instead of blasting 150-350 UDP datagrams back-to-back in <0.3ms.
#[derive(Debug, Clone, Copy)]
pub struct DatagramPacer {
    burst_packets: usize,
    inter_burst_delay: Duration,
    sent_in_burst: usize,
}

impl DatagramPacer {
    const BURST_PACKETS: usize = 8;

    pub fn for_frame(total_shards: usize, target_bps: u64, fps: u32, is_keyframe: bool) -> Self {
        if total_shards <= Self::BURST_PACKETS + 4 {
            return Self {
                burst_packets: Self::BURST_PACKETS,
                inter_burst_delay: Duration::ZERO,
                sent_in_burst: 0,
            };
        }
        let bursts = total_shards.div_ceil(Self::BURST_PACKETS).saturating_sub(1).max(1);
        let frame_period_us = 1_000_000u64 / fps.clamp(15, 144) as u64;
        let max_spread_us = if is_keyframe {
            12_000u64.min(frame_period_us * 3 / 4)
        } else {
            8_000u64.min(frame_period_us / 2)
        };
        let total_bytes = (total_shards as u64) * 1200;
        let paced_bps = target_bps.max(2_000_000).saturating_mul(5) / 2;
        let rate_spread_us = total_bytes.saturating_mul(8_000_000) / paced_bps;
        let spread_us = rate_spread_us.clamp(1_000, max_spread_us.max(1_000));
        let delay_us = (spread_us / bursts as u64).clamp(150, 1_500);
        Self {
            burst_packets: Self::BURST_PACKETS,
            inter_burst_delay: Duration::from_micros(delay_us),
            sent_in_burst: 0,
        }
    }

    pub fn inter_burst_delay(&self) -> Duration {
        self.inter_burst_delay
    }

    pub fn next_delay(&mut self) -> Option<Duration> {
        self.sent_in_burst += 1;
        if self.inter_burst_delay.is_zero() {
            return None;
        }
        if self.sent_in_burst >= self.burst_packets {
            self.sent_in_burst = 0;
            Some(self.inter_burst_delay)
        } else {
            None
        }
    }
}

struct Partial {
    header: VideoShardHeader,
    shards: Vec<Option<Vec<u8>>>,
    received: usize,
    first_seen: Instant,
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

/// `a` is newer than `b`, with u8 wrap-around.
fn newer_gen(a: u8, b: u8) -> bool {
    a != b && a.wrapping_sub(b) < 128
}

/// Encoded video frame queued between network reassembly and the decoder thread.
#[derive(Debug, Clone)]
pub struct QueuedVideoFrame {
    pub data: Vec<u8>,
    pub capture_ts_us: u64,
    pub stream_gen: u8,
    pub is_keyframe: bool,
}

struct VideoFrameQueueInner {
    queue: VecDeque<QueuedVideoFrame>,
    latest_gen: Option<u8>,
    closed: bool,
}

/// Real-time bounded queue that flushes obsolete frames on new generations or keyframes
/// and never drops an incoming IDR/keyframe when full.
pub struct VideoFrameQueue {
    inner: Mutex<VideoFrameQueueInner>,
    cv: Condvar,
    max_frames: usize,
}

impl VideoFrameQueue {
    pub fn new(max_frames: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(VideoFrameQueueInner {
                queue: VecDeque::with_capacity(max_frames.max(1)),
                latest_gen: None,
                closed: false,
            }),
            cv: Condvar::new(),
            max_frames: max_frames.max(1),
        })
    }

    /// Push a completed encoded frame.
    ///
    /// Returns `true` if accepted or intentionally ignored (stale generation / closed).
    /// Returns `false` if a non-keyframe backlog overflowed and was flushed (caller should
    /// request a fresh keyframe and wait for it).
    pub fn push(&self, frame: QueuedVideoFrame) -> bool {
        let mut g = self.inner.lock().unwrap();
        if g.closed {
            return true;
        }
        if let Some(cur_g) = g.latest_gen {
            if frame.stream_gen != cur_g {
                if !newer_gen(frame.stream_gen, cur_g) {
                    return true;
                }
                g.queue.clear();
                g.latest_gen = Some(frame.stream_gen);
            }
        } else {
            g.latest_gen = Some(frame.stream_gen);
        }
        if frame.is_keyframe {
            g.queue.clear();
        } else if g.queue.len() >= self.max_frames {
            g.queue.clear();
            return false;
        }
        g.queue.push_back(frame);
        self.cv.notify_one();
        true
    }

    /// Wait up to `timeout` for the next queued frame.
    ///
    /// Returns `Err(())` once the queue is closed and drained.
    pub fn pop_timeout(&self, timeout: Duration) -> Result<Option<QueuedVideoFrame>, ()> {
        let mut g = self.inner.lock().unwrap();
        if g.queue.is_empty() && !g.closed {
            let (ng, _) = self.cv.wait_timeout(g, timeout).unwrap();
            g = ng;
        }
        if let Some(f) = g.queue.pop_front() {
            Ok(Some(f))
        } else if g.closed {
            Err(())
        } else {
            Ok(None)
        }
    }

    pub fn close(&self) {
        let mut g = self.inner.lock().unwrap();
        g.closed = true;
        g.queue.clear();
        self.cv.notify_all();
    }
}

impl Reassembler {
    pub fn new() -> Self {
        Self { partial: BTreeMap::new(), stream_gen: None, last_delivered: None, stats: Default::default() }
    }

    pub fn stats(&self) -> ReassemblyStats {
        self.stats
    }

    /// Expire incomplete partial frames that have sat longer than `max_age` without completing.
    /// Critical on static screens where no newer frame arrives to evict a lost keyframe/tail frame.
    pub fn expire_stale(&mut self, now: Instant, max_age: Duration) -> u64 {
        let expired: Vec<u32> = self
            .partial
            .iter()
            .filter(|(_, p)| now.saturating_duration_since(p.first_seen) >= max_age)
            .map(|(&id, _)| id)
            .collect();
        for id in &expired {
            self.partial.remove(id);
        }
        let count = expired.len() as u64;
        self.stats.frames_lost += count;
        count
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

        // New encoder generation: drop everything from the old stream and ignore stale trailing shards.
        if let Some(cur_gen) = self.stream_gen {
            if h.stream_gen != cur_gen {
                if !newer_gen(h.stream_gen, cur_gen) {
                    self.stats.shards_late_or_dup += 1;
                    return None;
                }
                self.partial.clear();
                self.stream_gen = Some(h.stream_gen);
                self.last_delivered = None;
            }
        } else {
            self.stream_gen = Some(h.stream_gen);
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
            first_seen: Instant::now(),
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

    #[test]
    fn stale_generation_shards_do_not_clobber_new_generation_keyframe() {
        let mut p = Packetizer::new(PacketizerConfig::default()).unwrap();
        let mut r = Reassembler::new();
        let f_old = frame(5_000, 1);
        let f_new = frame(5_000, 2);

        let mut old_pkts = Vec::new();
        p.packetize(&f_old, FrameMeta { stream_gen: 1, ..meta(10) }, |d| old_pkts.push(d.to_vec()))
            .unwrap();
        let mut new_pkts = Vec::new();
        p.packetize(
            &f_new,
            FrameMeta { stream_gen: 2, flags: VideoFlags(VideoFlags::KEYFRAME), ..meta(0) },
            |d| new_pkts.push(d.to_vec()),
        )
        .unwrap();

        // Start partial gen-1 frame, then start gen-2 keyframe.
        assert!(r.push(&old_pkts[0]).is_none());
        assert!(r.push(&new_pkts[0]).is_none());
        assert_eq!(r.stats().frames_lost, 0, "generation cutover must not inflate frames_lost");

        // Trailing out-of-order shard from gen-1 must be ignored without wiping gen-2 partial.
        assert!(r.push(&old_pkts[1]).is_none());
        assert_eq!(r.stream_gen, Some(2));
        assert_eq!(r.stats().shards_late_or_dup, 1);

        // Remaining gen-2 shards must still assemble cleanly.
        let mut got = None;
        for d in &new_pkts[1..] {
            if let Some(c) = r.push(d) {
                got = Some(c);
            }
        }
        let c = got.expect("gen-2 keyframe should complete");
        assert_eq!(c.stream_gen, 2);
        assert_eq!(c.data, f_new);
    }

    #[test]
    fn video_frame_queue_flushes_on_keyframe_and_new_generation_and_never_drops_keyframes() {
        let q = VideoFrameQueue::new(3);
        let mk = |tag: u8, stream_gen: u8, is_keyframe: bool| QueuedVideoFrame {
            data: vec![tag],
            capture_ts_us: tag as u64,
            stream_gen,
            is_keyframe,
        };

        assert!(q.push(mk(1, 1, false)));
        assert!(q.push(mk(2, 1, false)));
        assert!(q.push(mk(3, 1, false)));
        // Overflow of non-keyframes flushes backlog and signals caller to request a keyframe.
        assert!(!q.push(mk(4, 1, false)));
        assert!(q.pop_timeout(Duration::from_millis(1)).unwrap().is_none());

        // Refill to capacity; an incoming keyframe must flush stale P-frames and be accepted.
        assert!(q.push(mk(10, 1, false)));
        assert!(q.push(mk(11, 1, false)));
        assert!(q.push(mk(12, 1, false)));
        assert!(q.push(mk(20, 1, true)));
        assert_eq!(q.pop_timeout(Duration::from_millis(1)).unwrap().unwrap().data, vec![20]);
        assert!(q.pop_timeout(Duration::from_millis(1)).unwrap().is_none());

        // New generation flushes old-generation frames; stale generation frame is ignored.
        assert!(q.push(mk(30, 2, false)));
        assert!(q.push(mk(31, 1, false))); // stale gen ignored
        assert!(q.push(mk(40, 3, true)));
        assert_eq!(q.pop_timeout(Duration::from_millis(1)).unwrap().unwrap().data, vec![40]);
        assert!(q.pop_timeout(Duration::from_millis(1)).unwrap().is_none());

        q.close();
        assert!(q.pop_timeout(Duration::from_millis(1)).is_err());
    }

    #[test]
    fn expire_stale_clears_abandoned_static_screen_partials() {
        let mut p = Packetizer::new(PacketizerConfig::default()).unwrap();
        let mut r = Reassembler::new();
        let f = frame(10_000, 5);
        let pk = packets(&mut p, &f, 7);
        assert!(r.push(&pk[0]).is_none());
        assert_eq!(r.partial.len(), 1);
        assert_eq!(r.expire_stale(Instant::now(), Duration::from_millis(500)), 0);
        let expired = r.expire_stale(
            Instant::now() + Duration::from_millis(200),
            Duration::from_millis(160),
        );
        assert_eq!(expired, 1);
        assert!(r.partial.is_empty());
        assert_eq!(r.stats().frames_lost, 1);
    }

    #[test]
    fn keyframe_fec_boost_and_datagram_pacer_behave_cleanly() {
        assert_eq!(effective_frame_parity_permille(100, false), 100);
        assert_eq!(effective_frame_parity_permille(100, true), 250);
        assert_eq!(effective_frame_parity_permille(275, true), 275);
        assert_eq!(effective_frame_parity_permille(400, true), 350);

        let mut small = DatagramPacer::for_frame(10, 10_000_000, 60, false);
        assert_eq!(small.inter_burst_delay(), Duration::ZERO);
        for _ in 0..10 {
            assert!(small.next_delay().is_none());
        }

        let mut kf = DatagramPacer::for_frame(200, 20_000_000, 60, true);
        let d = kf.inter_burst_delay();
        assert!(d >= Duration::from_micros(150) && d <= Duration::from_micros(1_500));
        let mut total_wait = Duration::ZERO;
        for _ in 0..200 {
            if let Some(w) = kf.next_delay() {
                total_wait += w;
            }
        }
        assert!(
            total_wait <= Duration::from_millis(40),
            "unexpectedly large total keyframe pacing wait: {total_wait:?}"
        );
    }
}
