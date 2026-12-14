//! Neutral Xbox 360 / XUSB gamepad state, normalization helpers, and the swappable
//! [`VirtualGamepadBackend`] host abstraction.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Maximum simultaneous virtual gamepads per session (XInput supports 4 players).
pub const MAX_GAMEPADS: usize = 4;

/// Exact `XUSB_BUTTON` bitmask values shared across protocol, clients, and `ViGEmBus`.
pub mod buttons {
    pub const DPAD_UP: u16 = 0x0001;
    pub const DPAD_DOWN: u16 = 0x0002;
    pub const DPAD_LEFT: u16 = 0x0004;
    pub const DPAD_RIGHT: u16 = 0x0008;
    pub const START: u16 = 0x0010;
    pub const BACK: u16 = 0x0020;
    pub const LEFT_THUMB: u16 = 0x0040;
    pub const RIGHT_THUMB: u16 = 0x0080;
    pub const LEFT_SHOULDER: u16 = 0x0100;
    pub const RIGHT_SHOULDER: u16 = 0x0200;
    pub const GUIDE: u16 = 0x0400;
    pub const A: u16 = 0x1000;
    pub const B: u16 = 0x2000;
    pub const X: u16 = 0x4000;
    pub const Y: u16 = 0x8000;
}

/// Complete virtual Xbox 360 controller state report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GamepadReport {
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub thumb_lx: i16,
    pub thumb_ly: i16,
    pub thumb_rx: i16,
    pub thumb_ry: i16,
}

/// Dual-motor force-feedback rumble state returned by the host OS/game.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RumbleFeedback {
    pub pad_id: u8,
    pub large_motor: u8,
    pub small_motor: u8,
}

pub type RumbleCallback = Arc<dyn Fn(RumbleFeedback) + Send + Sync>;

/// Normalize an integer joystick axis (`[min, max]` with center deadzone `flat`) to XInput `i16`.
///
/// Set `invert = true` when the source axis is down-positive (Linux evdev / Android) so it maps to
/// XInput's up-positive convention (`+32767` = up).
pub fn normalize_axis_i16(raw: i32, min: i32, max: i32, flat: i32, invert: bool) -> i16 {
    if max <= min {
        return 0;
    }
    let clamped = raw.clamp(min, max) as f64;
    let center = (min as f64 + max as f64) * 0.5;
    let half_span = (max as f64 - min as f64) * 0.5;
    if half_span <= 0.0 {
        return 0;
    }
    let offset = clamped - center;
    if flat > 0 && offset.abs() <= flat as f64 {
        return 0;
    }
    let norm = if flat > 0 && (half_span - flat as f64) > 0.0 {
        let sign = offset.signum();
        let mag = (offset.abs() - flat as f64) / (half_span - flat as f64);
        sign * mag.clamp(0.0, 1.0)
    } else {
        (offset / half_span).clamp(-1.0, 1.0)
    };
    let scaled = if norm >= 0.0 {
        (norm * 32767.0).round()
    } else {
        (norm * 32768.0).round()
    };
    let out = scaled.clamp(-32768.0, 32767.0) as i32 as i16;
    if invert {
        out.saturating_neg()
    } else {
        out
    }
}

/// Normalize an integer trigger axis (`[min, max]`) to XInput `u8` (`0..=255`).
pub fn normalize_trigger_u8(raw: i32, min: i32, max: i32) -> u8 {
    if max <= min {
        return 0;
    }
    let clamped = raw.clamp(min, max) as f64;
    let norm = ((clamped - min as f64) / (max as f64 - min as f64)).clamp(0.0, 1.0);
    (norm * 255.0).round().clamp(0.0, 255.0) as u8
}

/// Normalize a normalized float stick axis (`-1.0..=1.0`) to XInput `i16`.
pub fn normalize_f32_stick(val: f32, invert: bool) -> i16 {
    let clamped = (if invert { -val } else { val }).clamp(-1.0, 1.0) as f64;
    let scaled = if clamped >= 0.0 {
        (clamped * 32767.0).round()
    } else {
        (clamped * 32768.0).round()
    };
    scaled.clamp(-32768.0, 32767.0) as i32 as i16
}

