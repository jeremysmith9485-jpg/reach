//! Unreliable datagram formats.
//!
//! Every datagram starts with a one-byte [`DatagramKind`]. All integers are little-endian.

use std::fmt;

/// Datagram type tag (first byte of every datagram).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DatagramKind {
    /// One shard (data or parity) of an encoded video frame.
    Video = 0x01,
    /// One Opus audio packet.
    Audio = 0x02,
    /// One client microphone Opus packet (client -> host).
    MicAudio = 0x03,
    /// Absolute pointer position (newest wins).
    MouseAbs = 0x10,
    /// Relative pointer deltas with redundancy.
    MouseRel = 0x11,
    /// Complete gamepad state snapshot (newest `seq` wins per `pad_id`).
    GamepadState = 0x12,
}

impl TryFrom<u8> for DatagramKind {
    type Error = DecodeError;
    fn try_from(v: u8) -> Result<Self, DecodeError> {
        Ok(match v {
            0x01 => Self::Video,
            0x02 => Self::Audio,
            0x03 => Self::MicAudio,
            0x10 => Self::MouseAbs,
            0x11 => Self::MouseRel,
            0x12 => Self::GamepadState,
            other => return Err(DecodeError::UnknownKind(other)),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    Empty,
    UnknownKind(u8),
    Truncated { kind: DatagramKind, need: usize, got: usize },
    Invalid(&'static str),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "empty datagram"),
            Self::UnknownKind(k) => write!(f, "unknown datagram kind 0x{k:02x}"),
            Self::Truncated { kind, need, got } => {
                write!(f, "{kind:?} datagram truncated: need {need} bytes, got {got}")
            }
            Self::Invalid(why) => write!(f, "invalid datagram: {why}"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Peek at the kind of a received datagram.
pub fn kind_of(buf: &[u8]) -> Result<DatagramKind, DecodeError> {
    DatagramKind::try_from(*buf.first().ok_or(DecodeError::Empty)?)
}

// ---------------------------------------------------------------------------------------------
// Little-endian cursor helpers
// ---------------------------------------------------------------------------------------------

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
    kind: DatagramKind,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8], kind: DatagramKind, min_len: usize) -> Result<Self, DecodeError> {
        if buf.len() < min_len {
            return Err(DecodeError::Truncated { kind, need: min_len, got: buf.len() });
        }
        if buf[0] != kind as u8 {
            return Err(DecodeError::Invalid("kind mismatch"));
        }
        Ok(Self { buf, pos: 1, kind })
    }
    fn take<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        let end = self.pos + N;
        let s = self.buf.get(self.pos..end).ok_or(DecodeError::Truncated {
            kind: self.kind,
            need: end,
            got: self.buf.len(),
        })?;
        self.pos = end;
        Ok(s.try_into().expect("slice length checked"))
    }
    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take::<1>()?[0])
    }
    fn u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_le_bytes(self.take()?))
    }
    fn i16(&mut self) -> Result<i16, DecodeError> {
        Ok(i16::from_le_bytes(self.take()?))
    }
    fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(self.take()?))
    }
    fn u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_le_bytes(self.take()?))
    }
    fn rest(self) -> &'a [u8] {
        &self.buf[self.pos..]
    }
}

// ---------------------------------------------------------------------------------------------
// Video
// ---------------------------------------------------------------------------------------------

/// Header of a video shard datagram. Followed by `shard_len` bytes of shard payload.
///
/// A frame of `frame_len` encoded bytes is split into `data_shards` equal-sized shards of
/// `shard_len` bytes (the last one zero-padded) plus `parity_shards` Reed-Solomon parity shards.
/// Shard indices `0..data_shards` are data, `data_shards..data_shards+parity_shards` are parity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoShardHeader {
    /// Monotonic frame counter (wraps).
    pub frame_id: u32,
    /// Host clock timestamp (µs) at which the frame was captured.
    pub capture_ts_us: u64,
    /// Encoder generation. Bumped whenever the encoder is re-initialised (resize, codec change),
    /// so stale shards from the previous stream can be discarded.
    pub stream_gen: u8,
    pub flags: VideoFlags,
    pub shard_index: u16,
    pub data_shards: u16,
    pub parity_shards: u16,
    pub shard_len: u16,
    /// Total length of the encoded frame (to strip padding after reassembly).
    pub frame_len: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VideoFlags(pub u8);

