//! Pure-Rust Linux `/dev/uinput` keyboard, mouse (absolute + relative + hi-res wheel),
//! text typing, and Xbox 360 virtual gamepad injection, plus optional Hyprland `movecursor`.

#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::ffi::{c_ulong, c_void};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use reach_input::gamepad::{buttons, GamepadReport, RumbleCallback, VirtualGamepadBackend, MAX_GAMEPADS};
use reach_input::hid_to_evdev;
use reach_proto::control::MouseButton;
use reach_proto::datagram::{MouseAbs, MouseRel};

use super::hyprland::HyprlandIpc;

// Linux <linux/input-event-codes.h>
const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;

const SYN_REPORT: u16 = 0x00;

const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;
const REL_WHEEL_HI_RES: u16 = 0x0b;
const REL_HWHEEL_HI_RES: u16 = 0x0c;

const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_Z: u16 = 0x02;
const ABS_RX: u16 = 0x03;
const ABS_RY: u16 = 0x04;
const ABS_RZ: u16 = 0x05;
const ABS_HAT0X: u16 = 0x10;
const ABS_HAT0Y: u16 = 0x11;

const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_SIDE: u16 = 0x113;
const BTN_EXTRA: u16 = 0x114;

// Xbox 360 / xpad evdev button codes
const BTN_SOUTH: u16 = 0x130;
const BTN_EAST: u16 = 0x131;
const BTN_NORTH: u16 = 0x133;
const BTN_WEST: u16 = 0x134;
const BTN_TL: u16 = 0x136;
const BTN_TR: u16 = 0x137;
const BTN_SELECT: u16 = 0x13a;
const BTN_START: u16 = 0x13b;
const BTN_MODE: u16 = 0x13c;
const BTN_THUMBL: u16 = 0x13d;
const BTN_THUMBR: u16 = 0x13e;

const KEY_LEFTSHIFT: u16 = 42;
const KEY_SPACE: u16 = 57;
const KEY_ENTER: u16 = 28;
const KEY_TAB: u16 = 15;
const KEY_BACKSPACE: u16 = 14;

const INPUT_PROP_DIRECT: u16 = 0x01;
const BUS_VIRTUAL: u16 = 0x06;
const BUS_USB: u16 = 0x03;

// Linux <linux/uinput.h> ioctl request numbers
const UI_DEV_CREATE: c_ulong = 0x5501;
const UI_DEV_DESTROY: c_ulong = 0x5502;
const UI_DEV_SETUP: c_ulong = 0x405c_5503;
const UI_ABS_SETUP: c_ulong = 0x401c_5504;
const UI_SET_EVBIT: c_ulong = 0x4004_5564;
const UI_SET_KEYBIT: c_ulong = 0x4004_5565;
const UI_SET_RELBIT: c_ulong = 0x4004_5566;
const UI_SET_ABSBIT: c_ulong = 0x4004_5567;
const UI_SET_PROPBIT: c_ulong = 0x4004_556e;