/// Normalize a float trigger (`0.0..=1.0`) to XInput `u8`.
pub fn normalize_f32_trigger(val: f32) -> u8 {
    ((val.clamp(0.0, 1.0) * 255.0).round()).clamp(0.0, 255.0) as u8
}

/// Wrap-aware newest-wins sequence filter for unreliable gamepad datagrams.
#[derive(Debug, Default, Clone)]
pub struct GamepadSeqFilter {
    last_seq: Option<u32>,
}

impl GamepadSeqFilter {
    pub fn accept(&mut self, seq: u32) -> bool {
        match self.last_seq {
            None => {
                self.last_seq = Some(seq);
                true
            }
            Some(prev) => {
                let delta = seq.wrapping_sub(prev) as i32;
                if delta > 0 {
                    self.last_seq = Some(seq);
                    true
                } else {
                    false
                }
            }
        }
    }

    pub fn reset(&mut self) {
        self.last_seq = None;
    }
}

/// Swappable virtual controller backend (implemented by `ViGEmBus` on Windows, or mock/null
/// backends in tests and systems without a virtual bus driver).
pub trait VirtualGamepadBackend: Send + Sync {
    fn backend_name(&self) -> &str;
    fn is_available(&self) -> bool;
    fn connect_pad(&self, pad_id: u8, name: &str, on_rumble: RumbleCallback) -> Result<(), String>;
    fn disconnect_pad(&self, pad_id: u8);
    fn submit_report(&self, pad_id: u8, report: GamepadReport) -> Result<(), String>;
    fn disconnect_all(&self);
}

/// Safe fallback backend used when `ViGEmBus` is not installed on the host.
#[derive(Debug, Clone)]
pub struct UnavailableGamepadBackend {
    reason: String,
}

impl UnavailableGamepadBackend {
    pub fn new(reason: impl Into<String>) -> Self {
        Self { reason: reason.into() }
    }
}

impl VirtualGamepadBackend for UnavailableGamepadBackend {
    fn backend_name(&self) -> &str {
        "Unavailable (Install ViGEmBus)"
    }

    fn is_available(&self) -> bool {
        false
    }

    fn connect_pad(&self, _pad_id: u8, _name: &str, _on_rumble: RumbleCallback) -> Result<(), String> {
        Err(self.reason.clone())
    }

    fn disconnect_pad(&self, _pad_id: u8) {}

    fn submit_report(&self, _pad_id: u8, _report: GamepadReport) -> Result<(), String> {
        Err(self.reason.clone())
    }

    fn disconnect_all(&self) {}
}

/// Deterministic in-memory virtual gamepad backend for unit tests and host QUIC diagnostics.
#[derive(Default)]
pub struct MockGamepadBackend {
    inner: Mutex<MockGamepadState>,
}

#[derive(Default)]
struct MockGamepadState {
    pads: HashMap<u8, MockPadEntry>,
}

struct MockPadEntry {
    name: String,
    reports: Vec<GamepadReport>,
    on_rumble: RumbleCallback,
}

impl MockGamepadBackend {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn connected_pad_names(&self) -> Vec<(u8, String)> {
        let g = self.inner.lock().unwrap();
        let mut out: Vec<_> = g.pads.iter().map(|(&id, p)| (id, p.name.clone())).collect();
        out.sort_by_key(|(id, _)| *id);
        out
    }

    pub fn reports_for(&self, pad_id: u8) -> Vec<GamepadReport> {
        let g = self.inner.lock().unwrap();
        g.pads.get(&pad_id).map(|p| p.reports.clone()).unwrap_or_default()
    }

    pub fn emit_rumble(&self, fb: RumbleFeedback) -> bool {
        let cb = {
            let g = self.inner.lock().unwrap();
            g.pads.get(&fb.pad_id).map(|p| Arc::clone(&p.on_rumble))
        };
        if let Some(cb) = cb {
            cb(fb);
            true
        } else {
            false
        }
    }
}

impl VirtualGamepadBackend for MockGamepadBackend {
    fn backend_name(&self) -> &str {
        "MockGamepadBackend"
    }

    fn is_available(&self) -> bool {
        true
    }

