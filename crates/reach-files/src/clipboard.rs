//! Bidirectional text, PNG image, and lazy clipboard file synchronization over dedicated
//! low-priority QUIC streams (`RCLP` priority `-50`, `RCFL` priority `-60`), with canonical BLAKE3 echo prevention.

use std::collections::{HashMap, VecDeque};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use anyhow::{bail, Context, Result};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::engine::{format_bytes, TransferDirection};
use crate::protocol::{
    read_msg, write_msg, ClipFileRequest, ClipFileResponse, CLIP_FILE_STREAM_PRIORITY,
    STREAM_MAGIC_CLIP_FILE,
};
use crate::sandbox::{sanitize_filename, unique_destination_path};

/// 4-byte stream magic identifying a bidirectional clipboard sync stream (`RCLP`).
pub const STREAM_MAGIC_CLIPBOARD: [u8; 4] = *b"RCLP";

/// QUIC send-stream priority for clipboard updates.
/// Strictly lower than control (`0`) & datagrams, higher than bulk files (`-100`).
pub const CLIPBOARD_STREAM_PRIORITY: i32 = -50;

/// Maximum serialized clipboard payload accepted on the wire (24 MiB).
pub const MAX_CLIPBOARD_BYTES: usize = 24 * 1024 * 1024;

/// Maximum allowed clipboard image width or height in pixels.
pub const MAX_CLIPBOARD_IMAGE_DIM: u32 = 8192;

/// Maximum number of files offered in a single lazy clipboard `FileList`.
pub const MAX_CLIPBOARD_FILE_COUNT: usize = 64;

/// Maximum size of a single lazily pulled clipboard file (4 GiB).
pub const MAX_CLIPBOARD_LAZY_FILE_SIZE: u64 = 4 * 1024 * 1024 * 1024;

const KNOWN_HASH_HISTORY: usize = 8;
const MAX_LOCAL_FILE_OFFERS: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardFileEntry {
    pub id: u64,
    pub name: String,
    pub size: u64,
    pub modified_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFileOffer {
    pub offer_id: u64,
    pub files: Vec<ClipboardFileEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardPayload {
    Text(String),
    ImagePng {
        width: u32,
        height: u32,
        png: Vec<u8>,
    },
    FileList {
        offer_id: u64,
        files: Vec<ClipboardFileEntry>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardWireMsg {
    pub seq: u64,
    pub canonical_hash: [u8; 32],
    pub payload: ClipboardPayload,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingClipboard {
    pub seq: u64,
    pub canonical_hash: [u8; 32],
    pub payload: ClipboardPayload,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClipboardStatusSnapshot {
    pub enabled: bool,
    pub last_direction: Option<TransferDirection>,
    pub last_summary: String,
    pub synced_count: u64,
    pub remote_file_count: usize,
    pub remote_file_names: Vec<String>,
    pub lazy_pulls_completed: u64,
}

/// Canonical BLAKE3 digest for a list of offered clipboard files (sanitized name, size, mtime).
/// Deliberately excludes local file paths and ephemeral `offer_id` so echo suppression works cross-OS.
pub fn hash_clipboard_files(entries: &[ClipboardFileEntry]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"F");
    h.update(&(entries.len() as u32).to_le_bytes());
    for entry in entries {
        h.update(&(entry.name.len() as u32).to_le_bytes());
        h.update(entry.name.as_bytes());
        h.update(&entry.size.to_le_bytes());
        h.update(&entry.modified_unix.to_le_bytes());
    }
    *h.finalize().as_bytes()
}

/// Inspect existing regular files and build sanitized `ClipboardFileEntry` metadata + canonical hash.
pub fn inspect_files_for_clipboard(paths: &[PathBuf]) -> Option<([u8; 32], Vec<(ClipboardFileEntry, PathBuf)>)> {
    let mut items = Vec::new();
    for path in paths.iter().take(MAX_CLIPBOARD_FILE_COUNT) {
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let size = meta.len();
        if size > MAX_CLIPBOARD_LAZY_FILE_SIZE {
            continue;
        }
        let raw_name = path.file_name()?.to_str()?;
        let name = sanitize_filename(raw_name);
        let modified_unix = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let id = (items.len() as u64) + 1;
        items.push((
            ClipboardFileEntry {
                id,
                name,
                size,
                modified_unix,
            },
            path.clone(),
        ));
    }
    if items.is_empty() {
        return None;
    }
    let entries: Vec<ClipboardFileEntry> = items.iter().map(|(e, _)| e.clone()).collect();
    let hash = hash_clipboard_files(&entries);
    Some((hash, items))
}

/// Canonical BLAKE3 digest for UTF-8 clipboard text.
pub fn hash_clipboard_text(text: &str) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"T");
    h.update(text.as_bytes());
    *h.finalize().as_bytes()
}

/// Canonical BLAKE3 digest for tightly-packed RGBA8 pixel buffers (`w_le || h_le || rgba`).
pub fn hash_clipboard_rgba(width: u32, height: u32, rgba: &[u8]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"I");
    h.update(&width.to_le_bytes());
    h.update(&height.to_le_bytes());
    h.update(rgba);
    *h.finalize().as_bytes()
}

/// BLAKE3 digest of raw PNG bytes (used alongside pixel hash to suppress re-encoding loops).
pub fn hash_clipboard_png(png: &[u8]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"P");
    h.update(png);
    *h.finalize().as_bytes()
}

/// Encode tightly-packed RGBA8 pixels into a fast PNG byte vector.
pub fn encode_rgba_to_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    if width == 0 || height == 0 || width > MAX_CLIPBOARD_IMAGE_DIM || height > MAX_CLIPBOARD_IMAGE_DIM
    {
        bail!("clipboard image dimensions out of bounds: {width}x{height}");
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .context("clipboard image byte size overflow")?;
    if rgba.len() != expected {
        bail!(
            "clipboard RGBA buffer length {} != expected {} ({width}x{height}x4)",
            rgba.len(),
            expected
        );
    }

    let mut out = Vec::with_capacity((expected / 4).max(1024));
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut writer = enc.write_header().context("write PNG header")?;
        writer.write_image_data(rgba).context("write PNG pixels")?;
    }
    Ok(out)
}