impl VideoFlags {
    /// Frame is a keyframe (IDR) – decodable on its own.
    pub const KEYFRAME: u8 = 1 << 0;
    /// Frame completes an intra-refresh cycle (decoder fully recovered after this frame).
    pub const RECOVERY_POINT: u8 = 1 << 1;
    /// Encoded payload is a 10-bit P010 HDR10 (Main10 / AV1 10-bit BT.2020 PQ) frame.
    pub const HDR_10BIT: u8 = 1 << 2;

    pub fn keyframe(self) -> bool {
        self.0 & Self::KEYFRAME != 0
    }
    pub fn recovery_point(self) -> bool {
        self.0 & Self::RECOVERY_POINT != 0
    }
    pub fn hdr_10bit(self) -> bool {
        self.0 & Self::HDR_10BIT != 0
    }
}

impl VideoShardHeader {
    /// Encoded header size including the kind byte.
    pub const LEN: usize = 1 + 4 + 8 + 1 + 1 + 2 + 2 + 2 + 2 + 4;

    pub fn total_shards(&self) -> u16 {
        self.data_shards + self.parity_shards
    }

    pub fn is_parity(&self) -> bool {
        self.shard_index >= self.data_shards
    }

    /// Append header + payload to `out`.
    pub fn encode(&self, payload: &[u8], out: &mut Vec<u8>) {
        debug_assert_eq!(payload.len(), self.shard_len as usize);
        out.reserve(Self::LEN + payload.len());
        out.push(DatagramKind::Video as u8);
        out.extend_from_slice(&self.frame_id.to_le_bytes());
        out.extend_from_slice(&self.capture_ts_us.to_le_bytes());
        out.push(self.stream_gen);
        out.push(self.flags.0);
        out.extend_from_slice(&self.shard_index.to_le_bytes());
        out.extend_from_slice(&self.data_shards.to_le_bytes());
        out.extend_from_slice(&self.parity_shards.to_le_bytes());
        out.extend_from_slice(&self.shard_len.to_le_bytes());
        out.extend_from_slice(&self.frame_len.to_le_bytes());
        out.extend_from_slice(payload);
    }

    /// Parse a video datagram into header and payload.
    pub fn decode(buf: &[u8]) -> Result<(Self, &[u8]), DecodeError> {
        let mut r = Reader::new(buf, DatagramKind::Video, Self::LEN)?;
        let h = Self {
            frame_id: r.u32()?,
            capture_ts_us: r.u64()?,
            stream_gen: r.u8()?,
            flags: VideoFlags(r.u8()?),
            shard_index: r.u16()?,
            data_shards: r.u16()?,
            parity_shards: r.u16()?,
            shard_len: r.u16()?,
            frame_len: r.u32()?,
        };
        let payload = r.rest();
        if payload.len() != h.shard_len as usize {
            return Err(DecodeError::Invalid("payload length != shard_len"));
        }
        if h.data_shards == 0 || h.shard_index >= h.total_shards() {
            return Err(DecodeError::Invalid("bad shard index/count"));
        }
        if h.frame_len as usize > h.data_shards as usize * h.shard_len as usize {
            return Err(DecodeError::Invalid("frame_len exceeds data capacity"));
        }
        Ok((h, payload))
    }
}

// ---------------------------------------------------------------------------------------------
// Audio
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioHeader {
    pub seq: u32,
    /// Host clock timestamp (µs) of the first sample in the packet.
    pub capture_ts_us: u64,
}

