use std::collections::HashSet;

use reach_input::hid_to_win_scancode;
use reach_proto::control::{HostMsg, MouseButton, MouseMode};
use reach_proto::datagram::{MouseAbs, MouseRel};
use windows::core::{s, w, BOOL};
use windows::Win32::Foundation::{FreeLibrary, RECT};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationValuePattern, UIA_ComboBoxControlTypeId,
    UIA_CustomControlTypeId, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
    UIA_PaneControlTypeId, UIA_ValuePatternId, UIA_WindowControlTypeId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClipCursor, GetCursorInfo, GetForegroundWindow, GetGUIThreadInfo, GetIconInfo,
    GetSystemMetrics, GetWindowThreadProcessId, LoadCursorW, CURSORINFO, CURSOR_SHOWING,
    GUITHREADINFO, GUI_CARETBLINKING, ICONINFO, IDC_IBEAM, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

#[derive(Default)]
pub struct InputInjector {
    held_hid_keys: HashSet<u16>,
    held_buttons: HashSet<u8>,
    last_abs_seq: Option<u32>,
    last_rel_seq: Option<u32>,
}

/// Map normalized monitor coordinates (`0..=65535`) to Win32 `MOUSEEVENTF_VIRTUALDESK`
/// absolute coordinates using exact pixel-center math so cursor position has zero drift.
pub(crate) fn map_monitor_norm_to_virtual_desk(
    msg_x: u16,
    msg_y: u16,
    mon_rect: RECT,
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
) -> (i32, i32) {
    let vw = vw.max(1) as f64;
    let vh = vh.max(1) as f64;
    let mw = (mon_rect.right - mon_rect.left).max(1) as f64;
    let mh = (mon_rect.bottom - mon_rect.top).max(1) as f64;
    let px = mon_rect.left as f64 + (msg_x as f64 / 65535.0) * (mw - 1.0).max(0.0);
    let py = mon_rect.top as f64 + (msg_y as f64 / 65535.0) * (mh - 1.0).max(0.0);
    let nx = (((px - vx as f64 + 0.5) * 65536.0) / vw)
        .floor()
        .clamp(0.0, 65535.0) as i32;
    let ny = (((py - vy as f64 + 0.5) * 65536.0) / vh)
        .floor()
        .clamp(0.0, 65535.0) as i32;
    (nx, ny)
}

impl InputInjector {
    pub fn inject_abs(&mut self, msg: MouseAbs, mon_rect: RECT) {
        if let Some(prev) = self.last_abs_seq {
            if msg.seq == prev || msg.seq.wrapping_sub(prev) > u32::MAX / 2 {
                return;
            }
        }
        self.last_abs_seq = Some(msg.seq);

        unsafe {
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
            let (nx, ny) = map_monitor_norm_to_virtual_desk(msg.x, msg.y, mon_rect, vx, vy, vw, vh);

            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: nx,
                        dy: ny,
                        mouseData: 0,
                        dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        }
    }

