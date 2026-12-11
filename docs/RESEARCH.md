# Reach — Research Findings

Goal: a low-latency (gaming-grade) remote desktop where a **Windows host** shows up as a resizable window on **CachyOS/Hyprland** and on **Android**, and feels like a local app. It also needs fast file sharing.

---

## 1. Prior art: what to copy, what to avoid

| Project | What it does well | Where it falls short for you |
|---|---|---|
| **Sunshine / Moonlight** (GPLv3) | Best open-source latency. Uses NVENC/AMF/QSV, UDP with Reed-Solomon FEC, and has mature Android/Linux clients | Resolution is fixed when the session starts, so resizing the window just letterboxes. No cursor forwarding (the cursor is drawn into the video). No file transfer. The protocol is old GameStream baggage (RTSP + ENet + HTTP pairing) |
| **Apollo / Artemis** (Sunshine fork) | Spins up a **virtual display (SudoVDA)** sized to the client at connect time, gives each client a fixed display identity, syncs the clipboard | Still can't resize mid-stream |
| **Parsec** (closed) | Best "feel". **Automatically switches between absolute and relative mouse** when the remote app hides or clips the cursor, and draws the cursor on the client | Closed source. No Wayland-native client. Linux support is weak |
| **RDP / RemoteApp** | Resizes the desktop live as you resize the window. Cursor is drawn locally. Can show individual remote apps as separate windows | Not built for 60fps gaming |
| **RustDesk** | Cross-platform Rust codebase, includes file transfer | Latency is tuned for remote support, not gaming |
| **Looking Glass** | Gold standard for "feels native" | Same-machine VM only. Not networked |

**Takeaway:** nothing out there combines Moonlight-class latency, live resize, Parsec-style mouse handling, and file transfer. Each piece has been done somewhere, just never together.

---

## 2. Host (Windows) pipeline

```mermaid
flowchart LR
  VD["Virtual display (IddCx)"] --> CAP["Capture: DXGI DDA or WGC"]
  CAP -->|"GPU texture, zero-copy"| CSC["BGRA to NV12/P010 (shader)"]
  CSC --> ENC["HW encode: NVENC / AMF / QSV"]
  ENC --> PKT["Packetize + FEC"]
  PKT --> NET["UDP / QUIC datagrams"]
  CUR["Cursor shape + visibility + clip state"] --> NET
```

- **Capture:** DXGI Desktop Duplication (DDA) and Windows.Graphics.Capture (WGC) both hand back GPU textures, so encoding can be zero-copy. DDA also reports **cursor shape, position and visibility separately** from the image, which is exactly what client-side cursor rendering needs. WGC can capture a single window and may have lower latency on Win11. Plan to support both behind a trait.
- **Encode:** NVENC (or AMF/QSV) with low-latency tuning: P1–P3 preset, ultra-low-latency mode, CBR with a ~1-frame VBV buffer, no B-frames, infinite GOP with **intra-refresh** or on-demand IDR for recovery. Codecs: HEVC by default, AV1 where both sides have hardware for it, H.264 as a fallback.
- **Virtual display:** Indirect Display Driver (IddCx). Two options: **SudoVDA** (what Apollo uses) or **VirtualDrivers/Virtual-Display-Driver** (MIT). Both can add modes at runtime. That makes **live resize** possible: the client reports its window size → the host adds that mode → `ChangeDisplaySettingsEx` → the encoder re-inits. Expect a ~0.3–1s hiccup per resize, so resizes need debouncing.
- **Input injection:** `SendInput` covers mouse and keyboard. Relative moves (`MOUSEEVENTF_MOVE` without `ABSOLUTE`) are what raw-input games expect. Absolute moves (`ABSOLUTE|VIRTUALDESK`) suit desktop use. Gamepads: **ViGEmBus is retired** (final version 1.22). One search result says Sunshine is moving to a replacement library (`libvirtualhid`), but I couldn't confirm it — check before relying on it. ViGEmBus 1.22 still works in the meantime.
- **Secure desktop / UAC / lock screen:** the host has to run as a **SYSTEM service that launches a helper in the user session** (Sunshine does the same). Without it, capture and input die on UAC prompts and the login screen.

## 3. The mouse problem (your core UX requirement)

What you described ("cursor passes over the tile and the remote mouse follows exactly") is really **two modes that switch automatically**, the way Parsec does it:

