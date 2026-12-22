//! Reliable control messages, carried on QUIC streams as `u32` little-endian length prefix +
//! `postcard`-encoded body.

use serde::{Deserialize, Serialize};

/// Upper bound for a single control frame (cursor shapes are the largest: 256x256 RGBA).
pub const MAX_FRAME_LEN: usize = 512 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

/// What the client's window currently looks like, in *physical* pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayRequest {
    pub width: u32,
    pub height: u32,
    /// Client scale factor × 1000 (1500 = 150 %). Host sets its DPI scaling to match.
    pub scale_permille: u16,
    /// Desired refresh rate in millihertz (60000 = 60 Hz).
    pub refresh_mhz: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientCaps {
    /// Decodable codecs, in order of preference.
    pub codecs: Vec<Codec>,
    pub max_width: u32,
    pub max_height: u32,
    /// Client can draw forwarded cursor shapes locally.
    pub cursor_forwarding: bool,
    /// Client can lock the pointer and deliver raw relative motion.
    pub relative_mouse: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// How the client should deliver pointer input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseMode {
    /// Free cursor; client sends [`crate::datagram::MouseAbs`] and draws the forwarded shape.
    Absolute,
    /// Pointer locked; client sends raw [`crate::datagram::MouseRel`] deltas.
    Relative,
}

/// Client override of the host's automatic mouse mode detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseModePolicy {
    Auto,
    ForceAbsolute,
    ForceRelative,
}

/// Video transfer characteristic & color primaries signaled on the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ColorTransfer {
    #[default]
    SdrBt709,
    Hdr10PqBt2020,
}

/// SMPTE ST.2086 / CTA-861.3 static HDR10 mastering display + content light metadata.
///
/// Primaries use standard CTA-861.3 / SMPTE ST.2086 normalized units (`0.00002` per step;
/// e.g. BT.2020 Red `(0.708, 0.292)` -> `(35400, 14600)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HdrStaticMetadata {
    pub rx: u16,
    pub ry: u16,
    pub gx: u16,
    pub gy: u16,
    pub bx: u16,
    pub by: u16,
    pub wx: u16,
    pub wy: u16,
    /// Maximum mastering display luminance in nits (e.g. `1000`).
    pub max_luminance_nits: u32,
    /// Minimum mastering display luminance in 0.0001 nits (e.g. `50` = 0.005 nits).
    pub min_luminance_10000: u32,
    pub max_cll_nits: u16,
    pub max_fall_nits: u16,
}

impl HdrStaticMetadata {
    pub fn default_bt2020_1000nit() -> Self {
        Self {
            rx: 35400,
            ry: 14600,
            gx: 8500,
            gy: 39850,
            bx: 6550,
            by: 2300,
            wx: 15635,
            wy: 16450,
            max_luminance_nits: 1000,
            min_luminance_10000: 50,
            max_cll_nits: 1000,
            max_fall_nits: 400,
        }
    }
}

/// Metadata for a single file offered over a remote drag-and-drop session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DragFileMeta {
    pub id: u64,
    pub name: String,
    pub size: u64,
    pub modified_unix: u64,
}

/// Active display/monitor exposed by the host for multi-monitor switching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostMonitorInfo {
    pub id: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub left: i32,
    pub top: i32,
    pub is_primary: bool,
    pub is_virtual: bool,
}

/// Capturable top-level desktop application window for RemoteApp-style per-window streaming.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostWindowInfo {
    pub hwnd: u64,
    pub title: String,
    pub app_name: String,
    pub width: u32,
    pub height: u32,
}

/// Active capture source target on the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureTarget {
    Monitor(String),
    Window(u64),
}

