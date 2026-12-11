# Phase 0 spike results

Host machine: **Ryzen 5 7640HS, Radeon 760M iGPU (RDNA3, VCN 4)**, driver 32.0.32029.2010,
Windows 11, native display 3440x1440 @ 60 Hz (150 % scaling).

## Spike 1 – Capture → AMF encode (`spikes/capture-encode`)

Pipeline: D3D11 texture → AMF VideoConverter (BGRA→NV12, BT.709) → AMF HEVC/AV1 encoder in
`ULTRA_LOW_LATENCY` usage, CBR, VBV ≈ 1 frame, infinite GOP, 1 reference frame, input queue 1,
blocking `QueryOutput` (50 ms timeout). Timing = wall clock from texture ready to bitstream in hand.

Synthetic source (scrolling high-entropy pattern uploaded each frame), 30 Mbps, 60 fps, steady state:

| Resolution | Codec | Input | Convert p50 | Encode p50 | **Total p50** | Total p99 |
|---|---|---|---|---|---|---|
| 1920x1080 | HEVC | NV12 via converter | 1.07 ms | 2.81 ms | **3.9 ms** | 4.3 ms |
| 1920x1080 | AV1 | NV12 via converter | 1.09 ms | 2.69 ms | **3.8 ms** | 4.3 ms |
| 1718x1398 (odd tile) | HEVC | NV12 | 1.20 ms | 3.20 ms | **4.4 ms** | 5.0 ms |
| 1718x1398 (odd tile) | AV1 | NV12 | 1.19 ms | 2.96 ms | **4.2 ms** | 4.5 ms |
| 2560x1600 (tablet) | AV1 | NV12 | 1.90 ms | 4.74 ms | **6.7 ms** | 7.8 ms |
| 3440x1440 | HEVC | NV12 | 3.0 ms | 6.2 ms | 9.3 ms | 11.0 ms |
| 3440x1440 | HEVC | **BGRA direct** | – | 7.9 ms | **8.0 ms** | 8.3 ms |
| 3440x1440 | AV1 | **BGRA direct** | – | 7.3 ms | **7.3 ms** | 8.4 ms |

Findings:

- ✅ **Exit criterion met** (< 6 ms at 1080p60): ~3.9 ms. Even 5 MP ultrawide fits easily in a 16.7 ms frame.
- ✅ **AV1 encode works on the 760M** and is as fast as HEVC → AV1 can be the default when the client decodes it.
- ✅ **Arbitrary (non-16-aligned) sizes work** for both codecs (AV1 needs `Av1AlignmentMode = NO_RESTRICTIONS`),
  so live resize to any tile size is viable.
- ⚠️ **Odd dimensions are rejected** (`AMF_INVALID_RESOLUTION`) → virtual display sizes must be rounded to even.
- ⚠️ The AMF converter's cost scales with pixels; at high resolutions feeding **BGRA directly** to the
  encoder is faster. Phase 1 should default to BGRA-direct and keep the converter for colour-control cases.
- ⚠️ First second shows warm-up outliers (p99 up to ~26 ms) – pre-warm the encoder at session start.
- Keyframe flagging works: `HevcOutputDataType`/`Av1OutputFrameType` = 0 on the forced first IDR, 2 (P) after.
- 🔲 **Still to run by the user**: real desktop capture (DDA) and **encode while a game loads the GPU to 100 %**.
  DDA cannot run from the agent's sandboxed shell (`E_ACCESSDENIED` – no access to the interactive desktop).

## Spike 5 – iroh transport (`spikes/iroh`)

Synthetic 60 fps video-shaped stream (30 Mbps, 10 % FEC parity) packetized with `reach-net`.

| Path | Max datagram | Throughput | Frame delivery (one-way est.) | Loss |
|---|---|---|---|---|
| Loopback, direct UDP | 1288 B | 34 Mbps on wire, 60 fps | **p50 0.65 ms, p99 ~1 ms** | 0 / 720 frames |
| n0 public relay (forced) | 1162 B | **throttled to ~1.3 Mbps** | latency grew without bound (>5 s) | – |

Findings:

- ✅ iroh 1.7 datagrams + Reach FEC sustain 60 fps with sub-millisecond overhead on a direct path.
- ✅ `QuicTransportConfig::congestion_controller_factory` is exposed – a custom real-time controller is possible.
  Built-ins are only NewReno and Cubic (no BBR).
- ⚠️ **Public n0 relays rate-limit** heavily – usable for signalling/hole-punching only. A **self-hosted relay**
  (raised `Limits::client_rx`) is required for relayed video, as planned.
- ⚠️ **Bufferbloat**: when the path is slower than the encoder, datagrams queue (16 MB send buffer) and latency
  explodes instead of frames being dropped. Phase 1/3 must: keep the datagram send buffer to ~2 frames, watch
  `datagram_send_buffer_space()` and drop/skip frames, and drive encoder bitrate from a delay-based controller.
- ⚠️ `max_datagram_size` differs per path (1288 direct vs 1162 relay) and can change mid-session when iroh
  switches paths → the packetizer must re-read it per frame.
- ℹ️ Home WAN address is 98.97.x.x (Starlink range, likely CGNAT) → hole-punching may fail for remote access;
  self-hosted relay is a must, not a nice-to-have.
- 🔲 Still to run: LAN test against a second machine (CachyOS box) and over the internet.

## Spike 2 – Virtual display driver

🔲 Not started (needs driver install – requires admin and touches display config).

## Spikes 3 & 4 – Hyprland input / NVIDIA Vulkan decode

🔲 Not started (needs the CachyOS machine; WSL2 is not installed yet).