| Mode | When | Client (Hyprland) | Host (Windows) |
|---|---|---|---|
| **Desktop / absolute** | Remote cursor is visible and not clipped | Cursor moves freely in and out of the tile. Surface-local `wl_pointer` coords are sent as normalized absolute positions. **The remote cursor image is drawn by the local compositor** via `wl_pointer.set_cursor`, so the cursor itself has zero latency | `SendInput` with absolute coords. Hide the host's own cursor in the stream |
| **Game / relative** | Remote cursor is hidden or `ClipCursor`'d (FPS camera, MMO right-drag) | Client automatically takes `zwp_locked_pointer_v1` and reads **unaccelerated** deltas from `zwp_relative_pointer_v1`. A hotkey releases it | `SendInput` relative deltas, so raw-input games see real mouse counts |

- The host detects mode changes with `GetCursorInfo` (`CURSOR_SHOWING`), `GetClipCursor`, and the DDA pointer-visible flag, and sends a 1-byte state message.
- Hyprland supports both protocols. Known gotcha: binds with the `pass` flag can briefly steal focus and drop the pointer lock. Use the native Wayland backend (SDL3 or direct Wayland), not XWayland.
- Sensitivity: absolute mode uses your local Hyprland acceleration, which feels native. Relative mode sends raw deltas, so in-game sensitivity matches a local mouse.

## 4. Android client

- **Decode:** `MediaCodec` with `KEY_LOW_LATENCY=1` (Android 11+) plus vendor-specific low-latency keys (Moonlight's `MediaCodecHelper` has the list). Patch the SPS to `max_dec_frame_buffering=1`. Render straight to a `SurfaceView`. Snapdragon decodes in about 3–8 ms. MediaTek is less consistent.
- **Input:** a trackpad mode like Chrome Remote Desktop (relative deltas, tap = click, two-finger scroll/right-click, drag lock) plus a direct-touch mode. `View.requestPointerCapture()` handles physical mice for gaming. Bluetooth controllers come through `InputDevice`.
- **Code sharing:** write the core in Rust (network, FEC, protocol, file transfer) and build it with `cargo-ndk`. Kotlin does UI, MediaCodec, and input. You can also call MediaCodec from Rust through the NDK `AMediaCodec` API.

## 5. Transport

- Moonlight's approach is plain UDP + Reed-Solomon FEC + frame-level loss recovery (reference-frame invalidation or IDR request), which is proven to work.
- A cleaner modern option is **QUIC (`quinn`)**: unreliable **datagrams** for video, audio and mouse motion, and **reliable streams** for control, clipboard and **file transfer**. Encryption (TLS 1.3) comes free, plus multiplexing and NAT-friendly single-port behavior. Use `reed-solomon-simd` for FEC on top of the datagrams. One caveat: QUIC's congestion control can add latency. Swap in a custom controller or a BBR-style one tuned for real-time.
- Remote access outside the LAN: **Tailscale/WireGuard** is far easier than writing NAT traversal yourself.

## 6. File sharing options

1. **Drag-and-drop into the client window** (Wayland `wl_data_device`, Android share sheet) → streamed over a QUIC stream → lands in a host "Inbox" folder **and** goes on the Windows clipboard as `CF_HDROP` so you can paste it anywhere.
2. **Clipboard file sync** both ways: copy in Explorer, paste in Dolphin/Nautilus.
3. **Dropping onto a specific remote app** (real OLE drag-and-drop injection) is possible but much harder. Leave it for a later phase.
4. Throughput: multiple parallel QUIC streams, chunk hashing (BLAKE3) for resume, and a lower priority than video so a transfer never causes stutter.

## 7. Latency budget (60fps, LAN)

| Stage | Target |
|---|---|
| Capture | 1–3 ms |
| Color convert + encode | 3–6 ms |
| Network (LAN) | 1–2 ms |
| Reassembly + FEC | <1 ms |
| Decode | 2–8 ms |
| Present (mailbox / no vsync queue) | 0–16 ms (vsync-dependent) |
| **Total (glass-to-glass, excluding display)** | **~10–25 ms** |

Present is the stage you can control the most. Use Vulkan/EGL with mailbox or tearing presentation on Linux (Hyprland supports `wp_tearing_control`), and `SurfaceView` with frame timestamps on Android. A 120fps stream roughly halves the frame-time costs even if you only want 60fps.

## 8. Biggest technical risks

1. **Live resize** without visible glitches (virtual display mode change + encoder re-init).
2. **Secure desktop / UAC** capture and input.
3. **Android decoder latency** varies a lot across SoCs.
4. **Anti-cheat** games that reject injected input (affects every streaming tool).
5. Building from scratch vs. the maturity of Moonlight's years of edge-case fixes.