#[repr(C)]
#[derive(Clone, Copy)]
struct InputEvent {
    tv_sec: i64,
    tv_usec: i64,
    type_: u16,
    code: u16,
    value: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UinputSetup {
    id: InputId,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct InputAbsinfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UinputAbsSetup {
    code: u16,
    _pad: u16,
    absinfo: InputAbsinfo,
}

struct UinputDevice {
    file: File,
    created: bool,
}

impl UinputDevice {
    fn open_raw() -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/uinput")
            .context("open /dev/uinput")?;
        Ok(Self {
            file,
            created: false,
        })
    }

    fn set_bit(&self, req: c_ulong, bit: u16) -> Result<()> {
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), req, bit as libc::c_int) };
        if rc < 0 {
            bail!(
                "uinput ioctl(0x{req:x}, {bit}) failed: {}",
                std::io::Error::last_os_error()
            );
        }
        Ok(())
    }

    fn set_abs_setup(&self, code: u16, min: i32, max: i32, fuzz: i32, flat: i32) -> Result<()> {
        self.set_bit(UI_SET_ABSBIT, code)?;
        let setup = UinputAbsSetup {
            code,
            _pad: 0,
            absinfo: InputAbsinfo {
                value: 0,
                minimum: min,
                maximum: max,
                fuzz,
                flat,
                resolution: 0,
            },
        };
        let rc = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                UI_ABS_SETUP,
                (&setup as *const UinputAbsSetup).cast::<c_void>(),
            )
        };
        if rc < 0 {
            bail!(
                "uinput UI_ABS_SETUP(code={code}) failed: {}",
                std::io::Error::last_os_error()
            );
        }
        Ok(())
    }

    fn finalize(&mut self, name: &str, bustype: u16, vendor: u16, product: u16, version: u16) -> Result<()> {
        let mut name_buf = [0u8; 80];
        let bytes = name.as_bytes();
        let n = bytes.len().min(79);
        name_buf[..n].copy_from_slice(&bytes[..n]);

        let setup = UinputSetup {
            id: InputId {
                bustype,
                vendor,
                product,
                version,
            },
            name: name_buf,
            ff_effects_max: 0,
        };
        let rc_setup = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                UI_DEV_SETUP,
                (&setup as *const UinputSetup).cast::<c_void>(),
            )
        };
        if rc_setup < 0 {
            bail!(
                "uinput UI_DEV_SETUP failed: {}",
                std::io::Error::last_os_error()
            );
        }

        let rc_create = unsafe { libc::ioctl(self.file.as_raw_fd(), UI_DEV_CREATE) };
        if rc_create < 0 {
            bail!(
                "uinput UI_DEV_CREATE failed: {}",
                std::io::Error::last_os_error()
            );
        }
        self.created = true;
        Ok(())
    }

    fn emit_batch(&mut self, events: &[(u16, u16, i32)]) {
        if !self.created || events.is_empty() {
            return;
        }
        let mut bytes = Vec::with_capacity((events.len() + 1) * std::mem::size_of::<InputEvent>());
        for &(type_, code, value) in events {
            let ev = InputEvent {
                tv_sec: 0,
                tv_usec: 0,
                type_,
                code,
                value,
            };
            let raw = unsafe {
                std::slice::from_raw_parts(
                    (&ev as *const InputEvent).cast::<u8>(),
                    std::mem::size_of::<InputEvent>(),
                )
            };
            bytes.extend_from_slice(raw);
        }
        let syn = InputEvent {
            tv_sec: 0,
            tv_usec: 0,
            type_: EV_SYN,
            code: SYN_REPORT,
            value: 0,
        };
        let syn_raw = unsafe {
            std::slice::from_raw_parts(
                (&syn as *const InputEvent).cast::<u8>(),
                std::mem::size_of::<InputEvent>(),
            )
        };
        bytes.extend_from_slice(syn_raw);
        let _ = self.file.write_all(&bytes);
    }
}

impl Drop for UinputDevice {
    fn drop(&mut self) {
        if self.created {
            unsafe {
                let _ = libc::ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY);
            }
            self.created = false;
        }
    }
}

fn create_kbd_rel_mouse_device() -> Result<UinputDevice> {
    let mut dev = UinputDevice::open_raw()?;
    dev.set_bit(UI_SET_EVBIT, EV_KEY)?;
    dev.set_bit(UI_SET_EVBIT, EV_REL)?;

    for code in 1..=248u16 {
        dev.set_bit(UI_SET_KEYBIT, code)?;
    }
    for btn in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA] {
        dev.set_bit(UI_SET_KEYBIT, btn)?;
    }
    for rel in [
        REL_X,
        REL_Y,
        REL_WHEEL,
        REL_HWHEEL,
        REL_WHEEL_HI_RES,
        REL_HWHEEL_HI_RES,
    ] {
        dev.set_bit(UI_SET_RELBIT, rel)?;
    }

    dev.finalize("Reach Virtual Keyboard & Mouse", BUS_VIRTUAL, 0x1d6b, 0x0001, 1)?;
    Ok(dev)
}

fn create_abs_pointer_device() -> Result<UinputDevice> {
    let mut dev = UinputDevice::open_raw()?;
    dev.set_bit(UI_SET_EVBIT, EV_KEY)?;
    dev.set_bit(UI_SET_EVBIT, EV_ABS)?;
    dev.set_bit(UI_SET_PROPBIT, INPUT_PROP_DIRECT)?;
    dev.set_bit(UI_SET_KEYBIT, BTN_LEFT)?;
    dev.set_abs_setup(ABS_X, 0, 65535, 0, 0)?;
    dev.set_abs_setup(ABS_Y, 0, 65535, 0, 0)?;
    dev.finalize("Reach Virtual Absolute Pointer", BUS_VIRTUAL, 0x1d6b, 0x0002, 1)?;
    Ok(dev)
}