/// Public metadata for a host-pinned app or game launcher entry (no local paths leaked).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedAppInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub category: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientMsg {
    Hello { version: u16, caps: ClientCaps, display: DisplayRequest },
    /// Window size/scale changed. Host debounces and may defer while a fullscreen app runs.
    Resize(DisplayRequest),
    /// Force a resize even if the host would otherwise defer it.
    ForceResize,
    /// Keyboard key; `usage` is a USB HID usage on the Keyboard/Keypad page (0x07).
    Key { usage: u16, down: bool },
    Button { button: MouseButton, down: bool },
    /// Scroll in 1/120ths of a detent (Windows WHEEL_DELTA units). Positive y = away from user.
    Scroll { dx: i32, dy: i32 },
    /// Text that has no key equivalent (IME / Android soft keyboard).
    Text(String),
    /// Release every key and button the host believes is held (focus lost).
    ReleaseAll,
    SetMouseModePolicy(MouseModePolicy),
    RequestKeyframe,
    Ping { client_ts_us: u64 },
    Goodbye,
    /// Request one-time pairing using the 6-digit PIN shown on the host (or scanned via QR).
    PairRequest { pin: String, device_name: String },
    /// Lightweight reachability check; never triggers session takeover.
    StatusProbe,
    /// Optional per-host client preferences (max bitrate cap + live resize toggle).
    SetStreamPrefs { max_bitrate_mbps: u32, live_resize: bool },
    /// Dragged local files entered the remote viewer surface -> start host OLE DoDragDrop.
    DragInEnter {
        offer_id: u64,
        files: Vec<DragFileMeta>,
        x_norm: u16,
        y_norm: u16,
    },
    /// Pointer moved during an active remote drag-in session.
    DragInMove { x_norm: u16, y_norm: u16 },
    /// Dragged files dropped onto the remote window at `(x_norm, y_norm)`.
    DragInDrop { x_norm: u16, y_norm: u16 },
    /// Dragged pointer left the remote window or cancelled.
    DragInLeave,
    /// Pointer left client window while left mouse button was held -> check host OLE drag-out.
    DragOutProbe { x_norm: u16, y_norm: u16 },
    /// Client finished or cancelled the dragged-out session.
    DragOutCancel,
    /// Client connected/detected a physical controller (`pad_id` in `0..4`).
    GamepadConnect { pad_id: u8, name: String },
    /// Client unplugged or released a physical controller (`pad_id` in `0..4`).
    GamepadDisconnect { pad_id: u8 },
    /// Enable or disable client microphone capture -> host virtual microphone.
    MicEnable { enabled: bool, sample_rate: u32, channels: u8 },
    /// Negotiate high-refresh target and 10-bit P010 HDR10 preference.
    SetVideoColorPrefs { target_refresh_mhz: u32, hdr_p010_supported: bool, hdr_enabled: bool },
    /// Ask host to refresh and send its available monitors and capturable app windows.
    ListCaptureSources,
    /// Switch active capture stream seamlessly to another monitor or individual app window.
    SelectCaptureTarget(CaptureTarget),
    /// Live-toggle whether the client draws forwarded cursor shapes (`true`) or the host composites the cursor into captured video (`false`).
    SetCursorForwarding(bool),
    /// Ask the host for its configured pinned apps / game launchers.
    ListPinnedApps,
    /// Ask the host to launch a pinned app or game launcher by its public `app_id`.
    LaunchApp { app_id: String },
    /// Live-switch the active video codec without reconnecting (`None` = Auto best mutually supported, `Some(c)` = prefer `c`).
    SetVideoCodec { codec: Option<Codec> },
    /// Launch a pinned app (or attach to its existing window) in a dedicated seamless 1:1 window.
    LaunchAppSeamless { app_id: String },
    /// Request a graceful OS restart of the host PC, keeping the client in a 90s reconnect loop.
    RestartHostPc,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostMsg {
    Welcome { version: u16, host_name: String },
    /// A (new) video stream starts; shards with this `stream_gen` follow.
    StreamStart { stream_gen: u8, codec: Codec, width: u32, height: u32, refresh_mhz: u32 },
    /// Define a cursor shape. Clients cache by `id` (content hash).
    CursorShape { id: u64, width: u16, height: u16, hotspot_x: u16, hotspot_y: u16, rgba: Vec<u8> },
    /// Show cursor `id`, or hide the cursor (`None`).
    CursorSet { id: Option<u64> },
    MouseMode(MouseMode),
    /// Host is deferring resizes (fullscreen app in foreground) – client should scale.
    ResizeFrozen(bool),
    Pong { client_ts_us: u64, host_ts_us: u64 },
    /// Another client took over this host.
    TakenOver,
    Error { message: String },
    /// Peer's EndpointId is not yet in the host's trusted store; client must pair first.
    AuthRequired { host_name: String, pairing_open: bool, message: String },
    /// Result of a `ClientMsg::PairRequest`.
    PairResult { accepted: bool, host_name: String, message: String },
    /// Reply to `ClientMsg::StatusProbe`.
    StatusReply { host_name: String, busy_with_peer: bool, paired: bool },
    /// Host detected focus entering or leaving an editable text field (triggers mobile soft keyboard).
    TextInputFocus { active: bool, seq: u32 },
    /// Host OLE catcher captured a drag-out of the remote desktop window -> start client wl_data_source.
    DragOutOffer {
        offer_id: u64,
        files: Vec<DragFileMeta>,
    },
    /// Host DoDragDrop target feedback (whether the target app under pointer accepts the drop).
    DragInState { accepted: bool },
    /// Host force-feedback rumble motors for virtual controller `pad_id`.
    GamepadRumble { pad_id: u8, large_motor: u8, small_motor: u8 },
    /// Host acknowledgement of virtual controller plug/unplug and backend name.
    GamepadStatus { pad_id: u8, connected: bool, backend: String },
    /// Host status of the virtual microphone output sink.
    MicStatus { active: bool, device_name: String, message: String },
    /// Color space / bit-depth metadata for the active stream generation.
    StreamColorInfo {
        stream_gen: u8,
        bit_depth: u8,
        transfer: ColorTransfer,
        hdr_metadata: Option<HdrStaticMetadata>,
    },
    /// Host monitor and capturable window inventory + currently active target.
    CaptureSources {
        monitors: Vec<HostMonitorInfo>,
        windows: Vec<HostWindowInfo>,
        active: CaptureTarget,
    },
    /// Host's LAN hardware MAC address(es) for Wake-on-LAN (e.g. `["AA:BB:CC:DD:EE:FF"]`).
    HostNetworkInfo { wol_macs: Vec<String> },
    /// Effective per-device permissions enforced by the host (sent on connect and on live updates).
    SessionPermissions {
        allow_input: bool,
        allow_files: bool,
        allow_clipboard: bool,
        allow_mic_gamepads: bool,
    },
    /// Host's public list of pinned apps and game launchers.
    PinnedApps { apps: Vec<PinnedAppInfo> },
    /// Outcome of a `ClientMsg::LaunchApp` request.
    AppLaunchResult {
        app_id: String,
        launched: bool,
        message: String,
    },
    /// Periodic (1 Hz) host capture/encode timing and bitrate telemetry for the client Stats HUD.
    HostPipelineStats {
        capture_p50_us: u32,
        encode_p50_us: u32,
        encode_p99_us: u32,
        target_kbps: u32,
        sent_kbps: u32,
    },
    /// Host accepted a graceful restart request — client should arm an extended auto-reconnect
    /// window (`reconnect_window_secs`, e.g. 90s) and treat the upcoming drop as recoverable.
    HostRebooting {
        reconnect_window_secs: u16,
        message: String,
    },
}

