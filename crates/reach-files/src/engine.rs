//! Core async parallel QUIC file transfer engine (`FileTransferManager`).

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

use crate::clipboard::{ClipboardSyncManager, STREAM_MAGIC_CLIPBOARD};
use crate::protocol::{
    bitmap_get, bitmap_len, bitmap_missing_indices, bitmap_received_bytes, bitmap_set, blake3_hex,
    expected_chunk_len, read_chunk_header_opt, read_msg, write_msg, ChunkHeader, ChunkStreamAck,
    FileControlMsg, FileOffer, FileOfferReply, FileTransferPurpose, CHUNK_SIZE,
    FILE_STREAM_PRIORITY, MAX_FILE_SIZE, PARALLEL_CHUNK_STREAMS, STREAM_MAGIC_CLIP_FILE,
    STREAM_MAGIC_FILE_CHUNK, STREAM_MAGIC_FILE_CTRL,
};
use crate::sandbox::{sanitize_filename, unique_destination_path};

const MAX_HISTORY_ENTRIES: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferDirection {
    Send,
    Receive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferStatus {
    Hashing,
    InProgress,
    Verifying,
    Completed,
    Cancelled,
    Failed,
}

impl TransferStatus {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Hashing | Self::InProgress | Self::Verifying)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Hashing => "Hashing",
            Self::InProgress => "Transferring",
            Self::Verifying => "Verifying BLAKE3",
            Self::Completed => "Completed",
            Self::Cancelled => "Cancelled",
            Self::Failed => "Failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferSnapshot {
    pub transfer_id: u64,
    pub direction: TransferDirection,
    pub file_name: String,
    pub total_bytes: u64,
    pub transferred_bytes: u64,
    pub resumed_bytes: u64,
    pub speed_bps: u64,
    pub status: TransferStatus,
    pub error: Option<String>,
    pub saved_path: Option<PathBuf>,
    pub blake3_short: String,
    pub started_at_unix: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PartialMeta {
    file_name: String,
    total_size: u64,
    chunk_size: u32,
    total_chunks: u32,
    blake3_hash: [u8; 32],
    received_bitmap: Vec<u8>,
}

struct SpeedSample {
    started_at: Instant,
    last_tick: Instant,
    last_bytes: u64,
    smoothed_bps: u64,
}

impl SpeedSample {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            started_at: now,
            last_tick: now,
            last_bytes: 0,
            smoothed_bps: 0,
        }
    }

    fn record_delta(&mut self, delta_bytes: u64) -> u64 {
        self.last_bytes = self.last_bytes.saturating_add(delta_bytes);
        let elapsed = self.last_tick.elapsed();
        if elapsed >= Duration::from_millis(250) {
            let inst = ((self.last_bytes as f64) / elapsed.as_secs_f64()).round() as u64;
            self.smoothed_bps = if self.smoothed_bps == 0 {
                inst
            } else {
                (self.smoothed_bps * 3 + inst) / 4
            };
            self.last_bytes = 0;
            self.last_tick = Instant::now();
        } else if self.smoothed_bps == 0 && self.started_at.elapsed() >= Duration::from_millis(20) {
            let inst = ((self.last_bytes as f64) / self.started_at.elapsed().as_secs_f64()).round()
                as u64;
            return inst;
        }
        self.smoothed_bps
    }
}

struct TransferRecord {
    snapshot: TransferSnapshot,
    cancel: Arc<AtomicBool>,
    speed: SpeedSample,
}

struct IncomingTransfer {
    transfer_id: u64,
    clean_name: String,
    total_size: u64,
    chunk_size: u32,
    total_chunks: u32,
    blake3_hash: [u8; 32],
    part_path: PathBuf,
    meta_path: PathBuf,
    part_file: Arc<std::sync::Mutex<std::fs::File>>,
    bitmap: Arc<std::sync::Mutex<Vec<u8>>>,
    cancel: Arc<AtomicBool>,
    chunks_since_meta_flush: std::sync::atomic::AtomicU32,
    meta_write_lock: AsyncMutex<()>,
}

impl IncomingTransfer {
    async fn flush_meta(&self) -> Result<()> {
        let _guard = self.meta_write_lock.lock().await;
        let bitmap = self.bitmap.lock().unwrap().clone();
        let meta = PartialMeta {
            file_name: self.clean_name.clone(),
            total_size: self.total_size,
            chunk_size: self.chunk_size,
            total_chunks: self.total_chunks,
            blake3_hash: self.blake3_hash,
            received_bitmap: bitmap,
        };
        let meta_path = self.meta_path.clone();
        let json = serde_json::to_vec(&meta).context("serialize partial meta")?;
        tokio::task::spawn_blocking(move || {
            let tmp = meta_path.with_extension("reachmeta.tmp");
            if std::fs::write(&tmp, &json).is_ok() {
                if std::fs::rename(&tmp, &meta_path).is_ok() {
                    return Ok::<(), anyhow::Error>(());
                }
                let _ = std::fs::remove_file(&tmp);
            }
            std::fs::write(&meta_path, &json)?;
            Ok(())
        })
        .await??;
        Ok(())
    }
}

/// Manages concurrent low-priority bidirectional QUIC file transfers and a sandboxed Inbox.
pub struct FileTransferManager {
    inbox_dir: Mutex<PathBuf>,
    allow_incoming: AtomicBool,
    next_id: AtomicU64,
    records: Mutex<HashMap<u64, TransferRecord>>,
    order: Mutex<VecDeque<u64>>,
    incoming: Mutex<HashMap<u64, Arc<IncomingTransfer>>>,
    clipboard: Arc<ClipboardSyncManager>,
    pending_drop_paths: Mutex<VecDeque<PathBuf>>,
}