/// Decode a PNG image (grayscale/RGB/indexed/16-bit) into tightly-packed 8-bit `(width, height, rgba)`.
pub fn decode_png_to_rgba(png_bytes: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    if png_bytes.is_empty() || png_bytes.len() > MAX_CLIPBOARD_BYTES {
        bail!("invalid clipboard PNG size: {} bytes", png_bytes.len());
    }
    let mut dec = png::Decoder::new(Cursor::new(png_bytes));
    dec.set_transformations(
        png::Transformations::EXPAND
            | png::Transformations::STRIP_16
            | png::Transformations::ALPHA,
    );
    let mut reader = dec.read_info().context("read PNG info")?;
    let info = reader.info();
    let w = info.width;
    let h = info.height;
    if w == 0 || h == 0 || w > MAX_CLIPBOARD_IMAGE_DIM || h > MAX_CLIPBOARD_IMAGE_DIM {
        bail!("decoded PNG dimensions out of bounds: {w}x{h}");
    }

    let buf_size = reader
        .output_buffer_size()
        .context("unsupported PNG output buffer size")?;
    let mut raw = vec![0u8; buf_size];
    let frame = reader.next_frame(&mut raw).context("decode PNG frame")?;
    let used = &raw[..frame.buffer_size()];
    let px_count = (w as usize)
        .checked_mul(h as usize)
        .context("pixel count overflow")?;

    let rgba = match frame.color_type {
        png::ColorType::Rgba => {
            if used.len() != px_count * 4 {
                bail!("unexpected RGBA PNG buffer length");
            }
            used.to_vec()
        }
        png::ColorType::Rgb => {
            if used.len() != px_count * 3 {
                bail!("unexpected RGB PNG buffer length");
            }
            let mut out = Vec::with_capacity(px_count * 4);
            for rgb in used.chunks_exact(3) {
                out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            if used.len() != px_count * 2 {
                bail!("unexpected GrayscaleAlpha PNG buffer length");
            }
            let mut out = Vec::with_capacity(px_count * 4);
            for ga in used.chunks_exact(2) {
                out.extend_from_slice(&[ga[0], ga[0], ga[0], ga[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            if used.len() != px_count {
                bail!("unexpected Grayscale PNG buffer length");
            }
            let mut out = Vec::with_capacity(px_count * 4);
            for &g in used {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        other => bail!("unsupported PNG color type after transform: {other:?}"),
    };

    Ok((w, h, rgba))
}

fn summarize_payload(payload: &ClipboardPayload) -> String {
    match payload {
        ClipboardPayload::Text(s) => {
            let chars = s.chars().count();
            let preview: String = s.chars().take(28).map(|c| if c == '\n' || c == '\r' { ' ' } else { c }).collect();
            if chars > 28 {
                format!("Text ({chars} chars): \"{preview}...\"")
            } else {
                format!("Text ({chars} chars): \"{preview}\"")
            }
        }
        ClipboardPayload::ImagePng { width, height, png } => {
            format!("Image {width}x{height} ({})", format_bytes(png.len() as u64))
        }
        ClipboardPayload::FileList { files, .. } => {
            let total: u64 = files.iter().map(|f| f.size).sum();
            if files.len() == 1 {
                format!("File ready (lazy): {} ({})", files[0].name, format_bytes(total))
            } else {
                format!("{} files ready (lazy, {})", files.len(), format_bytes(total))
            }
        }
    }
}

/// Shared bidirectional clipboard sync state, hash deduplication, lazy file offers, and QUIC `RCLP`/`RCFL` handlers.
#[derive(Debug)]
pub struct ClipboardSyncManager {
    enabled: AtomicBool,
    next_seq: AtomicU64,
    next_offer_id: AtomicU64,
    known_hashes: Mutex<VecDeque<[u8; 32]>>,
    pending_incoming: Mutex<Option<IncomingClipboard>>,
    last_direction: Mutex<Option<TransferDirection>>,
    last_summary: Mutex<String>,
    synced_count: AtomicU64,
    local_file_offers: Mutex<HashMap<(u64, u64), (PathBuf, bool)>>,
    local_offer_order: Mutex<VecDeque<(u64, Vec<u64>)>>,
    remote_file_offer: Mutex<Option<RemoteFileOffer>>,
    fetched_cache: Mutex<HashMap<(u64, u64), PathBuf>>,
    in_flight_fetches: Mutex<HashMap<(u64, u64), Arc<tokio::sync::Mutex<()>>>>,
    next_tmp_seq: AtomicU64,
    lazy_pulls_completed: AtomicU64,
    last_remote_url: Mutex<Option<(u64, String)>>,
}

impl Default for ClipboardSyncManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardSyncManager {
    pub fn new() -> Self {
        Self {
            enabled: AtomicBool::new(true),
            next_seq: AtomicU64::new(1),
            next_offer_id: AtomicU64::new(1),
            known_hashes: Mutex::new(VecDeque::with_capacity(KNOWN_HASH_HISTORY)),
            pending_incoming: Mutex::new(None),
            last_direction: Mutex::new(None),
            last_summary: Mutex::new("Ready — copy text, an image, or files on either device".into()),
            synced_count: AtomicU64::new(0),
            local_file_offers: Mutex::new(HashMap::new()),
            local_offer_order: Mutex::new(VecDeque::with_capacity(MAX_LOCAL_FILE_OFFERS)),
            remote_file_offer: Mutex::new(None),
            fetched_cache: Mutex::new(HashMap::new()),
            in_flight_fetches: Mutex::new(HashMap::new()),
            next_tmp_seq: AtomicU64::new(1),
            lazy_pulls_completed: AtomicU64::new(0),
            last_remote_url: Mutex::new(None),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
        if !enabled {
            *self.pending_incoming.lock().unwrap() = None;
            *self.remote_file_offer.lock().unwrap() = None;
            *self.last_remote_url.lock().unwrap() = None;
        }
    }

    pub fn status(&self) -> ClipboardStatusSnapshot {
        let remote_offer = self.remote_file_offer.lock().unwrap().clone();
        let (remote_file_count, remote_file_names) = match remote_offer {
            Some(off) => {
                let names = off.files.iter().map(|f| f.name.clone()).collect();
                (off.files.len(), names)
            }
            None => (0, Vec::new()),
        };
        ClipboardStatusSnapshot {
            enabled: self.is_enabled(),
            last_direction: *self.last_direction.lock().unwrap(),
            last_summary: self.last_summary.lock().unwrap().clone(),
            synced_count: self.synced_count.load(Ordering::Relaxed),
            remote_file_count,
            remote_file_names,
            lazy_pulls_completed: self.lazy_pulls_completed.load(Ordering::Relaxed),
        }
    }

    pub fn remote_file_offer(&self) -> Option<RemoteFileOffer> {
        self.remote_file_offer.lock().unwrap().clone()
    }

    /// Return the most recent `http(s)://` URL received over remote clipboard sync `(seq, url)`.
    pub fn latest_remote_url(&self) -> Option<(u64, String)> {
        self.last_remote_url.lock().unwrap().clone()
    }

    /// Update the active remote lazy file offer (used by drag-out offers and UI status).
    pub fn set_remote_file_offer(&self, offer_id: u64, files: Vec<ClipboardFileEntry>) {
        if files.is_empty() {
            *self.remote_file_offer.lock().unwrap() = None;
        } else {
            *self.remote_file_offer.lock().unwrap() = Some(RemoteFileOffer { offer_id, files });
        }
    }

    fn store_offer_items(
        &self,
        items: Vec<(ClipboardFileEntry, PathBuf)>,
        is_dnd: bool,
    ) -> (u64, Vec<ClipboardFileEntry>) {
        let offer_id = self.next_offer_id.fetch_add(1, Ordering::Relaxed);
        let mut entries = Vec::with_capacity(items.len());
        let mut file_ids = Vec::with_capacity(items.len());
        {
            let mut map = self.local_file_offers.lock().unwrap();
            let mut order = self.local_offer_order.lock().unwrap();
            for (entry, path) in items {
                file_ids.push(entry.id);
                map.insert((offer_id, entry.id), (path, is_dnd));
                entries.push(entry);
            }
            order.push_back((offer_id, file_ids));
            while order.len() > MAX_LOCAL_FILE_OFFERS {
                if let Some((old_offer, old_ids)) = order.pop_front() {
                    for fid in old_ids {
                        map.remove(&(old_offer, fid));
                    }
                }
            }
        }
        (offer_id, entries)
    }

    /// Inspect `paths` and, if clipboard sync is enabled and the canonical file-list digest is new,
    /// register them for lazy `RCFL` pull and return `(canonical_hash, offer_id, entries)` to advertise.
    pub fn prepare_local_file_offer(
        &self,
        paths: &[PathBuf],
    ) -> Option<([u8; 32], u64, Vec<ClipboardFileEntry>)> {
        let (hash, items) = inspect_files_for_clipboard(paths)?;
        if !self.mark_local_and_check_send(hash, None) {
            return None;
        }
        let (offer_id, entries) = self.store_offer_items(items, false);
        Some((hash, offer_id, entries))
    }

    /// Register local files for lazy `RCFL` pull during drag-and-drop without modifying clipboard `known_hashes`.
    pub fn register_local_file_offer(
        &self,
        paths: &[PathBuf],
    ) -> Option<(u64, Vec<ClipboardFileEntry>)> {
        let (_hash, items) = inspect_files_for_clipboard(paths)?;
        Some(self.store_offer_items(items, true))
    }

    /// Remember `canonical_hash` (and optional `secondary_hash`, e.g. PNG digest) to prevent echoes.
    pub fn record_known_hash(&self, canonical_hash: [u8; 32], secondary_hash: Option<[u8; 32]>) {
        let mut q = self.known_hashes.lock().unwrap();
        push_unique_hash(&mut q, canonical_hash);
        if let Some(sec) = secondary_hash {
            push_unique_hash(&mut q, sec);
        }
    }

    pub fn is_known_hash(&self, hash: &[u8; 32]) -> bool {
        self.known_hashes.lock().unwrap().contains(hash)
    }

    /// Check if `canonical_hash` (or `secondary_hash`) is new local content. If enabled and unseen,
    /// records it immediately and returns `true` so the caller should push it to the remote peer.
    pub fn mark_local_and_check_send(
        &self,
        canonical_hash: [u8; 32],
        secondary_hash: Option<[u8; 32]>,
    ) -> bool {
        if !self.is_enabled() {
            return false;
        }
        let mut q = self.known_hashes.lock().unwrap();
        if q.contains(&canonical_hash) || secondary_hash.is_some_and(|s| q.contains(&s)) {
            return false;
        }
        push_unique_hash(&mut q, canonical_hash);
        if let Some(sec) = secondary_hash {
            push_unique_hash(&mut q, sec);
        }
        true
    }

    /// Pop the latest incoming remote clipboard update waiting to be written to the local OS clipboard.
    pub fn take_incoming(&self) -> Option<IncomingClipboard> {
        self.pending_incoming.lock().unwrap().take()
    }

    /// Send a clipboard update over a dedicated low-priority `RCLP` QUIC bi-stream.
    pub async fn send_payload(
        &self,
        conn: &Connection,
        canonical_hash: [u8; 32],
        secondary_hash: Option<[u8; 32]>,
        payload: ClipboardPayload,
    ) -> Result<bool> {
        if !self.is_enabled() {
            return Ok(false);
        }

        match &payload {
            ClipboardPayload::Text(s) => {
                if s.is_empty() || s.len() > MAX_CLIPBOARD_BYTES {
                    return Ok(false);
                }
            }
            ClipboardPayload::ImagePng { width, height, png } => {
                if *width == 0
                    || *height == 0
                    || *width > MAX_CLIPBOARD_IMAGE_DIM
                    || *height > MAX_CLIPBOARD_IMAGE_DIM
                    || png.is_empty()
                    || png.len() > MAX_CLIPBOARD_BYTES
                {
                    return Ok(false);
                }
            }
            ClipboardPayload::FileList { files, .. } => {
                if files.is_empty()
                    || files.len() > MAX_CLIPBOARD_FILE_COUNT
                    || files.iter().any(|f| f.name.is_empty() || f.size > MAX_CLIPBOARD_LAZY_FILE_SIZE)
                {
                    return Ok(false);
                }
            }
        }

        self.record_known_hash(canonical_hash, secondary_hash);
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let summary = summarize_payload(&payload);
        let msg = ClipboardWireMsg {
            seq,
            canonical_hash,
            payload,
        };
        let encoded = postcard::to_allocvec(&msg).context("encode ClipboardWireMsg")?;
        if encoded.len() > MAX_CLIPBOARD_BYTES + 4096 {
            bail!("clipboard wire frame exceeds cap ({} bytes)", encoded.len());
        }

        let (mut send, _recv) = conn.open_bi().await.context("open RCLP bi-stream")?;
        let _ = send.set_priority(CLIPBOARD_STREAM_PRIORITY);
        send.write_all(&STREAM_MAGIC_CLIPBOARD)
            .await
            .context("write RCLP magic")?;
        send.write_all(&(encoded.len() as u32).to_le_bytes())
            .await
            .context("write clipboard frame length")?;
        send.write_all(&encoded)
            .await
            .context("write clipboard frame body")?;
        send.finish().context("finish RCLP send stream")?;

        *self.last_direction.lock().unwrap() = Some(TransferDirection::Send);
        *self.last_summary.lock().unwrap() = summary;
        self.synced_count.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }

    /// Receive one clipboard update from a peer `RCLP` stream (magic already read).
    pub async fn handle_incoming_stream(
        &self,
        mut send: SendStream,
        recv: &mut RecvStream,
    ) -> Result<()> {
        let mut len_buf = [0u8; 4];
        recv.read_exact(&mut len_buf)
            .await
            .context("read clipboard frame length")?;
        let len = u32::from_le_bytes(len_buf) as usize;
        if len == 0 || len > MAX_CLIPBOARD_BYTES + 4096 {
            let _ = send.finish();
            bail!("clipboard frame length out of bounds: {len}");
        }
        let mut body = vec![0u8; len];
        recv.read_exact(&mut body)
            .await
            .context("read clipboard frame body")?;

        let msg: ClipboardWireMsg =
            postcard::from_bytes(&body).context("decode ClipboardWireMsg")?;
        let _ = send.finish();

        if !self.is_enabled() {
            tracing::debug!("dropping incoming clipboard update (sync disabled)");
            return Ok(());
        }

        let sec_hash = match &msg.payload {
            ClipboardPayload::Text(s) => {
                if s.len() > MAX_CLIPBOARD_BYTES {
                    bail!("clipboard text exceeds MAX_CLIPBOARD_BYTES");
                }
                *self.remote_file_offer.lock().unwrap() = None;
                if let Some(url) = crate::sandbox::extract_handoff_url(s) {
                    *self.last_remote_url.lock().unwrap() = Some((msg.seq, url));
                }
                None
            }
            ClipboardPayload::ImagePng { width, height, png } => {
                if *width == 0
                    || *height == 0
                    || *width > MAX_CLIPBOARD_IMAGE_DIM
                    || *height > MAX_CLIPBOARD_IMAGE_DIM
                    || png.is_empty()
                    || png.len() > MAX_CLIPBOARD_BYTES
                {
                    bail!("clipboard image dimensions/size invalid");
                }
                *self.remote_file_offer.lock().unwrap() = None;
                Some(hash_clipboard_png(png))
            }
            ClipboardPayload::FileList { offer_id, files } => {
                if files.is_empty()
                    || files.len() > MAX_CLIPBOARD_FILE_COUNT
                    || files
                        .iter()
                        .any(|f| f.name.is_empty() || f.size > MAX_CLIPBOARD_LAZY_FILE_SIZE)
                {
                    bail!("clipboard file offer count or file size invalid");
                }
                *self.remote_file_offer.lock().unwrap() = Some(RemoteFileOffer {
                    offer_id: *offer_id,
                    files: files.clone(),
                });
                None
            }
        };

        self.record_known_hash(msg.canonical_hash, sec_hash);
        let summary = summarize_payload(&msg.payload);
        *self.pending_incoming.lock().unwrap() = Some(IncomingClipboard {
            seq: msg.seq,
            canonical_hash: msg.canonical_hash,
            payload: msg.payload,
        });
        *self.last_direction.lock().unwrap() = Some(TransferDirection::Receive);
        *self.last_summary.lock().unwrap() = summary;
        self.synced_count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Serve one on-demand lazy clipboard file pull request (`RCFL` magic already consumed).
    pub async fn handle_incoming_file_pull(
        &self,
        mut send: SendStream,
        recv: &mut RecvStream,
    ) -> Result<()> {
        let _ = send.set_priority(CLIP_FILE_STREAM_PRIORITY);
        let req: ClipFileRequest = read_msg(recv).await.context("read ClipFileRequest")?;

        let entry_opt = self
            .local_file_offers
            .lock()
            .unwrap()
            .get(&(req.offer_id, req.file_id))
            .cloned();
        let Some((path, is_dnd)) = entry_opt else {
            let _ = write_msg(
                &mut send,
                &ClipFileResponse::Err {
                    reason: format!(
                        "Clipboard file offer {}/{} is expired or unknown.",
                        req.offer_id, req.file_id
                    ),
                },
            )
            .await;
            let _ = send.finish();
            return Ok(());
        };

        if !is_dnd && !self.is_enabled() {
            let _ = write_msg(
                &mut send,
                &ClipFileResponse::Err {
                    reason: "Clipboard sync is disabled on source device.".into(),
                },
            )
            .await;
            let _ = send.finish();
            return Ok(());
        }

        let mut file = match tokio::fs::File::open(&path).await {
            Ok(f) => f,
            Err(e) => {
                let _ = write_msg(
                    &mut send,
                    &ClipFileResponse::Err {
                        reason: format!("Failed opening offered file: {e}"),
                    },
                )
                .await;
                let _ = send.finish();
                return Ok(());
            }
        };
        let meta = match file.metadata().await {
            Ok(m) if m.is_file() && m.len() <= MAX_CLIPBOARD_LAZY_FILE_SIZE => m,
            Ok(m) => {
                let _ = write_msg(
                    &mut send,
                    &ClipFileResponse::Err {
                        reason: format!("Offered entry invalid or exceeds limit ({} B)", m.len()),
                    },
                )
                .await;
                let _ = send.finish();
                return Ok(());
            }
            Err(e) => {
                let _ = write_msg(
                    &mut send,
                    &ClipFileResponse::Err {
                        reason: format!("Failed reading offered file metadata: {e}"),
                    },
                )
                .await;
                let _ = send.finish();
                return Ok(());
            }
        };

        let size = meta.len();
        write_msg(&mut send, &ClipFileResponse::Ok { size })
            .await
            .context("write ClipFileResponse::Ok")?;

        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut remaining = size;
        while remaining > 0 {
            let want = buf.len().min(remaining as usize);
            let n = file
                .read(&mut buf[..want])
                .await
                .context("read offered clipboard file")?;
            if n == 0 {
                bail!("offered clipboard file truncated on disk");
            }
            hasher.update(&buf[..n]);
            send.write_all(&buf[..n])
                .await
                .context("write lazy clipboard file bytes")?;
            remaining -= n as u64;
        }
        let digest = *hasher.finalize().as_bytes();
        send.write_all(&digest)
            .await
            .context("write lazy clipboard BLAKE3 trailer")?;
        send.finish().context("finish RCFL stream")?;
        Ok(())
    }

    fn fetch_lock(&self, offer_id: u64, file_id: u64) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.in_flight_fetches.lock().unwrap();
        if map.len() > 64 {
            map.retain(|(oid, _), lk| *oid == offer_id || Arc::strong_count(lk) > 1);
        }
        Arc::clone(
            map.entry((offer_id, file_id))
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    /// Pull a remote offered clipboard file into `<cache_root>/offer_<offer_id>/<sanitized_name>`,
    /// returning an immediate cache hit if already fetched and verified.
    pub async fn fetch_remote_file_to_cache(
        &self,
        conn: &Connection,
        offer_id: u64,
        file_id: u64,
        file_name: &str,
        cache_root: &Path,
    ) -> Result<PathBuf> {
        let lock = self.fetch_lock(offer_id, file_id);
        let _guard = lock.lock().await;
        if let Some(cached) = self
            .fetched_cache
            .lock()
            .unwrap()
            .get(&(offer_id, file_id))
            .cloned()
        {
            if cached.is_file() {
                return Ok(cached);
            }
        }

        let current_dir_name = format!("offer_{offer_id}");
        if let Ok(mut rd) = std::fs::read_dir(cache_root) {
            while let Some(Ok(entry)) = rd.next() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.starts_with("offer_") && name_str != current_dir_name {
                    let _ = std::fs::remove_dir_all(entry.path());
                }
            }
        }

        let offer_dir = cache_root.join(&current_dir_name);
        tokio::fs::create_dir_all(&offer_dir)
            .await
            .context("create clipboard file cache directory")?;
        let clean = sanitize_filename(file_name);
        let dest = offer_dir.join(&clean);

        let size = self
            .pull_remote_file_to_path(conn, offer_id, file_id, &dest)
            .await?;

        {
            let mut cache = self.fetched_cache.lock().unwrap();
            cache.retain(|(oid, _), _| *oid == offer_id);
            cache.insert((offer_id, file_id), dest.clone());
        }
        self.lazy_pulls_completed.fetch_add(1, Ordering::Relaxed);
        *self.last_direction.lock().unwrap() = Some(TransferDirection::Receive);
        *self.last_summary.lock().unwrap() =
            format!("Pulled {clean} ({})", format_bytes(size));
        Ok(dest)
    }

    /// Pull a dragged-out remote file into `dest_dir` (e.g. `~/Downloads/Reach Inbox`) with
    /// single-flight deduplication so background prefetch and multiple drop requests share one download.
    /// Does not delete prior files and works even when clipboard sync is disabled.
    pub async fn fetch_remote_dnd_file_to_dir(
        &self,
        conn: &Connection,
        offer_id: u64,
        file_id: u64,
        file_name: &str,
        dest_dir: &Path,
    ) -> Result<PathBuf> {
        let lock = self.fetch_lock(offer_id, file_id);
        let _guard = lock.lock().await;
        if let Some(cached) = self
            .fetched_cache
            .lock()
            .unwrap()
            .get(&(offer_id, file_id))
            .cloned()
        {
            if cached.is_file() {
                return Ok(cached);
            }
        }

        tokio::fs::create_dir_all(dest_dir)
            .await
            .context("create drag-out destination directory")?;
        let clean = sanitize_filename(file_name);
        let dest = unique_destination_path(dest_dir, &clean);
        let size = self
            .pull_remote_file_to_path_inner(conn, offer_id, file_id, &dest, true)
            .await?;

        {
            let mut cache = self.fetched_cache.lock().unwrap();
            if cache.len() >= 64 {
                cache.retain(|(oid, _), _| *oid == offer_id);
            }
            cache.insert((offer_id, file_id), dest.clone());
        }
        self.lazy_pulls_completed.fetch_add(1, Ordering::Relaxed);
        *self.last_direction.lock().unwrap() = Some(TransferDirection::Receive);
        *self.last_summary.lock().unwrap() =
            format!("Dragged {clean} ({})", format_bytes(size));
        Ok(dest)
    }

    /// Pull a remote offered clipboard file directly into `dest_dir` with collision-free naming.
    pub async fn fetch_remote_file_to_dir(
        &self,
        conn: &Connection,
        offer_id: u64,
        file_id: u64,
        file_name: &str,
        dest_dir: &Path,
    ) -> Result<PathBuf> {
        tokio::fs::create_dir_all(dest_dir)
            .await
            .context("create destination directory")?;
        let clean = sanitize_filename(file_name);
        let dest = unique_destination_path(dest_dir, &clean);
        let size = self
            .pull_remote_file_to_path(conn, offer_id, file_id, &dest)
            .await?;
        self.lazy_pulls_completed.fetch_add(1, Ordering::Relaxed);
        *self.last_direction.lock().unwrap() = Some(TransferDirection::Receive);
        *self.last_summary.lock().unwrap() =
            format!("Pulled {clean} ({})", format_bytes(size));
        Ok(dest)
    }

    async fn pull_remote_file_to_path(
        &self,
        conn: &Connection,
        offer_id: u64,
        file_id: u64,
        dest: &Path,
    ) -> Result<u64> {
        self.pull_remote_file_to_path_inner(conn, offer_id, file_id, dest, false)
            .await
    }

    async fn pull_remote_file_to_path_inner(
        &self,
        conn: &Connection,
        offer_id: u64,
        file_id: u64,
        dest: &Path,
        allow_when_clipboard_disabled: bool,
    ) -> Result<u64> {
        if !allow_when_clipboard_disabled && !self.is_enabled() {
            bail!("clipboard sync is disabled");
        }
        let (mut send, mut recv) = conn.open_bi().await.context("open RCFL bi-stream")?;
        let _ = send.set_priority(CLIP_FILE_STREAM_PRIORITY);
        send.write_all(&STREAM_MAGIC_CLIP_FILE)
            .await
            .context("write RCFL magic")?;
        write_msg(&mut send, &ClipFileRequest { offer_id, file_id })
            .await
            .context("write ClipFileRequest")?;
        send.finish().context("finish RCFL request")?;

        let resp: ClipFileResponse = read_msg(&mut recv).await.context("read ClipFileResponse")?;
        let size = match resp {
            ClipFileResponse::Ok { size } => size,
            ClipFileResponse::Err { reason } => bail!("peer rejected clipboard file pull: {reason}"),
        };
        if size > MAX_CLIPBOARD_LAZY_FILE_SIZE {
            bail!("offered clipboard file exceeds size cap: {size}");
        }

        let seq = self.next_tmp_seq.fetch_add(1, Ordering::Relaxed);
        let base_name = dest
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file");
        let tmp = dest
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!(".{base_name}.reachpull.{seq}.tmp"));
        let res: Result<()> = async {
            let mut out = tokio::fs::File::create(&tmp)
                .await
                .with_context(|| format!("create temp file {}", tmp.display()))?;
            let mut hasher = blake3::Hasher::new();
            let mut buf = vec![0u8; 64 * 1024];
            let mut remaining = size;
            while remaining > 0 {
                let want = buf.len().min(remaining as usize);
                recv.read_exact(&mut buf[..want])
                    .await
                    .context("read lazy clipboard file payload")?;
                hasher.update(&buf[..want]);
                out.write_all(&buf[..want])
                    .await
                    .context("write temp clipboard file")?;
                remaining -= want as u64;
            }
            let mut expected_digest = [0u8; 32];
            recv.read_exact(&mut expected_digest)
                .await
                .context("read lazy clipboard BLAKE3 trailer")?;
            let actual_digest = *hasher.finalize().as_bytes();
            if actual_digest != expected_digest {
                bail!("lazy clipboard file BLAKE3 verification failed");
            }
            out.flush().await.context("flush clipboard temp file")?;
            drop(out);
            if tokio::fs::rename(&tmp, dest).await.is_err() {
                tokio::fs::copy(&tmp, dest)
                    .await
                    .context("copy verified clipboard file to destination")?;
                let _ = tokio::fs::remove_file(&tmp).await;
            }
            Ok(())
        }
        .await;

        if let Err(e) = res {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e);
        }
        Ok(size)
    }
}

fn push_unique_hash(q: &mut VecDeque<[u8; 32]>, h: [u8; 32]) {
    if !q.contains(&h) {
        if q.len() >= KNOWN_HASH_HISTORY {
            q.pop_front();
        }
        q.push_back(h);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use iroh::{Endpoint, EndpointAddr, RelayMode, TransportAddr};

    use super::*;
    use crate::engine::FileTransferManager;

    const TEST_ALPN: &[u8] = b"reach-clipboard-test/1";

    async fn connect_pair() -> (Endpoint, Endpoint, Connection, Connection) {
        let ep_srv = Endpoint::builder(iroh::endpoint::presets::N0)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![TEST_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let ep_cli = Endpoint::builder(iroh::endpoint::presets::N0)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![TEST_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();

        let srv_addr = ep_srv.addr();
        let target = EndpointAddr::from_parts(
            ep_srv.id(),
            srv_addr.ip_addrs().copied().map(TransportAddr::Ip),
        );
        let (srv_conn, cli_conn) = tokio::join!(
            async { ep_srv.accept().await.unwrap().await.unwrap() },
            async { ep_cli.connect(target, TEST_ALPN).await.unwrap() }
        );
        (ep_srv, ep_cli, srv_conn, cli_conn)
    }

    #[test]
    fn png_rgba_roundtrip_and_canonical_hash_stability() {
        let w = 16u32;
        let h = 12u32;
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&[(x * 15) as u8, (y * 20) as u8, 0x88, 0xff]);
            }
        }
        let h1 = hash_clipboard_rgba(w, h, &rgba);
        let png = encode_rgba_to_png(w, h, &rgba).unwrap();
        let (dw, dh, decoded) = decode_png_to_rgba(&png).unwrap();
        assert_eq!((dw, dh), (w, h));
        assert_eq!(decoded, rgba);
        let h2 = hash_clipboard_rgba(dw, dh, &decoded);
        assert_eq!(h1, h2);
    }

    #[test]
    fn clipboard_dedup_suppresses_echo_loop() {
        let mgr = ClipboardSyncManager::new();
        let text_hash = hash_clipboard_text("hello reach");
        assert!(mgr.mark_local_and_check_send(text_hash, None));
        assert!(!mgr.mark_local_and_check_send(text_hash, None));

        // Recording canonical + secondary PNG hash blocks both forms of echo.
        let img_hash = hash_clipboard_rgba(4, 4, &[1u8; 64]);
        let png_hash = hash_clipboard_png(b"fake-png-bytes");
        mgr.record_known_hash(img_hash, Some(png_hash));
        assert!(!mgr.mark_local_and_check_send(img_hash, None));
        assert!(!mgr.mark_local_and_check_send([9u8; 32], Some(png_hash)));

        mgr.set_enabled(false);
        assert!(!mgr.mark_local_and_check_send(hash_clipboard_text("blocked"), None));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn quic_bidirectional_text_and_image_clipboard_sync() {
        let root = std::env::temp_dir().join(format!(
            "reach-clip-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();

        let (ep_srv, ep_cli, srv_conn, cli_conn) = connect_pair().await;
        let stop = Arc::new(AtomicBool::new(false));
        let srv_mgr = Arc::new(FileTransferManager::new(root.join("srv_inbox")));
        let cli_mgr = Arc::new(FileTransferManager::new(root.join("cli_inbox")));

        let t1 = srv_mgr.spawn_accept_loop(srv_conn.clone(), stop.clone());
        let t2 = cli_mgr.spawn_accept_loop(cli_conn.clone(), stop.clone());

        // 1. Client -> Host UTF-8 text
        let txt = "Reach clipboard sync: hello Hyprland -> Windows! 🚀";
        let th = hash_clipboard_text(txt);
        assert!(cli_mgr
            .clipboard()
            .send_payload(&cli_conn, th, None, ClipboardPayload::Text(txt.into()))
            .await
            .unwrap());

        let mut got_text = None;
        for _ in 0..40 {
            if let Some(ev) = srv_mgr.clipboard().take_incoming() {
                got_text = Some(ev);
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let got_text = got_text.expect("server received text clipboard");
        assert_eq!(got_text.canonical_hash, th);
        assert_eq!(got_text.payload, ClipboardPayload::Text(txt.into()));
        assert!(!srv_mgr.clipboard().mark_local_and_check_send(th, None));

        // 2. Host -> Client 64x48 PNG image
        let (w, h) = (64u32, 48u32);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for i in 0..(w * h) {
            rgba.extend_from_slice(&[(i % 251) as u8, ((i * 3) % 251) as u8, 0x44, 0xff]);
        }
        let rgba_hash = hash_clipboard_rgba(w, h, &rgba);
        let png = encode_rgba_to_png(w, h, &rgba).unwrap();
        let png_hash = hash_clipboard_png(&png);
        assert!(srv_mgr
            .clipboard()
            .send_payload(
                &srv_conn,
                rgba_hash,
                Some(png_hash),
                ClipboardPayload::ImagePng {
                    width: w,
                    height: h,
                    png: png.clone(),
                },
            )
            .await
            .unwrap());

        let mut got_img = None;
        for _ in 0..40 {
            if let Some(ev) = cli_mgr.clipboard().take_incoming() {
                got_img = Some(ev);
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let got_img = got_img.expect("client received image clipboard");
        match got_img.payload {
            ClipboardPayload::ImagePng { width, height, png: rx_png } => {
                assert_eq!((width, height), (w, h));
                let (dw, dh, decoded_rgba) = decode_png_to_rgba(&rx_png).unwrap();
                assert_eq!((dw, dh), (w, h));
                assert_eq!(decoded_rgba, rgba);
            }
            other => panic!("expected ImagePng, got {other:?}"),
        }

        // 3. Per-peer disable drops incoming updates
        cli_mgr.clipboard().set_enabled(false);
        let blk_txt = "should be dropped";
        assert!(srv_mgr
            .clipboard()
            .send_payload(
                &srv_conn,
                hash_clipboard_text(blk_txt),
                None,
                ClipboardPayload::Text(blk_txt.into()),
            )
            .await
            .unwrap());
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(cli_mgr.clipboard().take_incoming().is_none());

        stop.store(true, Ordering::Relaxed);
        let _ = tokio::join!(t1, t2);
        cli_conn.close(0u32.into(), b"done");
        srv_conn.close(0u32.into(), b"done");
        ep_cli.close().await;
        ep_srv.close().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lazy_clipboard_file_offer_transfers_zero_bytes_until_pull_and_verifies_blake3() {
        let root = std::env::temp_dir().join(format!(
            "reach-clip-lazy-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let src_dir = root.join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let file_a = src_dir.join("report #1.bin");
        let payload_a = vec![0xA7u8; 320 * 1024 + 19];
        std::fs::write(&file_a, &payload_a).unwrap();

        let (ep_srv, ep_cli, srv_conn, cli_conn) = connect_pair().await;
        let stop = Arc::new(AtomicBool::new(false));
        let srv_mgr = Arc::new(FileTransferManager::new(root.join("srv_inbox")));
        let cli_mgr = Arc::new(FileTransferManager::new(root.join("cli_inbox")));

        let t1 = srv_mgr.spawn_accept_loop(srv_conn.clone(), stop.clone());
        let t2 = cli_mgr.spawn_accept_loop(cli_conn.clone(), stop.clone());

        // 1. Copy on Host -> advertises FileList only (zero payload bytes transferred yet).
        let (canon_hash, offer_id, entries) = srv_mgr
            .clipboard()
            .prepare_local_file_offer(&[file_a.clone()])
            .expect("prepare local file offer");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].size, payload_a.len() as u64);
        assert!(srv_mgr
            .clipboard()
            .send_payload(
                &srv_conn,
                canon_hash,
                None,
                ClipboardPayload::FileList {
                    offer_id,
                    files: entries.clone(),
                },
            )
            .await
            .unwrap());

        let mut got_offer = None;
        for _ in 0..40 {
            if let Some(ev) = cli_mgr.clipboard().take_incoming() {
                got_offer = Some(ev);
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let got_offer = got_offer.expect("client received FileList");
        assert_eq!(got_offer.canonical_hash, canon_hash);
        assert_eq!(cli_mgr.clipboard().status().lazy_pulls_completed, 0);
        assert_eq!(cli_mgr.clipboard().status().remote_file_count, 1);

        // Echo loop check: same file metadata on receiver must not re-broadcast.
        assert!(!cli_mgr.clipboard().mark_local_and_check_send(canon_hash, None));

        // 2. Unknown (offer_id, file_id) must be rejected cleanly.
        let bogus = cli_mgr
            .clipboard()
            .fetch_remote_file_to_cache(
                &cli_conn,
                offer_id + 999,
                1,
                "report #1.bin",
                &cli_mgr.clip_cache_dir(),
            )
            .await;
        assert!(bogus.is_err());
        assert_eq!(cli_mgr.clipboard().status().lazy_pulls_completed, 0);

        // 3. On-demand pull (simulating paste) pulls exact bytes & caches hit.
        let pulled = cli_mgr
            .clipboard()
            .fetch_remote_file_to_cache(
                &cli_conn,
                offer_id,
                entries[0].id,
                &entries[0].name,
                &cli_mgr.clip_cache_dir(),
            )
            .await
            .unwrap();
        assert_eq!(std::fs::read(&pulled).unwrap(), payload_a);
        assert_eq!(cli_mgr.clipboard().status().lazy_pulls_completed, 1);

        let pulled_again = cli_mgr
            .clipboard()
            .fetch_remote_file_to_cache(
                &cli_conn,
                offer_id,
                entries[0].id,
                &entries[0].name,
                &cli_mgr.clip_cache_dir(),
            )
            .await
            .unwrap();
        assert_eq!(pulled_again, pulled);
        assert_eq!(cli_mgr.clipboard().status().lazy_pulls_completed, 1);

        stop.store(true, Ordering::Relaxed);
        let _ = tokio::join!(t1, t2);
        cli_conn.close(0u32.into(), b"done");
        srv_conn.close(0u32.into(), b"done");
        ep_cli.close().await;
        ep_srv.close().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn register_local_file_offer_serves_lazy_pull_without_touching_clipboard_hashes() {
        let root = std::env::temp_dir().join(format!(
            "reach-dnd-offer-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let src_dir = root.join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let file = src_dir.join("dragged.txt");
        let payload = b"ole dnd lazy file bytes";
        std::fs::write(&file, payload).unwrap();

        let (ep_srv, ep_cli, srv_conn, cli_conn) = connect_pair().await;
        let stop = Arc::new(AtomicBool::new(false));
        let srv_mgr = Arc::new(FileTransferManager::new(root.join("srv_inbox")));
        let cli_mgr = Arc::new(FileTransferManager::new(root.join("cli_inbox")));

        let t1 = srv_mgr.spawn_accept_loop(srv_conn.clone(), stop.clone());
        let t2 = cli_mgr.spawn_accept_loop(cli_conn.clone(), stop.clone());

        let (offer_id, entries) = srv_mgr
            .clipboard()
            .register_local_file_offer(std::slice::from_ref(&file))
            .expect("register_local_file_offer");
        assert_eq!(entries.len(), 1);
        cli_mgr.clipboard().set_remote_file_offer(offer_id, entries.clone());
        assert_eq!(cli_mgr.clipboard().status().remote_file_count, 1);

        // Clipboard known_hashes must NOT have been mutated by register_local_file_offer,
        // so a subsequent regular clipboard copy of the same file still triggers prepare_local_file_offer.
        let clip_check = srv_mgr
            .clipboard()
            .prepare_local_file_offer(std::slice::from_ref(&file));
        assert!(clip_check.is_some());

        let pulled = cli_mgr
            .clipboard()
            .fetch_remote_file_to_cache(
                &cli_conn,
                offer_id,
                entries[0].id,
                &entries[0].name,
                &cli_mgr.clip_cache_dir(),
            )
            .await
            .unwrap();
        assert_eq!(std::fs::read(&pulled).unwrap(), payload);

        stop.store(true, Ordering::Relaxed);
        let _ = tokio::join!(t1, t2);
        cli_conn.close(0u32.into(), b"done");
        srv_conn.close(0u32.into(), b"done");
        ep_cli.close().await;
        ep_srv.close().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dnd_offer_pulls_to_inbox_when_clipboard_disabled_and_keeps_multiple_files() {
        let root = std::env::temp_dir().join(format!(
            "reach-dnd-inbox-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let src_dir = root.join("src");
        let inbox_dir = root.join("inbox");
        std::fs::create_dir_all(&src_dir).unwrap();
        let file1 = src_dir.join("benchy.stl");
        let file2 = src_dir.join("bracket.3mf");
        std::fs::write(&file1, b"solid benchy").unwrap();
        std::fs::write(&file2, b"3mf bytes").unwrap();

        let (ep_srv, ep_cli, srv_conn, cli_conn) = connect_pair().await;
        let stop = Arc::new(AtomicBool::new(false));
        let srv_mgr = Arc::new(FileTransferManager::new(root.join("srv_inbox")));
        let cli_mgr = Arc::new(FileTransferManager::new(inbox_dir.clone()));

        // Disable clipboard sync on BOTH ends — DnD file offers must still work!
        srv_mgr.clipboard().set_enabled(false);
        cli_mgr.clipboard().set_enabled(false);

        let t1 = srv_mgr.spawn_accept_loop(srv_conn.clone(), stop.clone());
        let t2 = cli_mgr.spawn_accept_loop(cli_conn.clone(), stop.clone());

        // Offer 1 (benchy.stl)
        let (oid1, e1) = srv_mgr
            .clipboard()
            .register_local_file_offer(std::slice::from_ref(&file1))
            .unwrap();
        // Same fetch lock returned for identical (offer_id, file_id), distinct for different key.
        assert!(Arc::ptr_eq(
            &cli_mgr.clipboard().fetch_lock(oid1, e1[0].id),
            &cli_mgr.clipboard().fetch_lock(oid1, e1[0].id)
        ));
        assert!(!Arc::ptr_eq(
            &cli_mgr.clipboard().fetch_lock(oid1, e1[0].id),
            &cli_mgr.clipboard().fetch_lock(oid1 + 1, e1[0].id)
        ));

        // Concurrent pull simulating background prefetch + immediate drop send_request.
        let (r1a, r1b) = tokio::join!(
            cli_mgr.clipboard().fetch_remote_dnd_file_to_dir(
                &cli_conn,
                oid1,
                e1[0].id,
                &e1[0].name,
                &inbox_dir,
            ),
            cli_mgr.clipboard().fetch_remote_dnd_file_to_dir(
                &cli_conn,
                oid1,
                e1[0].id,
                &e1[0].name,
                &inbox_dir,
            ),
        );
        let p1a = r1a.unwrap();
        let p1b = r1b.unwrap();
        assert_eq!(p1a, p1b);
        assert_eq!(p1a.parent(), Some(inbox_dir.as_path()));
        assert_eq!(std::fs::read(&p1a).unwrap(), b"solid benchy");
        assert_eq!(cli_mgr.clipboard().status().lazy_pulls_completed, 1);

        // Offer 2 (bracket.3mf) must NOT delete benchy.stl in Inbox!
        let (oid2, e2) = srv_mgr
            .clipboard()
            .register_local_file_offer(std::slice::from_ref(&file2))
            .unwrap();
        let p2 = cli_mgr
            .clipboard()
            .fetch_remote_dnd_file_to_dir(&cli_conn, oid2, e2[0].id, &e2[0].name, &inbox_dir)
            .await
            .unwrap();
        assert!(p1a.is_file(), "first dragged 3D model must remain in Inbox");
        assert_eq!(std::fs::read(&p2).unwrap(), b"3mf bytes");

        stop.store(true, Ordering::Relaxed);
        let _ = tokio::join!(t1, t2);
        cli_conn.close(0u32.into(), b"done");
        srv_conn.close(0u32.into(), b"done");
        ep_cli.close().await;
        ep_srv.close().await;
        let _ = std::fs::remove_dir_all(&root);
    }
}
