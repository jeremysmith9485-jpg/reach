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
}