impl AudioHeader {
    pub const LEN: usize = 1 + 4 + 8;

    pub fn encode(&self, opus: &[u8], out: &mut Vec<u8>) {
        out.reserve(Self::LEN + opus.len());
        out.push(DatagramKind::Audio as u8);
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&self.capture_ts_us.to_le_bytes());
        out.extend_from_slice(opus);
    }

    pub fn decode(buf: &[u8]) -> Result<(Self, &[u8]), DecodeError> {
        let mut r = Reader::new(buf, DatagramKind::Audio, Self::LEN)?;
        let h = Self { seq: r.u32()?, capture_ts_us: r.u64()? };
        Ok((h, r.rest()))
    }
}

/// Header of a client microphone Opus datagram (client -> host).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MicAudioHeader {
    pub seq: u32,
    pub capture_ts_us: u64,
}

impl MicAudioHeader {
    pub const LEN: usize = 1 + 4 + 8;

    pub fn encode(&self, opus: &[u8], out: &mut Vec<u8>) {
        out.reserve(Self::LEN + opus.len());
        out.push(DatagramKind::MicAudio as u8);
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&self.capture_ts_us.to_le_bytes());
        out.extend_from_slice(opus);
    }

    pub fn decode(buf: &[u8]) -> Result<(Self, &[u8]), DecodeError> {
        let mut r = Reader::new(buf, DatagramKind::MicAudio, Self::LEN)?;
        let h = Self { seq: r.u32()?, capture_ts_us: r.u64()? };
        Ok((h, r.rest()))
    }
}

// ---------------------------------------------------------------------------------------------
// Mouse
// ---------------------------------------------------------------------------------------------

/// Absolute pointer position, normalised to the host display: `0` = left/top edge,
/// `u16::MAX` = right/bottom edge. Newest `seq` wins; older ones are dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseAbs {
    pub seq: u32,
    pub x: u16,
    pub y: u16,
}

impl MouseAbs {
    pub const LEN: usize = 1 + 4 + 2 + 2;

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(DatagramKind::MouseAbs as u8);
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&self.x.to_le_bytes());
        out.extend_from_slice(&self.y.to_le_bytes());
    }

    pub fn decode(buf: &[u8]) -> Result<Self, DecodeError> {
        let mut r = Reader::new(buf, DatagramKind::MouseAbs, Self::LEN)?;
        Ok(Self { seq: r.u32()?, x: r.u16()?, y: r.u16()? })
    }
}

/// Relative pointer motion with redundancy.
///
/// Each datagram carries the newest delta (with sequence number `newest_seq`) plus up to
/// [`MouseRel::MAX_DELTAS`]` - 1` previous deltas (`newest_seq - 1`, `newest_seq - 2`, ...), so a
/// lost datagram is recovered by the next one without a retransmit round-trip. The receiver
/// applies every delta whose sequence number is newer than the last one it applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MouseRel {
    pub newest_seq: u32,
    /// Deltas, newest first: `deltas[i]` has sequence number `newest_seq - i`.
    pub deltas: Vec<(i16, i16)>,
}

impl MouseRel {
    pub const MAX_DELTAS: usize = 16;
    const FIXED: usize = 1 + 4 + 1;

    pub fn encode(&self, out: &mut Vec<u8>) {
        let n = self.deltas.len().min(Self::MAX_DELTAS);
        out.push(DatagramKind::MouseRel as u8);
        out.extend_from_slice(&self.newest_seq.to_le_bytes());
        out.push(n as u8);
        for &(dx, dy) in &self.deltas[..n] {
            out.extend_from_slice(&dx.to_le_bytes());
            out.extend_from_slice(&dy.to_le_bytes());
        }
    }