impl std::fmt::Debug for FileTransferManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileTransferManager")
            .field("inbox_dir", &self.inbox_dir())
            .field("allow_incoming", &self.allow_incoming.load(Ordering::Relaxed))
            .field("clipboard_enabled", &self.clipboard.is_enabled())
            .finish()
    }
}

impl FileTransferManager {
    pub fn new(inbox_dir: PathBuf) -> Self {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as u64)
            .unwrap_or(1)
            .max(1);
        Self {
            inbox_dir: Mutex::new(inbox_dir),
            allow_incoming: AtomicBool::new(true),
            next_id: AtomicU64::new(seed << 16 | 1),
            records: Mutex::new(HashMap::new()),
            order: Mutex::new(VecDeque::new()),
            incoming: Mutex::new(HashMap::new()),
            clipboard: Arc::new(ClipboardSyncManager::new()),
            pending_drop_paths: Mutex::new(VecDeque::new()),
        }
    }

    pub fn clipboard(&self) -> &Arc<ClipboardSyncManager> {
        &self.clipboard
    }

    pub fn clip_cache_dir(&self) -> PathBuf {
        self.inbox_dir().join(".clip_cache")
    }

    /// Pop completed files transferred via `FileTransferPurpose::WindowDrop` for OS clipboard/drop staging.
    pub fn take_completed_drops(&self) -> Vec<PathBuf> {
        self.pending_drop_paths.lock().unwrap().drain(..).collect()
    }

    pub fn inbox_dir(&self) -> PathBuf {
        self.inbox_dir.lock().unwrap().clone()
    }

    pub fn set_inbox_dir(&self, dir: PathBuf) {
        *self.inbox_dir.lock().unwrap() = dir;
    }

    pub fn allow_incoming(&self) -> bool {
        self.allow_incoming.load(Ordering::Relaxed)
    }

    pub fn set_allow_incoming(&self, allow: bool) {
        self.allow_incoming.store(allow, Ordering::Relaxed);
    }

    pub fn snapshots(&self) -> Vec<TransferSnapshot> {
        let order = self.order.lock().unwrap();
        let map = self.records.lock().unwrap();
        order
            .iter()
            .rev()
            .filter_map(|id| map.get(id).map(|r| r.snapshot.clone()))
            .collect()
    }

    pub fn active_count(&self) -> usize {
        self.records
            .lock()
            .unwrap()
            .values()
            .filter(|r| r.snapshot.status.is_active())
            .count()
    }

    pub fn cancel(&self, transfer_id: u64) {
        if let Some(rec) = self.records.lock().unwrap().get_mut(&transfer_id) {
            rec.cancel.store(true, Ordering::Relaxed);
            if rec.snapshot.status.is_active() {
                rec.snapshot.status = TransferStatus::Cancelled;
                rec.snapshot.speed_bps = 0;
            }
        }
        if let Some(inc) = self.incoming.lock().unwrap().get(&transfer_id) {
            inc.cancel.store(true, Ordering::Relaxed);
        }
    }

    pub fn clear_finished(&self) {
        let mut order = self.order.lock().unwrap();
        let mut map = self.records.lock().unwrap();
        order.retain(|id| map.get(id).is_some_and(|r| r.snapshot.status.is_active()));
        map.retain(|_, r| r.snapshot.status.is_active());
    }

    fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn insert_record(&self, snapshot: TransferSnapshot, cancel: Arc<AtomicBool>) {
        let id = snapshot.transfer_id;
        let mut map = self.records.lock().unwrap();
        let mut order = self.order.lock().unwrap();
        map.insert(
            id,
            TransferRecord {
                snapshot,
                cancel,
                speed: SpeedSample::new(),
            },
        );
        order.push_back(id);
        while order.len() > MAX_HISTORY_ENTRIES {
            if let Some(pos) = order
                .iter()
                .position(|old_id| map.get(old_id).is_some_and(|r| !r.snapshot.status.is_active()))
            {
                if let Some(removed) = order.remove(pos) {
                    map.remove(&removed);
                }
            } else {
                break;
            }
        }
    }

    fn update_record(&self, transfer_id: u64, f: impl FnOnce(&mut TransferRecord)) {
        if let Some(rec) = self.records.lock().unwrap().get_mut(&transfer_id) {
            f(rec);
        }
    }

    fn add_progress(&self, transfer_id: u64, delta_bytes: u64) {
        self.update_record(transfer_id, |rec| {
            rec.snapshot.transferred_bytes = rec
                .snapshot
                .transferred_bytes
                .saturating_add(delta_bytes)
                .min(rec.snapshot.total_bytes);
            rec.snapshot.speed_bps = rec.speed.record_delta(delta_bytes);
        });
    }

    fn get_snapshot(&self, transfer_id: u64) -> Option<TransferSnapshot> {
        self.records
            .lock()
            .unwrap()
            .get(&transfer_id)
            .map(|r| r.snapshot.clone())
    }

    /// Listen for incoming secondary `RFIL` / `RCHK` bi-directional streams on `conn` until `stop`.
    pub fn spawn_accept_loop(
        self: &Arc<Self>,
        conn: Connection,
        stop: Arc<AtomicBool>,
    ) -> tokio::task::JoinHandle<()> {
        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                if stop.load(Ordering::Relaxed) || conn.close_reason().is_some() {
                    break;
                }
                let accepted = tokio::select! {
                    res = conn.accept_bi() => res,
                    _ = tokio::time::sleep(Duration::from_millis(200)) => continue,
                };
                let (send, mut recv) = match accepted {
                    Ok(pair) => pair,
                    Err(_) => break,
                };
                let mgr_c = Arc::clone(&mgr);
                tokio::spawn(async move {
                    if let Err(e) = mgr_c.dispatch_incoming_stream(send, &mut recv).await {
                        tracing::debug!("file bi-stream closed/error: {e:#}");
                    }
                });
            }
        })
    }

    async fn dispatch_incoming_stream(
        &self,
        send: SendStream,
        recv: &mut RecvStream,
    ) -> Result<()> {
        let _ = send.set_priority(FILE_STREAM_PRIORITY);
        let mut magic = [0u8; 4];
        recv.read_exact(&mut magic)
            .await
            .context("read stream magic")?;
        if magic == STREAM_MAGIC_FILE_CTRL {
            self.handle_incoming_ctrl(send, recv).await
        } else if magic == STREAM_MAGIC_FILE_CHUNK {
            self.handle_incoming_chunk_stream(send, recv).await
        } else if magic == STREAM_MAGIC_CLIPBOARD {
            self.clipboard.handle_incoming_stream(send, recv).await
        } else if magic == STREAM_MAGIC_CLIP_FILE {
            self.clipboard.handle_incoming_file_pull(send, recv).await
        } else {
            tracing::debug!("ignoring unknown secondary bi-stream magic {:?}", magic);
            Ok(())
        }
    }

    async fn handle_incoming_ctrl(
        &self,
        mut send: SendStream,
        recv: &mut RecvStream,
    ) -> Result<()> {
        let offer: FileOffer = read_msg(recv).await.context("read FileOffer")?;

        if !self.allow_incoming() {
            let _ = write_msg(
                &mut send,
                &FileOfferReply::Rejected {
                    reason: "Incoming file transfers are disabled on the receiver.".into(),
                },
            )
            .await;
            let _ = send.finish();
            return Ok(());
        }
        if offer.total_size > MAX_FILE_SIZE || offer.chunk_size == 0 || offer.chunk_size > 16 * 1024 * 1024 {
            let _ = write_msg(
                &mut send,
                &FileOfferReply::Rejected {
                    reason: format!(
                        "Rejected offer ({} bytes, chunk {} B out of range).",
                        offer.total_size, offer.chunk_size
                    ),
                },
            )
            .await;
            let _ = send.finish();
            return Ok(());
        }
        let expected_chunks = if offer.total_size == 0 {
            0
        } else {
            offer.total_size.div_ceil(offer.chunk_size as u64) as u32
        };
        if offer.total_chunks != expected_chunks {
            let _ = write_msg(
                &mut send,
                &FileOfferReply::Rejected {
                    reason: "Mismatched total_chunks metadata.".into(),
                },
            )
            .await;
            let _ = send.finish();
            return Ok(());
        }
        if self.incoming.lock().unwrap().contains_key(&offer.transfer_id) {
            let _ = write_msg(
                &mut send,
                &FileOfferReply::Rejected {
                    reason: "Duplicate transfer_id.".into(),
                },
            )
            .await;
            let _ = send.finish();
            return Ok(());
        }

        let clean_name = sanitize_filename(&offer.file_name);
        let hex = blake3_hex(&offer.blake3_hash);
        let short_hash = hex[..12].to_string();
        let cur_inbox = self.inbox_dir();
        let partial_dir = cur_inbox.join(".partial");
        let part_path = partial_dir.join(format!("{hex}.reachpart"));
        let meta_path = partial_dir.join(format!("{hex}.reachmeta.json"));
        let bm_bytes = bitmap_len(offer.total_chunks);
        let cancel = Arc::new(AtomicBool::new(false));

        let setup_part_path = part_path.clone();
        let setup_meta_path = meta_path.clone();
        let setup_inbox = cur_inbox;
        let setup_partial = partial_dir.clone();
        let offer_clone = offer.clone();
        let clean_clone = clean_name.clone();

        let (file, bitmap) = tokio::task::spawn_blocking(move || -> Result<(std::fs::File, Vec<u8>)> {
            std::fs::create_dir_all(&setup_inbox).context("create Inbox dir")?;
            std::fs::create_dir_all(&setup_partial).context("create .partial dir")?;

            let mut existing_bitmap = None;
            if setup_meta_path.exists() && setup_part_path.exists() {
                if let Ok(raw) = std::fs::read(&setup_meta_path) {
                    if let Ok(meta) = serde_json::from_slice::<PartialMeta>(&raw) {
                        if meta.blake3_hash == offer_clone.blake3_hash
                            && meta.total_size == offer_clone.total_size
                            && meta.chunk_size == offer_clone.chunk_size
                            && meta.total_chunks == offer_clone.total_chunks
                            && meta.received_bitmap.len() == bm_bytes
                        {
                            if let Ok(md) = std::fs::metadata(&setup_part_path) {
                                if md.len() == offer_clone.total_size {
                                    existing_bitmap = Some(meta.received_bitmap);
                                }
                            }
                        }
                    }
                }
            }

            let bm = if let Some(bm) = existing_bitmap {
                bm
            } else {
                let f = std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .read(true)
                    .write(true)
                    .open(&setup_part_path)
                    .context("create .reachpart file")?;
                f.set_len(offer_clone.total_size)
                    .context("preallocate .reachpart file")?;
                let bm = vec![0u8; bm_bytes];
                let meta = PartialMeta {
                    file_name: clean_clone,
                    total_size: offer_clone.total_size,
                    chunk_size: offer_clone.chunk_size,
                    total_chunks: offer_clone.total_chunks,
                    blake3_hash: offer_clone.blake3_hash,
                    received_bitmap: bm.clone(),
                };
                let json = serde_json::to_vec(&meta)?;
                std::fs::write(&setup_meta_path, &json)?;
                return Ok((f, bm));
            };

            let f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&setup_part_path)
                .context("open existing .reachpart file")?;
            Ok((f, bm))
        })
        .await??;

        let resumed_bytes = bitmap_received_bytes(
            &bitmap,
            offer.total_chunks,
            offer.chunk_size,
            offer.total_size,
        );
        let initial_status = if offer.total_size == 0 || resumed_bytes == offer.total_size {
            TransferStatus::Verifying
        } else {
            TransferStatus::InProgress
        };
        self.insert_record(
            TransferSnapshot {
                transfer_id: offer.transfer_id,
                direction: TransferDirection::Receive,
                file_name: clean_name.clone(),
                total_bytes: offer.total_size,
                transferred_bytes: resumed_bytes,
                resumed_bytes,
                speed_bps: 0,
                status: initial_status,
                error: None,
                saved_path: None,
                blake3_short: short_hash,
                started_at_unix: now_unix(),
            },
            cancel.clone(),
        );

        let transfer = Arc::new(IncomingTransfer {
            transfer_id: offer.transfer_id,
            clean_name: clean_name.clone(),
            total_size: offer.total_size,
            chunk_size: offer.chunk_size,
            total_chunks: offer.total_chunks,
            blake3_hash: offer.blake3_hash,
            part_path: part_path.clone(),
            meta_path: meta_path.clone(),
            part_file: Arc::new(std::sync::Mutex::new(file)),
            bitmap: Arc::new(std::sync::Mutex::new(bitmap.clone())),
            cancel: cancel.clone(),
            chunks_since_meta_flush: std::sync::atomic::AtomicU32::new(0),
            meta_write_lock: AsyncMutex::new(()),
        });
        self.incoming
            .lock()
            .unwrap()
            .insert(offer.transfer_id, Arc::clone(&transfer));

        write_msg(
            &mut send,
            &FileOfferReply::Accepted {
                already_have_bitmap: bitmap,
                resumed_bytes,
            },
        )
        .await?;

        let ctrl_res: Result<()> = async {
            loop {
                match read_msg::<FileControlMsg>(recv).await? {
                    FileControlMsg::Cancel => {
                        cancel.store(true, Ordering::Relaxed);
                        self.update_record(offer.transfer_id, |r| {
                            if r.snapshot.status.is_active() {
                                r.snapshot.status = TransferStatus::Cancelled;
                                r.snapshot.speed_bps = 0;
                            }
                        });
                        let _ = transfer.flush_meta().await;
                        return Ok(());
                    }
                    FileControlMsg::Finish => {
                        if cancel.load(Ordering::Relaxed) {
                            let _ = write_msg(
                                &mut send,
                                &FileControlMsg::Failed {
                                    reason: "Transfer cancelled by receiver.".into(),
                                },
                            )
                            .await;
                            return Ok(());
                        }
                        self.update_record(offer.transfer_id, |r| {
                            r.snapshot.status = TransferStatus::Verifying;
                            r.snapshot.speed_bps = 0;
                        });
                        transfer.flush_meta().await?;
                        let missing_len = {
                            let bm = transfer.bitmap.lock().unwrap();
                            bitmap_missing_indices(&bm, offer.total_chunks).len()
                        };
                        if missing_len > 0 {
                            let msg = format!(
                                "Missing {missing_len} chunks before finish verification"
                            );
                            self.fail_record(offer.transfer_id, msg.clone());
                            let _ = write_msg(
                                &mut send,
                                &FileControlMsg::Failed { reason: msg },
                            )
                            .await;
                            return Ok(());
                        }

                        // Sync and verify whole-file BLAKE3, then move atomically to unique destination.
                        let verify_part = transfer.part_path.clone();
                        let verify_meta = transfer.meta_path.clone();
                        let verify_file = Arc::clone(&transfer.part_file);
                        let expected_hash = transfer.blake3_hash;
                        let inbox = self.inbox_dir();
                        let cname = transfer.clean_name.clone();

                        let finalized = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
                            {
                                let f = verify_file.lock().unwrap();
                                f.sync_all().context("sync partial file")?;
                            }
                            let actual = hash_file_blake3(&verify_part, None)?;
                            if actual != expected_hash {
                                bail!("whole-file BLAKE3 mismatch");
                            }
                            let dest = unique_destination_path(&inbox, &cname);
                            if std::fs::rename(&verify_part, &dest).is_err() {
                                std::fs::copy(&verify_part, &dest)
                                    .context("copy verified file to Inbox")?;
                                let _ = std::fs::remove_file(&verify_part);
                            }
                            let _ = std::fs::remove_file(&verify_meta);
                            Ok(dest)
                        })
                        .await??;

                        let saved_name = finalized
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or(&transfer.clean_name)
                            .to_string();
                        self.update_record(offer.transfer_id, |r| {
                            r.snapshot.status = TransferStatus::Completed;
                            r.snapshot.transferred_bytes = r.snapshot.total_bytes;
                            r.snapshot.speed_bps = 0;
                            r.snapshot.saved_path = Some(finalized.clone());
                        });
                        tracing::info!("file received into Inbox: {}", finalized.display());
                        if offer.purpose == FileTransferPurpose::WindowDrop {
                            self.pending_drop_paths.lock().unwrap().push_back(finalized.clone());
                        }
                        write_msg(&mut send, &FileControlMsg::Verified { saved_name }).await?;
                        return Ok(());
                    }
                    FileControlMsg::Verified { .. } | FileControlMsg::Failed { .. } => {}
                }
            }
        }
        .await;

        self.incoming.lock().unwrap().remove(&offer.transfer_id);
        let _ = send.finish();

        if let Err(e) = ctrl_res {
            let _ = transfer.flush_meta().await;
            self.fail_record(offer.transfer_id, format!("{e:#}"));
        }
        Ok(())
    }

    async fn handle_incoming_chunk_stream(
        &self,
        mut send: SendStream,
        recv: &mut RecvStream,
    ) -> Result<()> {
        let mut received_chunks = 0u32;
        let mut last_transfer: Option<Arc<IncomingTransfer>> = None;
        let mut chunk_buf = Vec::new();

        let stream_res: Result<()> = async {
            while let Some(hdr) = read_chunk_header_opt(recv).await? {
                let transfer = match last_transfer.as_ref() {
                    Some(t) if t.transfer_id == hdr.transfer_id => Arc::clone(t),
                    _ => {
                        let found = self
                            .incoming
                            .lock()
                            .unwrap()
                            .get(&hdr.transfer_id)
                            .cloned()
                            .context("unknown transfer_id for chunk")?;
                        last_transfer = Some(Arc::clone(&found));
                        found
                    }
                };

                if transfer.cancel.load(Ordering::Relaxed) {
                    bail!("transfer cancelled");
                }
                if hdr.chunk_idx >= transfer.total_chunks {
                    bail!("chunk_idx {} out of range", hdr.chunk_idx);
                }
                let exp_len = expected_chunk_len(
                    hdr.chunk_idx,
                    transfer.total_chunks,
                    transfer.chunk_size,
                    transfer.total_size,
                );
                if hdr.chunk_len != exp_len {
                    bail!(
                        "chunk {} length {} != expected {}",
                        hdr.chunk_idx,
                        hdr.chunk_len,
                        exp_len
                    );
                }

                chunk_buf.resize(hdr.chunk_len as usize, 0);
                recv.read_exact(&mut chunk_buf)
                    .await
                    .context("read chunk payload")?;

                let actual_hash = *blake3::hash(&chunk_buf).as_bytes();
                if actual_hash != hdr.chunk_blake3 {
                    bail!("chunk {} BLAKE3 mismatch", hdr.chunk_idx);
                }

                let already_had = {
                    let bm = transfer.bitmap.lock().unwrap();
                    bitmap_get(&bm, hdr.chunk_idx)
                };

                let write_data = chunk_buf.clone();
                let write_file = Arc::clone(&transfer.part_file);
                let offset = (hdr.chunk_idx as u64) * (transfer.chunk_size as u64);
                tokio::task::spawn_blocking(move || -> Result<()> {
                    let mut f = write_file.lock().unwrap();
                    f.seek(SeekFrom::Start(offset)).context("seek .reachpart")?;
                    f.write_all(&write_data).context("write .reachpart chunk")?;
                    Ok(())
                })
                .await??;

                {
                    let mut bm = transfer.bitmap.lock().unwrap();
                    bitmap_set(&mut bm, hdr.chunk_idx);
                }
                if !already_had {
                    self.add_progress(transfer.transfer_id, hdr.chunk_len as u64);
                }
                received_chunks += 1;
                if transfer
                    .chunks_since_meta_flush
                    .fetch_add(1, Ordering::Relaxed)
                    .is_multiple_of(8)
                {
                    let _ = transfer.flush_meta().await;
                }
            }
            Ok(())
        }
        .await;

        if let Some(t) = &last_transfer {
            let _ = t.flush_meta().await;
        }

        let ack = match stream_res {
            Ok(()) => ChunkStreamAck {
                received_chunks,
                error: None,
            },
            Err(e) => ChunkStreamAck {
                received_chunks,
                error: Some(format!("{e:#}")),
            },
        };
        let _ = write_msg(&mut send, &ack).await;
        let _ = send.finish();
        Ok(())
    }

    fn fail_record(&self, transfer_id: u64, reason: String) {
        self.update_record(transfer_id, |r| {
            if r.snapshot.status != TransferStatus::Cancelled {
                r.snapshot.status = TransferStatus::Failed;
                r.snapshot.error = Some(reason);
                r.snapshot.speed_bps = 0;
            }
        });
    }

    /// Send `path` over `conn` on low-priority parallel QUIC streams with BLAKE3 & resume.
    pub async fn send_file(
        self: &Arc<Self>,
        conn: &Connection,
        path: PathBuf,
    ) -> Result<TransferSnapshot> {
        self.send_file_with_purpose(conn, path, FileTransferPurpose::Standard)
            .await
    }

    /// Send `path` over `conn` tagging whether it was triggered by a remote window drop (`WindowDrop`).
    pub async fn send_file_with_purpose(
        self: &Arc<Self>,
        conn: &Connection,
        path: PathBuf,
        purpose: FileTransferPurpose,
    ) -> Result<TransferSnapshot> {
        let transfer_id = self.alloc_id();
        let meta = tokio::fs::metadata(&path)
            .await
            .with_context(|| format!("stat {}", path.display()))?;
        let total_size = meta.len();
        if total_size > MAX_FILE_SIZE {
            bail!("file too large ({total_size} bytes > {MAX_FILE_SIZE})");
        }
        let raw_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_string();
        let file_name = sanitize_filename(&raw_name);
        let cancel = Arc::new(AtomicBool::new(false));

        self.insert_record(
            TransferSnapshot {
                transfer_id,
                direction: TransferDirection::Send,
                file_name: file_name.clone(),
                total_bytes: total_size,
                transferred_bytes: 0,
                resumed_bytes: 0,
                speed_bps: 0,
                status: TransferStatus::Hashing,
                error: None,
                saved_path: None,
                blake3_short: String::from("..."),
                started_at_unix: now_unix(),
            },
            cancel.clone(),
        );

        let hash_path = path.clone();
        let hash_cancel = cancel.clone();
        let blake3_hash = match tokio::task::spawn_blocking(move || {
            hash_file_blake3(&hash_path, Some(&hash_cancel))
        })
        .await
        {
            Ok(Ok(h)) => h,
            Ok(Err(e)) => {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(self.get_snapshot(transfer_id).unwrap());
                }
                self.fail_record(transfer_id, format!("{e:#}"));
                return Err(e);
            }
            Err(e) => {
                let err = anyhow::anyhow!("hash task failed: {e}");
                self.fail_record(transfer_id, format!("{err:#}"));
                return Err(err);
            }
        };

        let short_hash = blake3_hex(&blake3_hash)[..12].to_string();
        self.update_record(transfer_id, |r| {
            r.snapshot.blake3_short = short_hash;
            r.snapshot.status = TransferStatus::InProgress;
        });

        let res: Result<TransferSnapshot> = async {
            let (mut ctrl_send, mut ctrl_recv) =
                conn.open_bi().await.context("open file control stream")?;
            let _ = ctrl_send.set_priority(FILE_STREAM_PRIORITY);
            ctrl_send
                .write_all(&STREAM_MAGIC_FILE_CTRL)
                .await
                .context("write RFIL magic")?;

            let chunk_size = CHUNK_SIZE as u32;
            let total_chunks = if total_size == 0 {
                0
            } else {
                total_size.div_ceil(chunk_size as u64) as u32
            };
            let offer = FileOffer {
                transfer_id,
                file_name: file_name.clone(),
                total_size,
                chunk_size,
                total_chunks,
                blake3_hash,
                purpose,
            };
            write_msg(&mut ctrl_send, &offer).await?;

            let reply: FileOfferReply = read_msg(&mut ctrl_recv)
                .await
                .context("read FileOfferReply")?;
            let (already_bm, resumed_bytes) = match reply {
                FileOfferReply::Accepted {
                    already_have_bitmap,
                    resumed_bytes,
                } => (already_have_bitmap, resumed_bytes),
                FileOfferReply::AlreadyComplete { saved_name } => {
                    self.update_record(transfer_id, |r| {
                        r.snapshot.status = TransferStatus::Completed;
                        r.snapshot.transferred_bytes = total_size;
                        r.snapshot.resumed_bytes = total_size;
                        r.snapshot.speed_bps = 0;
                    });
                    tracing::info!("peer reported already complete: {saved_name}");
                    let _ = ctrl_send.finish();
                    return Ok(self.get_snapshot(transfer_id).unwrap());
                }
                FileOfferReply::Rejected { reason } => {
                    bail!("file transfer rejected by peer: {reason}");
                }
            };

            self.update_record(transfer_id, |r| {
                r.snapshot.resumed_bytes = resumed_bytes;
                r.snapshot.transferred_bytes = resumed_bytes.min(total_size);
            });

            let missing = bitmap_missing_indices(&already_bm, total_chunks);
            if !missing.is_empty() {
                let queue = Arc::new(Mutex::new(VecDeque::from(missing)));
                let worker_count = PARALLEL_CHUNK_STREAMS.min(queue.lock().unwrap().len());
                let mut set = tokio::task::JoinSet::new();

                for _ in 0..worker_count {
                    let conn_w = conn.clone();
                    let queue_w = Arc::clone(&queue);
                    let path_w = path.clone();
                    let cancel_w = cancel.clone();
                    let mgr_w = Arc::clone(self);

                    set.spawn(async move {
                        let (mut c_send, mut c_recv) =
                            conn_w.open_bi().await.context("open RCHK stream")?;
                        let _ = c_send.set_priority(FILE_STREAM_PRIORITY);
                        c_send
                            .write_all(&STREAM_MAGIC_FILE_CHUNK)
                            .await
                            .context("write RCHK magic")?;

                        loop {
                            if cancel_w.load(Ordering::Relaxed) {
                                break;
                            }
                            let next_idx = { queue_w.lock().unwrap().pop_front() };
                            let Some(chunk_idx) = next_idx else { break };

                            let exp_len =
                                expected_chunk_len(chunk_idx, total_chunks, chunk_size, total_size);
                            let offset = (chunk_idx as u64) * (chunk_size as u64);
                            let p_read = path_w.clone();
                            let bytes = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
                                let mut f = std::fs::File::open(&p_read)
                                    .with_context(|| format!("open {}", p_read.display()))?;
                                f.seek(SeekFrom::Start(offset))?;
                                let mut buf = vec![0u8; exp_len as usize];
                                f.read_exact(&mut buf)?;
                                Ok(buf)
                            })
                            .await??;

                            let chunk_blake3 = *blake3::hash(&bytes).as_bytes();
                            let hdr = ChunkHeader {
                                transfer_id,
                                chunk_idx,
                                chunk_len: exp_len,
                                chunk_blake3,
                            };
                            write_msg(&mut c_send, &hdr).await?;
                            c_send.write_all(&bytes).await.context("write chunk bytes")?;
                            mgr_w.add_progress(transfer_id, exp_len as u64);
                        }

                        c_send.finish().context("finish RCHK stream")?;
                        let ack: ChunkStreamAck =
                            read_msg(&mut c_recv).await.context("read ChunkStreamAck")?;
                        if let Some(err) = ack.error {
                            bail!("chunk worker failed on peer: {err}");
                        }
                        Ok::<(), anyhow::Error>(())
                    });
                }

                let mut first_err: Option<anyhow::Error> = None;
                while let Some(joined) = set.join_next().await {
                    match joined {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            if first_err.is_none() {
                                first_err = Some(e);
                            }
                            cancel.store(true, Ordering::Relaxed);
                        }
                        Err(e) => {
                            if first_err.is_none() {
                                first_err = Some(anyhow::anyhow!("chunk worker panicked: {e}"));
                            }
                            cancel.store(true, Ordering::Relaxed);
                        }
                    }
                }
                if let Some(err) = first_err {
                    if !cancel.load(Ordering::Relaxed) {
                        return Err(err);
                    }
                    if self
                        .get_snapshot(transfer_id)
                        .is_some_and(|s| s.status != TransferStatus::Cancelled)
                    {
                        return Err(err);
                    }
                }
            }

            if cancel.load(Ordering::Relaxed) {
                let _ = write_msg(&mut ctrl_send, &FileControlMsg::Cancel).await;
                let _ = ctrl_send.finish();
                self.update_record(transfer_id, |r| {
                    r.snapshot.status = TransferStatus::Cancelled;
                    r.snapshot.speed_bps = 0;
                });
                return Ok(self.get_snapshot(transfer_id).unwrap());
            }

            self.update_record(transfer_id, |r| {
                r.snapshot.status = TransferStatus::Verifying;
                r.snapshot.speed_bps = 0;
            });
            write_msg(&mut ctrl_send, &FileControlMsg::Finish).await?;

            match read_msg::<FileControlMsg>(&mut ctrl_recv)
                .await
                .context("read Finish reply")?
            {
                FileControlMsg::Verified { saved_name } => {
                    self.update_record(transfer_id, |r| {
                        r.snapshot.status = TransferStatus::Completed;
                        r.snapshot.transferred_bytes = total_size;
                        r.snapshot.speed_bps = 0;
                    });
                    tracing::info!(
                        "file sent cleanly ({total_size} B, resumed {resumed_bytes} B -> {saved_name})"
                    );
                }
                FileControlMsg::Failed { reason } => {
                    bail!("receiver failed verification: {reason}");
                }
                other => {
                    bail!("unexpected Finish response: {other:?}");
                }
            }
            let _ = ctrl_send.finish();
            Ok(self.get_snapshot(transfer_id).unwrap())
        }
        .await;

        if let Err(e) = &res {
            self.fail_record(transfer_id, format!("{e:#}"));
        }
        res
    }
}

