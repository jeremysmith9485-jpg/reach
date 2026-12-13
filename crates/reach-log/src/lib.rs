//! Structured session logging, panic capture, diagnostic sections, and one-click export.

use std::backtrace::Backtrace;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result};
use chrono::Local;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context as LayerCtx, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

const MAX_RING_LINES: usize = 5_000;

struct LogState {
    app_name: String,
    ring: VecDeque<String>,
    sections: BTreeMap<String, String>,
    session_file_path: Option<PathBuf>,
    session_file: Option<File>,
}

impl LogState {
    fn push_line(&mut self, line: String) {
        if let Some(f) = self.session_file.as_mut() {
            let _ = writeln!(f, "{line}");
            let _ = f.flush();
        }
        if self.ring.len() >= MAX_RING_LINES {
            self.ring.pop_front();
        }
        self.ring.push_back(line);
    }
}

static STATE: OnceLock<Mutex<LogState>> = OnceLock::new();

fn state() -> &'static Mutex<LogState> {
    STATE.get_or_init(|| {
        Mutex::new(LogState {
            app_name: "reach".to_string(),
            ring: VecDeque::with_capacity(512),
            sections: BTreeMap::new(),
            session_file_path: None,
            session_file: None,
        })
    })
}

struct MessageVisitor {
    message: String,
    extras: Vec<String>,
}

impl MessageVisitor {
    fn new() -> Self {
        Self { message: String::new(), extras: Vec::new() }
    }
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.extras.push(format!("{}={:?}", field.name(), value));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.extras.push(format!("{}={}", field.name(), value));
        }
    }
}

struct RingLayer;

impl<S: Subscriber> Layer<S> for RingLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: LayerCtx<'_, S>) {
        let meta = event.metadata();
        let mut vis = MessageVisitor::new();
        event.record(&mut vis);
        let ts = Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let level = meta.level();
        let target = meta.target();
        let mut line = format!("{ts} [{level:<5}] {target}: {}", vis.message);
        if !vis.extras.is_empty() {
            line.push(' ');
            line.push_str(&vis.extras.join(" "));
        }
        if let Ok(mut guard) = state().lock() {
            guard.push_line(line);
        }
    }
}

static INIT_ONCE: OnceLock<()> = OnceLock::new();

/// Initialize global logging, session log file, panic hook, and environment diagnostic section.
/// Safe to call multiple times; subsequent calls are no-ops.
pub fn init(app_name: &str) {
    init_in_dir(app_name, session_log_dir());
}

/// Initialize global logging with an explicit writable directory for session log files.
/// Safe to call multiple times; subsequent calls are no-ops.
pub fn init_in_dir(app_name: &str, log_dir: PathBuf) {
    INIT_ONCE.get_or_init(|| {
        let mut session_path = None;
        let mut session_file = None;
        if fs::create_dir_all(&log_dir).is_ok() {
            let fname = format!("{}-{}.log", app_name, Local::now().format("%Y%m%d-%H%M%S"));
            let path = log_dir.join(fname);
            if let Ok(f) = OpenOptions::new().create(true).append(true).open(&path) {
                session_path = Some(path);
                session_file = Some(f);
            }
        }

        {
            let mut guard = state().lock().expect("reach-log mutex poisoned");
            guard.app_name = app_name.to_string();
            guard.session_file_path = session_path;
            guard.session_file = session_file;
            guard.sections.insert("System & Environment".to_string(), collect_env_info(app_name));
        }

        let filter = EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::new("info,iroh=warn,noq=warn,wgpu=warn,eframe=warn"));
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(RingLayer)
            .try_init();

        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let ts = Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
            let loc = info
                .location()
                .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
                .unwrap_or_else(|| "<unknown>".to_string());
            let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = info.payload().downcast_ref::<String>() {
                s.clone()
            } else {
                "non-string panic payload".to_string()
            };
            let bt = Backtrace::force_capture();
            let msg = format!("{ts} [PANIC] at {loc}: {payload}\n{bt}");
            if let Ok(mut guard) = state().lock() {
                for line in msg.lines() {
                    guard.push_line(line.to_string());
                }
            }
            prev_hook(info);
        }));

        tracing::info!("initialized reach-log for {app_name}");
    });
}

fn session_log_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(base) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(base).join("Reach").join("logs");
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(xdg).join("reach").join("logs");
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home).join(".local").join("share").join("reach").join("logs");
        }
    }
    std::env::temp_dir().join("reach-logs")
}

fn collect_env_info(app_name: &str) -> String {
    let mut lines = vec![
        format!("App: {app_name} v{}", env!("CARGO_PKG_VERSION")),
        format!("Git SHA: {}", env!("REACH_GIT_SHA")),
        format!("OS / Arch: {} / {}", std::env::consts::OS, std::env::consts::ARCH),
        format!("Captured At: {}", Local::now().to_rfc3339()),
    ];
    if let Ok(exe) = std::env::current_exe() {
        lines.push(format!("Executable: {}", exe.display()));
    }
    #[cfg(windows)]
    {
        lines.push(format!("Elevated (admin): {}", is_windows_elevated()));
        for key in ["OS", "PROCESSOR_IDENTIFIER", "NUMBER_OF_PROCESSORS", "SESSIONNAME"] {
            if let Ok(v) = std::env::var(key) {
                lines.push(format!("Env {key}: {v}"));
            }
        }
    }
    #[cfg(not(windows))]
    {
        for key in [
            "XDG_SESSION_TYPE",
            "XDG_CURRENT_DESKTOP",
            "HYPRLAND_INSTANCE_SIGNATURE",
            "WAYLAND_DISPLAY",
            "DISPLAY",
            "APPIMAGE",
            "LD_LIBRARY_PATH",
        ] {
            if let Ok(v) = std::env::var(key) {
                lines.push(format!("Env {key}: {v}"));
            }
        }
    }
    lines.join("\n")
}

