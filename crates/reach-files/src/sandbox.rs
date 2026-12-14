//! Sandboxed Inbox path handling, filename sanitization, and collision-free naming.

use std::path::{Path, PathBuf};

/// Max UTF-8 filename length stored in Inbox before collision suffixing.
const MAX_FILENAME_BYTES: usize = 200;

/// Windows reserved DOS device names (invalid on NTFS/FAT regardless of extension).
const WINDOWS_RESERVED_STEMS: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Default Inbox folder inside the user's Downloads directory (`Downloads/Reach Inbox`).
pub fn default_inbox_dir() -> PathBuf {
    reach_log::downloads_dir().join("Reach Inbox")
}

/// Strip directory traversal, drive prefixes, control chars, forbidden filesystem characters,
/// and Windows reserved names so incoming filenames are always a safe single basename.
pub fn sanitize_filename(raw: &str) -> String {
    // Take only the last component across either POSIX or Windows separators.
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();

    let mut cleaned = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }

    let trimmed = cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace());
    let mut name = if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "file".to_string()
    } else {
        trimmed.to_string()
    };

    // Guard against Windows reserved device stems even on Linux/Android transfers targeting Windows.
    let stem = name.split('.').next().unwrap_or("");
    if WINDOWS_RESERVED_STEMS
        .iter()
        .any(|r| stem.eq_ignore_ascii_case(r))
    {
        name.insert(0, '_');
    }

    truncate_utf8_preserving_ext(&name, MAX_FILENAME_BYTES)
}

fn truncate_utf8_preserving_ext(name: &str, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name.to_string();
    }
    if let Some((stem, ext)) = name.rsplit_once('.') {
        if !stem.is_empty() && !ext.is_empty() && ext.len() < max_bytes.saturating_sub(8) {
            let dot_ext_len = ext.len() + 1;
            let budget = max_bytes - dot_ext_len;
            let cut = floor_char_boundary(stem, budget);
            let safe_stem = stem[..cut].trim_end_matches('.');
            if !safe_stem.is_empty() {
                return format!("{safe_stem}.{ext}");
            }
        }
    }
    let cut = floor_char_boundary(name, max_bytes);
    let out = name[..cut].trim_end_matches('.');
    if out.is_empty() {
        "file".to_string()
    } else {
        out.to_string()
    }
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    let mut idx = max_bytes.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Return a path inside `inbox` that does not collide with any existing file (`name (1).ext`, ...).
pub fn unique_destination_path(inbox: &Path, clean_name: &str) -> PathBuf {
    let candidate = inbox.join(clean_name);
    if !candidate.exists() {
        return candidate;
    }
    let (stem, ext) = match clean_name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() => (s, Some(e)),
        _ => (clean_name, None),
    };
    for i in 1..=10_000u32 {
        let numbered = match ext {
            Some(e) => format!("{stem} ({i}).{e}"),
            None => format!("{stem} ({i})"),
        };
        let p = inbox.join(numbered);
        if !p.exists() {
            return p;
        }
    }
    inbox.join(format!("{clean_name}.dup"))
}

/// Open `dir` in the platform file manager (creates the folder first if absent).
pub fn open_folder(dir: &Path) {
    let _ = std::fs::create_dir_all(dir);
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_filename_blocks_traversal_and_reserved_names() {
        assert_eq!(sanitize_filename("../../evil.txt"), "evil.txt");
        assert_eq!(sanitize_filename(r"C:\Windows\System32\cmd.exe"), "cmd.exe");
        assert_eq!(sanitize_filename(".."), "file");
        assert_eq!(sanitize_filename("   ...  "), "file");
        assert_eq!(sanitize_filename("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_filename("nul"), "_nul");
        assert_eq!(sanitize_filename("a<b>c:d\"e|f?g*h.bin"), "a_b_c_d_e_f_g_h.bin");

        let long_name = format!("{}.tar.gz", "a".repeat(260));
        let truncated = sanitize_filename(&long_name);
        assert!(truncated.len() <= MAX_FILENAME_BYTES);
        assert!(truncated.ends_with(".gz"));
    }

    #[test]
    fn unique_destination_path_avoids_overwrite() {
        let dir = std::env::temp_dir().join(format!(
            "reach-files-unique-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let p0 = unique_destination_path(&dir, "notes.txt");
        assert_eq!(p0.file_name().unwrap(), "notes.txt");
        std::fs::write(&p0, b"first").unwrap();

        let p1 = unique_destination_path(&dir, "notes.txt");
        assert_eq!(p1.file_name().unwrap(), "notes (1).txt");
        std::fs::write(&p1, b"second").unwrap();

        let p2 = unique_destination_path(&dir, "notes.txt");
        assert_eq!(p2.file_name().unwrap(), "notes (2).txt");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
