//! Wake-on-LAN (WoL) MAC parsing, validation, magic-packet framing, and UDP broadcast sending.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::time::Duration;

use anyhow::{bail, Context, Result};

/// Parse a hardware MAC address from `AA:BB:CC:DD:EE:FF`, `AA-BB-CC-DD-EE-FF`, or `AABBCCDDEEFF`.
/// Rejects all-zero, broadcast (`FF:FF:...`), and multicast MAC addresses.
pub fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let cleaned: String = s
        .trim()
        .chars()
        .filter(|c| !matches!(c, ':' | '-' | '.' | ' '))
        .collect();
    if cleaned.len() != 12 || !cleaned.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut mac = [0u8; 6];
    for i in 0..6 {
        mac[i] = u8::from_str_radix(&cleaned[i * 2..i * 2 + 2], 16).ok()?;
    }
    if mac == [0u8; 6] || mac == [0xFF; 6] || (mac[0] & 0x01) != 0 {
        return None;
    }
    Some(mac)
}

/// Format a 6-byte MAC address as canonical uppercase colon-separated hex (`AA:BB:CC:DD:EE:FF`).
pub fn format_mac(mac: [u8; 6]) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

/// Parse, canonically format, and deduplicate a list of MAC address strings while preserving order.
pub fn normalize_mac_list<I, S>(iter: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = Vec::new();
    for item in iter {
        if let Some(mac) = parse_mac(item.as_ref()) {
            let formatted = format_mac(mac);
            if !out.contains(&formatted) {
                out.push(formatted);
            }
        }
    }
    out
}

/// Parse a comma-, semicolon-, or whitespace-separated MAC list into normalized MAC strings.
pub fn parse_mac_csv(csv: &str) -> Vec<String> {
    normalize_mac_list(csv.split(|c: char| c == ',' || c == ';' || c.is_whitespace()))
}

/// Build the standard 102-byte Wake-on-LAN magic packet (`6x 0xFF` + `16x MAC`).
pub fn build_magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut pkt = [0u8; 102];
    pkt[..6].fill(0xFF);
    for i in 0..16 {
        let start = 6 + i * 6;
        pkt[start..start + 6].copy_from_slice(&mac);
    }
    pkt
}

/// Build deduplicated IPv4 UDP broadcast targets (global + `/24` directed subnet broadcasts)
/// on both standard WoL ports (`9` and `7`).
pub fn build_broadcast_targets(hint_addrs: &[SocketAddr]) -> Vec<SocketAddr> {
    let mut targets = Vec::new();
    for port in [9u16, 7u16] {
        targets.push(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::BROADCAST, port)));
    }
    for addr in hint_addrs {
        if let SocketAddr::V4(v4) = addr {
            let ip = v4.ip();
            if !ip.is_loopback() && !ip.is_unspecified() && !ip.is_broadcast() {
                let oct = ip.octets();
                let directed = Ipv4Addr::new(oct[0], oct[1], oct[2], 255);
                for port in [9u16, 7u16] {
                    let sa = SocketAddr::V4(SocketAddrV4::new(directed, port));
                    if !targets.contains(&sa) {
                        targets.push(sa);
                    }
                }
            }
        }
    }
    targets
}

/// Send Wake-on-LAN magic packets for all valid MAC addresses in `mac_strings`.
/// Sends 2 bursts separated by 50 ms across global and directed subnet broadcast addresses.
pub fn send_wol_magic_packets(mac_strings: &[String], hint_addrs: &[SocketAddr]) -> Result<usize> {
    let macs: Vec<[u8; 6]> = normalize_mac_list(mac_strings)
        .into_iter()
        .filter_map(|s| parse_mac(&s))
        .collect();
    if macs.is_empty() {
        bail!("no valid Wake-on-LAN MAC addresses configured for this host");
    }

    let sock = UdpSocket::bind("0.0.0.0:0").context("bind UDP socket for Wake-on-LAN")?;
    sock.set_broadcast(true)
        .context("enable SO_BROADCAST for Wake-on-LAN")?;
    let targets = build_broadcast_targets(hint_addrs);

    for burst in 0..2 {
        for mac in &macs {
            let pkt = build_magic_packet(*mac);
            for dst in &targets {
                let _ = sock.send_to(&pkt, dst);
            }
        }
        if burst == 0 {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    tracing::info!(
        "sent Wake-on-LAN magic packets for {} MAC(s) to {} broadcast target(s)",
        macs.len(),
        targets.len()
    );
    Ok(macs.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_parsing_normalization_and_validation() {
        assert_eq!(
            parse_mac("aa:bb:cc:dd:ee:ff"),
            Some([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF])
        );
        assert_eq!(
            parse_mac("02-11-22-33-44-55"),
            Some([0x02, 0x11, 0x22, 0x33, 0x44, 0x55])
        );
        assert_eq!(
            parse_mac("D45D64AABBCC"),
            Some([0xD4, 0x5D, 0x64, 0xAA, 0xBB, 0xCC])
        );
        assert_eq!(parse_mac("00:00:00:00:00:00"), None);
        assert_eq!(parse_mac("FF:FF:FF:FF:FF:FF"), None);
        // Multicast bit set on first octet
        assert_eq!(parse_mac("01:00:5E:00:00:01"), None);
        assert_eq!(parse_mac("not-a-mac"), None);

        let csv = parse_mac_csv("d4-5d-64-aa-bb-cc, D4:5D:64:AA:BB:CC; 00:00:00:00:00:00 021122334455");
        assert_eq!(csv, vec!["D4:5D:64:AA:BB:CC", "02:11:22:33:44:55"]);
    }

    #[test]
    fn magic_packet_matches_wol_spec() {
        let mac = [0xD4, 0x5D, 0x64, 0x12, 0x34, 0x56];
        let pkt = build_magic_packet(mac);
        assert_eq!(pkt.len(), 102);
        assert_eq!(&pkt[..6], &[0xFF; 6]);
        for i in 0..16 {
            assert_eq!(&pkt[6 + i * 6..6 + (i + 1) * 6], &mac);
        }
    }

    #[test]
    fn broadcast_targets_include_global_and_directed_subnets() {
        let hints = vec![
            "127.0.0.1:55802".parse().unwrap(),
            "192.168.1.42:55802".parse().unwrap(),
            "192.168.1.99:55802".parse().unwrap(),
        ];
        let targets = build_broadcast_targets(&hints);
        assert_eq!(
            targets,
            vec![
                "255.255.255.255:9".parse::<SocketAddr>().unwrap(),
                "255.255.255.255:7".parse::<SocketAddr>().unwrap(),
                "192.168.1.255:9".parse::<SocketAddr>().unwrap(),
                "192.168.1.255:7".parse::<SocketAddr>().unwrap(),
            ]
        );
    }
}
