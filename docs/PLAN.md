# Reach — Multiphase Project Plan

A from-scratch, open-source (MIT/Apache-2.0) Rust remote desktop where a remote machine behaves like **just another resizable window**, at gaming-grade latency. Every platform (Windows, Linux, Android) can eventually be both host and client. The first target is **Windows (Ryzen iGPU) → CachyOS/Hyprland (NVIDIA)**, then Android (Snapdragon 8 Gen 1+).

Background research: [research.md](file:///C:/Users/Jerem/.gemini/antigravity/brain/ea494891-7796-4c85-a251-9d7d3701fea4/research.md)

---

## 1. Decision log (from the interview)

| # | Topic | Decision |
|---|---|---|
| 1 | Host platforms | All platforms both ways, Android host included (delivered last) |
| 2 | Build strategy | From scratch: shared Rust core, thin platform layers. Learn from Sunshine/Moonlight, don't fork them |
| 3 | Window model | Whole desktop in one window. The host's **virtual display live-resizes to match the window** (debounced). Never scaled or letterboxed |
| 4 | Host monitors | During a session the virtual display is the **only** active display. Physical monitors come back on disconnect |
| 5 | Mouse | **Auto-switch.** Absolute + locally drawn remote cursor when the host cursor is visible. Pointer lock + raw relative deltas when a game hides or clips it. Hotkeys to escape or force a mode |
| 6 | Keyboard | Forwarded only when the window has focus. Super/Hyprland binds stay local by default. A toggle forwards everything, and it turns on automatically while pointer-locked |
| 7 | Network | Full internet support with hole-punching + relay |
| 8 | Connectivity stack | **iroh** (QUIC/quinn) with a self-hosted `iroh-relay` on a VPS. n0's public relays during development |
| 9 | Auth | Per-device keypair (iroh NodeId). Pair once with a PIN/QR code, after that connections need no password. No accounts or cloud |
| 10 | Hardware | Host: **Ryzen 5 7640HS / Radeon 760M iGPU → AMD AMF** (both **AV1** and **HEVC** verified). Linux client: **NVIDIA**. Android: **Snapdragon 8 Gen 1+** |
| 11 | Quality | 60fps baseline, SDR, HEVC default, AV1 where available, adaptive bitrate. Higher fps later. No HDR in v1 |
| 12 | Audio | Host → client Opus (5–10 ms frames) in v1. Client mic → host later |
| 13 | Gamepads | Mid-phase. ViGEmBus 1.22 on Windows (swap later), uinput on Linux |
| 14 | File sharing | Drop onto window → Inbox + remote clipboard. Clipboard file sync both ways. Android share target + send button. Drag **out** of the window. Drop onto a **specific remote app** |
| 15 | Android input | Trackpad mode by default (like Chrome Remote Desktop). Toggle for direct touch. Automatic pointer capture when a mouse is connected |
| 16 | DPI | Stream at the window's **physical** pixel size. Set Windows scaling to the client's scale factor |
| 17 | Concurrency | One controller per host. A new connection **takes over** the session and the display resizes to the new device |
| 18 | Host lifecycle | **SYSTEM service** from boot: works on the login screen, lock screen and UAC prompts. Wake-on-LAN optional |
| 19 | Authorship & Testing | The agent writes the code and ships ready-to-run builds (`Reach.exe`, `Reach-x86_64.AppImage`, `Reach-arm64.apk`) with built-in diagnostics and **Export Logs to Downloads**. No coding/CLI required to test |
| 20 | Build & Release Pipeline | Native Windows builds staged locally in `dist/` (plus signed `Install-Or-Update-Driver.bat`); GitHub Actions CI compiles Linux `.AppImage`, Windows `.zip`, and (in Phase 4) Android `.apk` into GitHub Releases |
| 21 | Linux client stack | Native Wayland via **smithay-client-toolkit + Vulkan (ash)**, Vulkan Video/NVDEC zero-copy decode. No X11 |
| 22 | Launch UX | A single launcher app with a host list |
| 23 | Delivery order | Windows host diagnostics + single-PC Windows loopback viewer → Win→Linux core (when at Linux PC) → Android client → file sharing → gamepad/mic → full Windows client → Linux host → Android host |
| 24 | Presentation | Lowest latency: show each frame the moment it's decoded (tearing/mailbox), drop late frames. Optional "smooth" mode |
| 25 | Resize vs games | **Host resolution freezes** while a fullscreen app is in the foreground (the stream is scaled meanwhile). Live resize resumes on the desktop. Hotkey to force a resize |
| 26 | License | Open source from day one, MIT/Apache-2.0. **No GPL code copied** (Sunshine/Moonlight are reference only) |

---

## 2. Architecture

### 2.1 Repository layout (Cargo workspace)

```
reach/
├─ crates/
│  ├─ reach-proto      # wire messages, versioning, capability negotiation
│  ├─ reach-net        # iroh endpoint, datagram packetizer, FEC, pacing, RTT/clock sync, bitrate control
│  ├─ reach-session    # session state machine, pairing, takeover, mode switching (abs/rel, resize freeze)
│  ├─ reach-media      # traits: Capturer, Encoder, Decoder, Presenter, AudioSource/Sink; Opus
│  ├─ reach-input      # input event model, USB HID scancode tables, cursor shape cache
│  ├─ reach-files      # transfer engine (chunked, BLAKE3, resumable), clipboard model
│  └─ reach-test       # synthetic capturer/decoder, loopback harness, network impairment
├─ hosts/
│  ├─ windows          # service + session agent, DDA/WGC, AMF, SendInput, VDD control, WASAPI
│  ├─ linux            # (Phase 8) Hyprland headless output, screencopy/PipeWire, VAAPI, uinput
│  └─ android          # (Phase 9) MediaProjection, MediaCodec encoder, input via Shizuku/Accessibility
├─ clients/
│  ├─ linux            # SCTK + Vulkan presenter + Vulkan Video decode + PipeWire audio
│  ├─ windows          # (Phase 7) Win32 + D3D11, raw input, D3D11VA decode
│  └─ android          # Kotlin/Compose app + Rust core (cdylib via cargo-ndk, UniFFI bindings)
├─ launcher/           # egui host list / pairing / settings (Linux + Windows)
├─ drivers/            # vendored MIT Virtual-Display-Driver (IddCx) + build/sign scripts
├─ deploy/relay/       # iroh-relay config + systemd/docker for the VPS
└─ docs/               # protocol spec, latency methodology, ADRs
```

### 2.2 Data flow and channel mapping (one iroh/QUIC connection)

```mermaid
flowchart LR
  subgraph Host["Windows host"]
    SVC["SYSTEM service"] --> AG["Session agent (user/Winlogon desktop)"]
    AG --> CAP["DDA capture"] --> ENC["AMF encode (zero-copy D3D11)"]
    AG --> CUR["Cursor shape / visibility / clip"]
    AG --> AUD["WASAPI loopback + Opus"]
    INJ["SendInput / ViGEm"]
  end
  subgraph Net["iroh connection (direct, relay fallback)"]
    DG["Datagrams: video+FEC, audio, abs mouse, rel deltas"]
    ST["Streams: control, keys/clicks, cursor shapes, clipboard, files"]
  end
  subgraph Client["Hyprland client"]
    DEC["Vulkan Video decode"] --> PRS["Vulkan present (tearing)"]
    WL["Wayland input: pointer, lock, relative, keyboard, DnD"]
    WCUR["wl_pointer.set_cursor (remote shape)"]
  end
  ENC --> DG --> DEC
  CUR --> ST --> WCUR
  WL --> DG
  WL --> ST
  ST --> INJ
  DG --> INJ
```

| Data | Channel | Why |
|---|---|---|
| Video slices + FEC parity | Datagram | A late frame is worthless, so never retransmit |
| Audio (Opus) | Datagram, with optional in-band redundancy | Same reason |
| Absolute mouse position | Datagram, newest wins | Only the latest position matters |
| Relative mouse deltas | Datagram, each packet also carries the last N deltas with a sequence number | Lost deltas would make aim drift. Redundancy avoids paying a retransmit round-trip |
| Keys, buttons, scroll | Reliable stream | Must arrive in order |
| Cursor shapes (cached by hash), mode changes, resize requests | Reliable stream | Rare, small |
| Clipboard and files | Separate reliable streams at **low priority** | Must never starve video |

**Congestion control:** quinn's default controller also governs datagrams. We plug in a custom real-time controller (delay-based, GCC/BBR-like) that feeds the encoder's bitrate target. Phase 0 verifies that iroh exposes this.

**Latency instrumentation (built in from day one):** the host timestamps capture, encode-start and encode-end. A ping exchange on the control stream syncs the two clocks. The client records receive, decode-done and present times. A stats overlay (hotkey) shows each stage's milliseconds plus loss, bitrate and RTT.

---

## 3. Phases

Sizes are rough relative effort (S/M/L/XL), not dates.

### Phase 0 — Foundations & risk spikes · **M**
Set up the repo and prove the riskiest pieces work before building on them.

- Cargo workspace, `rustfmt`/`clippy`, GitHub Actions (Windows, Linux, Android builds), MIT/Apache dual license, `CONTRIBUTING`, ADR template.
- Toolchains: native MSVC, **WSL2** for the Linux target (Wayland/Vulkan dev libraries), **Android NDK + cargo-ndk**, Gradle.
- **Spikes**, each a throwaway binary that records numbers in `docs/spikes/`:
  1. **DDA → AMF zero-copy** on the Ryzen iGPU: ms/frame at 1080p60 and 1440p60, HEVC vs AV1, with a game running at 100% GPU.
  2. **Virtual display**: install the MIT IddCx driver, add an arbitrary mode at runtime, measure how long a mode switch takes, make it the only display, then restore the physical monitors.
  3. **Hyprland input**: SCTK window with a remote-style custom cursor surface, auto `zwp_locked_pointer`, `zwp_relative_pointer` raw deltas, `wp_fractional_scale`, `wp_tearing_control`.
  4. **NVIDIA decode**: FFmpeg's Vulkan hwaccel (or ash + `VK_KHR_video_decode_h265/av1`) decoding into a VkImage we present without copies.
  5. **iroh**: datagram throughput and latency on LAN, through n0's relay, and with a custom congestion controller.

**Exit criteria:** every spike has a written result. Encode under 6 ms at 1080p60 on the iGPU. Mode switch under 1 s. Pointer lock + relative input works on Hyprland. If a spike fails, we revise the plan here (e.g. WGC instead of DDA, FFmpeg AMF instead of the raw SDK).

### Phase 1 — MVP stream: Windows → Hyprland, LAN · **L**
The first end-to-end pixels and input.

- Host runs as a **user-mode app** for now: DDA capture → shader-based BGRA→NV12 → AMF HEVC (low-latency usage, no B-frames, infinite GOP, IDR on request).
- `reach-proto` v0, plus `reach-net` packetizing over iroh datagrams with a fixed bitrate on LAN.
- Linux client: SCTK window, Vulkan Video decode, Vulkan present with tearing/mailbox, drops late frames.
- Input v0: absolute mouse, buttons, scroll, keyboard as USB HID scancodes (layout-independent, right for games) → `SendInput`.
- Stats overlay plus a glass-to-glass test (host shows a timestamp, client compares it).
- `reach-test` loopback harness (synthetic capture → real encoder → loopback → real decoder) in CI where possible.

**Exit criteria:** 1080p60 on LAN, stable frame pacing, **≤ 25 ms capture-to-present** median on the overlay, usable desktop control.

### Phase 2 — "Feels like an app" · **XL**
The core UX you asked for.

- **Virtual display management:** created when a session starts, made the only display, given a fixed identity per client so Windows remembers layout and scaling, torn down and physical monitors restored on disconnect, crash-safe restore.
- **Live resize:** the client sends physical size + scale → debounce (~150–250 ms after the drag stops) → the host adds the mode, switches, sets DPI scaling → the encoder re-inits. Until the new stream arrives, the client scales the last frame so the window never shows garbage.
- **Fullscreen freeze:** detect a fullscreen foreground app (`SHQueryUserNotificationState` plus a window-rect check) → freeze the host mode and scale the stream instead. Resize resumes on the desktop. "Resize host now" hotkey.
- **Cursor forwarding:** DDA pointer shape + visibility → hashed shape cache → client draws it with `wl_pointer.set_cursor`, so the cursor has zero latency. The host cursor is left out of the video.
- **Auto mouse mode:** host watches `CURSOR_SHOWING`, `GetClipCursor` and DDA visibility, and sends a mode message → client locks/unlocks the pointer and switches absolute/relative. In relative mode it sends raw deltas → `SendInput` relative. Escape hotkey and force-mode hotkeys. Handle host-side cursor warps.
- **Keyboard rules:** Super and Hyprland binds stay local. Forward-all toggle that turns on automatically while pointer-locked. Release all keys on focus loss (no stuck keys).
- **Audio:** WASAPI loopback → Opus 5 ms frames → datagrams → PipeWire with a small adaptive jitter buffer.
- Presentation modes: "lowest latency" (default) and "smooth".

**Exit criteria:** in a quarter-screen Hyprland tile, moving across the tile is seamless and feels like a native app. Resizing the tile reflows the Windows desktop at native resolution and scaling. An FPS game auto-locks the mouse with correct raw sensitivity. Alt-tabbing out of the game unlocks it.

### Phase 3 — Robustness, internet & daily-driver host · **XL**
Make it reliable everywhere, including off-LAN.

- **Loss resilience:** Reed-Solomon FEC (`reed-solomon-simd`) with adaptive parity, packet pacing, recovery through IDR requests (or LTR/intra-refresh if AMF supports them), and freezing instead of showing smeared frames.
- **Adaptive bitrate** driven by the custom congestion controller, with a resolution floor.
- **Internet:** iroh hole-punching + `deploy/relay` (self-hosted `iroh-relay`, TLS, systemd/Docker). Show the path in the overlay (direct or relay).
- **Pairing:** the host shows a PIN/QR, the client shows a confirmation, NodeIds go into the trusted store, and paired devices can be revoked.
- **Takeover:** a new session preempts the old one cleanly, and the display resizes to the new client.
- **SYSTEM service:** the service starts a session agent on the active console session. The agent follows **Winlogon/secure desktop** switches (login screen, lock screen, UAC) so capture and input keep working. Wake-on-LAN through a LAN peer.
- **Launcher (egui):** host list with online status, pair/unpair, per-host settings, opens the stream window.

**Exit criteria:** works through home NAT from a phone hotspot, survives 2% packet loss without visible corruption, works through UAC and the lock screen, survives host reboots.

### Phase 4 — Android client · **L**
- The Rust core (`reach-net/session/proto/files`) builds as a cdylib with **UniFFI** bindings to Kotlin.
- Compose UI: host list, pairing via **QR scan**, settings.
- `MediaCodec` decode to a `SurfaceView`: `KEY_LOW_LATENCY`, vendor low-latency keys, SPS rewrite for `max_dec_frame_buffering=1`, render-immediately path.
- Audio through AAudio (low-latency mode) + Opus.
- **Input:** trackpad mode (drag moves, tap clicks, two-finger tap right-clicks, two-finger drag scrolls, double-tap-hold drags, with inertia). Direct-touch toggle. **Pointer capture** when a physical mouse connects, with automatic abs/rel switching like Linux. Soft keyboard with a modifier/special-key bar. Hardware keyboards.
- Live resize follows split-screen, freeform and rotation, with matching density scaling.

**Exit criteria:** Snapdragon tablet at 60fps, decode under 8 ms, trackpad feels like Chrome Remote Desktop, a BT mouse in a game gets pointer capture.

### Phase 5 — File sharing · **L**
- `reach-files` engine: dedicated QUIC streams, parallel chunks, BLAKE3 hashing, resume, progress UI, lower priority than media.
- **Text and image clipboard sync** both ways (`wl_data_device` ↔ Windows clipboard ↔ Android ClipboardManager).
- **Drop onto the window** (Wayland DnD in) → host Inbox folder + `CF_HDROP` on the Windows clipboard.
- **Clipboard file sync:** copy files in Explorer → the client offers `text/uri-list` and fetches lazily on paste. The reverse direction uses Windows **delayed rendering** (`CFSTR_FILEDESCRIPTOR` / `CFSTR_FILECONTENTS`), so nothing transfers until you paste.
- **Android:** share-sheet target, "send file" picker (SAF), received files go to Downloads/Reach.
- **Drop onto a specific remote app:** after transfer the host runs a real OLE `DoDragDrop` at the cursor, driven by the forwarded pointer motion, so the drop lands wherever you release.
- **Drag out of the window:** when the pointer leaves the client with a button held, the host checks for an active OLE drag (with a transparent topmost drop-target window) → the client starts a Wayland `wl_data_source` drag → transfer on drop.

**Exit criteria:** a 1 GB file between LAN devices at ≥ 80% of link speed with no stream stutter. All five interactions work.

### Phase 6 — Gamepads & microphone · **M**
- Client gamepad capture: Linux evdev/SDL3 gamecontroller mapping, Android `InputDevice`. Sent on the input datagram/stream path. Rumble returns to the client.
- Windows: Xbox 360/One virtual pads through **ViGEmBus 1.22**, behind a trait so a maintained replacement can be swapped in. Linux hosts later use uinput.
- Mic: client capture → Opus → host virtual mic. Windows needs a virtual audio driver. Evaluate an open-source virtual audio driver before considering writing our own.

### Phase 7 — Windows client · **M**
Win32 window + D3D11 present (flip model, tearing allowed), D3D11VA decode, Raw Input for relative mode, `ClipCursor` for pointer lock, `SetCursor` with forwarded shapes, low-level keyboard hook for the forward-all toggle, OLE drag-and-drop in and out.

### Phase 8 — Linux host (Hyprland first) · **L**
- Virtual display: `hyprctl output create headless` plus monitor rules for **live resize**. This is easier than on Windows.
- Capture: `hyprland-toplevel-export`/`wlr-screencopy` or the PipeWire ScreenCast portal with **DMA-BUF zero copy**. Encode with NVENC (your NVIDIA box) or VAAPI.
- Input with `uinput` (works on any compositor). Cursor state from the compositor. Audio from a PipeWire monitor source.
- GNOME/KDE through portals (RemoteDesktop + ScreenCast) as a stretch goal.

### Phase 9 — Android host · **M–L**
- Capture: MediaProjection → MediaCodec low-latency encoder. Asks for user consent on every boot, an Android restriction.
- Input: by default through an **AccessibilityService** (`dispatchGesture`: taps, swipes, no real mouse). **Shizuku** is optional (ADB-level `injectInputEvent`, full mouse and keyboard, scrcpy-like).
- The virtual display is fixed to the device's screen. Live resize doesn't apply, so the client window scales or letterboxes.
- File sharing and clipboard work fully.

### Phase 10 — Polish & stretch · ongoing
120/144fps option, HDR (P010 + HDR metadata), multi-monitor hosts, per-app "seamless" windows (RemoteApp-style, built on WGC per-window capture), signed driver/installer packaging (MSI, AUR/CachyOS package, Play Store/F-Droid), auto-update.

---

## 4. Cross-cutting practices

- **Testing:** unit tests per crate. Loopback integration tests with synthetic media. Network impairment with `netem` in WSL2 and `clumsy` on Windows. A manual latency checklist per release.
- **Protocol:** versioned and capability-negotiated from v0 (codecs, features, input modes), so old and new clients interoperate.
- **Security:** QUIC TLS 1.3 everywhere, only paired NodeIds accepted, file and clipboard features can be switched off per peer, Inbox writes are sandboxed.
- **Docs:** an ADR for each major decision, starting with the 26 above.

## 5. Top risks & mitigations

| Risk | Mitigation |
|---|---|
| iGPU encoder starved while a game uses 100% of the GPU | Phase 0 measurement. Raise encoder/GPU scheduling priority, enable HAGS, cap the game's fps |
| Visible glitch on live resize | Debounce, keep showing the scaled last frame, freeze during fullscreen |
| Secure desktop / UAC handling | SYSTEM service + desktop-switching agent (Phase 3) |
| QUIC congestion control adding latency | Custom controller (Phase 0 spike) |
| Unsigned IddCx/ViGEm drivers | Test-signing during development. Use the upstream signed releases where possible |
| Anti-cheat rejecting injected input | Known limitation for every streaming tool. Document it |
| Android host input limits | Accessibility by default, Shizuku for full control |

## 6. Testing & Release Workflow (Click-to-Test + Log Export)

Because development takes place primarily on the Windows PC without constant physical access to the CachyOS/Hyprland machine, the workflow separates **Windows-Now** progress from **Linux Test Batches**:

1. **Windows (Local `dist\`):** Every Windows milestone builds a fresh double-clickable `dist\Reach.exe` (and updates `dist\Install-Or-Update-Driver.bat` only when ReachVDD changes). A lightweight local loopback viewer inside `Reach.exe` allows testing virtual-display live resize, fullscreen freeze, capture under game load, and latency overlays on the Windows PC alone.
2. **Linux & Android (GitHub Releases):** Pushing a release tag builds `Reach-x86_64.AppImage` (and later `Reach-arm64.apk`) via GitHub Actions so you can download, click to run, and batch-test whenever you are at those devices.
3. **Diagnostic Loop:** Every milestone adds GUI diagnostic buttons and writes structured findings plus panic/runtime logs into **Export Logs to Downloads** (`reach-diagnostic-*.txt`) so you can pass a single text file back into chat without running terminal commands.