fn hash_file_blake3(path: &Path, cancel: Option<&AtomicBool>) -> Result<[u8; 32]> {
    let mut file =
        std::fs::File::open(path).with_context(|| format!("open {} for hashing", path.display()))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            bail!("transfer cancelled");
        }
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(*hasher.finalize().as_bytes())
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_speed(bps: u64) -> String {
    if bps == 0 {
        return "--".into();
    }
    format!("{}/s", format_bytes(bps))
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::{Endpoint, EndpointAddr, RelayMode, TransportAddr};

    const TEST_ALPN: &[u8] = b"reach-files-test/1";

    fn temp_test_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "reach-files-test-{tag}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    async fn connect_pair() -> (Endpoint, Endpoint, Connection, Connection) {
        let ep_server = Endpoint::builder(iroh::endpoint::presets::N0)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![TEST_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let ep_client = Endpoint::builder(iroh::endpoint::presets::N0)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![TEST_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();

        let srv_addr = ep_server.addr();
        let target = EndpointAddr::from_parts(
            ep_server.id(),
            srv_addr.ip_addrs().copied().map(TransportAddr::Ip),
        );

        let (srv_res, cli_res) = tokio::join!(
            async {
                let inc = ep_server.accept().await.unwrap();
                inc.await.unwrap()
            },
            async { ep_client.connect(target, TEST_ALPN).await.unwrap() }
        );
        (ep_server, ep_client, srv_res, cli_res)
    }

    fn make_pattern_bytes(len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let mut x: u32 = 0x1234_5678;
        for (i, b) in out.iter_mut().enumerate() {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223 ^ i as u32);
            *b = (x >> 24) as u8;
        }
        out
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn quic_parallel_transfer_and_blake3_verification_roundtrip() {
        let root = temp_test_dir("roundtrip");
        let src_dir = root.join("src");
        let inbox = root.join("inbox");
        std::fs::create_dir_all(&src_dir).unwrap();

        let payload = make_pattern_bytes(4 * 1024 * 1024 + 137);
        let src_file = src_dir.join("large_capture.bin");
        std::fs::write(&src_file, &payload).unwrap();

        let (ep_srv, ep_cli, srv_conn, cli_conn) = connect_pair().await;
        let stop = Arc::new(AtomicBool::new(false));
        let rx_mgr = Arc::new(FileTransferManager::new(inbox.clone()));
        let tx_mgr = Arc::new(FileTransferManager::new(root.join("tx_inbox")));

        let accept_task = rx_mgr.spawn_accept_loop(srv_conn, stop.clone());
        let snap = tx_mgr.send_file(&cli_conn, src_file).await.unwrap();

        assert_eq!(snap.status, TransferStatus::Completed);
        assert_eq!(snap.total_bytes, payload.len() as u64);
        assert_eq!(snap.transferred_bytes, payload.len() as u64);
        assert_eq!(snap.resumed_bytes, 0);

        let rx_snaps = rx_mgr.snapshots();
        assert_eq!(rx_snaps.len(), 1);
        assert_eq!(rx_snaps[0].status, TransferStatus::Completed);
        let saved = rx_snaps[0].saved_path.clone().unwrap();
        assert_eq!(std::fs::read(&saved).unwrap(), payload);

        stop.store(true, Ordering::Relaxed);
        let _ = accept_task.await;
        ep_cli.close().await;
        ep_srv.close().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn quic_transfer_resumes_from_partial_chunks_and_verifies_blake3() {
        let root = temp_test_dir("resume");
        let src_dir = root.join("src");
        let inbox = root.join("inbox");
        let partial = inbox.join(".partial");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&partial).unwrap();

        // 4 full chunks (2 MiB total). Pre-seed chunks 0 and 2 cleanly in `.partial`.
        let payload = make_pattern_bytes(4 * CHUNK_SIZE);
        let src_file = src_dir.join("resume_me.iso");
        std::fs::write(&src_file, &payload).unwrap();

        let hash = *blake3::hash(&payload).as_bytes();
        let hex = blake3_hex(&hash);
        let part_path = partial.join(format!("{hex}.reachpart"));
        let meta_path = partial.join(format!("{hex}.reachmeta.json"));

        let mut partial_bytes = vec![0u8; payload.len()];
        partial_bytes[0..CHUNK_SIZE].copy_from_slice(&payload[0..CHUNK_SIZE]);
        partial_bytes[2 * CHUNK_SIZE..3 * CHUNK_SIZE]
            .copy_from_slice(&payload[2 * CHUNK_SIZE..3 * CHUNK_SIZE]);
        std::fs::write(&part_path, &partial_bytes).unwrap();

        let mut bm = vec![0u8; bitmap_len(4)];
        bitmap_set(&mut bm, 0);
        bitmap_set(&mut bm, 2);
        let meta = PartialMeta {
            file_name: "resume_me.iso".into(),
            total_size: payload.len() as u64,
            chunk_size: CHUNK_SIZE as u32,
            total_chunks: 4,
            blake3_hash: hash,
            received_bitmap: bm,
        };
        std::fs::write(&meta_path, serde_json::to_vec(&meta).unwrap()).unwrap();

        let (ep_srv, ep_cli, srv_conn, cli_conn) = connect_pair().await;
        let stop = Arc::new(AtomicBool::new(false));
        let rx_mgr = Arc::new(FileTransferManager::new(inbox.clone()));
        let tx_mgr = Arc::new(FileTransferManager::new(root.join("tx_inbox")));

        let accept_task = rx_mgr.spawn_accept_loop(srv_conn, stop.clone());
        let snap = tx_mgr.send_file(&cli_conn, src_file).await.unwrap();

        assert_eq!(snap.status, TransferStatus::Completed);
        assert_eq!(snap.resumed_bytes, (2 * CHUNK_SIZE) as u64);
        assert!(!meta_path.exists());
        assert!(!part_path.exists());
        assert_eq!(std::fs::read(inbox.join("resume_me.iso")).unwrap(), payload);

        stop.store(true, Ordering::Relaxed);
        let _ = accept_task.await;
        ep_cli.close().await;
        ep_srv.close().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn quic_transfer_respects_allow_incoming_false() {
        let root = temp_test_dir("disabled");
        let src_dir = root.join("src");
        let inbox = root.join("inbox");
        std::fs::create_dir_all(&src_dir).unwrap();
        let src_file = src_dir.join("secret.txt");
        std::fs::write(&src_file, b"blocked payload").unwrap();

        let (ep_srv, ep_cli, srv_conn, cli_conn) = connect_pair().await;
        let stop = Arc::new(AtomicBool::new(false));
        let rx_mgr = Arc::new(FileTransferManager::new(inbox.clone()));
        rx_mgr.set_allow_incoming(false);
        let tx_mgr = Arc::new(FileTransferManager::new(root.join("tx_inbox")));

        let accept_task = rx_mgr.spawn_accept_loop(srv_conn, stop.clone());
        let err = tx_mgr.send_file(&cli_conn, src_file).await.unwrap_err();
        assert!(format!("{err:#}").contains("rejected"));
        assert!(!inbox.join("secret.txt").exists());

        stop.store(true, Ordering::Relaxed);
        let _ = accept_task.await;
        ep_cli.close().await;
        ep_srv.close().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn quic_transfer_zero_byte_file_roundtrip() {
        let root = temp_test_dir("empty");
        let src_dir = root.join("src");
        let inbox = root.join("inbox");
        std::fs::create_dir_all(&src_dir).unwrap();
        let src_file = src_dir.join("empty.txt");
        std::fs::write(&src_file, b"").unwrap();

        let (ep_srv, ep_cli, srv_conn, cli_conn) = connect_pair().await;
        let stop = Arc::new(AtomicBool::new(false));
        let rx_mgr = Arc::new(FileTransferManager::new(inbox.clone()));
        let tx_mgr = Arc::new(FileTransferManager::new(root.join("tx_inbox")));

        let accept_task = rx_mgr.spawn_accept_loop(srv_conn, stop.clone());
        let snap = tx_mgr.send_file(&cli_conn, src_file).await.unwrap();
        assert_eq!(snap.status, TransferStatus::Completed);
        assert_eq!(snap.total_bytes, 0);
        assert_eq!(std::fs::read(inbox.join("empty.txt")).unwrap(), b"");

        stop.store(true, Ordering::Relaxed);
        let _ = accept_task.await;
        ep_cli.close().await;
        ep_srv.close().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn window_drop_records_completed_drop_path_for_hdrop() {
        let root = temp_test_dir("windowdrop");
        let src_dir = root.join("src");
        let inbox = root.join("inbox");
        std::fs::create_dir_all(&src_dir).unwrap();
        let src_file = src_dir.join("dropped_asset.txt");
        std::fs::write(&src_file, b"window drop payload").unwrap();

        let (ep_srv, ep_cli, srv_conn, cli_conn) = connect_pair().await;
        let stop = Arc::new(AtomicBool::new(false));
        let rx_mgr = Arc::new(FileTransferManager::new(inbox.clone()));
        let tx_mgr = Arc::new(FileTransferManager::new(root.join("tx_inbox")));

        let accept_task = rx_mgr.spawn_accept_loop(srv_conn, stop.clone());
        let snap = tx_mgr
            .send_file_with_purpose(&cli_conn, src_file, FileTransferPurpose::WindowDrop)
            .await
            .unwrap();
        assert_eq!(snap.status, TransferStatus::Completed);

        let drops = rx_mgr.take_completed_drops();
        assert_eq!(drops.len(), 1);
        assert_eq!(drops[0], inbox.join("dropped_asset.txt"));
        assert!(rx_mgr.take_completed_drops().is_empty());

        stop.store(true, Ordering::Relaxed);
        let _ = accept_task.await;
        ep_cli.close().await;
        ep_srv.close().await;
        let _ = std::fs::remove_dir_all(&root);
    }
}