/// Host keyboard + mouse + scroll + ASCII text injector backed by `/dev/uinput`
/// (with optional Hyprland `movecursor` for exact multi-monitor absolute targeting).
pub struct LinuxInputInjector {
    kbd_rel: Option<UinputDevice>,
    abs_ptr: Option<UinputDevice>,
    hypr_ipc: Option<HyprlandIpc>,
    held_keys: HashSet<u16>,
    held_buttons: HashSet<u16>,
    last_abs_seq: Option<u32>,
    last_rel_seq: Option<u32>,
    wheel_accum_x: i32,
    wheel_accum_y: i32,
}

impl LinuxInputInjector {
    pub fn open(hypr_ipc: Option<HyprlandIpc>) -> Self {
        let kbd_rel = match create_kbd_rel_mouse_device() {
            Ok(d) => Some(d),
            Err(e) => {
                tracing::warn!(
                    "Linux uinput keyboard/mouse unavailable ({e:#}); check /dev/uinput permissions"
                );
                None
            }
        };
        let abs_ptr = match create_abs_pointer_device() {
            Ok(d) => Some(d),
            Err(e) => {
                tracing::debug!("Linux uinput abs pointer unavailable ({e:#})");
                None
            }
        };
        Self {
            kbd_rel,
            abs_ptr,
            hypr_ipc,
            held_keys: HashSet::new(),
            held_buttons: HashSet::new(),
            last_abs_seq: None,
            last_rel_seq: None,
            wheel_accum_x: 0,
            wheel_accum_y: 0,
        }
    }

    pub fn is_uinput_active(&self) -> bool {
        self.kbd_rel.is_some()
    }

