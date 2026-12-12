//! Zero-config UDP LAN discovery on port 49872.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};

use crate::ticket::ConnectionTicket;

pub const DISCOVERY_PORT: u16 = 49872;
const MAGIC_LINE: &str = "REACH_DISCOVER_V1";
const BROADCAST_INTERVAL: Duration = Duration::from_secs(2);
const STALE_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone)]
pub struct DiscoveredHost {
    pub ticket: ConnectionTicket,
    pub source_ip: SocketAddr,
    pub last_seen: Instant,
}

/// Periodically broadcasts a host's [`ConnectionTicket`] on the local subnet until dropped.
pub struct LanBroadcaster {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl LanBroadcaster {
    pub fn start(ticket: ConnectionTicket) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let thread = std::thread::Builder::new()
            .name("reach-lan-broadcaster".into())
            .spawn(move || {
                let Ok(encoded) = ticket.encode() else {
                    return;
                };
                let payload = format!("{MAGIC_LINE}\n{encoded}");
                let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
                    tracing::warn!("LAN broadcaster failed to bind UDP socket");
                    return;
                };
                let _ = sock.set_broadcast(true);
                let mut targets = vec![SocketAddr::V4(SocketAddrV4::new(
                    Ipv4Addr::BROADCAST,
                    DISCOVERY_PORT,
                ))];
                // Also send directly to each host IPv4 /24 subnet broadcast in case 255.255.255.255 is filtered.
                for a in &ticket.addrs {
                    if let SocketAddr::V4(v4) = a {
                        let oct = v4.ip().octets();
                        if !v4.ip().is_loopback() {
                            let directed = Ipv4Addr::new(oct[0], oct[1], oct[2], 255);
                            let sa = SocketAddr::V4(SocketAddrV4::new(directed, DISCOVERY_PORT));
                            if !targets.contains(&sa) {
                                targets.push(sa);
                            }
                        }
                    }
                }
                while !stop_bg.load(Ordering::Relaxed) {
                    for dst in &targets {
                        let _ = sock.send_to(payload.as_bytes(), dst);
                    }
                    for _ in 0..20 {
                        if stop_bg.load(Ordering::Relaxed) {
                            break;
                        }
                        std::thread::sleep(BROADCAST_INTERVAL / 20);
                    }
                }
            })
            .ok();
        Self { stop, thread }
    }
}

impl Drop for LanBroadcaster {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Listens on UDP port 49872 in the background and tracks active LAN Reach hosts.
pub struct LanScanner {
    stop: Arc<AtomicBool>,
    hosts: Arc<Mutex<HashMap<String, DiscoveredHost>>>,
    thread: Option<JoinHandle<()>>,
    bind_error: Option<String>,
}

impl LanScanner {
    pub fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let hosts: Arc<Mutex<HashMap<String, DiscoveredHost>>> = Arc::new(Mutex::new(HashMap::new()));

        let bind_res = (|| -> std::io::Result<UdpSocket> {
            let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
            sock.set_reuse_address(true)?;
            let addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT);
            sock.bind(&addr.into())?;
            let udp: UdpSocket = sock.into();
            udp.set_read_timeout(Some(Duration::from_millis(500)))?;
            Ok(udp)
        })();

        match bind_res {
            Ok(udp) => {
                let stop_bg = stop.clone();
                let hosts_bg = hosts.clone();
                let thread = std::thread::Builder::new()
                    .name("reach-lan-scanner".into())
                    .spawn(move || {
                        let mut buf = [0u8; 4096];
                        while !stop_bg.load(Ordering::Relaxed) {
                            match udp.recv_from(&mut buf) {
                                Ok((n, src)) => {
                                    if let Ok(text) = std::str::from_utf8(&buf[..n]) {
                                        if let Some(rest) = text.strip_prefix(MAGIC_LINE) {
                                            if let Ok(ticket) = ConnectionTicket::decode(rest.trim()) {
                                                let mut g = hosts_bg.lock().unwrap();
                                                g.insert(
                                                    ticket.endpoint_id.clone(),
                                                    DiscoveredHost {
                                                        ticket,
                                                        source_ip: src,
                                                        last_seen: Instant::now(),
                                                    },
                                                );
                                            }
                                        }
                                    }
                                }
                                Err(e)
                                    if matches!(
                                        e.kind(),
                                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                    ) => {}
                                Err(_) => std::thread::sleep(Duration::from_millis(200)),
                            }
                            let now = Instant::now();
                            if let Ok(mut g) = hosts_bg.lock() {
                                g.retain(|_, v| now.duration_since(v.last_seen) <= STALE_TIMEOUT);
                            }
                        }
                    })
                    .ok();
                Self { stop, hosts, thread, bind_error: None }
            }
            Err(e) => {
                tracing::warn!("LAN scanner bind failed on port {DISCOVERY_PORT}: {e}");
                Self { stop, hosts, thread: None, bind_error: Some(e.to_string()) }
            }
        }
    }

    pub fn bind_error(&self) -> Option<&str> {
        self.bind_error.as_deref()
    }

    pub fn discovered_hosts(&self) -> Vec<DiscoveredHost> {
        let now = Instant::now();
        let Ok(mut g) = self.hosts.lock() else {
            return Vec::new();
        };
        g.retain(|_, v| now.duration_since(v.last_seen) <= STALE_TIMEOUT);
        let mut out: Vec<_> = g.values().cloned().collect();
        out.sort_by(|a, b| a.ticket.host_name.cmp(&b.ticket.host_name));
        out
    }
}

impl Drop for LanScanner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
