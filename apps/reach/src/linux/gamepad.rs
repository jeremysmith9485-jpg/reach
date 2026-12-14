//! Pure-Rust Linux `/dev/input/event*` gamepad capture, hotplug scanner, and `FF_RUMBLE`
//! force-feedback playback (zero C library linkage to preserve the AppImage `ldd` invariant).

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::fs;
use std::mem::{size_of, zeroed};
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use bytes::Bytes;
use reach_input::gamepad::{
    buttons, normalize_axis_i16, normalize_trigger_u8, GamepadReport, MAX_GAMEPADS,
};
use reach_proto::control::ClientMsg;
use reach_proto::datagram::GamepadStateDatagram;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;
const EV_FF: u16 = 0x15;

const SYN_REPORT: u16 = 0x00;

const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_Z: u16 = 0x02;
const ABS_RX: u16 = 0x03;
const ABS_RY: u16 = 0x04;
const ABS_RZ: u16 = 0x05;
const ABS_GAS: u16 = 0x09;
const ABS_BRAKE: u16 = 0x0a;
const ABS_HAT0X: u16 = 0x10;
const ABS_HAT0Y: u16 = 0x11;
const ABS_MAX: usize = 0x3f;

const BTN_LEFT: u16 = 0x110;
const BTN_SOUTH: u16 = 0x130;
const BTN_EAST: u16 = 0x131;
const BTN_NORTH: u16 = 0x133;
const BTN_WEST: u16 = 0x134;
const BTN_TL: u16 = 0x136;
const BTN_TR: u16 = 0x137;
const BTN_TL2: u16 = 0x138;
const BTN_TR2: u16 = 0x139;
const BTN_SELECT: u16 = 0x13a;
const BTN_START: u16 = 0x13b;
const BTN_MODE: u16 = 0x13c;
const BTN_THUMBL: u16 = 0x13d;
const BTN_THUMBR: u16 = 0x13e;
const BTN_DPAD_UP: u16 = 0x220;
const BTN_DPAD_DOWN: u16 = 0x221;
const BTN_DPAD_LEFT: u16 = 0x222;
const BTN_DPAD_RIGHT: u16 = 0x223;
const KEY_MAX: usize = 0x2ff;

const FF_RUMBLE: u16 = 0x50;
const FF_MAX: usize = 0x7f;

