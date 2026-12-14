use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use iroh::endpoint::{presets, Builder, Connection};
use iroh::{Endpoint, RelayMode, RelayUrl, TransportAddr};
use reach_files::FileTransferManager;
use reach_net::relay::RelaySettingsStore;

use crate::identity;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PathKind {
    #[default]
    Unknown,
    Direct,
    Relay,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PathSummary {
    pub kind: PathKind,
    pub short_badge: String,
    pub label: String,
    pub rtt_ms: f64,
}

impl PathSummary {
    pub fn is_known(&self) -> bool {
        self.kind != PathKind::Unknown
    }
}

/// Read persisted relay settings and construct the corresponding `iroh::RelayMode` + human label.
pub fn configured_relay_mode(is_service: bool) -> (RelayMode, String, String) {
    let mut store = RelaySettingsStore::load(identity::relay_config_path(is_service)).ok();
    // If service mode has no explicit service-level override, fall back cleanly to default n0.
    let custom_str = store
        .take()
        .and_then(|s| s.settings().custom_relay_url.clone());

    if let Some(raw) = custom_str {
        match raw.parse::<RelayUrl>() {
            Ok(url) => {
                let s = url.to_string();
                return (
                    RelayMode::custom([url]),
                    format!("Custom ({s})"),
                    s,
                );
            }
            Err(e) => {
                tracing::warn!("invalid saved custom_relay_url '{raw}': {e}; using n0 default");
            }
        }
    }
    (RelayMode::Default, "n0 Public Relays (Auto)".into(), String::new())
}

pub fn endpoint_builder(is_service: bool) -> (Builder, String) {
    let (mode, label, _raw) = configured_relay_mode(is_service);
    (Endpoint::builder(presets::N0).relay_mode(mode), label)
}

/// Summarize the currently selected QUIC path on an active `iroh` connection.
pub fn describe_connection_path(conn: &Connection) -> PathSummary {
    let paths = conn.paths();
    let chosen = paths.iter().find(|p| p.is_selected()).or_else(|| paths.iter().next());
    let Some(p) = chosen else {
        return PathSummary {
            kind: PathKind::Unknown,
            short_badge: "CONNECTING".into(),
            label: "Negotiating path...".into(),
            rtt_ms: 0.0,
        };
    };

    let rtt_ms = p.rtt().as_secs_f64() * 1e3;
    match p.remote_addr() {
        TransportAddr::Ip(sa) => PathSummary {
            kind: PathKind::Direct,
            short_badge: "DIRECT".into(),
            label: format!("Direct ({sa}, {rtt_ms:.1}ms)"),
            rtt_ms,
        },
        TransportAddr::Relay(url) => {
            let url_str = url.to_string();
            let host = short_relay_host(&url_str);
            PathSummary {
                kind: PathKind::Relay,
                short_badge: "RELAY".into(),
                label: format!("Relay ({host}, {rtt_ms:.1}ms)"),
                rtt_ms,
            }
        }
        other => PathSummary {
            kind: PathKind::Unknown,
            short_badge: "PATH".into(),
            label: format!("{other:?} ({rtt_ms:.1}ms)"),
            rtt_ms,
        },
    }
}

fn short_relay_host(url: &str) -> &str {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    rest.split('/').next().unwrap_or(rest)
}

/// Manages incoming and outbound low-priority QUIC file transfers for an active session.
pub struct FileSessionBridge {
    accept_task: tokio::task::JoinHandle<()>,
    send_task: tokio::task::JoinHandle<()>,
}

impl FileSessionBridge {
    pub fn start(
        file_mgr: Arc<FileTransferManager>,
        conn: Connection,
        stop: Arc<AtomicBool>,
        egui_ctx: Option<eframe::egui::Context>,
    ) -> (tokio::sync::mpsc::UnboundedSender<PathBuf>, Self) {
        let accept_task = file_mgr.spawn_accept_loop(conn.clone(), stop);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
        let send_task = tokio::spawn(async move {
            while let Some(path) = rx.recv().await {
                let mgr = Arc::clone(&file_mgr);
                let c = conn.clone();
                let ctx = egui_ctx.clone();
                tokio::spawn(async move {
                    if let Err(e) = mgr.send_file(&c, path).await {
                        tracing::warn!("file send failed: {e:#}");
                    }
                    if let Some(egui) = ctx {
                        egui.request_repaint();
                    }
                });
            }
        });
        (tx, Self { accept_task, send_task })
    }

    pub fn stop(self) {
        self.accept_task.abort();
        self.send_task.abort();
    }
}