    pub fn backend_label(&self) -> &'static str {
        match (self.kbd_rel.is_some(), self.hypr_ipc.is_some()) {
            (true, true) => "uinput + Hyprland movecursor",
            (true, false) => "uinput (kbd/mouse)",
            (false, true) => "Hyprland movecursor only (/dev/uinput unavailable)",
            (false, false) => "Unavailable (/dev/uinput permission denied)",
        }
    }

    pub fn inject_abs(&mut self, msg: MouseAbs, mon_rect: Option<(i32, i32, u32, u32)>) {
        if let Some(prev) = self.last_abs_seq {
            if msg.seq == prev || msg.seq.wrapping_sub(prev) > u32::MAX / 2 {
                return;
            }
        }
        self.last_abs_seq = Some(msg.seq);

        if let (Some(ipc), Some((mx, my, mw, mh))) = (&self.hypr_ipc, mon_rect) {
            let px = mx + ((msg.x as f64 / 65535.0) * mw.saturating_sub(1) as f64).round() as i32;
            let py = my + ((msg.y as f64 / 65535.0) * mh.saturating_sub(1) as f64).round() as i32;
            if ipc.send_raw(&format!("dispatch movecursor {px} {py}")).is_ok() {
                return;
            }
        }

        if let Some(ptr) = &mut self.abs_ptr {
            ptr.emit_batch(&[
                (EV_ABS, ABS_X, msg.x as i32),
                (EV_ABS, ABS_Y, msg.y as i32),
            ]);
        }
    }

    pub fn inject_rel(&mut self, msg: &MouseRel) {
        let last = self.last_rel_seq.unwrap_or(msg.newest_seq.wrapping_sub(1));
        let mut events = Vec::new();
        for (dx, dy) in msg.unseen_since(last) {
            if dx != 0 {
                events.push((EV_REL, REL_X, dx as i32));
            }
            if dy != 0 {
                events.push((EV_REL, REL_Y, dy as i32));
            }
        }
        if msg.newest_seq.wrapping_sub(last) < u32::MAX / 2 {
            self.last_rel_seq = Some(msg.newest_seq);
        }
        if !events.is_empty() {
            if let Some(dev) = &mut self.kbd_rel {
                dev.emit_batch(&events);
            }
        }
    }

    pub fn inject_key(&mut self, hid_usage: u16, down: bool) {
        let Some(ev) = hid_to_evdev(hid_usage) else {
            return;
        };
        let code = ev as u16;
        if down {
            if !self.held_keys.insert(code) {
                return;
            }
        } else if !self.held_keys.remove(&code) {
            return;
        }
        if let Some(dev) = &mut self.kbd_rel {
            dev.emit_batch(&[(EV_KEY, code, if down { 1 } else { 0 })]);
        }
    }

    pub fn inject_button(&mut self, button: MouseButton, down: bool) {
        let code = match button {
            MouseButton::Left => BTN_LEFT,
            MouseButton::Right => BTN_RIGHT,
            MouseButton::Middle => BTN_MIDDLE,
            MouseButton::Back => BTN_SIDE,
            MouseButton::Forward => BTN_EXTRA,
        };
        if down {
            self.held_buttons.insert(code);
        } else {
            self.held_buttons.remove(&code);
        }
        if let Some(dev) = &mut self.kbd_rel {
            dev.emit_batch(&[(EV_KEY, code, if down { 1 } else { 0 })]);
        }
    }

    pub fn inject_scroll(&mut self, dx: i32, dy: i32) {
        let Some(dev) = &mut self.kbd_rel else {
            return;
        };
        let mut events = Vec::new();
        if dy != 0 {
            events.push((EV_REL, REL_WHEEL_HI_RES, dy));
            self.wheel_accum_y += dy;
            let detents = self.wheel_accum_y / 120;
            if detents != 0 {
                self.wheel_accum_y -= detents * 120;
                events.push((EV_REL, REL_WHEEL, detents));
            }
        }
        if dx != 0 {
            events.push((EV_REL, REL_HWHEEL_HI_RES, dx));
            self.wheel_accum_x += dx;
            let detents = self.wheel_accum_x / 120;
            if detents != 0 {
                self.wheel_accum_x -= detents * 120;
                events.push((EV_REL, REL_HWHEEL, detents));
            }
        }
        if !events.is_empty() {
            dev.emit_batch(&events);
        }
    }

    pub fn inject_text(&mut self, text: &str) {
        let Some(dev) = &mut self.kbd_rel else {
            return;
        };
        for ch in text.chars() {
            let Some((code, shift)) = char_to_evdev(ch) else {
                continue;
            };
            let mut events = Vec::with_capacity(4);
            if shift {
                events.push((EV_KEY, KEY_LEFTSHIFT, 1));
            }
            events.push((EV_KEY, code, 1));
            events.push((EV_KEY, code, 0));
            if shift {
                events.push((EV_KEY, KEY_LEFTSHIFT, 0));
            }
            dev.emit_batch(&events);
        }
    }

    pub fn release_all(&mut self) {
        let Some(dev) = &mut self.kbd_rel else {
            self.held_keys.clear();
            self.held_buttons.clear();
            return;
        };
        let mut events = Vec::new();
        for code in self.held_keys.drain() {
            events.push((EV_KEY, code, 0));
        }
        for btn in self.held_buttons.drain() {
            events.push((EV_KEY, btn, 0));
        }
        if !events.is_empty() {
            dev.emit_batch(&events);
        }
    }
}

/// Maps printable ASCII characters, space, tab, and newline to `(linux_evdev, needs_shift)` for US ANSI.
pub fn char_to_evdev(ch: char) -> Option<(u16, bool)> {
    let pair = match ch {
        'a'..='z' => {
            let codes: [u16; 26] = [
                30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22,
                47, 17, 45, 21, 44,
            ];
            (codes[(ch as usize) - ('a' as usize)], false)
        }
        'A'..='Z' => {
            let codes: [u16; 26] = [
                30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22,
                47, 17, 45, 21, 44,
            ];
            (codes[(ch as usize) - ('A' as usize)], true)
        }
        '1' => (2, false),
        '!' => (2, true),
        '2' => (3, false),
        '@' => (3, true),
        '3' => (4, false),
        '#' => (4, true),
        '4' => (5, false),
        '$' => (5, true),
        '5' => (6, false),
        '%' => (6, true),
        '6' => (7, false),
        '^' => (7, true),
        '7' => (8, false),
        '&' => (8, true),
        '8' => (9, false),
        '*' => (9, true),
        '9' => (10, false),
        '(' => (10, true),
        '0' => (11, false),
        ')' => (11, true),
        '-' => (12, false),
        '_' => (12, true),
        '=' => (13, false),
        '+' => (13, true),
        '[' => (26, false),
        '{' => (26, true),
        ']' => (27, false),
        '}' => (27, true),
        '\\' => (43, false),
        '|' => (43, true),
        ';' => (39, false),
        ':' => (39, true),
        '\'' => (40, false),
        '"' => (40, true),
        '`' => (41, false),
        '~' => (41, true),
        ',' => (51, false),
        '<' => (51, true),
        '.' => (52, false),
        '>' => (52, true),
        '/' => (53, false),
        '?' => (53, true),
        ' ' => (KEY_SPACE, false),
        '\t' => (KEY_TAB, false),
        '\n' | '\r' => (KEY_ENTER, false),
        '\x08' => (KEY_BACKSPACE, false),
        _ => return None,
    };
    Some(pair)
}