#[derive(Debug)]
pub enum FrameError {
    TooLarge(usize),
    Postcard(postcard::Error),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge(n) => write!(f, "control frame too large: {n} bytes"),
            Self::Postcard(e) => write!(f, "control frame codec error: {e}"),
        }
    }
}

impl std::error::Error for FrameError {}

impl From<postcard::Error> for FrameError {
    fn from(e: postcard::Error) -> Self {
        Self::Postcard(e)
    }
}

/// Serialize `msg` as a length-prefixed frame appended to `out`.
pub fn encode_frame<T: Serialize>(msg: &T, out: &mut Vec<u8>) -> Result<(), FrameError> {
    let body = postcard::to_allocvec(msg)?;
    if body.len() > MAX_FRAME_LEN {
        return Err(FrameError::TooLarge(body.len()));
    }
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    Ok(())
}

/// Incremental decoder for a byte stream of length-prefixed frames.
#[derive(Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Pop the next complete message, if any.
    pub fn next<T: for<'de> Deserialize<'de>>(&mut self) -> Result<Option<T>, FrameError> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_le_bytes(self.buf[..4].try_into().unwrap()) as usize;
        if len > MAX_FRAME_LEN {
            return Err(FrameError::TooLarge(len));
        }
        if self.buf.len() < 4 + len {
            return Ok(None);
        }
        let msg = postcard::from_bytes(&self.buf[4..4 + len])?;
        self.buf.drain(..4 + len);
        Ok(Some(msg))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_roundtrip_across_split_reads() {
        let msgs = vec![
            ClientMsg::Hello {
                version: crate::PROTOCOL_VERSION,
                caps: ClientCaps {
                    codecs: vec![Codec::Av1, Codec::Hevc],
                    max_width: 7680,
                    max_height: 4320,
                    cursor_forwarding: true,
                    relative_mouse: true,
                },
                display: DisplayRequest {
                    width: 1280,
                    height: 1400,
                    scale_permille: 1500,
                    refresh_mhz: 60_000,
                },
            },
            ClientMsg::Key { usage: 0x04, down: true },
            ClientMsg::Scroll { dx: 0, dy: -120 },
            ClientMsg::Text("héllo".into()),
        ];
        let mut wire = Vec::new();
        for m in &msgs {
            encode_frame(m, &mut wire).unwrap();
        }
        // Feed one byte at a time to exercise partial reads.
        let mut dec = FrameDecoder::new();
        let mut out = Vec::new();
        for b in wire {
            dec.push(&[b]);
            while let Some(m) = dec.next::<ClientMsg>().unwrap() {
                out.push(m);
            }
        }
        assert_eq!(out, msgs);
    }

    #[test]
    fn rejects_oversized_frame() {
        let mut dec = FrameDecoder::new();
        dec.push(&((MAX_FRAME_LEN as u32) + 1).to_le_bytes());
        assert!(matches!(dec.next::<HostMsg>(), Err(FrameError::TooLarge(_))));
    }

    #[test]
    fn pairing_messages_roundtrip() {
        let cmsg = ClientMsg::PairRequest {
            pin: "482917".into(),
            device_name: "cachyos-desktop".into(),
        };
        let mut wire = Vec::new();
        encode_frame(&cmsg, &mut wire).unwrap();
        let mut dec = FrameDecoder::new();
        dec.push(&wire);
        assert_eq!(dec.next::<ClientMsg>().unwrap(), Some(cmsg));

        let hmsgs = vec![
            HostMsg::AuthRequired {
                host_name: "DESKTOP-RYZEN".into(),
                pairing_open: true,
                message: "Enter 6-digit pairing PIN shown on host.".into(),
            },
            HostMsg::PairResult {
                accepted: true,
                host_name: "DESKTOP-RYZEN".into(),
                message: "Paired cleanly.".into(),
            },
        ];
        wire.clear();
        for m in &hmsgs {
            encode_frame(m, &mut wire).unwrap();
        }
        let mut hdec = FrameDecoder::new();
        hdec.push(&wire);
        let mut out = Vec::new();
        while let Some(m) = hdec.next::<HostMsg>().unwrap() {
            out.push(m);
        }
        assert_eq!(out, hmsgs);
    }

    #[test]
    fn launcher_probe_and_prefs_roundtrip() {
        let cmsgs = vec![
            ClientMsg::StatusProbe,
            ClientMsg::SetStreamPrefs { max_bitrate_mbps: 45, live_resize: false },
        ];
        let mut wire = Vec::new();
        for m in &cmsgs {
            encode_frame(m, &mut wire).unwrap();
        }
        let mut dec = FrameDecoder::new();
        dec.push(&wire);
        let mut cout = Vec::new();
        while let Some(m) = dec.next::<ClientMsg>().unwrap() {
            cout.push(m);
        }
        assert_eq!(cout, cmsgs);

        let reply = HostMsg::StatusReply {
            host_name: "JEREMY-MINI".into(),
            busy_with_peer: true,
            paired: true,
        };
        wire.clear();
        encode_frame(&reply, &mut wire).unwrap();
        let mut hdec = FrameDecoder::new();
        hdec.push(&wire);
        assert_eq!(hdec.next::<HostMsg>().unwrap(), Some(reply));

        let text_focus = HostMsg::TextInputFocus { active: true, seq: 3 };
        wire.clear();
        encode_frame(&text_focus, &mut wire).unwrap();
        hdec.push(&wire);
        assert_eq!(hdec.next::<HostMsg>().unwrap(), Some(text_focus));
    }

    #[test]
    fn drag_and_drop_messages_roundtrip() {
        let sample = vec![DragFileMeta {
            id: 1,
            name: "asset.png".into(),
            size: 12345,
            modified_unix: 1_700_000_000,
        }];
        let cmsgs = vec![
            ClientMsg::DragInEnter {
                offer_id: 9,
                files: sample.clone(),
                x_norm: 32768,
                y_norm: 16384,
            },
            ClientMsg::DragInMove { x_norm: 33000, y_norm: 16500 },
            ClientMsg::DragInDrop { x_norm: 33100, y_norm: 16600 },
            ClientMsg::DragInLeave,
            ClientMsg::DragOutProbe { x_norm: 65500, y_norm: 32000 },
            ClientMsg::DragOutCancel,
        ];
        let mut wire = Vec::new();
        for m in &cmsgs {
            encode_frame(m, &mut wire).unwrap();
        }
        let mut dec = FrameDecoder::new();
        dec.push(&wire);
        let mut cout = Vec::new();
        while let Some(m) = dec.next::<ClientMsg>().unwrap() {
            cout.push(m);
        }
        assert_eq!(cout, cmsgs);

        let hmsgs = vec![
            HostMsg::DragOutOffer { offer_id: 42, files: sample },
            HostMsg::DragInState { accepted: true },
        ];
        wire.clear();
        for m in &hmsgs {
            encode_frame(m, &mut wire).unwrap();
        }
        let mut hdec = FrameDecoder::new();
        hdec.push(&wire);
        let mut hout = Vec::new();
        while let Some(m) = hdec.next::<HostMsg>().unwrap() {
            hout.push(m);
        }
        assert_eq!(hout, hmsgs);
    }

    #[test]
    fn gamepad_control_messages_roundtrip() {
        let cmsgs = vec![
            ClientMsg::GamepadConnect { pad_id: 0, name: "Xbox Wireless Controller".into() },
            ClientMsg::GamepadDisconnect { pad_id: 0 },
        ];
        let mut wire = Vec::new();
        for m in &cmsgs {
            encode_frame(m, &mut wire).unwrap();
        }
        let mut dec = FrameDecoder::new();
        dec.push(&wire);
        let mut cout = Vec::new();
        while let Some(m) = dec.next::<ClientMsg>().unwrap() {
            cout.push(m);
        }
        assert_eq!(cout, cmsgs);

        let hmsgs = vec![
            HostMsg::GamepadStatus { pad_id: 0, connected: true, backend: "ViGEmBus".into() },
            HostMsg::GamepadRumble { pad_id: 0, large_motor: 210, small_motor: 95 },
        ];
        wire.clear();
        for m in &hmsgs {
            encode_frame(m, &mut wire).unwrap();
        }
        let mut hdec = FrameDecoder::new();
        hdec.push(&wire);
        let mut hout = Vec::new();
        while let Some(m) = hdec.next::<HostMsg>().unwrap() {
            hout.push(m);
        }
        assert_eq!(hout, hmsgs);
    }

    #[test]
    fn mic_control_messages_roundtrip() {
        let cmsg = ClientMsg::MicEnable {
            enabled: true,
            sample_rate: 48_000,
            channels: 1,
        };
        let mut wire = Vec::new();
        encode_frame(&cmsg, &mut wire).unwrap();
        let mut dec = FrameDecoder::new();
        dec.push(&wire);
        assert_eq!(dec.next::<ClientMsg>().unwrap(), Some(cmsg));

        let hmsg = HostMsg::MicStatus {
            active: true,
            device_name: "CABLE Input (VB-Audio Virtual Cable)".into(),
            message: "Virtual Mic active".into(),
        };
        wire.clear();
        encode_frame(&hmsg, &mut wire).unwrap();
        let mut hdec = FrameDecoder::new();
        hdec.push(&wire);
        assert_eq!(hdec.next::<HostMsg>().unwrap(), Some(hmsg));
    }

    #[test]
    fn hdr_color_and_high_refresh_messages_roundtrip() {
        let cmsg = ClientMsg::SetVideoColorPrefs {
            target_refresh_mhz: 144_000,
            hdr_p010_supported: true,
            hdr_enabled: true,
        };
        let mut wire = Vec::new();
        encode_frame(&cmsg, &mut wire).unwrap();
        let mut dec = FrameDecoder::new();
        dec.push(&wire);
        assert_eq!(dec.next::<ClientMsg>().unwrap(), Some(cmsg));

        let hmsg = HostMsg::StreamColorInfo {
            stream_gen: 3,
            bit_depth: 10,
            transfer: ColorTransfer::Hdr10PqBt2020,
            hdr_metadata: Some(HdrStaticMetadata::default_bt2020_1000nit()),
        };
        wire.clear();
        encode_frame(&hmsg, &mut wire).unwrap();
        let mut hdec = FrameDecoder::new();
        hdec.push(&wire);
        assert_eq!(hdec.next::<HostMsg>().unwrap(), Some(hmsg));
    }

    #[test]
    fn capture_sources_and_target_messages_roundtrip() {
        let cmsgs = vec![
            ClientMsg::ListCaptureSources,
            ClientMsg::SelectCaptureTarget(CaptureTarget::Monitor(r"\\.\DISPLAY2".into())),
            ClientMsg::SelectCaptureTarget(CaptureTarget::Window(0x1234_5678)),
        ];
        let mut wire = Vec::new();
        for m in &cmsgs {
            encode_frame(m, &mut wire).unwrap();
        }
        let mut dec = FrameDecoder::new();
        dec.push(&wire);
        let mut cout = Vec::new();
        while let Some(m) = dec.next::<ClientMsg>().unwrap() {
            cout.push(m);
        }
        assert_eq!(cout, cmsgs);

        let hmsg = HostMsg::CaptureSources {
            monitors: vec![HostMonitorInfo {
                id: r"\\.\DISPLAY1".into(),
                name: "Primary".into(),
                width: 3440,
                height: 1440,
                refresh_hz: 144,
                left: 0,
                top: 0,
                is_primary: true,
                is_virtual: false,
            }],
            windows: vec![HostWindowInfo {
                hwnd: 0xABCD_1234,
                title: "Steam".into(),
                app_name: "steam.exe".into(),
                width: 1600,
                height: 900,
            }],
            active: CaptureTarget::Window(0xABCD_1234),
        };
        wire.clear();
        encode_frame(&hmsg, &mut wire).unwrap();
        let mut hdec = FrameDecoder::new();
        hdec.push(&wire);
        assert_eq!(hdec.next::<HostMsg>().unwrap(), Some(hmsg));

        let net_msg = HostMsg::HostNetworkInfo {
            wol_macs: vec!["AA:BB:CC:DD:EE:FF".into()],
        };
        wire.clear();
        encode_frame(&net_msg, &mut wire).unwrap();
        let mut ndec = FrameDecoder::new();
        ndec.push(&wire);
        assert_eq!(ndec.next::<HostMsg>().unwrap(), Some(net_msg));
    }

    #[test]
    fn set_cursor_forwarding_roundtrip() {
        let msgs = vec![
            ClientMsg::SetCursorForwarding(true),
            ClientMsg::SetCursorForwarding(false),
        ];
        let mut wire = Vec::new();
        for m in &msgs {
            encode_frame(m, &mut wire).unwrap();
        }
        let mut dec = FrameDecoder::new();
        dec.push(&wire);
        let mut out = Vec::new();
        while let Some(m) = dec.next::<ClientMsg>().unwrap() {
            out.push(m);
        }
        assert_eq!(out, msgs);
    }

    #[test]
    fn session_permissions_roundtrip() {
        let msg = HostMsg::SessionPermissions {
            allow_input: false,
            allow_files: true,
            allow_clipboard: false,
            allow_mic_gamepads: false,
        };
        let mut wire = Vec::new();
        encode_frame(&msg, &mut wire).unwrap();
        let mut dec = FrameDecoder::new();
        dec.push(&wire);
        assert_eq!(dec.next::<HostMsg>().unwrap(), Some(msg));
    }

    #[test]
    fn pinned_apps_messages_roundtrip() {
        let cmsgs = vec![
            ClientMsg::ListPinnedApps,
            ClientMsg::LaunchApp {
                app_id: "steam-big-picture".into(),
            },
        ];
        let mut wire = Vec::new();
        for m in &cmsgs {
            encode_frame(m, &mut wire).unwrap();
        }
        let mut dec = FrameDecoder::new();
        dec.push(&wire);
        let mut cout = Vec::new();
        while let Some(m) = dec.next::<ClientMsg>().unwrap() {
            cout.push(m);
        }
        assert_eq!(cout, cmsgs);

        let hmsgs = vec![
            HostMsg::PinnedApps {
                apps: vec![PinnedAppInfo {
                    id: "steam-big-picture".into(),
                    name: "Steam Big Picture".into(),
                    category: "game".into(),
                }],
            },
            HostMsg::AppLaunchResult {
                app_id: "steam-big-picture".into(),
                launched: true,
                message: "Launched Steam Big Picture".into(),
            },
        ];
        wire.clear();
        for m in &hmsgs {
            encode_frame(m, &mut wire).unwrap();
        }
        let mut hdec = FrameDecoder::new();
        hdec.push(&wire);
        let mut hout = Vec::new();
        while let Some(m) = hdec.next::<HostMsg>().unwrap() {
            hout.push(m);
        }
        assert_eq!(hout, hmsgs);
    }

    #[test]
    fn live_codec_and_pipeline_stats_roundtrip() {
        let cmsgs = vec![
            ClientMsg::SetVideoCodec { codec: None },
            ClientMsg::SetVideoCodec { codec: Some(Codec::Av1) },
            ClientMsg::SetVideoCodec { codec: Some(Codec::Hevc) },
            ClientMsg::SetVideoCodec { codec: Some(Codec::H264) },
            ClientMsg::LaunchAppSeamless { app_id: "steam-big-picture".into() },
        ];
        let mut wire = Vec::new();
        for m in &cmsgs {
            encode_frame(m, &mut wire).unwrap();
        }
        let mut dec = FrameDecoder::new();
        dec.push(&wire);
        let mut cout = Vec::new();
        while let Some(m) = dec.next::<ClientMsg>().unwrap() {
            cout.push(m);
        }
        assert_eq!(cout, cmsgs);

        let hmsg = HostMsg::HostPipelineStats {
            capture_p50_us: 1200,
            encode_p50_us: 4500,
            encode_p99_us: 7800,
            target_kbps: 30_000,
            sent_kbps: 24_500,
        };
        wire.clear();
        encode_frame(&hmsg, &mut wire).unwrap();
        let mut hdec = FrameDecoder::new();
        hdec.push(&wire);
        assert_eq!(hdec.next::<HostMsg>().unwrap(), Some(hmsg));
    }

    #[test]
    fn host_reboot_messages_roundtrip() {
        let mut wire = Vec::new();
        encode_frame(&ClientMsg::RestartHostPc, &mut wire).unwrap();
        let mut cdec = FrameDecoder::new();
        cdec.push(&wire);
        assert_eq!(cdec.next::<ClientMsg>().unwrap(), Some(ClientMsg::RestartHostPc));

        let hmsg = HostMsg::HostRebooting {
            reconnect_window_secs: 90,
            message: "Restarting host PC — waiting up to 90s for login...".into(),
        };
        wire.clear();
        encode_frame(&hmsg, &mut wire).unwrap();
        let mut hdec = FrameDecoder::new();
        hdec.push(&wire);
        assert_eq!(hdec.next::<HostMsg>().unwrap(), Some(hmsg));
    }
}