#[cfg(windows)]
fn is_windows_elevated() -> bool {
    // Check via `net session`? Avoid spawning subprocesses at startup. Use Advapi32 CheckTokenMembership or simple fallback.
    // Using a quick standard Win32 check via std? We keep reach-log dependency-free from windows-rs; report in Windows diag section instead.
    std::env::var_os("REACH_ELEVATED").is_some()
}

/// Return the embedded Git short SHA stamped at build time.
pub fn git_sha() -> &'static str {
    env!("REACH_GIT_SHA")
}

/// Update or insert a named diagnostic section that appears at the top of exported reports.
pub fn set_section(title: impl Into<String>, body: impl Into<String>) {
    if let Ok(mut guard) = state().lock() {
        guard.sections.insert(title.into(), body.into());
    }
}

/// Read all current diagnostic sections in sorted order.
pub fn sections() -> Vec<(String, String)> {
    state()
        .lock()
        .map(|g| g.sections.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

/// Return up to `max` most recent log lines (oldest to newest among the returned slice).
pub fn recent_lines(max: usize) -> Vec<String> {
    let Ok(guard) = state().lock() else {
        return Vec::new();
    };
    let len = guard.ring.len();
    let skip = len.saturating_sub(max);
    guard.ring.iter().skip(skip).cloned().collect()
}

/// Path of the active background session log file, if created.
pub fn session_log_path() -> Option<PathBuf> {
    state().lock().ok().and_then(|g| g.session_file_path.clone())
}

/// Build the full human-readable diagnostic report (all sections + buffered log lines).
pub fn build_full_report() -> String {
    let guard = state().lock().expect("reach-log mutex poisoned");
    let mut out = String::with_capacity(32 * 1024);
    out.push_str("========================================================================\n");
    out.push_str(&format!("Reach Diagnostic Report — {}\n", Local::now().to_rfc3339()));
    if let Some(p) = &guard.session_file_path {
        out.push_str(&format!("Session Log File: {}\n", p.display()));
    }
    out.push_str("========================================================================\n\n");

    for (title, body) in &guard.sections {
        out.push_str(&format!("--- {title} ---\n"));
        out.push_str(body.trim_end());
        out.push_str("\n\n");
    }

    out.push_str(&format!("--- Event Log ({} lines) ---\n", guard.ring.len()));
    for line in &guard.ring {
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Locate the user's Downloads folder (with safe fallbacks).
pub fn downloads_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(profile) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            let dl = PathBuf::from(profile).join("Downloads");
            if dl.is_dir() {
                return dl;
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DOWNLOAD_DIR").filter(|v| !v.is_empty()) {
            let dl = PathBuf::from(xdg);
            if dl.is_dir() {
                return dl;
            }
        }
        // Check ~/.config/user-dirs.dirs for XDG_DOWNLOAD_DIR if env var isn't set
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            let home_p = PathBuf::from(&home);
            if let Ok(ud) = fs::read_to_string(home_p.join(".config").join("user-dirs.dirs")) {
                for line in ud.lines() {
                    if let Some(rest) = line.trim().strip_prefix("XDG_DOWNLOAD_DIR=") {
                        let cleaned = rest.trim().trim_matches('"').replace("$HOME", &home.to_string_lossy());
                        let p = PathBuf::from(cleaned);
                        if p.is_dir() {
                            return p;
                        }
                    }
                }
            }
            let dl = home_p.join("Downloads");
            if dl.is_dir() {
                return dl;
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir())
}

/// Write a complete diagnostic report to `Downloads/Reach-Logs-YYYYMMDD-HHMMSS.txt`.
pub fn export_to_downloads() -> Result<PathBuf> {
    let dir = downloads_dir();
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let name = format!("Reach-Logs-{}.txt", Local::now().format("%Y%m%d-%H%M%S"));
    let path = dir.join(name);
    let report = build_full_report();
    fs::write(&path, report.as_bytes()).with_context(|| format!("write {}", path.display()))?;
    tracing::info!("exported diagnostic report to {}", path.display());
    Ok(path)
}

/// Open the folder containing `path` in the OS file manager (best-effort).
pub fn reveal_file(path: &Path) {
    #[cfg(windows)]
    {
        let arg = format!("/select,{}", path.display());
        let _ = std::process::Command::new("explorer.exe").arg(arg).spawn();
    }
    #[cfg(not(windows))]
    {
        let target = path.parent().unwrap_or(path);
        let _ = std::process::Command::new("xdg-open").arg(target).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sections_and_ring_buffer_appear_in_report() {
        {
            let mut g = state().lock().unwrap();
            g.sections.insert("Test Section".into(), "alpha=1\nbeta=2".into());
            for i in 0..10 {
                g.push_line(format!("line {i}"));
            }
        }
        let recent = recent_lines(3);
        assert_eq!(recent, vec!["line 7", "line 8", "line 9"]);
        let report = build_full_report();
        assert!(report.contains("--- Test Section ---"));
        assert!(report.contains("alpha=1"));
        assert!(report.contains("line 9"));
    }

    #[test]
    fn ring_buffer_caps_at_max_lines() {
        let mut s = LogState {
            app_name: "test".into(),
            ring: VecDeque::new(),
            sections: BTreeMap::new(),
            session_file_path: None,
            session_file: None,
        };
        for i in 0..(MAX_RING_LINES + 50) {
            s.push_line(format!("row {i}"));
        }
        assert_eq!(s.ring.len(), MAX_RING_LINES);
        assert_eq!(s.ring.front().unwrap(), "row 50");
    }
}
