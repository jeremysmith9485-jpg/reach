# Self-Hosted Internet Relay for Reach (`iroh-relay` 1.7)

Reach uses **iroh** (QUIC) for NAT traversal and hole-punching, and automatically falls back to a relay when direct UDP hole-punching is blocked (for example, Starlink CGNAT, symmetric NAT, or strict hotel/campus Wi-Fi).

During development Reach uses **n0's public relays** by default. Hosting your own VPS relay gives you dedicated bandwidth, predictable latency close to home, and private access control.

---

## 1. Prerequisites

- A small VPS with a public IPv4/IPv6 address (even a \$4–\$6/mo 1 vCPU VM works).
- A domain or subdomain pointed at that VPS (`A` / `AAAA` record, e.g., `relay.yourdomain.com`).
- Open firewall ports on the VPS:
  - **`80/tcp`** — Let's Encrypt HTTP-01 challenge + HTTP captive portal
  - **`443/tcp`** — HTTPS / WebSocket relay transport (`iroh-relay`)
  - **`7842/udp`** — QUIC address discovery (speeds up hole-punching)

---

## 2. Configure `iroh-relay.toml`

Edit [iroh-relay.toml](iroh-relay.toml):

1. Set `hostname = ["relay.yourdomain.com"]` and `contact = "you@yourdomain.com"`.
2. *(Recommended once tested)* Replace `access = "everyone"` with an allowlist of your own Reach device NodeIds (shown at the top of **Host This PC** and **Connect to PC**):
   ```toml
   access.allowlist = [
     "<windows-pc-node-id>",
     "<linux-pc-node-id>",
   ]
   ```

---

## 3. Deploy with Docker Compose (Recommended)

From `deploy/relay/` on your VPS:

```bash
mkdir -p certs
docker compose up -d --build
docker compose logs -f
```

Let's Encrypt automatically provisions TLS certificates on first startup into `./certs/`.

### Alternative: Native `systemd` Service

```bash
cargo install iroh-relay --version 1.7.0 --locked --features server
sudo cp iroh-relay.toml /etc/iroh-relay/iroh-relay.toml
sudo cp iroh-relay.service /etc/systemd/system/iroh-relay.service
sudo systemctl daemon-reload
sudo systemctl enable --now iroh-relay
```

---

## 4. Point Reach at Your Custom Relay

1. Open **Reach** on your Windows host (**Host This PC** → **Internet Relay**) and your Linux client (**Connect to PC** → **Internet Relay**).
2. Enter `https://relay.yourdomain.com/` and click **Save Relay URL** (then restart hosting if already running).
3. On Windows **Diagnostics & Driver**, run **10. Test Internet Relay & Direct Path Upgrade** to confirm your custom relay accepts connections and upgrades to a Direct path when UDP hole-punching succeeds.
