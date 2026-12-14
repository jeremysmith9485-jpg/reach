//! OS clipboard watcher and applier for bidirectional text, PNG image,
//! and lazy file (`CF_HDROP` / OLE delayed rendering / Wayland `text/uri-list`) sync.

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iroh::endpoint::Connection;
use reach_files::{
    decode_png_to_rgba, encode_rgba_to_png, hash_clipboard_png, hash_clipboard_rgba,
    hash_clipboard_text, inspect_files_for_clipboard, ClipboardPayload, ClipboardSyncManager,
    FileTransferManager, MAX_CLIPBOARD_BYTES, MAX_CLIPBOARD_IMAGE_DIM,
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
        file_mgr: Arc<FileTransferManager>,
        conn: Connection,
        session_stop: Arc<AtomicBool>,
        egui_ctx: Option<eframe::egui::Context>,
        rt: tokio::runtime::Handle,
    ) -> Self {
        let bridge_stop = Arc::new(AtomicBool::new(false));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<OutboundClip>();

        let mgr_tx = Arc::clone(file_mgr.clipboard());
        let conn_tx = conn.clone();
        let ctx_tx = egui_ctx.clone();
        let send_task = tokio::spawn(async move {
            while let Some(item) = rx.recv().await {
                if let Err(e) = mgr_tx
                    .send_payload(&conn_tx, item.canonical_hash, item.secondary_hash, item.payload)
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
                run_os_clipboard_loop(file_mgr, conn, tx, stop_w, sess_stop_w, egui_ctx, rt);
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

#[cfg(windows)]
fn read_os_file_list(cache_dir: &std::path::Path) -> Option<Vec<PathBuf>> {
    crate::win::clip_files::read_windows_clipboard_hdrop(cache_dir)
}

#[cfg(not(windows))]
fn read_os_file_list(cache_dir: &std::path::Path) -> Option<Vec<PathBuf>> {
    crate::linux::clip_files::read_wayland_clipboard_files(cache_dir)
}

fn seed_initial_clipboard_hashes(
    mgr: &ClipboardSyncManager,
    cb: Option<&mut arboard::Clipboard>,
    cache_dir: &std::path::Path,
) {
    if let Some(paths) = read_os_file_list(cache_dir) {
        if let Some((h, _)) = inspect_files_for_clipboard(&paths) {
            mgr.record_known_hash(h, None);
            return;
        }
    }
    let Some(c) = cb else { return };
    if let Ok(text) = c.get_text() {
        if !text.is_empty() && text.len() <= MAX_CLIPBOARD_BYTES {
            mgr.record_known_hash(hash_clipboard_text(&text), None);
            return;
        }
    }
    if let Ok(img) = c.get_image() {
        if let (Ok(w), Ok(h)) = (u32::try_from(img.width), u32::try_from(img.height)) {
            if w > 0 && h > 0 && w <= MAX_CLIPBOARD_IMAGE_DIM && h <= MAX_CLIPBOARD_IMAGE_DIM {
                let expected = (w as usize).saturating_mul(h as usize).saturating_mul(4);
                if img.bytes.len() == expected {
                    let rgba_hash = hash_clipboard_rgba(w, h, &img.bytes);
                    let png_hash = encode_rgba_to_png(w, h, &img.bytes)
                        .ok()
                        .filter(|p| p.len() <= MAX_CLIPBOARD_BYTES)
                        .map(|p| hash_clipboard_png(&p));
                    mgr.record_known_hash(rgba_hash, png_hash);
                }
            }
        }
    }
}

fn run_os_clipboard_loop(
    file_mgr: Arc<FileTransferManager>,
    conn: Connection,
    tx: tokio::sync::mpsc::UnboundedSender<OutboundClip>,
    stop: Arc<AtomicBool>,
    session_stop: Arc<AtomicBool>,
    egui_ctx: Option<eframe::egui::Context>,
    rt: tokio::runtime::Handle,
) {
    let mgr = Arc::clone(file_mgr.clipboard());
    let cache_dir = file_mgr.clip_cache_dir();

    #[cfg(windows)]
    let ole_initialized = unsafe { windows::Win32::System::Ole::OleInitialize(None).is_ok() };
    #[cfg(windows)]
    let mut owned_data_obj: Option<windows::Win32::System::Com::IDataObject> = None;

    #[cfg(not(windows))]
    let linux_lazy = crate::linux::clip_files::LinuxLazyFileClipboard::start(
        Arc::clone(&mgr),
        conn.clone(),
        cache_dir.clone(),
        rt.clone(),
    );

    let mut cb = match arboard::Clipboard::new() {
        Ok(c) => Some(c),
        Err(e) => {
            tracing::warn!("OS clipboard unavailable ({e}); text/image sync paused for this session");
            None
        }
    };

    // Seed pre-existing OS clipboard digest so connecting never overwrites remote clipboard unprompted.
    let mut last_seq = os_clip_seq();
    seed_initial_clipboard_hashes(&mgr, cb.as_mut(), &cache_dir);

    #[cfg(windows)]
    let poll_interval = Duration::from_millis(200);
    #[cfg(not(windows))]
    let poll_interval = Duration::from_millis(350);

    #[cfg(windows)]
    let idle_sleep = Duration::from_millis(15);
    #[cfg(not(windows))]
    let idle_sleep = Duration::from_millis(80);

    let mut last_poll = Instant::now();

    while !stop.load(Ordering::Relaxed) && !session_stop.load(Ordering::Relaxed) {
        #[cfg(windows)]
        crate::win::clip_files::pump_sta_messages();

        // 0. Stage completed remote WindowDrop files onto Windows CF_HDROP clipboard so user can Paste directly.
        let completed_drops = file_mgr.take_completed_drops();
        if !completed_drops.is_empty() {
            if let Some((h, _)) = inspect_files_for_clipboard(&completed_drops) {
                mgr.record_known_hash(h, None);
            }
            #[cfg(windows)]
            {
                owned_data_obj = None;
                if let Err(e) = crate::win::clip_files::set_windows_clipboard_hdrop(&completed_drops)
                {
                    tracing::warn!("failed placing WindowDrop files on CF_HDROP: {e:#}");
                } else {
                    tracing::info!(
                        "staged {} WindowDrop file(s) onto Windows CF_HDROP",
                        completed_drops.len()
                    );
                }
                last_seq = os_clip_seq();
            }
            if let Some(ctx) = &egui_ctx {
                ctx.request_repaint();
            }
        }

        // 1. Apply any pending remote clipboard update (text, image, or lazy file offer) to the local OS.
        if let Some(incoming) = mgr.take_incoming() {
            match incoming.payload {
                ClipboardPayload::Text(text) => {
                    #[cfg(windows)]
                    {
                        owned_data_obj = None;
                    }
                    #[cfg(not(windows))]
                    linux_lazy.clear_offer();

                    if cb.is_none() {
                        cb = arboard::Clipboard::new().ok();
                    }
                    if let Some(c) = cb.as_mut() {
                        if let Err(e) = c.set_text(text) {
                            tracing::debug!("set_text clipboard failed: {e}");
                        }
                    }
                }
                ClipboardPayload::ImagePng { png, .. } => {
                    #[cfg(windows)]
                    {
                        owned_data_obj = None;
                    }
                    #[cfg(not(windows))]
                    linux_lazy.clear_offer();

                    if cb.is_none() {
                        cb = arboard::Clipboard::new().ok();
                    }
                    if let Some(c) = cb.as_mut() {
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
                ClipboardPayload::FileList { offer_id, files } => {
                    #[cfg(windows)]
                    {
                        match crate::win::clip_files::set_windows_delayed_file_offer(
                            offer_id,
                            files,
                            Arc::clone(&mgr),
                            conn.clone(),
                            cache_dir.clone(),
                            rt.clone(),
                        ) {
                            Ok(obj) => owned_data_obj = Some(obj),
                            Err(e) => tracing::warn!("failed setting Windows delayed file offer: {e:#}"),
                        }
                    }
                    #[cfg(not(windows))]
                    {
                        linux_lazy.set_offer(offer_id, files);
                    }
                }
            }
            last_seq = os_clip_seq();
            if let Some(ctx) = &egui_ctx {
                ctx.request_repaint();
            }
        }

        // 2. Poll local OS clipboard for changes to send to peer (files first, then text/image).
        if mgr.is_enabled() && last_poll.elapsed() >= poll_interval {
            last_poll = Instant::now();
            #[cfg(windows)]
            let should_read = {
                let cur = os_clip_seq();
                if cur != last_seq {
                    last_seq = cur;
                    if owned_data_obj
                        .as_ref()
                        .is_some_and(crate::win::clip_files::is_current_ole_clipboard)
                    {
                        false
                    } else {
                        owned_data_obj = None;
                        true
                    }
                } else {
                    false
                }
            };
            #[cfg(not(windows))]
            let should_read = {
                let _ = last_seq;
                !linux_lazy.owns_offer()
            };

            if should_read {
                if let Some(paths) = read_os_file_list(&cache_dir) {
                    if let Some((canon_hash, offer_id, files)) = mgr.prepare_local_file_offer(&paths)
                    {
                        let _ = tx.send(OutboundClip {
                            canonical_hash: canon_hash,
                            secondary_hash: None,
                            payload: ClipboardPayload::FileList { offer_id, files },
                        });
                    }
                } else {
                    if cb.is_none() {
                        cb = arboard::Clipboard::new().ok();
                    }
                    if let Some(c) = cb.as_mut() {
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
                            if let (Ok(w), Ok(h)) =
                                (u32::try_from(img.width), u32::try_from(img.height))
                            {
                                if w > 0
                                    && h > 0
                                    && w <= MAX_CLIPBOARD_IMAGE_DIM
                                    && h <= MAX_CLIPBOARD_IMAGE_DIM
                                {
                                    let expected =
                                        (w as usize).saturating_mul(h as usize).saturating_mul(4);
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
        }

        std::thread::sleep(idle_sleep);
    }

    #[cfg(windows)]
    {
        if let Some(obj) = owned_data_obj.take() {
            crate::win::clip_files::clear_ole_clipboard_if_owned(&obj);
        }
        if ole_initialized {
            unsafe {
                windows::Win32::System::Ole::OleUninitialize();
            }
        }
    }
    #[cfg(not(windows))]
    {
        linux_lazy.stop();
    }
}
