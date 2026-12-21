# Reach

Low-latency, open-source remote desktop that behaves like **just another resizable window** across **Windows**, **Linux (Wayland/Hyprland)**, and **Android**. Every platform works as both **host** and **client**.

> **Current milestone:** **`v0.11.0`** — download ready-to-run installers from [GitHub Releases](https://github.com/jeremysmith9485-jpg/reach/releases/latest).

## Highlights

- **Gaming-grade latency (30–144 fps, SDR & HDR10 P010)**
  - Hardware-accelerated encode & decode: AMD AMF, NVIDIA NVENC & Intel QuickSync (via zero-copy D3D11 Media Foundation on Windows), Vulkan/NVDEC/VA-API on Linux, and low-latency `MediaCodec` on Android.
  - Iroh QUIC datagrams with adaptive bitrate control (ABR), Reed-Solomon FEC, and 5 ms Opus audio (WASAPI / PipeWire / AAudio).
- **Virtual displays that match your window**
  - Automatic Windows Virtual Display (`ReachVDD`) and Hyprland headless outputs that live-resize and match DPI scaling cleanly with zero letterboxing, plus fullscreen-game resolution freeze.
- **Native-feeling input on every device**
  - Auto-switching desktop absolute cursor and game pointer lock with raw relative mouse deltas.
  - Android Chrome-Remote-Desktop-style trackpad mode (default), direct touch, BT/USB mouse capture, on-screen virtual Xbox gamepad overlay, orientation/resolution presets, and haptic shortcut macros.
  - Controller forwarding (up to 4 pads with rumble) and client microphone forwarding.
- **Fast file sharing & clipboard sync**
  - Resumable, BLAKE3-verified chunked transfers on low-priority QUIC streams so video never stutters.
  - Bidirectional text, PNG image, and lazy file clipboard sync, drag-and-drop in/out of windows, and Android Share Sheet integration.
- **Daily-driver controls & security**
  - One-time PIN/QR device pairing over QUIC TLS 1.3 (no accounts or cloud required) with self-hostable `iroh-relay`.
  - Per-device permissions (`View-Only`, `Files`, `Clipboard`, `Mic & Gamepads`), Direct App & Game Launcher (auto-detecting Steam Big Picture & Playnite), persistent host settings, system tray, optional login autostart, automatic host speaker muting, opt-in auto-lock, 30-second auto-reconnect, and Wake-on-LAN.
  - Sleek clickable `Ctrl+Alt+H` desktop in-session overlay and built-in GitHub Releases update checker.

## Downloads

Prebuilt artifacts are published for every release on [GitHub Releases](https://github.com/jeremysmith9485-jpg/reach/releases/latest):

| Platform | File | Notes |
|---|---|---|
| **Windows (x86_64)** | `Reach-Windows-x64.msi` / `Reach-Windows-x64.zip` | Installer or portable binary + ReachVDD driver scripts |
| **Linux (x86_64)** | `Reach-x86_64.AppImage` / `Reach-Linux-x86_64.tar.gz` | Wayland/Hyprland ready; Arch/CachyOS `PKGBUILD` in `packaging/arch/` |
| **Android (arm64)** | `Reach-arm64.apk` | Signed arm64 release APK (Android 10+) |
| **Checksums** | `SHA256SUMS.txt` | SHA-256 verification digests for all release assets |

## Repository Layout

| Path | Purpose |
|---|---|
| `apps/reach` | Unified desktop launcher, host, viewer & diagnostics GUI (`egui` + native Win32/Wayland presenters) |
| `crates/reach-proto` | Wire protocol: datagram formats and control messages |
| `crates/reach-net` | Iroh QUIC transport, FEC, ABR, discovery, pairing, saved hosts, pinned apps, and update checker |
| `crates/reach-media` | Hardware/software video decoders, Opus audio, jitter buffer & shader/overlay assets |
| `crates/reach-input` | Shared HID input, cursor, and gamepad models |
| `crates/reach-files` | Resumable low-priority file transfer engine & bidirectional clipboard sync |
| `crates/reach-android` | Rust core + UniFFI bindings for Android host & client |
| `crates/reach-log` | Session logging & diagnostic report exporter |
| `android/` | Kotlin / Jetpack Compose Android app |
| `drivers/reach-vdd/` | Windows virtual display driver (`IddCx`) and install scripts |
| `deploy/relay/` | Self-hostable `iroh-relay` VPS bundle |
| `packaging/` | Windows WiX MSI, Linux AppStream/desktop, and Arch `PKGBUILD` metadata |

## Building from Source

```powershell
# Desktop app (Windows or Linux)
cargo build --release -p reach

# Full workspace tests
cargo test --workspace
```

For Android, see `android/build-rust.sh` and `android/` (uses `cargo-ndk` + Gradle).

## License

Dual-licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE) at your option.
