//! RFC 2483 `text/uri-list` and `x-special/gnome-copied-files` parser & formatter.

use std::path::{Path, PathBuf};

/// Parse a `text/uri-list` (or `x-special/gnome-copied-files` tail) payload into local file paths.
///
/// Ignores blank lines and `#` comments, accepts `file:///...` and `file://localhost/...`,
/// percent-decodes `%XX` sequences cleanly, and normalizes `/C:/...` on Windows.
pub fn parse_uri_list(raw: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // Handle `x-special/gnome-copied-files` leading action word if passed directly.
        if trimmed == "copy" || trimmed == "cut" {
            continue;
        }
        if let Some(path) = parse_single_file_uri(trimmed) {
            out.push(path);
        }
    }
    out
}

fn parse_single_file_uri(uri: &str) -> Option<PathBuf> {
    let rest = if uri.len() >= 7 && uri[..7].eq_ignore_ascii_case("file://") {
        &uri[7..]
    } else {
        return None;
    };

    let raw_path = if rest.starts_with('/') {
        rest
    } else if rest.len() >= 10 && rest[..10].eq_ignore_ascii_case("localhost/") {
        &rest[9..]
    } else {
        return None;
    };

    let decoded_bytes = percent_decode(raw_path);
    bytes_to_pathbuf(decoded_bytes)
}

fn percent_decode(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(unix)]
fn bytes_to_pathbuf(bytes: Vec<u8>) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    if bytes.is_empty() || bytes.contains(&0) {
        return None;
    }
    Some(PathBuf::from(OsString::from_vec(bytes)))
}

#[cfg(not(unix))]
fn bytes_to_pathbuf(bytes: Vec<u8>) -> Option<PathBuf> {
    if bytes.is_empty() || bytes.contains(&0) {
        return None;
    }
    let s = String::from_utf8(bytes).ok()?;
    let norm = if let Some(after_slash) = s.strip_prefix('/') {
        let ab = after_slash.as_bytes();
        if ab.len() >= 2 && ab[0].is_ascii_alphabetic() && ab[1] == b':' {
            after_slash.replace('/', "\\")
        } else {
            s
        }
    } else {
        s
    };
    Some(PathBuf::from(norm))
}

/// Format local file paths as RFC 2483 `text/uri-list` (`file://...` lines terminated with `\r\n`).
pub fn format_uri_list(paths: &[PathBuf]) -> String {
    let mut out = String::new();
    for p in paths {
        if let Some(uri) = path_to_file_uri(p) {
            out.push_str(&uri);
            out.push_str("\r\n");
        }
    }
    out
}

/// Format local file paths as `x-special/gnome-copied-files` (`"copy\nfile://..."`).
pub fn format_gnome_copied_files(paths: &[PathBuf]) -> String {
    let mut out = String::from("copy");
    for p in paths {
        if let Some(uri) = path_to_file_uri(p) {
            out.push('\n');
            out.push_str(&uri);
        }
    }
    out
}

fn path_to_file_uri(path: &Path) -> Option<String> {
    #[cfg(unix)]
    let raw_bytes: Vec<u8> = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    };

    #[cfg(not(unix))]
    let raw_bytes: Vec<u8> = {
        let s = path.to_str()?;
        let forward = s.replace('\\', "/");
        if forward.starts_with('/') {
            forward.into_bytes()
        } else {
            format!("/{forward}").into_bytes()
        }
    };

    let mut out = String::from("file://");
    percent_encode_uri_path(&raw_bytes, &mut out);
    Some(out)
}

fn percent_encode_uri_path(bytes: &[u8], out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in bytes {
        let unreserved = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/' | b':');
        if unreserved {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_list_parse_and_format_roundtrip() {
        #[cfg(windows)]
        let samples = vec![
            PathBuf::from(r"C:\Users\Jerem\Downloads\my file #1%.txt"),
            PathBuf::from(r"D:\Games\café 🚀\save.bin"),
        ];
        #[cfg(not(windows))]
        let samples = vec![
            PathBuf::from("/home/jerem/Downloads/my file #1%.txt"),
            PathBuf::from("/tmp/café 🚀/save.bin"),
        ];

        let uri_list = format_uri_list(&samples);
        assert!(uri_list.contains("%20"));
        assert!(uri_list.contains("%23"));
        assert!(uri_list.contains("%25"));
        assert!(uri_list.contains("\r\n"));

        let with_comments = format!(
            "# comment line\r\n\r\n{uri_list}# trailing comment\r\n"
        );
        let parsed = parse_uri_list(&with_comments);
        assert_eq!(parsed, samples);

        let gnome = format_gnome_copied_files(&samples);
        assert!(gnome.starts_with("copy\nfile://"));
        assert_eq!(parse_uri_list(&gnome), samples);

        // `file://localhost/...` handling
        #[cfg(windows)]
        assert_eq!(
            parse_uri_list("file://localhost/C:/Temp/hello%20world.txt\r\n"),
            vec![PathBuf::from(r"C:\Temp\hello world.txt")]
        );
        #[cfg(not(windows))]
        assert_eq!(
            parse_uri_list("file://localhost/tmp/hello%20world.txt\r\n"),
            vec![PathBuf::from("/tmp/hello world.txt")]
        );
    }
}
