use std::time::Duration;

use anyhow::{Context, Result};
use eframe::egui;
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayUrl, TransportAddr};
use reach_net::ticket::ConnectionTicket;
use reach_net::trust::TrustedPeerStore;
use reach_proto::control::{encode_frame, ClientMsg, FrameDecoder, HostMsg};

use crate::identity;
use crate::state::SharedHandle;

#[derive(Debug, Clone)]
pub struct PairOutcome {
    pub accepted: bool,
    pub host_name: String,
    pub message: String,
}

pub fn endpoint_addr_from_ticket(ticket: &ConnectionTicket) -> Result<EndpointAddr> {
    let id: EndpointId = ticket.endpoint_id.parse().context("parse host endpoint_id")?;
    let mut t_addrs: Vec<TransportAddr> = ticket.addrs.iter().copied().map(TransportAddr::Ip).collect();
    if let Some(r) = ticket.relay_url.as_deref().and_then(|s| s.parse::<RelayUrl>().ok()) {
        t_addrs.push(TransportAddr::Relay(r));
    }
    Ok(if t_addrs.is_empty() {
        EndpointAddr::from(id)
    } else {
        EndpointAddr::from_parts(id, t_addrs)
    })
}

pub async fn send_pair_request(ticket: ConnectionTicket, pin: String) -> Result<PairOutcome> {
    let client_key = identity::client_secret_key_for_target(&ticket.endpoint_id, false);
    let ep = Endpoint::builder(presets::N0)
        .secret_key(client_key)
        .alpns(vec![reach_proto::ALPN.to_vec()])
        .bind()
        .await
        .context("bind pairing client endpoint")?;
    let _ = tokio::time::timeout(Duration::from_secs(3), ep.online()).await;

    let res = send_pair_request_with_endpoint(&ep, &ticket, pin, &identity::device_name()).await;
    ep.close().await;
    res
}

pub async fn send_pair_request_with_endpoint(
    ep: &Endpoint,
    ticket: &ConnectionTicket,
    pin: String,
    dev_name: &str,
) -> Result<PairOutcome> {
    let target = endpoint_addr_from_ticket(ticket)?;
    let conn = tokio::time::timeout(
        Duration::from_secs(10),
        ep.connect(target, reach_proto::ALPN),
    )
    .await
    .context("pairing connect timed out")?
    .context("pairing connect failed")?;

    let (mut send_stream, mut recv_stream) = conn.open_bi().await.context("open_bi pairing")?;
    let mut wire = Vec::new();
    encode_frame(
        &ClientMsg::PairRequest {
            pin,
            device_name: dev_name.to_string(),
        },
        &mut wire,
    )?;
    send_stream.write_all(&wire).await?;
    let _ = send_stream.finish();

    let mut dec = FrameDecoder::new();
    let mut buf = [0u8; 4096];
    let msg = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let n = recv_stream
                .read(&mut buf)
                .await
                .context("read PairResult")?
                .context("host closed pairing stream before replying")?;
            dec.push(&buf[..n]);
            if let Some(m) = dec.next::<HostMsg>()? {
                return anyhow::Ok(m);
            }
        }
    })
    .await
    .context("timed out waiting for host pairing response")??;

    match msg {
        HostMsg::PairResult {
            accepted,
            host_name,
            message,
        } => Ok(PairOutcome {
            accepted,
            host_name,
            message,
        }),
        HostMsg::Error { message } => Ok(PairOutcome {
            accepted: false,
            host_name: ticket.host_name.clone(),
            message,
        }),
        other => anyhow::bail!("unexpected host response to PairRequest: {other:?}"),
    }
}

pub fn spawn_pair_request(
    ticket: ConnectionTicket,
    pin: String,
    shared: SharedHandle,
    ctx: egui::Context,
) {
    {
        let mut g = shared.lock().unwrap();
        if g.busy_task.is_some() {
            return;
        }
        g.busy_task = Some(format!("Pairing with {}...", ticket.host_name));
        g.pairing_feedback = None;
    }
    ctx.request_repaint();

    std::thread::Builder::new()
        .name("reach-pair-client".into())
        .spawn(move || {
            let rt = match tokio::runtime::Runtime::new() {
                Ok(r) => r,
                Err(e) => {
                    if let Ok(mut g) = shared.lock() {
                        g.busy_task = None;
                        g.pairing_feedback = Some((false, format!("Runtime error: {e:#}")));
                    }
                    ctx.request_repaint();
                    return;
                }
            };
            let host_id = ticket.endpoint_id.clone();
            let fallback_name = ticket.host_name.clone();
            let res = rt.block_on(send_pair_request(ticket, pin));
            match res {
                Ok(outcome) if outcome.accepted => {
                    tracing::info!("paired successfully with {} ({})", outcome.host_name, host_id);
                    if let Ok(mut host_store) =
                        TrustedPeerStore::load(identity::trusted_hosts_path())
                    {
                        let _ = host_store.trust_peer(host_id.clone(), outcome.host_name.clone());
                        if let Ok(mut g) = shared.lock() {
                            g.trusted_hosts = host_store.peers().to_vec();
                        }
                    }
                    // Also refresh host trusted_peers in case we tested single-PC pairing against ourselves.
                    if let Ok(peer_store) =
                        TrustedPeerStore::load(identity::trusted_peers_path(false))
                    {
                        if let Ok(mut g) = shared.lock() {
                            g.trusted_peers = peer_store.peers().to_vec();
                        }
                    }
                    if let Ok(mut g) = shared.lock() {
                        g.busy_task = None;
                        g.auth_prompt = None;
                        g.client_status_line = format!(
                            "Paired with {} — click Connect whenever ready.",
                            outcome.host_name
                        );
                        g.pairing_feedback = Some((true, outcome.message));
                    }
                }
                Ok(outcome) => {
                    tracing::warn!("pairing rejected by {}: {}", fallback_name, outcome.message);
                    if let Ok(mut g) = shared.lock() {
                        g.busy_task = None;
                        g.pairing_feedback = Some((false, outcome.message.clone()));
                        if let Some(p) = g.auth_prompt.as_mut() {
                            p.message = outcome.message;
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!("pairing failed: {e:#}");
                    if let Ok(mut g) = shared.lock() {
                        g.busy_task = None;
                        g.pairing_feedback = Some((false, format!("Pairing failed: {e}")));
                    }
                }
            }
            ctx.request_repaint();
        })
        .ok();
}
