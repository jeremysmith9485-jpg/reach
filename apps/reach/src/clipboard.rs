//! OS clipboard watcher and applier for bidirectional text + PNG image sync.

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iroh::endpoint::Connection;
use reach_files::{
    decode_png_to_rgba, encode_rgba_to_png, hash_clipboard_png, hash_clipboard_rgba,
    hash_clipboard_text, ClipboardPayload, ClipboardSyncManager, MAX_CLIPBOARD_BYTES,
    MAX_CLIPBOARD_IMAGE_DIM,
};

struct OutboundClip {
    canonical_hash: [u8; 32],
    secondary_hash: Option<[u8; 32]>,
    payload: ClipboardPayload,
}

pub struct ClipboardBridge {
    stop: Arc<AtomicBool>,
    send_task: tokio::task::JoinHandle<()>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl ClipboardBridge {
    pub fn start(
        clip_mgr: Arc<ClipboardSyncManager>,
        conn: Connection,
        session_stop: Arc<AtomicBool>,
        egui_ctx: Option<eframe::egui::Context>,
    ) -> Self {
        let bridge_stop = Arc::new(AtomicBool::new(false));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<OutboundClip>();

        let mgr_tx = Arc::clone(&clip_mgr);
        let ctx_tx = egui_ctx.clone();
        let send_task = tokio::spawn(async move {
            while let Some(item) = rx.recv().await {
                if let Err(e) = mgr_tx
                    .send_payload(&conn, item.canonical_hash, item.secondary_hash, item.payload)
                    .await
                {
                    tracing::debug!("clipboard send skipped/failed: {e:#}");
                } else if let Some(ctx) = &ctx_tx {
                    ctx.request_repaint();
                }
            }
        });

        let stop_w = Arc::clone(&bridge_stop);
        let sess_stop_w = Arc::clone(&session_stop);
        let worker = std::thread::Builder::new()
            .name("reach-clipboard-sync".into())
            .spawn(move || {
                run_os_clipboard_loop(clip_mgr, tx, stop_w, sess_stop_w, egui_ctx);
            })
            .ok();

        Self {
            stop: bridge_stop,
            send_task,
            worker,
        }
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.send_task.abort();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

#[cfg(windows)]
fn os_clip_seq() -> u32 {
    unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() }
}

#[cfg(not(windows))]
fn os_clip_seq() -> u32 {
    0
}

fn read_os_clip_digest(cb: &mut arboard::Clipboard) -> Option<([u8; 32], Option<[u8; 32]>, ClipboardPayload)> {
    if let Ok(text) = cb.get_text() {
        if !text.is_empty() && text.len() <= MAX_CLIPBOARD_BYTES {
            let h = hash_clipboard_text(&text);
            return Some((h, None, ClipboardPayload::Text(text)));
        }
    }
    if let Ok(img) = cb.get_image() {
        let w = u32::try_from(img.width).ok()?;
        let h = u32::try_from(img.height).ok()?;
        if w > 0 && h > 0 && w <= MAX_CLIPBOARD_IMAGE_DIM && h <= MAX_CLIPBOARD_IMAGE_DIM {
            let expected = (w as usize).saturating_mul(h as usize).saturating_mul(4);
            if img.bytes.len() == expected {
                let rgba_hash = hash_clipboard_rgba(w, h, &img.bytes);
                if let Ok(png) = encode_rgba_to_png(w, h, &img.bytes) {
                    if png.len() <= MAX_CLIPBOARD_BYTES {
                        let png_hash = hash_clipboard_png(&png);
                        return Some((
                            rgba_hash,
                            Some(png_hash),
                            ClipboardPayload::ImagePng { width: w, height: h, png },
                        ));
                    }
                }
            }
        }
    }
    None
}

fn run_os_clipboard_loop(
    mgr: Arc<ClipboardSyncManager>,
    tx: tokio::sync::mpsc::UnboundedSender<OutboundClip>,
    stop: Arc<AtomicBool>,
    session_stop: Arc<AtomicBool>,
    egui_ctx: Option<eframe::egui::Context>,
) {
    let mut cb = match arboard::Clipboard::new() {
        Ok(c) => Some(c),
        Err(e) => {
            tracing::warn!("OS clipboard unavailable ({e}); sync paused for this session");
            None
        }
    };

    // Seed pre-existing OS clipboard digest so connecting never overwrites remote clipboard unprompted.
    let mut last_seq = os_clip_seq();
    if let Some(c) = cb.as_mut() {
        if let Some((canon, sec, _)) = read_os_clip_digest(c) {
            mgr.record_known_hash(canon, sec);
        }
    }

    #[cfg(windows)]
    let poll_interval = Duration::from_millis(200);
    #[cfg(not(windows))]
    let poll_interval = Duration::from_millis(350);

    let mut last_poll = Instant::now();

    while !stop.load(Ordering::Relaxed) && !session_stop.load(Ordering::Relaxed) {
        // 1. Apply any pending remote clipboard update to the local OS clipboard.
        if let Some(incoming) = mgr.take_incoming() {
            if cb.is_none() {
                cb = arboard::Clipboard::new().ok();
            }
            if let Some(c) = cb.as_mut() {
                match incoming.payload {
                    ClipboardPayload::Text(text) => {
                        if let Err(e) = c.set_text(text) {
                            tracing::debug!("set_text clipboard failed: {e}");
                        }
                    }
                    ClipboardPayload::ImagePng { png, .. } => {
                        let png_hash = hash_clipboard_png(&png);
                        match decode_png_to_rgba(&png) {
                            Ok((w, h, rgba)) => {
                                let rgba_hash = hash_clipboard_rgba(w, h, &rgba);
                                mgr.record_known_hash(rgba_hash, Some(png_hash));
                                let img = arboard::ImageData {
                                    width: w as usize,
                                    height: h as usize,
                                    bytes: Cow::Owned(rgba),
                                };
                                if let Err(e) = c.set_image(img) {
                                    tracing::debug!("set_image clipboard failed: {e}");
                                }
                            }
                            Err(e) => tracing::warn!("failed decoding incoming PNG clipboard: {e:#}"),
                        }
                    }
                }
                last_seq = os_clip_seq();
                if let Some(ctx) = &egui_ctx {
                    ctx.request_repaint();
                }
            }
        }

        // 2. Poll local OS clipboard for changes to send to peer.
        if mgr.is_enabled() && last_poll.elapsed() >= poll_interval {
            last_poll = Instant::now();
            #[cfg(windows)]
            let changed = {
                let cur = os_clip_seq();
                if cur != last_seq {
                    last_seq = cur;
                    true
                } else {
                    false
                }
            };
            #[cfg(not(windows))]
            let changed = {
                let _ = last_seq;
                true
            };

            if changed {
                if cb.is_none() {
                    cb = arboard::Clipboard::new().ok();
                }
                if let Some(c) = cb.as_mut() {
                    // Only inspect & send if content hash has changed and was not written by remote sync.
                    if let Ok(text) = c.get_text() {
                        if !text.is_empty() && text.len() <= MAX_CLIPBOARD_BYTES {
                            let h = hash_clipboard_text(&text);
                            if mgr.mark_local_and_check_send(h, None) {
                                let _ = tx.send(OutboundClip {
                                    canonical_hash: h,
                                    secondary_hash: None,
                                    payload: ClipboardPayload::Text(text),
                                });
                            }
                        }
                    } else if let Ok(img) = c.get_image() {
                        if let (Ok(w), Ok(h)) = (u32::try_from(img.width), u32::try_from(img.height))
                        {
                            if w > 0
                                && h > 0
                                && w <= MAX_CLIPBOARD_IMAGE_DIM
                                && h <= MAX_CLIPBOARD_IMAGE_DIM
                            {
                                let expected = (w as usize).saturating_mul(h as usize).saturating_mul(4);
                                if img.bytes.len() == expected {
                                    let rgba_hash = hash_clipboard_rgba(w, h, &img.bytes);
                                    if !mgr.is_known_hash(&rgba_hash) {
                                        if let Ok(png) = encode_rgba_to_png(w, h, &img.bytes) {
                                            if png.len() <= MAX_CLIPBOARD_BYTES {
                                                let png_hash = hash_clipboard_png(&png);
                                                if mgr.mark_local_and_check_send(
                                                    rgba_hash,
                                                    Some(png_hash),
                                                ) {
                                                    let _ = tx.send(OutboundClip {
                                                        canonical_hash: rgba_hash,
                                                        secondary_hash: Some(png_hash),
                                                        payload: ClipboardPayload::ImagePng {
                                                            width: w,
                                                            height: h,
                                                            png,
                                                        },
                                                    });
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        std::thread::sleep(Duration::from_millis(80));
    }
}
