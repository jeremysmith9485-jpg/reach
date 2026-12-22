//! Low-priority QUIC file transfer & clipboard sync engine (`reach-files`) with parallel
//! chunk streams, per-chunk + whole-file BLAKE3 verification, partial-file resume, and Inbox.

pub mod clipboard;
pub mod engine;
pub mod protocol;
pub mod sandbox;
pub mod uri_list;

pub use clipboard::{
    decode_png_to_rgba, encode_rgba_to_png, hash_clipboard_files, hash_clipboard_png,
    hash_clipboard_rgba, hash_clipboard_text, inspect_files_for_clipboard, ClipboardFileEntry,
    ClipboardPayload, ClipboardStatusSnapshot, ClipboardSyncManager, IncomingClipboard,
    RemoteFileOffer, CLIPBOARD_STREAM_PRIORITY, MAX_CLIPBOARD_BYTES, MAX_CLIPBOARD_FILE_COUNT,
    MAX_CLIPBOARD_IMAGE_DIM, MAX_CLIPBOARD_LAZY_FILE_SIZE, STREAM_MAGIC_CLIPBOARD,
};
pub use engine::{
    format_bytes, format_speed, FileTransferManager, TransferDirection, TransferSnapshot,
    TransferStatus,
};
pub use protocol::{
    ClipFileRequest, ClipFileResponse, FileTransferPurpose, CHUNK_SIZE, CLIP_FILE_STREAM_PRIORITY,
    FILE_STREAM_PRIORITY, MAX_FILE_SIZE, PARALLEL_CHUNK_STREAMS, STREAM_MAGIC_CLIP_FILE,
    STREAM_MAGIC_FILE_CHUNK, STREAM_MAGIC_FILE_CTRL,
};
pub use sandbox::{
    default_inbox_dir, extract_handoff_url, open_file, open_folder, open_url_in_browser,
    reveal_in_folder, sanitize_filename, unique_destination_path,
};
pub use uri_list::{format_gnome_copied_files, format_uri_list, parse_uri_list};
