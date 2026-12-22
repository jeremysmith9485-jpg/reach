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

/// Validate and normalize a standalone `http://` or `https://` URL for one-click browser handoff.
pub fn extract_handoff_url(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if !(10..=2048).contains(&trimmed.len()) {
        return None;
    }
    if trimmed
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '<' | '>'))
    {
        return None;
    }
    let (scheme, rest) = if let Some(r) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.get(..8).filter(|p| p.eq_ignore_ascii_case("https://")).and_then(|_| trimmed.get(8..)))
    {
        ("https://", r)
    } else if let Some(r) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.get(..7).filter(|p| p.eq_ignore_ascii_case("http://")).and_then(|_| trimmed.get(7..)))
    {
        ("http://", r)
    } else {
        return None;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return None;
    }
    let host_looks_valid = authority.contains('.')
        || authority.contains(':')
        || authority.starts_with('[')
        || authority.eq_ignore_ascii_case("localhost");
    if !host_looks_valid {
        return None;
    }
    Some(format!("{scheme}{rest}"))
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

/// Open a regular file in the OS default handler application.
pub fn open_file(path: &Path) {
    if !path.is_file() {
        return;
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer.exe").arg(path).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
}

/// Highlight `path` inside its parent folder (or open the parent folder on non-Windows).
pub fn reveal_in_folder(path: &Path) {
    #[cfg(windows)]
    if path.exists() {
        let _ = std::process::Command::new("explorer.exe")
            .arg(format!("/select,{}", path.display()))
            .spawn();
        return;
    }
    open_folder(path.parent().unwrap_or(path));
}

/// Validate `url` strictly as `http(s)://` and open it in the local system browser.
pub fn open_url_in_browser(url: &str) -> bool {
    let Some(clean) = extract_handoff_url(url) else {
        return false;
    };
    #[cfg(windows)]
    {
        std::process::Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", &clean])
            .spawn()
            .is_ok()
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("xdg-open")
            .arg(&clean)
            .spawn()
            .is_ok()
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

    #[test]
    fn extract_handoff_url_validates_and_rejects_unsafe_inputs() {
        assert_eq!(
            extract_handoff_url("  https://github.com/jeremysmith9485-jpg/reach  "),
            Some("https://github.com/jeremysmith9485-jpg/reach".into())
        );
        assert_eq!(
            extract_handoff_url("HTTP://localhost:3000/Auth?Code=AbC"),
            Some("http://localhost:3000/Auth?Code=AbC".into())
        );
        assert_eq!(
            extract_handoff_url("http://[::1]:8080/status"),
            Some("http://[::1]:8080/status".into())
        );
        assert!(extract_handoff_url("https://example.com\nhttps://evil.com").is_none());
        assert!(extract_handoff_url("file:///etc/passwd").is_none());
        assert!(extract_handoff_url("javascript:alert(1)").is_none());
        assert!(extract_handoff_url("https://example.com \"bad\"").is_none());
        assert!(extract_handoff_url("https://example.com/<script>").is_none());
        assert!(extract_handoff_url("just some text").is_none());
    }
}
