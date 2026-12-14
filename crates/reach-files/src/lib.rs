//! Low-priority QUIC file transfer engine (`reach-files`) with parallel chunk streams,
//! per-chunk + whole-file BLAKE3 verification, partial-file resume, and a sandboxed Inbox.

pub mod engine;
pub mod protocol;
pub mod sandbox;

pub use engine::{
    format_bytes, format_speed, FileTransferManager, TransferDirection, TransferSnapshot,
    TransferStatus,
};
pub use protocol::{
    CHUNK_SIZE, FILE_STREAM_PRIORITY, MAX_FILE_SIZE, PARALLEL_CHUNK_STREAMS,
    STREAM_MAGIC_FILE_CHUNK, STREAM_MAGIC_FILE_CTRL,
};
pub use sandbox::{default_inbox_dir, open_folder, sanitize_filename, unique_destination_path};