    fn connect_pad(&self, pad_id: u8, name: &str, on_rumble: RumbleCallback) -> Result<(), String> {
        if pad_id as usize >= MAX_GAMEPADS {
            return Err(format!("pad_id {pad_id} out of range (max {MAX_GAMEPADS})"));
        }
        let mut g = self.inner.lock().unwrap();
        g.pads.insert(
            pad_id,
            MockPadEntry {
                name: name.to_string(),
                reports: Vec::new(),
                on_rumble,
            },
        );
        Ok(())
    }

    fn disconnect_pad(&self, pad_id: u8) {
        let mut g = self.inner.lock().unwrap();
        g.pads.remove(&pad_id);
    }

    fn submit_report(&self, pad_id: u8, report: GamepadReport) -> Result<(), String> {
        let mut g = self.inner.lock().unwrap();
        let pad = g
            .pads
            .get_mut(&pad_id)
            .ok_or_else(|| format!("pad_id {pad_id} is not connected"))?;
        pad.reports.push(report);
        Ok(())
    }

    fn disconnect_all(&self) {
        let mut g = self.inner.lock().unwrap();
        g.pads.clear();
    }
}

#[derive(Default)]
struct PadSlot {
    connected: bool,
    seq_filter: GamepadSeqFilter,
    last_report: GamepadReport,
}

/// Manages up to [`MAX_GAMEPADS`] virtual controllers during a remote desktop session.
pub struct GamepadSessionRouter {
    backend: Arc<dyn VirtualGamepadBackend>,
    on_rumble: RumbleCallback,
    slots: [PadSlot; MAX_GAMEPADS],
}

impl GamepadSessionRouter {
    pub fn new(backend: Arc<dyn VirtualGamepadBackend>, on_rumble: RumbleCallback) -> Self {
        Self {
            backend,
            on_rumble,
            slots: std::array::from_fn(|_| PadSlot::default()),
        }
    }

    pub fn backend_name(&self) -> &str {
        self.backend.backend_name()
    }

    pub fn active_count(&self) -> u8 {
        self.slots.iter().filter(|s| s.connected).count() as u8
    }

    pub fn connect(&mut self, pad_id: u8, name: &str) -> Result<(), String> {
        let idx = pad_id as usize;
        if idx >= MAX_GAMEPADS {
            return Err(format!("pad_id {pad_id} exceeds MAX_GAMEPADS ({MAX_GAMEPADS})"));
        }
        if self.slots[idx].connected {
            self.backend.disconnect_pad(pad_id);
            self.slots[idx].connected = false;
        }
        self.slots[idx].seq_filter.reset();
        self.slots[idx].last_report = GamepadReport::default();
        self.backend
            .connect_pad(pad_id, name, Arc::clone(&self.on_rumble))?;
        self.slots[idx].connected = true;
        Ok(())
    }

    pub fn disconnect(&mut self, pad_id: u8) {
        let idx = pad_id as usize;
        if idx >= MAX_GAMEPADS {
            return;
        }
        if self.slots[idx].connected {
            self.backend.disconnect_pad(pad_id);
            self.slots[idx].connected = false;
        }
        self.slots[idx].seq_filter.reset();
        self.slots[idx].last_report = GamepadReport::default();
    }

    /// Apply an unreliable gamepad state datagram if `seq` is strictly newer than the last seen.
    ///
    /// Automatically plugs the virtual controller if a datagram arrives before `GamepadConnect`
    /// completes on the control stream.
    pub fn submit_datagram(&mut self, pad_id: u8, seq: u32, report: GamepadReport) -> bool {
        let idx = pad_id as usize;
        if idx >= MAX_GAMEPADS {
            return false;
        }
        if !self.slots[idx].connected {
            if !self.backend.is_available() {
                return false;
            }
            if self.connect(pad_id, "Remote Controller").is_err() {
                return false;
            }
        }
        if !self.slots[idx].seq_filter.accept(seq) {
            return false;
        }
        self.slots[idx].last_report = report;
        self.backend.submit_report(pad_id, report).is_ok()
    }