// ---------------------------------------------------------------------------
// Virtual Xbox 360 gamepad backend via /dev/uinput
// ---------------------------------------------------------------------------

struct UinputPadSlot {
    dev: UinputDevice,
    last: GamepadReport,
}

#[derive(Default)]
pub struct UinputGamepadBackend {
    pads: Mutex<HashMap<u8, UinputPadSlot>>,
}

impl UinputGamepadBackend {
    fn open_pad(pad_id: u8, name: &str) -> Result<UinputDevice> {
        let mut dev = UinputDevice::open_raw()?;
        dev.set_bit(UI_SET_EVBIT, EV_KEY)?;
        dev.set_bit(UI_SET_EVBIT, EV_ABS)?;

        for btn in [
            BTN_SOUTH, BTN_EAST, BTN_NORTH, BTN_WEST, BTN_TL, BTN_TR, BTN_SELECT, BTN_START,
            BTN_MODE, BTN_THUMBL, BTN_THUMBR,
        ] {
            dev.set_bit(UI_SET_KEYBIT, btn)?;
        }

        for axis in [ABS_X, ABS_Y, ABS_RX, ABS_RY] {
            dev.set_abs_setup(axis, -32768, 32767, 16, 128)?;
        }
        for trig in [ABS_Z, ABS_RZ] {
            dev.set_abs_setup(trig, 0, 255, 0, 0)?;
        }
        for hat in [ABS_HAT0X, ABS_HAT0Y] {
            dev.set_abs_setup(hat, -1, 1, 0, 0)?;
        }

        let label = format!("Reach Xbox 360 Pad #{} ({name})", pad_id + 1);
        dev.finalize(&label, BUS_USB, 0x045e, 0x028e, 0x0114)?;
        Ok(dev)
    }
}

impl VirtualGamepadBackend for UinputGamepadBackend {
    fn backend_name(&self) -> &str {
        "Linux /dev/uinput (Xbox 360)"
    }

    fn is_available(&self) -> bool {
        can_open_uinput_rw()
    }

    fn connect_pad(&self, pad_id: u8, name: &str, _on_rumble: RumbleCallback) -> Result<(), String> {
        if pad_id as usize >= MAX_GAMEPADS {
            return Err(format!("pad_id {pad_id} out of range (max {MAX_GAMEPADS})"));
        }
        let dev = Self::open_pad(pad_id, name).map_err(|e| format!("{e:#}"))?;
        let mut g = self.pads.lock().unwrap();
        g.insert(
            pad_id,
            UinputPadSlot {
                dev,
                last: GamepadReport::default(),
            },
        );
        Ok(())
    }

    fn disconnect_pad(&self, pad_id: u8) {
        self.pads.lock().unwrap().remove(&pad_id);
    }