    pub fn decode(buf: &[u8]) -> Result<Self, DecodeError> {
        let mut r = Reader::new(buf, DatagramKind::MouseRel, Self::FIXED)?;
        let newest_seq = r.u32()?;
        let n = r.u8()? as usize;
        if n == 0 || n > Self::MAX_DELTAS {
            return Err(DecodeError::Invalid("bad delta count"));
        }
        let mut deltas = Vec::with_capacity(n);
        for _ in 0..n {
            deltas.push((r.i16()?, r.i16()?));
        }
        Ok(Self { newest_seq, deltas })
    }

    /// Return the deltas the receiver has not applied yet, oldest first, given the last applied
    /// sequence number. Handles `u32` wrap-around.
    pub fn unseen_since(&self, last_applied: u32) -> impl Iterator<Item = (i16, i16)> + '_ {
        let unseen = self.newest_seq.wrapping_sub(last_applied);
        // Treat "behind" (huge wrapping distance) as nothing new.
        let unseen = if unseen > u32::MAX / 2 { 0 } else { unseen as usize };
        let take = unseen.min(self.deltas.len());
        self.deltas[..take].iter().rev().copied()
    }
}

// ---------------------------------------------------------------------------------------------
// Gamepad
// ---------------------------------------------------------------------------------------------

/// Compact XInput/XUSB-compatible gamepad snapshot carried over unreliable QUIC datagrams.
///
/// Always 18 bytes on the wire: `[kind(1), pad_id(1), seq(4 LE), buttons(2 LE), lt(1), rt(1),
/// lx(2 LE), ly(2 LE), rx(2 LE), ry(2 LE)]`. Newest `seq` wins per `pad_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GamepadStateDatagram {
    pub pad_id: u8,
    pub seq: u32,
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub thumb_lx: i16,
    pub thumb_ly: i16,
    pub thumb_rx: i16,
    pub thumb_ry: i16,
}

