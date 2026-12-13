use std::time::Duration;

use anyhow::{Context, Result};
use eframe::egui;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayUrl, TransportAddr};
use reach_net::hosts::{SavedHost, SavedHostStore};
use reach_net::ticket::ConnectionTicket;
use reach_net::trust::TrustedPeerStore;
use reach_proto::control::{encode_frame, ClientMsg, FrameDecoder, HostMsg};

use crate::identity;
use crate::state::{HostOnlineState, SharedHandle};

#[derive(Debug, Clone)]
pub struct HostProbeResult {
    pub online: bool,
    pub busy_with_peer: bool,
    pub paired: bool,
    pub host_name: Option<String>,
}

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
    let (builder, _) = crate::net_cfg::endpoint_builder(false);
    let ep = builder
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
            let ticket_for_save = ticket.clone();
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
                    if let Ok(mut saved_store) = SavedHostStore::load(identity::saved_hosts_path()) {
                        let _ = saved_store.upsert_from_ticket(ticket_for_save, true);
                        if let Ok(mut g) = shared.lock() {
                            g.saved_hosts = saved_store.hosts().to_vec();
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

pub async fn probe_host_status_with_endpoint(
    ep: &Endpoint,
    ticket: &ConnectionTicket,
) -> Result<HostProbeResult> {
    let target = endpoint_addr_from_ticket(ticket)?;
    let conn = tokio::time::timeout(
        Duration::from_secs(4),
        ep.connect(target, reach_proto::ALPN),
    )
    .await
    .context("probe connect timed out")?
    .context("probe connect failed")?;

    let (mut send_stream, mut recv_stream) = tokio::time::timeout(
        Duration::from_secs(3),
        conn.open_bi(),
    )
    .await
    .context("probe open_bi timed out")?
    .context("probe open_bi failed")?;

    let mut wire = Vec::new();
    encode_frame(&ClientMsg::StatusProbe, &mut wire)?;
    send_stream.write_all(&wire).await?;
    let _ = send_stream.finish();

    let mut dec = FrameDecoder::new();
    let mut buf = [0u8; 2048];
    let reply = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let n = recv_stream
                .read(&mut buf)
                .await
                .context("read StatusReply")?
                .context("host closed StatusProbe stream")?;
            dec.push(&buf[..n]);
            if let Some(m) = dec.next::<HostMsg>()? {
                return anyhow::Ok(m);
            }
        }
    })
    .await
    .context("timed out waiting for StatusReply")??;

    match reply {
        HostMsg::StatusReply {
            host_name,
            busy_with_peer,
            paired,
        } => Ok(HostProbeResult {
            online: true,
            busy_with_peer,
            paired,
            host_name: Some(host_name),
        }),
        other => anyhow::bail!("unexpected StatusProbe reply: {other:?}"),
    }
}

pub async fn probe_host_status(ticket: ConnectionTicket) -> HostProbeResult {
    let client_key = identity::client_secret_key_for_target(&ticket.endpoint_id, false);
    let (builder, _) = crate::net_cfg::endpoint_builder(false);
    let Ok(ep) = builder
        .secret_key(client_key)
        .alpns(vec![reach_proto::ALPN.to_vec()])
        .bind()
        .await
    else {
        return HostProbeResult {
            online: false,
            busy_with_peer: false,
            paired: false,
            host_name: None,
        };
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), ep.online()).await;
    let res = probe_host_status_with_endpoint(&ep, &ticket).await;
    ep.close().await;
    match res {
        Ok(r) => r,
        Err(_) => HostProbeResult {
            online: false,
            busy_with_peer: false,
            paired: false,
            host_name: None,
        },
    }
}

pub fn spawn_probe_saved_hosts(
    hosts: Vec<SavedHost>,
    shared: SharedHandle,
    ctx: egui::Context,
) {
    if hosts.is_empty() {
        return;
    }
    if let Ok(mut g) = shared.lock() {
        for h in &hosts {
            g.host_online_status
                .insert(h.endpoint_id.clone(), HostOnlineState::Checking);
        }
    }
    ctx.request_repaint();

    std::thread::Builder::new()
        .name("reach-host-prober".into())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Runtime::new() else {
                return;
            };
            rt.block_on(async move {
                let mut handles = Vec::new();
                for h in hosts {
                    let id = h.endpoint_id.clone();
                    let ticket = h.last_ticket.clone();
                    let shared_c = shared.clone();
                    let ctx_c = ctx.clone();
                    handles.push(tokio::spawn(async move {
                        let res = probe_host_status(ticket).await;
                        if res.online {
                            if let Ok(mut store) =
                                SavedHostStore::load(identity::saved_hosts_path())
                            {
                                store.set_paired(&id, res.paired);
                            }
                        }
                        if let Ok(mut g) = shared_c.lock() {
                            // Keep LAN status if LAN scanner already sees it locally.
                            let keep_lan = matches!(
                                g.host_online_status.get(&id),
                                Some(HostOnlineState::OnlineLan { .. })
                            );
                            if !keep_lan {
                                let state = if res.online {
                                    HostOnlineState::OnlineRemote {
                                        busy: res.busy_with_peer,
                                    }
                                } else {
                                    HostOnlineState::Offline
                                };
                                g.host_online_status.insert(id.clone(), state);
                            }
                            if res.online {
                                if let Some(saved) =
                                    g.saved_hosts.iter_mut().find(|s| s.endpoint_id == id)
                                {
                                    saved.paired = res.paired;
                                    if let Some(name) = res.host_name {
                                        saved.name = name;
                                    }
                                }
                            }
                        }
                        ctx_c.request_repaint();
                    }));
                }
                for j in handles {
                    let _ = j.await;
                }
            });
        })
        .ok();
}