    fn submit_report(&self, pad_id: u8, report: GamepadReport) -> Result<(), String> {
        let mut g = self.pads.lock().unwrap();
        let slot = g
            .get_mut(&pad_id)
            .ok_or_else(|| format!("uinput gamepad #{pad_id} not connected"))?;

        let prev = slot.last;
        let mut events = Vec::with_capacity(20);

        let btn_map = [
            (buttons::A, BTN_SOUTH),
            (buttons::B, BTN_EAST),
            (buttons::X, BTN_NORTH),
            (buttons::Y, BTN_WEST),
            (buttons::LEFT_SHOULDER, BTN_TL),
            (buttons::RIGHT_SHOULDER, BTN_TR),
            (buttons::BACK, BTN_SELECT),
            (buttons::START, BTN_START),
            (buttons::GUIDE, BTN_MODE),
            (buttons::LEFT_THUMB, BTN_THUMBL),
            (buttons::RIGHT_THUMB, BTN_THUMBR),
        ];
        for (mask, ev_code) in btn_map {
            let now_down = (report.buttons & mask) != 0;
            let was_down = (prev.buttons & mask) != 0;
            if now_down != was_down {
                events.push((EV_KEY, ev_code, if now_down { 1 } else { 0 }));
            }
        }

        let hat_x = ((report.buttons & buttons::DPAD_RIGHT) != 0) as i32
            - ((report.buttons & buttons::DPAD_LEFT) != 0) as i32;
        let hat_y = ((report.buttons & buttons::DPAD_DOWN) != 0) as i32
            - ((report.buttons & buttons::DPAD_UP) != 0) as i32;
        events.push((EV_ABS, ABS_HAT0X, hat_x));
        events.push((EV_ABS, ABS_HAT0Y, hat_y));

        events.push((EV_ABS, ABS_X, report.thumb_lx as i32));
        // XInput Y axes are up-positive, while Linux evdev ABS_Y/ABS_RY are down-positive.
        events.push((EV_ABS, ABS_Y, report.thumb_ly.saturating_neg() as i32));
        events.push((EV_ABS, ABS_RX, report.thumb_rx as i32));
        events.push((EV_ABS, ABS_RY, report.thumb_ry.saturating_neg() as i32));
        events.push((EV_ABS, ABS_Z, report.left_trigger as i32));
        events.push((EV_ABS, ABS_RZ, report.right_trigger as i32));

        slot.dev.emit_batch(&events);
        slot.last = report;
        Ok(())
    }

    fn disconnect_all(&self) {
        self.pads.lock().unwrap().clear();
    }
}

pub fn create_linux_gamepad_backend() -> std::sync::Arc<dyn VirtualGamepadBackend> {
    if can_open_uinput_rw() {
        std::sync::Arc::new(UinputGamepadBackend::default())
    } else {
        std::sync::Arc::new(reach_input::gamepad::UnavailableGamepadBackend::new(
            "/dev/uinput unavailable (add user to 'input' group + udev rule)",
        ))
    }
}

fn can_open_uinput_rw() -> bool {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/uinput")
        .is_ok()
}

// ---------------------------------------------------------------------------
// Safe diagnostics probe (does NOT allocate virtual kernel devices)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct UinputProbe {
    pub device_exists: bool,
    pub writable: bool,
    pub hypr_movecursor: bool,
    pub summary: String,
}

pub fn probe_uinput() -> UinputProbe {
    let device_exists = Path::new("/dev/uinput").exists();
    let writable = if device_exists {
        can_open_uinput_rw()
    } else {
        false
    };
    let hypr_movecursor = HyprlandIpc::discover().is_ok();

    let summary = if writable {
        format!(
            "Linux Input (/dev/uinput): OK (read+write accessible, virtual keyboard/mouse + Xbox 360 pads ready | hypr_movecursor={hypr_movecursor})"
        )
    } else if device_exists {
        format!(
            "Linux Input (/dev/uinput): Permission denied (exists, needs udev rule KERNEL==\"uinput\", GROUP=\"input\", MODE=\"0660\" | hypr_movecursor={hypr_movecursor})"
        )
    } else {
        "Linux Input (/dev/uinput): /dev/uinput not present (run `sudo modprobe uinput` or headless container)".into()
    };

    UinputProbe {
        device_exists,
        writable,
        hypr_movecursor,
        summary,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uinput_abi_struct_sizes_match_linux_kernel() {
        assert_eq!(std::mem::size_of::<InputEvent>(), 24);
        assert_eq!(std::mem::size_of::<InputId>(), 8);
        assert_eq!(std::mem::size_of::<UinputSetup>(), 92);
        assert_eq!(std::mem::size_of::<InputAbsinfo>(), 24);
        assert_eq!(std::mem::size_of::<UinputAbsSetup>(), 28);
    }

    #[test]
    fn ascii_text_mapping_covers_common_chars() {
        assert_eq!(char_to_evdev('a'), Some((30, false)));
        assert_eq!(char_to_evdev('A'), Some((30, true)));
        assert_eq!(char_to_evdev(' '), Some((KEY_SPACE, false)));
        assert_eq!(char_to_evdev('\n'), Some((KEY_ENTER, false)));
        assert_eq!(char_to_evdev('@'), Some((3, true)));
        assert_eq!(char_to_evdev('\u{2603}'), None);
    }

    #[test]
    fn probe_uinput_never_panics_headless() {
        let p = probe_uinput();
        assert!(!p.summary.is_empty());
    }
}
