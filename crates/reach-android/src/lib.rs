//! Android shared Rust core exposed to Kotlin/Compose via UniFFI 0.33.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey, TransportAddr};
use reach_net::discovery::LanScanner;
use reach_net::hosts::SavedHostStore;
use reach_net::relay::RelaySettingsStore;
use reach_net::ticket::ConnectionTicket;
use reach_net::trust::{short_id, PairingTicket, TrustedPeerStore};
use reach_proto::control::{encode_frame, ClientMsg, FrameDecoder, HostMsg};
use reach_proto::PROTOCOL_VERSION;

uniffi::setup_scaffolding!();

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum ReachCoreError {
    #[error("{reason}")]
    Failed { reason: String },
}

fn core_err(msg: impl Into<String>) -> ReachCoreError {
    ReachCoreError::Failed { reason: msg.into() }
}

impl From<anyhow::Error> for ReachCoreError {
    fn from(err: anyhow::Error) -> Self {
        core_err(format!("{err:#}"))
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct CoreInfo {
    pub endpoint_id: String,
    pub short_id: String,
    pub device_name: String,
    pub git_sha: String,
    pub version: String,
    pub relay_mode_label: String,
    pub custom_relay_url: String,
    pub saved_host_count: u32,
    pub trusted_host_count: u32,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct DiscoveredHostInfo {
    pub host_name: String,
    pub endpoint_id: String,
    pub short_id: String,
    pub source_ip: String,
    pub ticket_code: String,
    pub addr_count: u32,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct ParsedTicketInfo {
    pub kind: String,
    pub host_name: String,
    pub endpoint_id: String,
    pub short_id: String,
    pub has_relay: bool,
    pub pin: String,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct HostProbeInfo {
    pub host_name: String,
    pub endpoint_id: String,
    pub online: bool,
    pub path_badge: String,
    pub path_label: String,
    pub rtt_ms: f64,
    pub busy_with_peer: bool,
    pub paired: bool,
    pub relay_mode_label: String,
}

struct CoreState {
    data_dir: PathBuf,
    device_name: String,
    secret_key: SecretKey,
}

static CORE_STATE: OnceLock<Mutex<CoreState>> = OnceLock::new();
static TOKIO_RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

fn runtime() -> Result<&'static tokio::runtime::Runtime, ReachCoreError> {
    if let Some(rt) = TOKIO_RT.get() {
        return Ok(rt);
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("reach-android-rt")
        .build()
        .map_err(|e| core_err(format!("failed to build tokio runtime: {e}")))?;
    let _ = TOKIO_RT.set(rt);
    TOKIO_RT
        .get()
        .ok_or_else(|| core_err("tokio runtime unavailable"))
}

fn load_or_create_secret_key(path: &Path) -> SecretKey {
    if let Ok(bytes) = std::fs::read(path) {
        if bytes.len() == 32 {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&bytes);
            return SecretKey::from_bytes(&arr);
        }
    }
    let key = SecretKey::generate();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::write(path, key.to_bytes()).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
    }
    key
}

fn relay_mode_from_dir(data_dir: &Path) -> (RelayMode, String, String) {
    let custom = RelaySettingsStore::load(data_dir.join("relay.json"))
        .ok()
        .and_then(|s| s.settings().custom_relay_url.clone())
        .unwrap_or_default();
    if !custom.is_empty() {
        if let Ok(url) = custom.parse::<RelayUrl>() {
            let s = url.to_string();
            return (RelayMode::custom([url]), format!("Custom ({s})"), s);
        }
    }
    (RelayMode::Default, "n0 Public Relays (Auto)".into(), String::new())
}

fn build_core_info(state: &CoreState) -> CoreInfo {
    let endpoint_id = state.secret_key.public().to_string();
    let short = short_id(&endpoint_id);
    let (_mode, relay_mode_label, custom_relay_url) = relay_mode_from_dir(&state.data_dir);
    let saved_host_count = SavedHostStore::load(state.data_dir.join("saved_hosts.json"))
        .map(|s| s.hosts().len() as u32)
        .unwrap_or(0);
    let trusted_host_count = TrustedPeerStore::load(state.data_dir.join("trusted_hosts.json"))
        .map(|s| s.peers().len() as u32)
        .unwrap_or(0);

    reach_log::set_section(
        "Device Identity & Trust",
        format!(
            "Device: {} ({short}) | Paired Hosts: {trusted_host_count} | Saved Hosts: {saved_host_count} | Relay: {relay_mode_label}",
            state.device_name
        ),
    );

    CoreInfo {
        endpoint_id,
        short_id: short,
        device_name: state.device_name.clone(),
        git_sha: reach_log::git_sha().to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        relay_mode_label,
        custom_relay_url,
        saved_host_count,
        trusted_host_count,
    }
}

#[uniffi::export]
pub fn init_android_core(
    data_dir: String,
    device_name: String,
) -> Result<CoreInfo, ReachCoreError> {
    let trimmed_dir = data_dir.trim();
    if trimmed_dir.is_empty() {
        return Err(core_err("data_dir cannot be empty"));
    }
    let dir = PathBuf::from(trimmed_dir);
    let _ = std::fs::create_dir_all(&dir);
    reach_log::init_in_dir("reach-android", dir.join("logs"));

    let clean_name = if device_name.trim().is_empty() {
        "Android-Device".to_string()
    } else {
        device_name.trim().to_string()
    };

    if let Some(existing) = CORE_STATE.get() {
        let mut guard = existing.lock().map_err(|_| core_err("core state lock poisoned"))?;
        // Re-load key if called from a unit test or different directory, else update name.
        if guard.data_dir != dir {
            guard.data_dir = dir.clone();
            guard.secret_key = load_or_create_secret_key(&dir.join("secret.key"));
        }
        guard.device_name = clean_name;
        return Ok(build_core_info(&guard));
    }

    let secret_key = load_or_create_secret_key(&dir.join("secret.key"));
    let state = CoreState { data_dir: dir, device_name: clean_name, secret_key };
    let info = build_core_info(&state);
    let _ = CORE_STATE.set(Mutex::new(state));
    tracing::info!(
        "initialized Android Rust core for {} ({})",
        info.device_name,
        info.short_id
    );
    Ok(info)
}

#[uniffi::export]
pub fn set_diagnostic_section(title: String, body: String) {
    reach_log::set_section(title, body);
}

#[uniffi::export]
pub fn log_info(message: String) {
    tracing::info!("{message}");
}

#[uniffi::export]
pub fn build_diagnostic_report() -> String {
    reach_log::build_full_report()
}

#[uniffi::export]
pub fn recent_log_lines(max_lines: u32) -> Vec<String> {
    reach_log::recent_lines(max_lines as usize)
}

#[uniffi::export]
pub fn get_relay_url() -> String {
    let Some(lock) = CORE_STATE.get() else {
        return String::new();
    };
    let Ok(guard) = lock.lock() else {
        return String::new();
    };
    relay_mode_from_dir(&guard.data_dir).2
}

#[uniffi::export]
pub fn set_relay_url(raw_url: String) -> Result<String, ReachCoreError> {
    let lock = CORE_STATE
        .get()
        .ok_or_else(|| core_err("init_android_core must be called before set_relay_url"))?;
    let guard = lock.lock().map_err(|_| core_err("core state lock poisoned"))?;
    let mut store = RelaySettingsStore::load(guard.data_dir.join("relay.json"))?;
    let arg = (!raw_url.trim().is_empty()).then_some(raw_url.as_str());
    let saved = store.set_custom_url(arg)?;
    let _ = build_core_info(&guard);
    Ok(saved.unwrap_or_default())
}

#[uniffi::export]
pub fn parse_ticket_code(raw: String) -> Result<ParsedTicketInfo, ReachCoreError> {
    let trimmed = raw.trim();
    if trimmed.starts_with("reachpair1:") {
        let pt = PairingTicket::decode(trimmed)?;
        return Ok(ParsedTicketInfo {
            kind: "pair".into(),
            host_name: pt.ticket.host_name,
            short_id: short_id(&pt.ticket.endpoint_id),
            endpoint_id: pt.ticket.endpoint_id,
            has_relay: pt.ticket.relay_url.is_some(),
            pin: pt.pin,
        });
    }
    let t = ConnectionTicket::decode(trimmed)?;
    Ok(ParsedTicketInfo {
        kind: "connect".into(),
        host_name: t.host_name,
        short_id: short_id(&t.endpoint_id),
        endpoint_id: t.endpoint_id,
        has_relay: t.relay_url.is_some(),
        pin: String::new(),
    })
}

#[uniffi::export]
pub fn discover_lan_hosts(timeout_ms: u32) -> Vec<DiscoveredHostInfo> {
    let wait = Duration::from_millis((timeout_ms as u64).clamp(300, 6000));
    let scanner = LanScanner::start();
    if let Some(err) = scanner.bind_error() {
        tracing::warn!("LAN discovery bind error: {err}");
    }
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut list: Vec<DiscoveredHostInfo> = scanner
        .discovered_hosts()
        .into_iter()
        .filter_map(|d| {
            let code = d.ticket.encode().ok()?;
            Some(DiscoveredHostInfo {
                host_name: d.ticket.host_name,
                short_id: short_id(&d.ticket.endpoint_id),
                endpoint_id: d.ticket.endpoint_id,
                source_ip: d.source_ip.ip().to_string(),
                ticket_code: code,
                addr_count: d.ticket.addrs.len() as u32,
            })
        })
        .collect();
    list.sort_by(|a, b| a.host_name.cmp(&b.host_name));
    tracing::info!("Android LAN scan found {} host(s) in {}ms", list.len(), wait.as_millis());
    reach_log::set_section(
        "Android LAN Discovery",
        if list.is_empty() {
            format!("Scanned {} ms: 0 Reach hosts found on local subnet", wait.as_millis())
        } else {
            list.iter()
                .map(|h| format!("{} ({}) via {}", h.host_name, h.short_id, h.source_ip))
                .collect::<Vec<_>>()
                .join("\n")
        },
    );
    list
}

#[uniffi::export]
pub fn probe_host_status(
    ticket_code: String,
    timeout_ms: u32,
) -> Result<HostProbeInfo, ReachCoreError> {
    let trimmed = ticket_code.trim();
    let ticket = if trimmed.starts_with("reachpair1:") {
        PairingTicket::decode(trimmed)?.ticket
    } else {
        ConnectionTicket::decode(trimmed)?
    };

    let (secret_key, relay_mode, relay_mode_label) = if let Some(lock) = CORE_STATE.get() {
        let guard = lock.lock().map_err(|_| core_err("core state lock poisoned"))?;
        let (rm, rl, _) = relay_mode_from_dir(&guard.data_dir);
        (guard.secret_key.clone(), rm, rl)
    } else {
        (SecretKey::generate(), RelayMode::Default, "n0 Public Relays (Auto)".into())
    };

    let rt = runtime()?;
    let wait = Duration::from_millis((timeout_ms as u64).clamp(1500, 12000));
    let res = rt.block_on(async move {
        tokio::time::timeout(wait, async move {
            let ep = Endpoint::builder(presets::N0)
                .relay_mode(relay_mode)
                .secret_key(secret_key)
                .alpns(vec![reach_proto::ALPN.to_vec()])
                .bind()
                .await?;
            let _ = tokio::time::timeout(Duration::from_secs(3), ep.online()).await;

            let id: EndpointId = ticket.endpoint_id.parse()?;
            let mut t_addrs: Vec<TransportAddr> =
                ticket.addrs.iter().copied().map(TransportAddr::Ip).collect();
            if let Some(r) = ticket.relay_url.as_deref().and_then(|s| s.parse::<RelayUrl>().ok()) {
                t_addrs.push(TransportAddr::Relay(r));
            }
            let target = if t_addrs.is_empty() {
                EndpointAddr::from(id)
            } else {
                EndpointAddr::from_parts(id, t_addrs)
            };

            let conn = ep.connect(target, reach_proto::ALPN).await?;
            let (mut send_stream, mut recv_stream) = conn.open_bi().await?;
            let mut wire = Vec::new();
            encode_frame(&ClientMsg::StatusProbe, &mut wire)?;
            encode_frame(&ClientMsg::Goodbye, &mut wire)?;
            send_stream.write_all(&wire).await?;

            // Brief yield so iroh finishes selecting best direct/relay path before reading stats.
            let (path_badge, path_label, rtt_ms) = summarize_conn_path(&conn);

            let mut dec = FrameDecoder::new();
            let mut buf = [0u8; 2048];
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                match tokio::time::timeout(Duration::from_millis(500), recv_stream.read(&mut buf)).await {
                    Ok(Ok(Some(n))) => {
                        dec.push(&buf[..n]);
                        while let Ok(Some(msg)) = dec.next::<HostMsg>() {
                            if let HostMsg::StatusReply {
                                host_name,
                                busy_with_peer,
                                paired,
                            } = msg
                            {
                                ep.close().await;
                                return Ok::<HostProbeInfo, anyhow::Error>(HostProbeInfo {
                                    host_name,
                                    endpoint_id: ticket.endpoint_id,
                                    online: true,
                                    path_badge,
                                    path_label,
                                    rtt_ms,
                                    busy_with_peer,
                                    paired,
                                    relay_mode_label,
                                });
                            }
                        }
                    }
                    _ => break,
                }
            }
            ep.close().await;
            anyhow::bail!(
                "connected to {} ({}) but did not receive StatusReply (proto v{PROTOCOL_VERSION})",
                ticket.host_name,
                short_id(&ticket.endpoint_id)
            )
        })
        .await
        .map_err(|_| anyhow::anyhow!("probe timed out after {} ms", wait.as_millis()))?
    })?;

    reach_log::set_section(
        "Android Host Probe",
        format!(
            "Host: {} ({}) | Path: {} ({}) | Paired: {} | Busy: {} | Relay: {}",
            res.host_name,
            short_id(&res.endpoint_id),
            res.path_badge,
            res.path_label,
            res.paired,
            res.busy_with_peer,
            res.relay_mode_label
        ),
    );
    Ok(res)
}

fn summarize_conn_path(conn: &iroh::endpoint::Connection) -> (String, String, f64) {
    let paths = conn.paths();
    let chosen = paths.iter().find(|p| p.is_selected()).or_else(|| paths.iter().next());
    let Some(p) = chosen else {
        return ("CONNECTING".into(), "Negotiating path".into(), 0.0);
    };
    let rtt_ms = p.rtt().as_secs_f64() * 1e3;
    match p.remote_addr() {
        TransportAddr::Ip(sa) => ("DIRECT".into(), format!("Direct ({sa}, {rtt_ms:.1}ms)"), rtt_ms),
        TransportAddr::Relay(url) => ("RELAY".into(), format!("Relayed ({url}, {rtt_ms:.1}ms)"), rtt_ms),
        _ => ("UNKNOWN".into(), format!("Unknown ({rtt_ms:.1}ms)"), rtt_ms),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("reach-android-test-{tag}-{nanos}"))
    }

    #[test]
    fn android_core_init_persists_identity_and_builds_report() {
        let _g = TEST_LOCK.lock().unwrap();
        let dir = unique_temp_dir("init");
        let first = init_android_core(dir.display().to_string(), "Galaxy Tab S9".into()).unwrap();
        let second = init_android_core(dir.display().to_string(), "Galaxy Tab S9".into()).unwrap();
        assert_eq!(first.endpoint_id, second.endpoint_id);
        assert_eq!(first.device_name, "Galaxy Tab S9");

        set_diagnostic_section("Android Unit Test".into(), "hw_av1=true".into());
        log_info("android unit test log line".into());
        let report = build_diagnostic_report();
        assert!(report.contains("--- Android Unit Test ---"));
        assert!(report.contains("hw_av1=true"));
        assert!(report.contains(&first.short_id));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_ticket_code_handles_connect_and_pair_tickets() {
        let key = SecretKey::generate();
        let ticket = ConnectionTicket {
            endpoint_id: key.public().to_string(),
            host_name: "DESKTOP-GAMING".into(),
            addrs: vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)), 4433)],
            relay_url: Some("https://relay.example.com/".into()),
        };
        let encoded = ticket.encode().unwrap();
        let parsed = parse_ticket_code(encoded).unwrap();
        assert_eq!(parsed.kind, "connect");
        assert_eq!(parsed.host_name, "DESKTOP-GAMING");
        assert!(parsed.has_relay);
        assert!(parsed.pin.is_empty());

        let pair = PairingTicket { ticket, pin: "482910".into() };
        let parsed_pair = parse_ticket_code(pair.encode().unwrap()).unwrap();
        assert_eq!(parsed_pair.kind, "pair");
        assert_eq!(parsed_pair.pin, "482910");
    }

    #[test]
    fn relay_url_roundtrip_and_reset() {
        let _g = TEST_LOCK.lock().unwrap();
        let dir = unique_temp_dir("relay");
        let _ = init_android_core(dir.display().to_string(), "Pixel Tablet".into()).unwrap();
        let saved = set_relay_url("https://relay.reach.example".into()).unwrap();
        assert_eq!(saved, "https://relay.reach.example/");
        assert_eq!(get_relay_url(), "https://relay.reach.example/");

        let cleared = set_relay_url("".into()).unwrap();
        assert_eq!(cleared, "");
        assert_eq!(get_relay_url(), "");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
