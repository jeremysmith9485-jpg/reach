# Reach

Low-latency remote desktop that feels like just another window.

- **Gaming-grade latency** – hardware encode/decode, zero-copy pipelines, UDP/QUIC datagrams with FEC.
- **Live resize** – the host's virtual display follows your window size and DPI scale exactly; no letterboxing.
- **Native-feeling mouse** – locally-rendered remote cursor in desktop mode, automatic pointer lock with raw
  relative input when a game captures the mouse.
- **Fast file sharing** – drag & drop, clipboard file sync, Android share sheet.
- **Everywhere** – Windows, Linux (Wayland/Hyprland) and Android, each as host *and* client.
- **Works over the internet** – iroh hole-punching with a self-hostable relay. Pair once, connect instantly.

> Status: **Phase 0** (foundations & risk spikes). See [docs/PLAN.md](docs/PLAN.md).

## Layout

| Path | Purpose |
|---|---|
| `crates/reach-proto` | Wire protocol: datagram formats and control messages |
| `crates/reach-net` | Packetization, FEC, transport glue |
| `spikes/*` | Throwaway measurement programs for Phase 0 (results in `docs/spikes/`) |
| `docs/` | Plan, research, decisions, spike reports |

## Building

```powershell
# Windows host side
cargo build --release
```

Linux and Android build instructions will be added as those targets land.

## License

Dual-licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE) at your option.