impl GamepadStateDatagram {
    pub const FIXED: usize = 1 + 1 + 4 + 2 + 1 + 1 + 2 * 4;

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.reserve(Self::FIXED);
        out.push(DatagramKind::GamepadState as u8);
        out.push(self.pad_id);
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&self.buttons.to_le_bytes());
        out.push(self.left_trigger);
        out.push(self.right_trigger);
        out.extend_from_slice(&self.thumb_lx.to_le_bytes());
        out.extend_from_slice(&self.thumb_ly.to_le_bytes());
        out.extend_from_slice(&self.thumb_rx.to_le_bytes());
        out.extend_from_slice(&self.thumb_ry.to_le_bytes());
    }

    pub fn decode(buf: &[u8]) -> Result<Self, DecodeError> {
        let mut r = Reader::new(buf, DatagramKind::GamepadState, Self::FIXED)?;
        Ok(Self {
            pad_id: r.u8()?,
            seq: r.u32()?,
            buttons: r.u16()?,
            left_trigger: r.u8()?,
            right_trigger: r.u8()?,
            thumb_lx: r.i16()?,
            thumb_ly: r.i16()?,
            thumb_rx: r.i16()?,
            thumb_ry: r.i16()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_roundtrip() {
        let h = VideoShardHeader {
            frame_id: 42,
            capture_ts_us: 123_456_789,
            stream_gen: 3,
            flags: VideoFlags(VideoFlags::KEYFRAME | VideoFlags::HDR_10BIT),
            shard_index: 5,
            data_shards: 10,
            parity_shards: 2,
            shard_len: 8,
            frame_len: 75,
        };
        let mut buf = Vec::new();
        h.encode(&[9u8; 8], &mut buf);
        assert_eq!(buf.len(), VideoShardHeader::LEN + 8);
        assert_eq!(kind_of(&buf).unwrap(), DatagramKind::Video);
        let (h2, p) = VideoShardHeader::decode(&buf).unwrap();
        assert_eq!(h, h2);
        assert_eq!(p, &[9u8; 8]);
        assert!(h2.flags.keyframe());
        assert!(h2.flags.hdr_10bit());
    }

    #[test]
    fn video_rejects_bad_lengths() {
        let h = VideoShardHeader {
            frame_id: 1,
            capture_ts_us: 0,
            stream_gen: 0,
            flags: VideoFlags::default(),
            shard_index: 0,
            data_shards: 1,
            parity_shards: 0,
            shard_len: 4,
            frame_len: 4,
        };
        let mut buf = Vec::new();
        h.encode(&[0; 4], &mut buf);
        buf.pop();
        assert!(VideoShardHeader::decode(&buf).is_err());
        assert!(VideoShardHeader::decode(&buf[..3]).is_err());
    }

    #[test]
    fn audio_roundtrip() {
        let h = AudioHeader { seq: 7, capture_ts_us: 99 };
        let mut buf = Vec::new();
        h.encode(b"opus", &mut buf);
        let (h2, p) = AudioHeader::decode(&buf).unwrap();
        assert_eq!(h, h2);
        assert_eq!(p, b"opus");

        let mh = MicAudioHeader { seq: 42, capture_ts_us: 123_456 };
        buf.clear();
        mh.encode(b"mic-opus", &mut buf);
        assert_eq!(kind_of(&buf).unwrap(), DatagramKind::MicAudio);
        let (mh2, mp) = MicAudioHeader::decode(&buf).unwrap();
        assert_eq!(mh, mh2);
        assert_eq!(mp, b"mic-opus");
    }

    #[test]
    fn mouse_abs_roundtrip() {
        let m = MouseAbs { seq: 1, x: 0, y: u16::MAX };
        let mut buf = Vec::new();
        m.encode(&mut buf);
        assert_eq!(MouseAbs::decode(&buf).unwrap(), m);
    }

    #[test]
    fn mouse_rel_redundancy() {
        // Sender has produced deltas with seq 1..=5; datagram carries 5,4,3.
        let m = MouseRel { newest_seq: 5, deltas: vec![(5, 0), (4, 0), (3, 0)] };
        let mut buf = Vec::new();
        m.encode(&mut buf);
        let m2 = MouseRel::decode(&buf).unwrap();
        assert_eq!(m, m2);
        // Receiver last applied seq 2 (datagram with 3 was lost): gets 3,4,5 oldest first.
        assert_eq!(m2.unseen_since(2).collect::<Vec<_>>(), vec![(3, 0), (4, 0), (5, 0)]);
        // Already up to date.
        assert_eq!(m2.unseen_since(5).count(), 0);
        // Stale datagram arriving late.
        assert_eq!(m2.unseen_since(9).count(), 0);
        // Gap larger than redundancy: apply what we have.
        assert_eq!(m2.unseen_since(0).count(), 3);
    }

    #[test]
    fn mouse_rel_wraparound() {
        let m = MouseRel { newest_seq: 1, deltas: vec![(1, 1), (0, 0), (-1, -1)] };
        // seq 1, 0, u32::MAX ; last applied u32::MAX - 1
        assert_eq!(m.unseen_since(u32::MAX - 1).count(), 3);
        assert_eq!(m.unseen_since(u32::MAX).count(), 2);
    }

    #[test]
    fn gamepad_state_roundtrip() {
        let g = GamepadStateDatagram {
            pad_id: 2,
            seq: 99_123,
            buttons: 0xF001,
            left_trigger: 128,
            right_trigger: 255,
            thumb_lx: i16::MIN,
            thumb_ly: i16::MAX,
            thumb_rx: -1234,
            thumb_ry: 4321,
        };
        let mut buf = Vec::new();
        g.encode(&mut buf);
        assert_eq!(buf.len(), GamepadStateDatagram::FIXED);
        assert_eq!(buf.len(), 18);
        assert_eq!(kind_of(&buf).unwrap(), DatagramKind::GamepadState);
        assert_eq!(GamepadStateDatagram::decode(&buf).unwrap(), g);

        assert!(matches!(
            GamepadStateDatagram::decode(&buf[..buf.len() - 1]),
            Err(DecodeError::Truncated { kind: DatagramKind::GamepadState, need: 18, got: 17 })
        ));
    }
}