    pub fn inject_rel(&mut self, msg: &MouseRel) {
        let last = self.last_rel_seq.unwrap_or(msg.newest_seq.wrapping_sub(1));
        let mut sent = false;
        let mut inputs = Vec::new();
        for (dx, dy) in msg.unseen_since(last) {
            if dx == 0 && dy == 0 {
                continue;
            }
            sent = true;
            inputs.push(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: dx as i32,
                        dy: dy as i32,
                        mouseData: 0,
                        dwFlags: MOUSEEVENTF_MOVE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        if msg.newest_seq.wrapping_sub(last) < u32::MAX / 2 {
            self.last_rel_seq = Some(msg.newest_seq);
        }
        if sent && !inputs.is_empty() {
            unsafe {
                SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
            }
        }
    }

    pub fn inject_button(&mut self, button: MouseButton, down: bool) {
        let (flag, data, tag) = match button {
            MouseButton::Left => (
                if down { MOUSEEVENTF_LEFTDOWN } else { MOUSEEVENTF_LEFTUP },
                0u32,
                0u8,
            ),
            MouseButton::Right => (
                if down { MOUSEEVENTF_RIGHTDOWN } else { MOUSEEVENTF_RIGHTUP },
                0,
                1,
            ),
            MouseButton::Middle => (
                if down { MOUSEEVENTF_MIDDLEDOWN } else { MOUSEEVENTF_MIDDLEUP },
                0,
                2,
            ),
            MouseButton::Back => (
                if down { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP },
                1,
                3,
            ),
            MouseButton::Forward => (
                if down { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP },
                2,
                4,
            ),
        };
        if down {
            self.held_buttons.insert(tag);
        } else {
            self.held_buttons.remove(&tag);
        }
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: data, dwFlags: flag, time: 0, dwExtraInfo: 0 },
            },
        };
        unsafe {
            SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        }
    }

    pub fn inject_scroll(&self, dx: i32, dy: i32) {
        let mut inputs = Vec::new();
        if dy != 0 {
            inputs.push(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: dy as u32,
                        dwFlags: MOUSEEVENTF_WHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        if dx != 0 {
            inputs.push(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: dx as u32,
                        dwFlags: MOUSEEVENTF_HWHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        if !inputs.is_empty() {
            unsafe {
                SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
            }
        }
    }

    pub fn inject_key(&mut self, hid_usage: u16, down: bool) {
        let Some((scancode, extended)) = hid_to_win_scancode(hid_usage) else {
            return;
        };
        if down {
            self.held_hid_keys.insert(hid_usage);
        } else {
            self.held_hid_keys.remove(&hid_usage);
        }
        let mut flags = KEYEVENTF_SCANCODE;
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: scancode,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        unsafe {
            SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        }
    }

    pub fn is_ctrl_alt_del_chord(&self, usage: u16, down: bool) -> bool {
        if !down || usage != 0x4C {
            return false;
        }
        let ctrl_held = self.held_hid_keys.contains(&0xE0) || self.held_hid_keys.contains(&0xE4);
        let alt_held = self.held_hid_keys.contains(&0xE2) || self.held_hid_keys.contains(&0xE6);
        ctrl_held && alt_held
    }

    pub fn inject_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let mut inputs = Vec::with_capacity(text.len() * 2);
        for c in text.chars() {
            match c {
                '\n' | '\r' => {
                    if !inputs.is_empty() {
                        unsafe {
                            SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
                        }
                        inputs.clear();
                    }
                    self.inject_key(0x28, true);
                    self.inject_key(0x28, false);
                }
                '\t' => {
                    if !inputs.is_empty() {
                        unsafe {
                            SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
                        }
                        inputs.clear();
                    }
                    self.inject_key(0x2B, true);
                    self.inject_key(0x2B, false);
                }
                _ => {
                    let mut u16_buf = [0u16; 2];
                    for &mut unit in c.encode_utf16(&mut u16_buf) {
                        for flags in [KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP] {
                            inputs.push(INPUT {
                                r#type: INPUT_KEYBOARD,
                                Anonymous: INPUT_0 {
                                    ki: KEYBDINPUT {
                                        wVk: VIRTUAL_KEY(0),
                                        wScan: unit,
                                        dwFlags: flags,
                                        time: 0,
                                        dwExtraInfo: 0,
                                    },
                                },
                            });
                        }
                    }
                }
            }
        }
        if !inputs.is_empty() {
            unsafe {
                SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
            }
        }
    }

    pub fn release_all(&mut self) {
        let keys: Vec<u16> = self.held_hid_keys.drain().collect();
        for k in keys {
            if let Some((sc, ext)) = hid_to_win_scancode(k) {
                let mut flags = KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP;
                if ext {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                let input = INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: sc,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                };
                unsafe {
                    SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
                }
            }
        }
        let btns: Vec<u8> = self.held_buttons.drain().collect();
        for b in btns {
            let btn = match b {
                0 => MouseButton::Left,
                1 => MouseButton::Right,
                2 => MouseButton::Middle,
                3 => MouseButton::Back,
                _ => MouseButton::Forward,
            };
            self.inject_button(btn, false);
        }
    }
}

impl Drop for InputInjector {
    fn drop(&mut self) {
        self.release_all();
    }
}

// ---------------------------------------------------------------------------------------------
// Cursor visibility / clip-rect polling + shape extraction
// ---------------------------------------------------------------------------------------------

pub struct CursorTracker {
    last_mode: Option<MouseMode>,
    last_hcursor: usize,
    last_shape_id: Option<u64>,
    sent_shapes: HashSet<u64>,
}

impl CursorTracker {
    pub fn new() -> Self {
        Self {
            last_mode: None,
            last_hcursor: 0,
            last_shape_id: None,
            sent_shapes: HashSet::new(),
        }
    }

    pub fn reset_shape_cache(&mut self) {
        self.last_hcursor = 0;
        self.last_shape_id = None;
        self.sent_shapes.clear();
    }

    pub fn poll(&mut self, mon_rect: RECT, out_msgs: &mut Vec<HostMsg>) {
        unsafe {
            let mut ci = CURSORINFO { cbSize: std::mem::size_of::<CURSORINFO>() as u32, ..Default::default() };
            if GetCursorInfo(&mut ci).is_err() {
                return;
            }
            let showing = (ci.flags.0 & CURSOR_SHOWING.0) != 0;
            let mut clip = RECT::default();
            let clipped_small = if GetClipCursor(&mut clip).is_ok() {
                let cw = clip.right - clip.left;
                let ch = clip.bottom - clip.top;
                let mw = mon_rect.right - mon_rect.left;
                let mh = mon_rect.bottom - mon_rect.top;
                cw > 0 && ch > 0 && (cw < mw - 8 || ch < mh - 8)
            } else {
                false
            };

            let mode = if !showing || clipped_small {
                MouseMode::Relative
            } else {
                MouseMode::Absolute
            };

            if self.last_mode != Some(mode) {
                self.last_mode = Some(mode);
                out_msgs.push(HostMsg::MouseMode(mode));
                if mode == MouseMode::Relative {
                    self.last_shape_id = None;
                    out_msgs.push(HostMsg::CursorSet { id: None });
                } else {
                    self.last_hcursor = 0; // force resend shape on returning to Absolute
                }
            }

            if mode == MouseMode::Absolute && !ci.hCursor.is_invalid() {
                let hc = ci.hCursor.0 as usize;
                if hc != self.last_hcursor {
                    self.last_hcursor = hc;
                    if let Some((w, h, hx, hy, rgba)) = extract_cursor_rgba(ci.hCursor) {
                        let id = fnv1a_64(&rgba, w, h, hx, hy);
                        if !self.sent_shapes.contains(&id) {
                            if self.sent_shapes.len() > 256 {
                                self.sent_shapes.clear();
                            }
                            self.sent_shapes.insert(id);
                            out_msgs.push(HostMsg::CursorShape {
                                id,
                                width: w,
                                height: h,
                                hotspot_x: hx,
                                hotspot_y: hy,
                                rgba,
                            });
                        }
                        if self.last_shape_id != Some(id) {
                            self.last_shape_id = Some(id);
                            out_msgs.push(HostMsg::CursorSet { id: Some(id) });
                        }
                    }
                }
            }
        }
    }
}

fn fnv1a_64(rgba: &[u8], w: u16, h: u16, hx: u16, hy: u16) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for b in w
        .to_le_bytes()
        .into_iter()
        .chain(h.to_le_bytes())
        .chain(hx.to_le_bytes())
        .chain(hy.to_le_bytes())
        .chain(rgba.iter().copied())
    {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

unsafe fn extract_cursor_rgba(hcursor: windows::Win32::UI::WindowsAndMessaging::HCURSOR) -> Option<(u16, u16, u16, u16, Vec<u8>)> {
    let mut ii = ICONINFO::default();
    if unsafe { GetIconInfo(hcursor.into(), &mut ii) }.is_err() {
        return None;
    }
    struct IconCleanup(ICONINFO);
    impl Drop for IconCleanup {
        fn drop(&mut self) {
            unsafe {
                if !self.0.hbmColor.is_invalid() {
                    let _ = DeleteObject(self.0.hbmColor.into());
                }
                if !self.0.hbmMask.is_invalid() {
                    let _ = DeleteObject(self.0.hbmMask.into());
                }
            }
        }
    }
    let _guard = IconCleanup(ii);
    let hdc = unsafe { CreateCompatibleDC(None) };
    if hdc.is_invalid() {
        return None;
    }
    struct DcGuard(windows::Win32::Graphics::Gdi::HDC);
    impl Drop for DcGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
    let _dc = DcGuard(hdc);

    if !ii.hbmColor.is_invalid() {
        let mut bm = BITMAP::default();
        if unsafe {
            GetObjectW(
                ii.hbmColor.into(),
                std::mem::size_of::<BITMAP>() as i32,
                Some((&mut bm as *mut BITMAP).cast()),
            )
        } == 0
        {
            return None;
        }
        let w = bm.bmWidth.clamp(1, 256) as u16;
        let h = bm.bmHeight.clamp(1, 256) as u16;
        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32), // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let mut bgra = vec![0u8; w as usize * h as usize * 4];
        let got = unsafe {
            GetDIBits(
                hdc,
                ii.hbmColor,
                0,
                h as u32,
                Some(bgra.as_mut_ptr().cast()),
                &mut bmi,
                DIB_RGB_COLORS,
            )
        };
        if got == 0 {
            return None;
        }
        // Check if color bitmap actually has alpha; if all alphas are 0, derive alpha from hbmMask.
        let has_alpha = bgra.chunks_exact(4).any(|p| p[3] != 0);
        if !has_alpha && !ii.hbmMask.is_invalid() {
            let mut mask = vec![0u8; w as usize * h as usize * 4];
            if unsafe {
                GetDIBits(
                    hdc,
                    ii.hbmMask,
                    0,
                    h as u32,
                    Some(mask.as_mut_ptr().cast()),
                    &mut bmi,
                    DIB_RGB_COLORS,
                )
            } != 0
            {
                for (px, mp) in bgra.chunks_exact_mut(4).zip(mask.chunks_exact(4)) {
                    px[3] = if mp[0] == 0 { 255 } else { 0 };
                }
            }
        }
        // Convert BGRA -> RGBA for neutral wire format.
        for px in bgra.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        Some((w, h, (ii.xHotspot as u16).min(w - 1), (ii.yHotspot as u16).min(h - 1), bgra))
    } else if !ii.hbmMask.is_invalid() {
        // Monochrome cursor (e.g. I-beam): hbmMask is 2*h tall (AND mask top half, XOR mask bottom half).
        let mut bm = BITMAP::default();
        if unsafe {
            GetObjectW(
                ii.hbmMask.into(),
                std::mem::size_of::<BITMAP>() as i32,
                Some((&mut bm as *mut BITMAP).cast()),
            )
        } == 0
        {
            return None;
        }
        let w = bm.bmWidth.clamp(1, 256) as u16;
        let full_h = bm.bmHeight.clamp(2, 512) as u16;
        let h = (full_h / 2).max(1);
        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(full_h as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let mut mask = vec![0u8; w as usize * full_h as usize * 4];
        if unsafe {
            GetDIBits(
                hdc,
                ii.hbmMask,
                0,
                full_h as u32,
                Some(mask.as_mut_ptr().cast()),
                &mut bmi,
                DIB_RGB_COLORS,
            )
        } == 0
        {
            return None;
        }
        let half = w as usize * h as usize * 4;
        let (and_m, xor_m) = mask.split_at(half);
        let mut rgba = vec![0u8; half];
        for i in (0..half).step_by(4) {
            let and_white = and_m[i] > 128;
            let xor_white = xor_m[i] > 128;
            match (and_white, xor_white) {
                (false, false) => {
                    rgba[i..i + 4].copy_from_slice(&[0, 0, 0, 255]); // black
                }
                (false, true) => {
                    rgba[i..i + 4].copy_from_slice(&[255, 255, 255, 255]); // white
                }
                (true, true) => {
                    // Inverted pixels (classic I-beam): draw high-contrast dark with white outline fallback.
                    rgba[i..i + 4].copy_from_slice(&[240, 240, 240, 255]);
                }
                (true, false) => {
                    rgba[i..i + 4].copy_from_slice(&[0, 0, 0, 0]); // transparent
                }
            }
        }
        Some((w, h, (ii.xHotspot as u16).min(w - 1), (ii.yHotspot as u16).min(h - 1), rgba))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------------------------
// Text-field focus detection for automatic mobile soft-keyboard triggers
// ---------------------------------------------------------------------------------------------

pub fn is_cursor_ibeam() -> bool {
    unsafe {
        let mut ci = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if GetCursorInfo(&mut ci).is_err() || (ci.flags.0 & CURSOR_SHOWING.0) == 0 {
            return false;
        }
        let Ok(ibeam) = LoadCursorW(None, IDC_IBEAM) else {
            return false;
        };
        ci.hCursor == ibeam
    }
}

/// Asynchronous detector that probes Win32 caret + Windows UI Automation shortly after
/// a client left-click release so editable fields open the mobile keyboard automatically.
pub struct TextFocusDetector {
    tx: Option<std::sync::mpsc::SyncSender<bool>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TextFocusDetector {
    pub fn spawn(msg_tx: tokio::sync::mpsc::UnboundedSender<HostMsg>) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(4);
        let thread = std::thread::Builder::new()
            .name("reach-text-focus".into())
            .spawn(move || {
                let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
                let uia: Option<IUIAutomation> = unsafe {
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()
                };
                let mut seq: u32 = 0;

                while let Ok(mut was_ibeam) = rx.recv() {
                    // Let the target window process the click and shift focus, coalescing rapid double-clicks.
                    std::thread::sleep(std::time::Duration::from_millis(85));
                    while let Ok(newer) = rx.try_recv() {
                        was_ibeam = newer;
                    }

                    let active = probe_focused_text_input(uia.as_ref(), was_ibeam);
                    seq = seq.wrapping_add(1).max(1);
                    let _ = msg_tx.send(HostMsg::TextInputFocus { active, seq });
                }

                drop(uia);
                if com_ok {
                    unsafe { CoUninitialize() };
                }
            })
            .ok();

        Self { tx: Some(tx), thread }
    }

    pub fn notify_left_click(&self, cursor_was_ibeam: bool) {
        if let Some(tx) = &self.tx {
            let _ = tx.try_send(cursor_was_ibeam);
        }
    }
}

impl Drop for TextFocusDetector {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn probe_focused_text_input(uia: Option<&IUIAutomation>, cursor_was_ibeam: bool) -> bool {
    // 1. Classic Win32 caret check (Notepad, Run dialog, Explorer, Win32 edits).
    unsafe {
        let fg = GetForegroundWindow();
        if !fg.0.is_null() {
            let tid = GetWindowThreadProcessId(fg, None);
            if tid != 0 {
                let mut gti = GUITHREADINFO {
                    cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                    ..Default::default()
                };
                if GetGUIThreadInfo(tid, &mut gti).is_ok()
                    && !gti.hwndCaret.0.is_null()
                    && (gti.rcCaret.bottom > gti.rcCaret.top
                        || (gti.flags.0 & GUI_CARETBLINKING.0) != 0)
                {
                    return true;
                }
            }
        }
    }

    // 2. UI Automation focused-element check (Chromium/Edge/Electron/UWP/WinUI/apps).
    if let Some(uia) = uia {
        unsafe {
            if let Ok(elem) = uia.GetFocusedElement() {
                if let Ok(enabled) = elem.CurrentIsEnabled() {
                    if !enabled.as_bool() {
                        return false;
                    }
                }
                if let Ok(ctype) = elem.CurrentControlType() {
                    let vp = elem.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId).ok();
                    let writable_value = vp
                        .as_ref()
                        .and_then(|p| p.CurrentIsReadOnly().ok())
                        .map(|ro| !ro.as_bool());

                    if ctype == UIA_EditControlTypeId {
                        return writable_value.unwrap_or(true);
                    }
                    if ctype == UIA_ComboBoxControlTypeId {
                        return writable_value.unwrap_or(false);
                    }
                    if ctype == UIA_DocumentControlTypeId {
                        return writable_value.unwrap_or(false) || cursor_was_ibeam;
                    }
                    if ctype == UIA_PaneControlTypeId
                        || ctype == UIA_WindowControlTypeId
                        || ctype == UIA_CustomControlTypeId
                    {
                        return cursor_was_ibeam;
                    }
                    // Semantic non-editable UI controls (Button, ListItem, TabItem, Hyperlink, etc.).
                    return false;
                }
            }
        }
    }

    // 3. Fallback when foreground app exposes neither caret nor UIA.
    cursor_was_ibeam
}

/// Attempt to invoke Windows `sas.dll!SendSAS(FALSE)` when running as the elevated SYSTEM service.
/// Returns `true` if the `SendSAS` entrypoint was loaded and called, or `false` if unavailable.
pub fn try_send_windows_sas() -> bool {
    type SendSasFn = unsafe extern "system" fn(BOOL);
    unsafe {
        let Ok(module) = LoadLibraryW(w!("sas.dll")) else {
            return false;
        };
        let proc = GetProcAddress(module, s!("SendSAS"));
        let called = if let Some(addr) = proc {
            let send_sas: SendSasFn = std::mem::transmute(addr);
            send_sas(BOOL(0));
            true
        } else {
            false
        };
        let _ = FreeLibrary(module);
        called
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_ctrl_alt_del_chord_without_sending_input() {
        let mut inj = InputInjector::default();
        assert!(!inj.is_ctrl_alt_del_chord(0x4C, true));

        inj.held_hid_keys.insert(0xE0); // Left Ctrl
        assert!(!inj.is_ctrl_alt_del_chord(0x4C, true));

        inj.held_hid_keys.insert(0xE2); // Left Alt
        assert!(inj.is_ctrl_alt_del_chord(0x4C, true));
        assert!(!inj.is_ctrl_alt_del_chord(0x4C, false));
        assert!(!inj.is_ctrl_alt_del_chord(0x2B, true));

        inj.held_hid_keys.clear();
        inj.held_hid_keys.insert(0xE4); // Right Ctrl
        inj.held_hid_keys.insert(0xE6); // Right Alt
        assert!(inj.is_ctrl_alt_del_chord(0x4C, true));
        inj.held_hid_keys.clear();
    }

    #[test]
    fn map_monitor_norm_to_virtual_desk_roundtrips_without_pixel_drift() {
        let decode_px = |n: i32, origin: i32, span: i32| -> i32 {
            origin + ((n as i64 * span as i64) / 65536) as i32
        };

        // 1. Solo 1920x1080 monitor
        let solo = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        for (mx, my) in [(0u16, 0u16), (32768, 32768), (65535, 65535), (16384, 49152)] {
            let (nx, ny) = map_monitor_norm_to_virtual_desk(mx, my, solo, 0, 0, 1920, 1080);
            let expected_x = ((mx as f64 / 65535.0) * 1919.0).floor() as i32;
            let expected_y = ((my as f64 / 65535.0) * 1079.0).floor() as i32;
            assert!((decode_px(nx, 0, 1920) - expected_x).abs() <= 1);
            assert!((decode_px(ny, 0, 1080) - expected_y).abs() <= 1);
        }
        let (rx, ry) = map_monitor_norm_to_virtual_desk(65535, 65535, solo, 0, 0, 1920, 1080);
        assert_eq!(decode_px(rx, 0, 1920), 1919);
        assert_eq!(decode_px(ry, 0, 1080), 1079);

        // 2. Extended virtual display to the right of a 3440x1440 ultrawide (total 5360x1440)
        let ext = RECT { left: 3440, top: 0, right: 5360, bottom: 1080 };
        let (lx, ly) = map_monitor_norm_to_virtual_desk(0, 0, ext, 0, 0, 5360, 1440);
        assert_eq!(decode_px(lx, 0, 5360), 3440);
        assert_eq!(decode_px(ly, 0, 1440), 0);
        let (ex, ey) = map_monitor_norm_to_virtual_desk(65535, 65535, ext, 0, 0, 5360, 1440);
        assert_eq!(decode_px(ex, 0, 5360), 5359);
        assert_eq!(decode_px(ey, 0, 1440), 1079);

        // 3. Negative-origin multi-monitor desktop
        let neg = RECT { left: -1920, top: -200, right: 0, bottom: 880 };
        let (nx0, ny0) = map_monitor_norm_to_virtual_desk(0, 0, neg, -1920, -200, 5360, 1640);
        assert_eq!(decode_px(nx0, -1920, 5360), -1920);
        assert_eq!(decode_px(ny0, -200, 1640), -200);
        let (nx1, ny1) = map_monitor_norm_to_virtual_desk(65535, 65535, neg, -1920, -200, 5360, 1640);
        assert_eq!(decode_px(nx1, -1920, 5360), -1);
        assert_eq!(decode_px(ny1, -200, 1640), 879);
    }
}
