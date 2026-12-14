//! Bidirectional text & PNG image clipboard synchronization over dedicated
//! low-priority QUIC streams (`RCLP`, priority `-50`), with canonical BLAKE3 echo prevention.

use std::collections::VecDeque;
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use serde::{Deserialize, Serialize};

use crate::engine::{format_bytes, TransferDirection};

/// 4-byte stream magic identifying a bidirectional clipboard sync stream (`RCLP`).
pub const STREAM_MAGIC_CLIPBOARD: [u8; 4] = *b"RCLP";

/// QUIC send-stream priority for clipboard updates.
/// Strictly lower than control (`0`) & datagrams, higher than bulk files (`-100`).
pub const CLIPBOARD_STREAM_PRIORITY: i32 = -50;

/// Maximum serialized clipboard payload accepted on the wire (24 MiB).
pub const MAX_CLIPBOARD_BYTES: usize = 24 * 1024 * 1024;

/// Maximum allowed clipboard image width or height in pixels.
pub const MAX_CLIPBOARD_IMAGE_DIM: u32 = 8192;

const KNOWN_HASH_HISTORY: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardPayload {
    Text(String),
    ImagePng {
        width: u32,
        height: u32,
        png: Vec<u8>,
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
    }
}

/// Shared bidirectional clipboard sync state, hash deduplication, and QUIC `RCLP` handlers.
#[derive(Debug)]
pub struct ClipboardSyncManager {
    enabled: AtomicBool,
    next_seq: AtomicU64,
    known_hashes: Mutex<VecDeque<[u8; 32]>>,
    pending_incoming: Mutex<Option<IncomingClipboard>>,
    last_direction: Mutex<Option<TransferDirection>>,
    last_summary: Mutex<String>,
    synced_count: AtomicU64,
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
            known_hashes: Mutex::new(VecDeque::with_capacity(KNOWN_HASH_HISTORY)),
            pending_incoming: Mutex::new(None),
            last_direction: Mutex::new(None),
            last_summary: Mutex::new("Ready — copy text or an image on either device".into()),
            synced_count: AtomicU64::new(0),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
        if !enabled {
            *self.pending_incoming.lock().unwrap() = None;
        }
    }

    pub fn status(&self) -> ClipboardStatusSnapshot {
        ClipboardStatusSnapshot {
            enabled: self.is_enabled(),
            last_direction: *self.last_direction.lock().unwrap(),
            last_summary: self.last_summary.lock().unwrap().clone(),
            synced_count: self.synced_count.load(Ordering::Relaxed),
        }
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
                Some(hash_clipboard_png(png))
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
}