    /// Zero all buttons/sticks/triggers on active pads (used on client window focus loss).
    pub fn neutralize_all(&mut self) {
        let neutral = GamepadReport::default();
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if slot.connected && slot.last_report != neutral {
                slot.last_report = neutral;
                let _ = self.backend.submit_report(idx as u8, neutral);
            }
        }
    }

    pub fn disconnect_all(&mut self) {
        for slot in &mut self.slots {
            slot.connected = false;
            slot.seq_filter.reset();
            slot.last_report = GamepadReport::default();
        }
        self.backend.disconnect_all();
    }
}

impl Drop for GamepadSessionRouter {
    fn drop(&mut self) {
        self.disconnect_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_axes_and_triggers() {
        // Symmetrical Linux stick (-32768..32767) with Y inverted (down positive -> up positive)
        assert_eq!(normalize_axis_i16(0, -32768, 32767, 128, true), 0);
        assert_eq!(normalize_axis_i16(64, -32768, 32767, 128, true), 0);
        assert_eq!(normalize_axis_i16(-32768, -32768, 32767, 0, true), 32767);
        assert_eq!(normalize_axis_i16(32767, -32768, 32767, 0, true), -32767);

        // Unsigned HID range (0..255, center 127/128)
        assert_eq!(normalize_axis_i16(255, 0, 255, 0, false), 32767);
        assert_eq!(normalize_axis_i16(0, 0, 255, 0, false), -32768);

        // Trigger range (0..1023 -> 0..255)
        assert_eq!(normalize_trigger_u8(0, 0, 1023), 0);
        assert_eq!(normalize_trigger_u8(1023, 0, 1023), 255);
        assert_eq!(normalize_trigger_u8(512, 0, 1023), 128);

        // Android floats
        assert_eq!(normalize_f32_stick(-1.0, true), 32767);
        assert_eq!(normalize_f32_stick(1.0, true), i16::MIN);
        assert_eq!(normalize_f32_trigger(0.5), 128);
    }

    #[test]
    fn seq_filter_rejects_stale_and_handles_wrap() {
        let mut f = GamepadSeqFilter::default();
        assert!(f.accept(10));
        assert!(!f.accept(9));
        assert!(!f.accept(10));
        assert!(f.accept(11));

        let mut wrap = GamepadSeqFilter::default();
        assert!(wrap.accept(u32::MAX - 1));
        assert!(wrap.accept(u32::MAX));
        assert!(wrap.accept(0));
        assert!(wrap.accept(1));
        assert!(!wrap.accept(u32::MAX));
    }

    #[test]
    fn router_handles_connect_stale_drop_rumble_and_neutralize() {
        let mock = Arc::new(MockGamepadBackend::new());
        let rumbles = Arc::new(Mutex::new(Vec::<RumbleFeedback>::new()));
        let rumbles_c = Arc::clone(&rumbles);
        let mut router = GamepadSessionRouter::new(
            mock.clone(),
            Arc::new(move |fb| rumbles_c.lock().unwrap().push(fb)),
        );

        router.connect(0, "Test Pad").unwrap();
        assert_eq!(router.active_count(), 1);
        assert_eq!(mock.connected_pad_names(), vec![(0, "Test Pad".into())]);

        let r1 = GamepadReport {
            buttons: buttons::A | buttons::RIGHT_SHOULDER,
            left_trigger: 0,
            right_trigger: 200,
            thumb_lx: 12345,
            thumb_ly: -4321,
            thumb_rx: 0,
            thumb_ry: 0,
        };
        assert!(router.submit_datagram(0, 5, r1));
        // Older packet must be ignored
        assert!(!router.submit_datagram(0, 4, GamepadReport::default()));
        assert_eq!(mock.reports_for(0), vec![r1]);

        // Focus loss neutralizes without unplugging
        router.neutralize_all();
        assert_eq!(mock.reports_for(0).last(), Some(&GamepadReport::default()));
        assert_eq!(router.active_count(), 1);

        // Rumble forwards back to callback
        assert!(mock.emit_rumble(RumbleFeedback {
            pad_id: 0,
            large_motor: 180,
            small_motor: 60,
        }));
        assert_eq!(
            *rumbles.lock().unwrap(),
            vec![RumbleFeedback {
                pad_id: 0,
                large_motor: 180,
                small_motor: 60,
            }]
        );

        drop(router);
        assert!(mock.connected_pad_names().is_empty());
    }
}