const VENDOR_SONY: u16 = 0x054C;
const VENDOR_NINTENDO: u16 = 0x057E;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputEvent {
    tv_sec: libc::time_t,
    tv_usec: libc::suseconds_t,
    type_: u16,
    code: u16,
    value: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputAbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FfTrigger {
    button: u16,
    interval: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FfReplay {
    length: u16,
    delay: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FfRumbleEffect {
    strong_magnitude: u16,
    weak_magnitude: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
union FfEffectUnion {
    rumble: FfRumbleEffect,
    raw: [u64; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FfEffect {
    type_: u16,
    id: i16,
    direction: u16,
    trigger: FfTrigger,
    replay: FfReplay,
    u: FfEffectUnion,
}

const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> u32 {
    (dir << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | (nr as u32)
}

fn eviocgid() -> libc::Ioctl {
    ioc(IOC_READ, b'E', 0x02, size_of::<InputId>()) as libc::Ioctl
}

fn eviocgname(len: usize) -> libc::Ioctl {
    ioc(IOC_READ, b'E', 0x06, len) as libc::Ioctl
}

fn eviocgbit(ev: u8, len: usize) -> libc::Ioctl {
    ioc(IOC_READ, b'E', 0x20 + ev, len) as libc::Ioctl
}

fn eviocgabs(abs: u16) -> libc::Ioctl {
    ioc(IOC_READ, b'E', 0x40 + (abs as u8), size_of::<InputAbsInfo>()) as libc::Ioctl
}

fn eviocsff() -> libc::Ioctl {
    ioc(IOC_WRITE, b'E', 0x80, size_of::<FfEffect>()) as libc::Ioctl
}

fn test_bit(bits: &[u8], bit: usize) -> bool {
    let byte = bit / 8;
    let mask = 1u8 << (bit % 8);
    bits.get(byte).is_some_and(|b| (b & mask) != 0)
}

struct DiscoveredPad {
    fd: RawFd,
    node: String,
    name: String,
    vendor: u16,
    product: u16,
    writable: bool,
    ff_rumble: bool,
    abs_info: HashMap<u16, InputAbsInfo>,
}

fn open_evdev_gamepad(node: &str) -> Option<DiscoveredPad> {
    let cpath = CString::new(node).ok()?;
    let (fd, writable) = unsafe {
        let f = libc::open(cpath.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC);
        if f >= 0 {
            (f, true)
        } else {
            let ro = libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC);
            (ro, false)
        }
    };
    if fd < 0 {
        return None;
    }

    let mut ev_bits = [0u8; 8];
    let mut key_bits = [0u8; (KEY_MAX / 8) + 1];
    let mut abs_bits = [0u8; (ABS_MAX / 8) + 1];

    let ok = unsafe {
        libc::ioctl(fd, eviocgbit(0, ev_bits.len()), ev_bits.as_mut_ptr()) >= 0
            && test_bit(&ev_bits, EV_KEY as usize)
            && test_bit(&ev_bits, EV_ABS as usize)
            && libc::ioctl(fd, eviocgbit(EV_KEY as u8, key_bits.len()), key_bits.as_mut_ptr()) >= 0
            && libc::ioctl(fd, eviocgbit(EV_ABS as u8, abs_bits.len()), abs_bits.as_mut_ptr()) >= 0
    };
    if !ok {
        unsafe { libc::close(fd) };
        return None;
    }

    let has_gamepad_btns = test_bit(&key_bits, BTN_SOUTH as usize)
        && (test_bit(&key_bits, BTN_EAST as usize) || test_bit(&key_bits, BTN_START as usize));
    let has_sticks = test_bit(&abs_bits, ABS_X as usize) && test_bit(&abs_bits, ABS_Y as usize);
    let looks_like_mouse_only = test_bit(&key_bits, BTN_LEFT as usize) && !has_gamepad_btns;
    if !has_gamepad_btns || !has_sticks || looks_like_mouse_only {
        unsafe { libc::close(fd) };
        return None;
    }

    let mut id = InputId::default();
    unsafe {
        let _ = libc::ioctl(fd, eviocgid(), &mut id);
    }
    let mut name_buf = [0u8; 128];
    let name = unsafe {
        if libc::ioctl(fd, eviocgname(name_buf.len()), name_buf.as_mut_ptr()) >= 0 {
            name_buf[127] = 0;
            CStr::from_ptr(name_buf.as_ptr().cast())
                .to_string_lossy()
                .trim()
                .to_string()
        } else {
            "Linux Controller".to_string()
        }
    };

    let mut ff_bits = [0u8; (FF_MAX / 8) + 1];
    let ff_rumble = test_bit(&ev_bits, EV_FF as usize)
        && unsafe {
            libc::ioctl(fd, eviocgbit(EV_FF as u8, ff_bits.len()), ff_bits.as_mut_ptr()) >= 0
        }
        && test_bit(&ff_bits, FF_RUMBLE as usize);

    let mut abs_info = HashMap::new();
    for code in [
        ABS_X, ABS_Y, ABS_Z, ABS_RX, ABS_RY, ABS_RZ, ABS_GAS, ABS_BRAKE, ABS_HAT0X, ABS_HAT0Y,
    ] {
        if test_bit(&abs_bits, code as usize) {
            let mut info = InputAbsInfo::default();
            if unsafe { libc::ioctl(fd, eviocgabs(code), &mut info) } >= 0 {
                abs_info.insert(code, info);
            }
        }
    }

    Some(DiscoveredPad {
        fd,
        node: node.to_string(),
        name,
        vendor: id.vendor,
        product: id.product,
        writable,
        ff_rumble,
        abs_info,
    })
}

fn list_evdev_nodes() -> Vec<String> {
    let mut out: Vec<(u32, String)> = Vec::new();
    let Ok(rd) = fs::read_dir("/dev/input") else {
        return Vec::new();
    };
    for ent in rd.flatten() {
        let fname = ent.file_name();
        let s = fname.to_string_lossy();
        if let Some(rest) = s.strip_prefix("event") {
            if let Ok(num) = rest.parse::<u32>() {
                out.push((num, format!("/dev/input/{s}")));
            }
        }
    }
    out.sort_by_key(|(n, _)| *n);
    out.into_iter().map(|(_, p)| p).collect()
}

/// Probe currently connected Linux evdev gamepads for the Diagnostics panel & exported logs.
pub fn probe_gamepads() -> String {
    let mut found = Vec::new();
    for node in list_evdev_nodes() {
        if let Some(pad) = open_evdev_gamepad(&node) {
            found.push(format!(
                "  - {} ({:04x}:{:04x}) @ {} | rumble={} writable={}",
                pad.name, pad.vendor, pad.product, pad.node, pad.ff_rumble, pad.writable
            ));
            unsafe { libc::close(pad.fd) };
        }
    }
    if found.is_empty() {
        "Linux Gamepads (/dev/input/event*): none connected (or missing read permission)".into()
    } else {
        let mut out = vec![format!("Linux Gamepads ({} connected):", found.len())];
        out.extend(found);
        out.join("\n")
    }
}

struct LivePad {
    pad_id: u8,
    info: DiscoveredPad,
    seq: u32,
    report: GamepadReport,
    digital_lt: bool,
    digital_rt: bool,
    hat_x: i32,
    hat_y: i32,
    dpad_btn_mask: u16,
    dirty: bool,
    ff_effect_id: i16,
}

impl LivePad {
    fn new(pad_id: u8, info: DiscoveredPad) -> Self {
        Self {
            pad_id,
            info,
            seq: 0,
            report: GamepadReport::default(),
            digital_lt: false,
            digital_rt: false,
            hat_x: 0,
            hat_y: 0,
            dpad_btn_mask: 0,
            dirty: false,
            ff_effect_id: -1,
        }
    }

    fn swap_nintendo_sony_xy(&self) -> bool {
        self.info.vendor == VENDOR_SONY || self.info.vendor == VENDOR_NINTENDO
    }

    fn apply_event(&mut self, ev: &InputEvent) -> bool {
        match ev.type_ {
            EV_KEY => {
                let down = ev.value != 0;
                match ev.code {
                    BTN_SOUTH => self.set_btn(buttons::A, down),
                    BTN_EAST => self.set_btn(buttons::B, down),
                    BTN_NORTH => {
                        let b = if self.swap_nintendo_sony_xy() { buttons::Y } else { buttons::X };
                        self.set_btn(b, down);
                    }
                    BTN_WEST => {
                        let b = if self.swap_nintendo_sony_xy() { buttons::X } else { buttons::Y };
                        self.set_btn(b, down);
                    }
                    BTN_TL => self.set_btn(buttons::LEFT_SHOULDER, down),
                    BTN_TR => self.set_btn(buttons::RIGHT_SHOULDER, down),
                    BTN_SELECT => self.set_btn(buttons::BACK, down),
                    BTN_START => self.set_btn(buttons::START, down),
                    BTN_MODE => self.set_btn(buttons::GUIDE, down),
                    BTN_THUMBL => self.set_btn(buttons::LEFT_THUMB, down),
                    BTN_THUMBR => self.set_btn(buttons::RIGHT_THUMB, down),
                    BTN_TL2 => {
                        self.digital_lt = down;
                        if !self.info.abs_info.contains_key(&ABS_Z)
                            && !self.info.abs_info.contains_key(&ABS_BRAKE)
                        {
                            self.report.left_trigger = if down { 255 } else { 0 };
                            self.dirty = true;
                        }
                    }
                    BTN_TR2 => {
                        self.digital_rt = down;
                        if !self.info.abs_info.contains_key(&ABS_RZ)
                            && !self.info.abs_info.contains_key(&ABS_GAS)
                        {
                            self.report.right_trigger = if down { 255 } else { 0 };
                            self.dirty = true;
                        }
                    }
                    BTN_DPAD_UP => self.set_dpad_btn(buttons::DPAD_UP, down),
                    BTN_DPAD_DOWN => self.set_dpad_btn(buttons::DPAD_DOWN, down),
                    BTN_DPAD_LEFT => self.set_dpad_btn(buttons::DPAD_LEFT, down),
                    BTN_DPAD_RIGHT => self.set_dpad_btn(buttons::DPAD_RIGHT, down),
                    _ => {}
                }
                false
            }
            EV_ABS => {
                let info = self.info.abs_info.get(&ev.code).copied().unwrap_or(InputAbsInfo {
                    value: ev.value,
                    minimum: -32768,
                    maximum: 32767,
                    fuzz: 0,
                    flat: 128,
                    resolution: 0,
                });
                match ev.code {
                    ABS_X => {
                        let v = normalize_axis_i16(ev.value, info.minimum, info.maximum, info.flat, false);
                        if self.report.thumb_lx != v {
                            self.report.thumb_lx = v;
                            self.dirty = true;
                        }
                    }
                    ABS_Y => {
                        let v = normalize_axis_i16(ev.value, info.minimum, info.maximum, info.flat, true);
                        if self.report.thumb_ly != v {
                            self.report.thumb_ly = v;
                            self.dirty = true;
                        }
                    }
                    ABS_RX => {
                        let v = normalize_axis_i16(ev.value, info.minimum, info.maximum, info.flat, false);
                        if self.report.thumb_rx != v {
                            self.report.thumb_rx = v;
                            self.dirty = true;
                        }
                    }
                    ABS_RY => {
                        let v = normalize_axis_i16(ev.value, info.minimum, info.maximum, info.flat, true);
                        if self.report.thumb_ry != v {
                            self.report.thumb_ry = v;
                            self.dirty = true;
                        }
                    }
                    ABS_Z | ABS_BRAKE => {
                        let v = normalize_trigger_u8(ev.value, info.minimum, info.maximum);
                        if self.report.left_trigger != v {
                            self.report.left_trigger = v;
                            self.dirty = true;
                        }
                    }
                    ABS_RZ | ABS_GAS => {
                        let v = normalize_trigger_u8(ev.value, info.minimum, info.maximum);
                        if self.report.right_trigger != v {
                            self.report.right_trigger = v;
                            self.dirty = true;
                        }
                    }
                    ABS_HAT0X => {
                        if self.hat_x != ev.value {
                            self.hat_x = ev.value;
                            self.recompute_dpad();
                        }
                    }
                    ABS_HAT0Y => {
                        if self.hat_y != ev.value {
                            self.hat_y = ev.value;
                            self.recompute_dpad();
                        }
                    }
                    _ => {}
                }
                false
            }
            EV_SYN if ev.code == SYN_REPORT => {
                if self.dirty {
                    self.dirty = false;
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    fn set_btn(&mut self, mask: u16, down: bool) {
        let before = self.report.buttons;
        if down {
            self.report.buttons |= mask;
        } else {
            self.report.buttons &= !mask;
        }
        if self.report.buttons != before {
            self.dirty = true;
        }
    }

    fn set_dpad_btn(&mut self, mask: u16, down: bool) {
        if down {
            self.dpad_btn_mask |= mask;
        } else {
            self.dpad_btn_mask &= !mask;
        }
        self.recompute_dpad();
    }

    fn recompute_dpad(&mut self) {
        let dpad_bits = buttons::DPAD_UP | buttons::DPAD_DOWN | buttons::DPAD_LEFT | buttons::DPAD_RIGHT;
        let mut mask = self.dpad_btn_mask;
        if self.hat_x < 0 {
            mask |= buttons::DPAD_LEFT;
        } else if self.hat_x > 0 {
            mask |= buttons::DPAD_RIGHT;
        }
        if self.hat_y < 0 {
            mask |= buttons::DPAD_UP;
        } else if self.hat_y > 0 {
            mask |= buttons::DPAD_DOWN;
        }
        let next = (self.report.buttons & !dpad_bits) | mask;
        if next != self.report.buttons {
            self.report.buttons = next;
            self.dirty = true;
        }
    }

    fn set_rumble(&mut self, large_motor: u8, small_motor: u8) {
        if !self.info.ff_rumble || !self.info.writable {
            return;
        }
        if large_motor == 0 && small_motor == 0 {
            if self.ff_effect_id >= 0 {
                let stop_ev = InputEvent {
                    type_: EV_FF,
                    code: self.ff_effect_id as u16,
                    value: 0,
                    ..Default::default()
                };
                unsafe {
                    let _ = libc::write(
                        self.info.fd,
                        (&stop_ev as *const InputEvent).cast(),
                        size_of::<InputEvent>(),
                    );
                }
            }
            return;
        }

        let mut effect: FfEffect = unsafe { zeroed() };
        effect.type_ = FF_RUMBLE;
        effect.id = self.ff_effect_id;
        effect.replay = FfReplay {
            length: 1500,
            delay: 0,
        };
        effect.u.rumble = FfRumbleEffect {
            strong_magnitude: (large_motor as u16) * 257,
            weak_magnitude: (small_motor as u16) * 257,
        };
        if unsafe { libc::ioctl(self.info.fd, eviocsff(), &mut effect) } >= 0 {
            self.ff_effect_id = effect.id;
            let play_ev = InputEvent {
                type_: EV_FF,
                code: effect.id as u16,
                value: 1,
                ..Default::default()
            };
            unsafe {
                let _ = libc::write(
                    self.info.fd,
                    (&play_ev as *const InputEvent).cast(),
                    size_of::<InputEvent>(),
                );
            }
        }
    }

    fn next_datagram(&mut self, report: GamepadReport, out: &mut Vec<u8>) {
        self.seq = self.seq.wrapping_add(1);
        out.clear();
        GamepadStateDatagram {
            pad_id: self.pad_id,
            seq: self.seq,
            buttons: report.buttons,
            left_trigger: report.left_trigger,
            right_trigger: report.right_trigger,
            thumb_lx: report.thumb_lx,
            thumb_ly: report.thumb_ly,
            thumb_rx: report.thumb_rx,
            thumb_ry: report.thumb_ry,
        }
        .encode(out);
    }
}

impl Drop for LivePad {
    fn drop(&mut self) {
        self.set_rumble(0, 0);
        unsafe { libc::close(self.info.fd) };
    }
}

enum GamepadCmd {
    Rumble {
        pad_id: u8,
        large_motor: u8,
        small_motor: u8,
    },
    Stop,
}

/// Background Linux controller capture + `FF_RUMBLE` manager scoped to a live stream session.
pub struct LinuxGamepadManager {
    cmd_tx: mpsc::Sender<GamepadCmd>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LinuxGamepadManager {
    pub fn start(
        ctrl_tx: tokio::sync::mpsc::UnboundedSender<ClientMsg>,
        conn: iroh::endpoint::Connection,
        focused: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<GamepadCmd>();
        let thread = std::thread::Builder::new()
            .name("reach-linux-gamepad".into())
            .spawn(move || {
                run_gamepad_loop(ctrl_tx, conn, focused, stop, cmd_rx);
            })
            .ok();
        Self { cmd_tx, thread }
    }

    pub fn set_rumble(&self, pad_id: u8, large_motor: u8, small_motor: u8) {
        let _ = self.cmd_tx.send(GamepadCmd::Rumble {
            pad_id,
            large_motor,
            small_motor,
        });
    }
}

impl Drop for LinuxGamepadManager {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(GamepadCmd::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run_gamepad_loop(
    ctrl_tx: tokio::sync::mpsc::UnboundedSender<ClientMsg>,
    conn: iroh::endpoint::Connection,
    focused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    cmd_rx: mpsc::Receiver<GamepadCmd>,
) {
    let mut slots: [Option<LivePad>; MAX_GAMEPADS] = std::array::from_fn(|_| None);
    let mut active_nodes: HashSet<String> = HashSet::new();
    let mut last_scan = Instant::now() - Duration::from_secs(5);
    let mut was_focused = focused.load(Ordering::Relaxed);
    let mut dgram_buf = Vec::with_capacity(GamepadStateDatagram::FIXED);
    let mut ev_buf = [InputEvent::default(); 64];

    while !stop.load(Ordering::Acquire) {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                GamepadCmd::Stop => {
                    for s in slots.iter_mut().flatten() {
                        s.set_rumble(0, 0);
                        let _ = ctrl_tx.send(ClientMsg::GamepadDisconnect { pad_id: s.pad_id });
                    }
                    return;
                }
                GamepadCmd::Rumble {
                    pad_id,
                    large_motor,
                    small_motor,
                } => {
                    if let Some(Some(p)) = slots.get_mut(pad_id as usize) {
                        p.set_rumble(large_motor, small_motor);
                    }
                }
            }
        }

        let is_focused = focused.load(Ordering::Relaxed);
        if was_focused && !is_focused {
            for pad in slots.iter_mut().flatten() {
                pad.set_rumble(0, 0);
                pad.next_datagram(GamepadReport::default(), &mut dgram_buf);
                let _ = conn.send_datagram(Bytes::copy_from_slice(&dgram_buf));
            }
        }
        was_focused = is_focused;

        if last_scan.elapsed() >= Duration::from_millis(1500) {
            last_scan = Instant::now();
            for node in list_evdev_nodes() {
                if active_nodes.contains(&node) {
                    continue;
                }
                let Some(free_idx) = slots.iter().position(|s| s.is_none()) else {
                    break;
                };
                if let Some(pad) = open_evdev_gamepad(&node) {
                    tracing::info!(
                        "Linux attached gamepad slot #{free_idx}: '{}' ({:04x}:{:04x}) @ {} (rumble={})",
                        pad.name,
                        pad.vendor,
                        pad.product,
                        pad.node,
                        pad.ff_rumble
                    );
                    let _ = ctrl_tx.send(ClientMsg::GamepadConnect {
                        pad_id: free_idx as u8,
                        name: pad.name.clone(),
                    });
                    active_nodes.insert(node);
                    slots[free_idx] = Some(LivePad::new(free_idx as u8, pad));
                }
            }
        }

        let mut poll_fds = Vec::with_capacity(MAX_GAMEPADS);
        let mut poll_slots = Vec::with_capacity(MAX_GAMEPADS);
        for (idx, s) in slots.iter().enumerate() {
            if let Some(p) = s {
                poll_fds.push(libc::pollfd {
                    fd: p.info.fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
                poll_slots.push(idx);
            }
        }

        if poll_fds.is_empty() {
            std::thread::sleep(Duration::from_millis(40));
            continue;
        }

        let nready = unsafe { libc::poll(poll_fds.as_mut_ptr(), poll_fds.len() as libc::nfds_t, 40) };
        if nready <= 0 {
            continue;
        }

        for (pfd, &slot_idx) in poll_fds.iter().zip(poll_slots.iter()) {
            if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                if let Some(dead) = slots[slot_idx].take() {
                    active_nodes.remove(&dead.info.node);
                    tracing::info!("Linux unplugged gamepad #{}: {}", dead.pad_id, dead.info.name);
                    let _ = ctrl_tx.send(ClientMsg::GamepadDisconnect {
                        pad_id: dead.pad_id,
                    });
                }
                continue;
            }
            if (pfd.revents & libc::POLLIN) == 0 {
                continue;
            }

            let Some(pad) = slots[slot_idx].as_mut() else {
                continue;
            };
            let mut disconnected = false;
            loop {
                let bytes = unsafe {
                    libc::read(
                        pad.info.fd,
                        ev_buf.as_mut_ptr().cast(),
                        size_of::<InputEvent>() * ev_buf.len(),
                    )
                };
                if bytes > 0 {
                    let count = (bytes as usize) / size_of::<InputEvent>();
                    for ev in &ev_buf[..count] {
                        if pad.apply_event(ev) && is_focused {
                            pad.next_datagram(pad.report, &mut dgram_buf);
                            let _ = conn.send_datagram(Bytes::copy_from_slice(&dgram_buf));
                        }
                    }
                } else if bytes == 0 {
                    disconnected = true;
                    break;
                } else {
                    let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                    if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK || errno == libc::EINTR {
                        break;
                    }
                    disconnected = true;
                    break;
                }
            }

            if disconnected {
                if let Some(dead) = slots[slot_idx].take() {
                    active_nodes.remove(&dead.info.node);
                    tracing::info!("Linux gamepad removed #{}: {}", dead.pad_id, dead.info.name);
                    let _ = ctrl_tx.send(ClientMsg::GamepadDisconnect {
                        pad_id: dead.pad_id,
                    });
                }
            }
        }
    }

    for s in slots.iter_mut().flatten() {
        s.set_rumble(0, 0);
        let _ = ctrl_tx.send(ClientMsg::GamepadDisconnect { pad_id: s.pad_id });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ff_effect_matches_linux_lp64_size() {
        assert_eq!(size_of::<FfEffect>(), 48);
        assert_eq!(size_of::<InputAbsInfo>(), 24);
        assert_eq!(size_of::<InputId>(), 8);
    }
}
