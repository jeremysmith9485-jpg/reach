//! Binary wire protocol and chunk bitmap helpers for `reach-files`.

use anyhow::{bail, Context, Result};
use iroh::endpoint::{RecvStream, SendStream};
use serde::{Deserialize, Serialize};

/// 4-byte stream magic identifying a file-transfer control stream (`RFIL`).
pub const STREAM_MAGIC_FILE_CTRL: [u8; 4] = *b"RFIL";
/// 4-byte stream magic identifying a parallel file-chunk stream (`RCHK`).
pub const STREAM_MAGIC_FILE_CHUNK: [u8; 4] = *b"RCHK";
/// 4-byte stream magic identifying an on-demand clipboard file pull stream (`RCFL`).
pub const STREAM_MAGIC_CLIP_FILE: [u8; 4] = *b"RCFL";

/// QUIC send-stream priority for file transfers.
/// Lower than default `0` (control stream) and QUIC datagrams so video/audio/input never starve.
pub const FILE_STREAM_PRIORITY: i32 = -100;

/// QUIC send-stream priority for on-demand lazy clipboard file pulls.
/// Higher than bulk transfers (`-100`) so interactive Ctrl+V pastes feel snappy, still below control/video.
pub const CLIP_FILE_STREAM_PRIORITY: i32 = -60;

/// Chunk size for parallel transfer & partial-file resume (512 KiB).
pub const CHUNK_SIZE: usize = 512 * 1024;

/// Maximum concurrent QUIC chunk streams opened per file transfer.
pub const PARALLEL_CHUNK_STREAMS: usize = 4;

/// Safety upper bound per transferred file (64 GiB).
pub const MAX_FILE_SIZE: u64 = 64 * 1024 * 1024 * 1024;

/// Safety cap on length-prefixed postcard control frames (2 MiB, fits huge bitmaps safely).
pub const MAX_CTRL_MSG_LEN: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum FileTransferPurpose {
    #[default]
    Standard,
    /// Initiated by dropping a file onto the remote desktop window (Inbox + OS drop/clipboard staging).
    WindowDrop,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileOffer {
    pub transfer_id: u64,
    pub file_name: String,
    pub total_size: u64,
    pub chunk_size: u32,
    pub total_chunks: u32,
    pub blake3_hash: [u8; 32],
    #[serde(default)]
    pub purpose: FileTransferPurpose,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipFileRequest {
    pub offer_id: u64,
    pub file_id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipFileResponse {
    Ok { size: u64 },
    Err { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileOfferReply {
    Accepted {
        already_have_bitmap: Vec<u8>,
        resumed_bytes: u64,
    },
    AlreadyComplete {
        saved_name: String,
    },
    Rejected {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkHeader {
    pub transfer_id: u64,
    pub chunk_idx: u32,
    pub chunk_len: u32,
    pub chunk_blake3: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkStreamAck {
    pub received_chunks: u32,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileControlMsg {
    Finish,
    Cancel,
    Verified { saved_name: String },
    Failed { reason: String },
}

pub fn bitmap_len(total_chunks: u32) -> usize {
    (total_chunks as usize).div_ceil(8)
}

pub fn bitmap_get(bm: &[u8], idx: u32) -> bool {
    let byte_idx = (idx / 8) as usize;
    let bit = (idx % 8) as u8;
    bm.get(byte_idx).is_some_and(|b| (b & (1 << bit)) != 0)
}

pub fn bitmap_set(bm: &mut [u8], idx: u32) {
    let byte_idx = (idx / 8) as usize;
    let bit = (idx % 8) as u8;
    if let Some(slot) = bm.get_mut(byte_idx) {
        *slot |= 1 << bit;
    }
}

pub fn bitmap_missing_indices(bm: &[u8], total_chunks: u32) -> Vec<u32> {
    (0..total_chunks).filter(|&i| !bitmap_get(bm, i)).collect()
}

pub fn expected_chunk_len(chunk_idx: u32, total_chunks: u32, chunk_size: u32, total_size: u64) -> u32 {
    if total_chunks == 0 || chunk_idx >= total_chunks {
        return 0;
    }
    let offset = (chunk_idx as u64) * (chunk_size as u64);
    let rem = total_size.saturating_sub(offset);
    rem.min(chunk_size as u64) as u32
}

pub fn bitmap_received_bytes(
    bm: &[u8],
    total_chunks: u32,
    chunk_size: u32,
    total_size: u64,
) -> u64 {
    let mut sum = 0u64;
    for idx in 0..total_chunks {
        if bitmap_get(bm, idx) {
            sum += expected_chunk_len(idx, total_chunks, chunk_size, total_size) as u64;
        }
    }
    sum
}

pub fn blake3_hex(hash: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for b in hash {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub async fn write_msg<T: Serialize>(send: &mut SendStream, msg: &T) -> Result<()> {
    let body = postcard::to_allocvec(msg).context("encode file control message")?;
    if body.len() > MAX_CTRL_MSG_LEN {
        bail!("control message exceeds MAX_CTRL_MSG_LEN: {}", body.len());
    }
    let len_bytes = (body.len() as u32).to_le_bytes();
    send.write_all(&len_bytes).await.context("write msg length")?;
    send.write_all(&body).await.context("write msg body")?;
    Ok(())
}

pub async fn read_msg<T: for<'de> Deserialize<'de>>(recv: &mut RecvStream) -> Result<T> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf)
        .await
        .context("read msg length")?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_CTRL_MSG_LEN {
        bail!("invalid file control message length: {len}");
    }
    let mut body = vec![0u8; len];
    recv.read_exact(&mut body).await.context("read msg body")?;
    postcard::from_bytes(&body).context("decode file control message")
}

/// Read an optional length-prefixed header on a chunk stream; returns `Ok(None)` on clean EOF.
pub async fn read_chunk_header_opt(recv: &mut RecvStream) -> Result<Option<ChunkHeader>> {
    let mut len_buf = [0u8; 4];
    match recv.read_exact(&mut len_buf).await {
        Ok(()) => {}
        Err(iroh::endpoint::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(e) => return Err(anyhow::anyhow!("read chunk header length: {e}")),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > 4096 {
        bail!("invalid chunk header length: {len}");
    }
    let mut body = vec![0u8; len];
    recv.read_exact(&mut body)
        .await
        .context("read chunk header body")?;
    let hdr = postcard::from_bytes(&body).context("decode ChunkHeader")?;
    Ok(Some(hdr))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitmap_tracks_received_chunks_and_missing_list() {
        let mut bm = vec![0u8; bitmap_len(11)];
        assert_eq!(bm.len(), 2);
        bitmap_set(&mut bm, 0);
        bitmap_set(&mut bm, 3);
        bitmap_set(&mut bm, 10);

        assert!(bitmap_get(&bm, 0));
        assert!(!bitmap_get(&bm, 1));
        assert!(bitmap_get(&bm, 3));
        assert!(bitmap_get(&bm, 10));

        assert_eq!(
            bitmap_missing_indices(&bm, 11),
            vec![1, 2, 4, 5, 6, 7, 8, 9]
        );

        let chunk_sz = 1000u32;
        let total_sz = 10_250u64; // chunks 0..9 = 1000B, chunk 10 = 250B
        assert_eq!(bitmap_received_bytes(&bm, 11, chunk_sz, total_sz), 2250);
    }
}
