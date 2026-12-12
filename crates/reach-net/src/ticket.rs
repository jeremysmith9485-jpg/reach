//! Compact, copy-pasteable connection codes (`reach1:...`) for pairing/connecting without a
//! central directory server.

use std::net::SocketAddr;

use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};

const PREFIX: &str = "reach1:";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionTicket {
    pub endpoint_id: String,
    pub addrs: Vec<SocketAddr>,
    pub relay_url: Option<String>,
    pub host_name: String,
}

impl ConnectionTicket {
    pub fn encode(&self) -> Result<String> {
        let raw = postcard::to_allocvec(self).context("serialize ConnectionTicket")?;
        Ok(format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(raw)))
    }

    pub fn decode(s: &str) -> Result<Self> {
        let trimmed = s.trim();
        let payload = trimmed
            .strip_prefix(PREFIX)
            .context("connection code must start with 'reach1:'")?;
        let bytes = URL_SAFE_NO_PAD
            .decode(payload)
            .context("invalid base64 in connection code")?;
        let ticket: Self = postcard::from_bytes(&bytes).context("corrupt connection code")?;
        if ticket.endpoint_id.trim().is_empty() {
            bail!("connection code has empty endpoint_id");
        }
        Ok(ticket)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_roundtrip() {
        let t = ConnectionTicket {
            endpoint_id: "13be7d2246365dd5aded50df6fa574d1d53f7179c6dfe42f29de2e65d27ae04b".into(),
            addrs: vec!["192.168.1.129:55802".parse().unwrap()],
            relay_url: Some("https://use1-1.relay.n0.iroh.link./".into()),
            host_name: "DESKTOP-RYZEN".into(),
        };
        let encoded = t.encode().unwrap();
        assert!(encoded.starts_with("reach1:"));
        let decoded = ConnectionTicket::decode(&format!("  {encoded}\n")).unwrap();
        assert_eq!(t, decoded);
    }

    #[test]
    fn ticket_rejects_bad_inputs() {
        assert!(ConnectionTicket::decode("").is_err());
        assert!(ConnectionTicket::decode("reach2:abc").is_err());
        assert!(ConnectionTicket::decode("reach1:!!!not_base64!!!").is_err());
        let empty = ConnectionTicket {
            endpoint_id: "".into(),
            addrs: vec![],
            relay_url: None,
            host_name: "x".into(),
        };
        let enc = empty.encode().unwrap();
        assert!(ConnectionTicket::decode(&enc).is_err());
    }
}
