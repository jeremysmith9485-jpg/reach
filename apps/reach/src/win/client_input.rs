//! Windows native viewer input subsystem:
//! - Redundant `MouseRelHistory` delta packer
//! - Forwarded RGBA cursor -> Win32 alpha `HCURSOR` cache + `WM_SETCURSOR` handler
//! - Raw Input relative mouse (`RegisterRawInputDevices` / `WM_INPUT`)
//! - `ClipCursor` + centered pointer lock state machine
//! - Forward-All `WH_KEYBOARD_LL` hook (`Ctrl+Alt+K`) with guaranteed hotkey pass-through

#![allow(dead_code, unsafe_op_in_unsafe_fn)]

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::{mpsc, Mutex};

use anyhow::{Context, Result};
use reach_input::win_scancode_to_hid;
use reach_proto::control::{MouseMode, MouseModePolicy};
use reach_proto::datagram::MouseRel;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPV5HEADER,
    BI_BITFIELDS, DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU,
    VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN,
};
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT,
    RAWINPUTDEVICE, RAWINPUTDEVICE_FLAGS, RAWINPUTHEADER, RID_INPUT, RIM_TYPEMOUSE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, ClipCursor, CreateIconIndirect, DestroyIcon, GetClientRect,
    GetForegroundWindow, LoadCursorW, SetCursor, SetCursorPos, SetWindowsHookExW, ShowCursor,
    UnhookWindowsHookEx, HC_ACTION, HCURSOR, HHOOK, HICON, ICONINFO, IDC_ARROW, KBDLLHOOKSTRUCT,
    LLKHF_EXTENDED, LLKHF_INJECTED, WH_KEYBOARD_LL, WM_KEYDOWN, WM_SYSKEYDOWN,
};

const MAX_CACHED_CURSORS: usize = 64;

/// Maintains up to `MouseRel::MAX_DELTAS` recent relative mouse deltas so a single lost
/// QUIC datagram is recovered immediately on the next packet without retransmit latency.
#[derive(Default)]
pub struct MouseRelHistory {
    seq: u32,
    recent: VecDeque<(i16, i16)>,
}

impl MouseRelHistory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.recent.clear();
    }

    pub fn push_delta(&mut self, dx: i32, dy: i32) -> Option<MouseRel> {
        if dx == 0 && dy == 0 {
            return None;
        }
        let cx = dx.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let cy = dy.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        self.seq = self.seq.wrapping_add(1);
        self.recent.push_front((cx, cy));
        while self.recent.len() > MouseRel::MAX_DELTAS {
            self.recent.pop_back();
        }
        Some(MouseRel {
            newest_seq: self.seq,
            deltas: self.recent.iter().copied().collect(),
        })
    }
}

/// Convert an RGBA8 bitmap + hotspot into a Win32 `HCURSOR` with full 8-bit alpha.
pub fn rgba_to_hcursor(
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    rgba: &[u8],
) -> Result<HCURSOR> {
    let w = width as i32;
    let h = height as i32;
    anyhow::ensure!(w > 0 && h > 0 && w <= 512 && h <= 512, "invalid cursor size {w}x{h}");
    anyhow::ensure!(
        rgba.len() >= (w as usize) * (h as usize) * 4,
        "cursor buffer too small"
    );

    unsafe {
        let mut bi = BITMAPV5HEADER {
            bV5Size: std::mem::size_of::<BITMAPV5HEADER>() as u32,
            bV5Width: w,
            // Top-down DIB so row 0 is the top scanline.
            bV5Height: -h,
            bV5Planes: 1,
            bV5BitCount: 32,
            bV5Compression: BI_BITFIELDS,
            bV5RedMask: 0x00FF_0000,
            bV5GreenMask: 0x0000_FF00,
            bV5BlueMask: 0x0000_00FF,
            bV5AlphaMask: 0xFF00_0000,
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let color_bmp: HBITMAP = CreateDIBSection(
            None,
            (&mut bi as *mut BITMAPV5HEADER).cast::<BITMAPINFO>(),
            DIB_RGB_COLORS,
            &mut bits,
            None,
            0,
        )
        .context("CreateDIBSection for cursor")?;
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ(color_bmp.0));
            anyhow::bail!("CreateDIBSection returned null pixel pointer");
        }
        let px_count = (w as usize) * (h as usize);
        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, px_count * 4);
        for (src_px, dst_px) in rgba.chunks_exact(4).take(px_count).zip(dst.chunks_exact_mut(4)) {
            dst_px[0] = src_px[2]; // B
            dst_px[1] = src_px[1]; // G
            dst_px[2] = src_px[0]; // R
            dst_px[3] = src_px[3]; // A
        }

        // 1-bpp AND mask (all zero -> alpha channel controls transparency).
        let stride = (((w as usize) + 15) / 16) * 2;
        let mask_bytes = vec![0u8; stride * (h as usize)];
        let mask_bmp: HBITMAP =
            CreateBitmap(w, h, 1, 1, Some(mask_bytes.as_ptr().cast()));
        if mask_bmp.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(color_bmp.0));
            anyhow::bail!("CreateBitmap AND mask failed");
        }

        let icon_info = ICONINFO {
            fIcon: false.into(),
            xHotspot: (hotspot_x.min(width.saturating_sub(1))) as u32,
            yHotspot: (hotspot_y.min(height.saturating_sub(1))) as u32,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon: HICON = CreateIconIndirect(&icon_info).context("CreateIconIndirect")?;
        let _ = DeleteObject(HGDIOBJ(color_bmp.0));
        let _ = DeleteObject(HGDIOBJ(mask_bmp.0));
        Ok(HCURSOR(icon.0))
    }
}

/// Manages forwarded host cursor `HCURSOR` shapes keyed by content hash.
pub struct CursorShapeCache {
    shapes: HashMap<u64, HCURSOR>,
    order: VecDeque<u64>,
    current_id: Option<u64>,
    visible: bool,
    arrow: Option<HCURSOR>,
}

impl CursorShapeCache {
    pub fn new() -> Self {
        let arrow = unsafe { LoadCursorW(None, IDC_ARROW).ok() };
        Self {
            shapes: HashMap::new(),
            order: VecDeque::new(),
            current_id: None,
            visible: true,
            arrow,
        }
    }

    pub fn insert_shape(
        &mut self,
        id: u64,
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
        rgba: &[u8],
    ) {
        if self.shapes.contains_key(&id) {
            return;
        }
        let Ok(hc) = rgba_to_hcursor(width, height, hotspot_x, hotspot_y, rgba) else {
            return;
        };
        while self.order.len() >= MAX_CACHED_CURSORS {
            if let Some(old_id) = self.order.pop_front() {
                if let Some(old_hc) = self.shapes.remove(&old_id) {
                    unsafe {
                        let _ = DestroyIcon(HICON(old_hc.0));
                    }
                }
            }
        }
        self.order.push_back(id);
        self.shapes.insert(id, hc);
    }

    pub fn set_current(&mut self, id: Option<u64>) {
        self.visible = id.is_some();
        self.current_id = id;
    }

    pub fn active_cursor(&self, locked: bool, cursor_forwarding: bool) -> Option<HCURSOR> {
        if locked || !self.visible {
            return None;
        }
        if cursor_forwarding {
            if let Some(id) = self.current_id {
                if let Some(&hc) = self.shapes.get(&id) {
                    return Some(hc);
                }
            }
        }
        self.arrow
    }

    pub fn apply_now(&self, locked: bool, cursor_forwarding: bool) {
        unsafe {
            let _ = SetCursor(self.active_cursor(locked, cursor_forwarding));
        }
    }
}

impl Default for CursorShapeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for CursorShapeCache {
    fn drop(&mut self) {
        for (_, hc) in self.shapes.drain() {
            unsafe {
                let _ = DestroyIcon(HICON(hc.0));
            }
        }
    }
}

/// Register the viewer HWND for unbuffered Raw Input relative mouse packets.
pub fn register_raw_mouse(hwnd: HWND) -> Result<()> {
    let dev = RAWINPUTDEVICE {
        usUsagePage: 0x01, // Generic Desktop Controls
        usUsage: 0x02,     // Mouse
        dwFlags: RAWINPUTDEVICE_FLAGS(0),
        hwndTarget: hwnd,
    };
    unsafe {
        RegisterRawInputDevices(&[dev], std::mem::size_of::<RAWINPUTDEVICE>() as u32)
            .context("RegisterRawInputDevices(mouse)")?;
    }
    Ok(())
}

/// Read raw relative `(dx, dy)` deltas from a `WM_INPUT` `lParam`.
pub fn parse_raw_mouse_delta(lparam: LPARAM) -> Option<(i32, i32)> {
    unsafe {
        let hraw = HRAWINPUT(lparam.0 as *mut c_void);
        let mut size = 0u32;
        let hdr_sz = std::mem::size_of::<RAWINPUTHEADER>() as u32;
        if GetRawInputData(hraw, RID_INPUT, None, &mut size, hdr_sz) != 0 || size == 0 {
            return None;
        }
        if (size as usize) < std::mem::size_of::<RAWINPUTHEADER>() || size > 4096 {
            return None;
        }
        let mut raw = RAWINPUT::default();
        let mut buf_sz = std::mem::size_of::<RAWINPUT>() as u32;
        if (size as usize) <= std::mem::size_of::<RAWINPUT>() {
            let copied = GetRawInputData(
                hraw,
                RID_INPUT,
                Some((&mut raw as *mut RAWINPUT).cast()),
                &mut buf_sz,
                hdr_sz,
            );
            if copied == u32::MAX {
                return None;
            }
        } else {
            let mut buf = vec![0u8; size as usize];
            let mut sz2 = size;
            if GetRawInputData(hraw, RID_INPUT, Some(buf.as_mut_ptr().cast()), &mut sz2, hdr_sz)
                == u32::MAX
            {
                return None;
            }
            raw = std::ptr::read_unaligned(buf.as_ptr().cast::<RAWINPUT>());
        }
        if raw.header.dwType != RIM_TYPEMOUSE.0 {
            return None;
        }
        let mouse = raw.data.mouse;
        if (mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0) != 0 {
            return None;
        }
        let dx = mouse.lLastX;
        let dy = mouse.lLastY;
        if dx == 0 && dy == 0 {
            None
        } else {
            Some((dx, dy))
        }
    }
}

/// Coordinates mouse mode policy, `HostMsg::MouseMode`, `ClipCursor`, and hidden OS cursor state.
pub struct PointerLockController {
    pub policy: MouseModePolicy,
    pub host_mode: MouseMode,
    pub locked: bool,
    show_cursor_hidden: bool,
}

impl PointerLockController {
    pub fn new() -> Self {
        Self {
            policy: MouseModePolicy::Auto,
            host_mode: MouseMode::Absolute,
            locked: false,
            show_cursor_hidden: false,
        }
    }

    pub fn effective_relative(&self) -> bool {
        match self.policy {
            MouseModePolicy::Auto => self.host_mode == MouseMode::Relative,
            MouseModePolicy::ForceAbsolute => false,
            MouseModePolicy::ForceRelative => true,
        }
    }

    pub fn cycle_policy(&mut self) -> MouseModePolicy {
        self.policy = match self.policy {
            MouseModePolicy::Auto => MouseModePolicy::ForceRelative,
            MouseModePolicy::ForceRelative => MouseModePolicy::ForceAbsolute,
            MouseModePolicy::ForceAbsolute => MouseModePolicy::Auto,
        };
        self.policy
    }

    pub fn policy_short_label(&self) -> &'static str {
        match self.policy {
            MouseModePolicy::Auto if self.host_mode == MouseMode::Relative => "Auto(Rel)",
            MouseModePolicy::Auto => "Auto(Abs)",
            MouseModePolicy::ForceRelative => "ForceRel",
            MouseModePolicy::ForceAbsolute => "ForceAbs",
        }
    }

    /// Reconcile Win32 `ClipCursor` + cursor visibility with `(forward_input, focused)`.
    pub fn sync_lock(&mut self, hwnd: HWND, forward_input: bool, focused: bool) {
        let should_lock = forward_input && focused && self.effective_relative();
        if should_lock && !self.locked {
            self.engage(hwnd);
        } else if !should_lock && self.locked {
            self.release();
        } else if should_lock && self.locked {
            let _ = clip_to_client(hwnd);
        }
    }

    pub fn engage(&mut self, hwnd: HWND) {
        if clip_to_client(hwnd).is_ok() {
            center_cursor_in_client(hwnd);
            if !self.show_cursor_hidden {
                unsafe {
                    while ShowCursor(false) >= 0 {}
                    let _ = SetCursor(None);
                }
                self.show_cursor_hidden = true;
            }
            self.locked = true;
        }
    }

    pub fn release(&mut self) {
        unsafe {
            let _ = ClipCursor(None);
            if self.show_cursor_hidden {
                while ShowCursor(true) < 0 {}
                self.show_cursor_hidden = false;
            }
        }
        self.locked = false;
    }
}

impl Default for PointerLockController {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PointerLockController {
    fn drop(&mut self) {
        self.release();
    }
}

pub fn clip_to_client(hwnd: HWND) -> Result<RECT> {
    let mut rc = RECT::default();
    unsafe {
        GetClientRect(hwnd, &mut rc).context("GetClientRect")?;
        let mut tl = POINT { x: rc.left, y: rc.top };
        let mut br = POINT { x: rc.right, y: rc.bottom };
        let _ = ClientToScreen(hwnd, &mut tl);
        let _ = ClientToScreen(hwnd, &mut br);
        let screen_rc = RECT {
            left: tl.x + 1,
            top: tl.y + 1,
            right: (br.x - 1).max(tl.x + 2),
            bottom: (br.y - 1).max(tl.y + 2),
        };
        ClipCursor(Some(&screen_rc)).context("ClipCursor")?;
        Ok(screen_rc)
    }
}

fn center_cursor_in_client(hwnd: HWND) {
    let mut rc = RECT::default();
    unsafe {
        if GetClientRect(hwnd, &mut rc).is_ok() {
            let mut center = POINT {
                x: (rc.left + rc.right) / 2,
                y: (rc.top + rc.bottom) / 2,
            };
            let _ = ClientToScreen(hwnd, &mut center);
            let _ = SetCursorPos(center.x, center.y);
        }
    }
}

/// Normalize Win32 `KBDLLHOOKSTRUCT` `(vk, scan_code, extended)` into Reach's Set-1 table coordinates.
pub fn normalize_ll_key(vk: u32, scan_code: u16, extended: bool) -> (u16, bool) {
    if vk == VK_LSHIFT.0 as u32 {
        (0x2A, false)
    } else if vk == VK_RSHIFT.0 as u32 {
        (0x36, false)
    } else if vk == VK_LCONTROL.0 as u32 {
        (0x1D, false)
    } else if vk == VK_RCONTROL.0 as u32 {
        (0x1D, true)
    } else if vk == VK_LMENU.0 as u32 {
        (0x38, false)
    } else if vk == VK_RMENU.0 as u32 {
        (0x38, true)
    } else if vk == VK_LWIN.0 as u32 {
        (0x5B, true)
    } else if vk == VK_RWIN.0 as u32 {
        (0x5C, true)
    } else {
        (scan_code & 0xFF, extended)
    }
}

struct HookContext {
    hwnd_raw: usize,
    tx: mpsc::Sender<(u16, bool)>,
    notify_hwnd: usize,
    notify_msg: u32,
}

static LL_HOOK_CTX: Mutex<Option<HookContext>> = Mutex::new(None);

fn is_reach_hotkey(vk: u32) -> bool {
    matches!(
        vk,
        0x41 /* A */ | 0x46 /* F */ | 0x49 /* I */ | 0x4B /* K */ | 0x4D /* M */
            | 0x50 /* P */ | 0x52 /* R */ | 0x53 /* S */ | 0x5A /* Z */
    )
}

unsafe extern "system" fn ll_keyboard_proc(ncode: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if ncode == HC_ACTION as i32 && lparam.0 != 0 {
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let injected = (kb.flags.0 & LLKHF_INJECTED.0) != 0;
        if !injected {
            let fg = GetForegroundWindow().0 as usize;
            let guard = LL_HOOK_CTX.lock().ok();
            if let Some(Some(ctx)) = guard.as_deref() {
                if fg == ctx.hwnd_raw {
                    let ctrl = GetAsyncKeyState(VK_CONTROL.0 as i32) < 0;
                    let alt = GetAsyncKeyState(VK_MENU.0 as i32) < 0;
                    if ctrl && alt && is_reach_hotkey(kb.vkCode) {
                        // Never swallow Reach's own hotkeys (e.g., Ctrl+Alt+K/Z).
                        return CallNextHookEx(None, ncode, wparam, lparam);
                    }
                    let msg = wparam.0 as u32;
                    let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
                    let ext = (kb.flags.0 & LLKHF_EXTENDED.0) != 0;
                    let (sc, is_ext) = normalize_ll_key(kb.vkCode, kb.scanCode as u16, ext);
                    if let Some(hid) = win_scancode_to_hid(sc, is_ext) {
                        let _ = ctx.tx.send((hid, down));
                        let hwnd = HWND(ctx.notify_hwnd as *mut c_void);
                        let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                            Some(hwnd),
                            ctx.notify_msg,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                    return LRESULT(1);
                }
            }
        }
    }
    CallNextHookEx(None, ncode, wparam, lparam)
}

/// Scoped `WH_KEYBOARD_LL` manager for Forward-All mode (`Win`, `Alt+Tab`, system chords).
pub struct LlKeyboardHook {
    hook: Option<HHOOK>,
}

impl LlKeyboardHook {
    pub fn new() -> Self {
        Self { hook: None }
    }

    pub fn is_installed(&self) -> bool {
        self.hook.is_some()
    }

    pub fn install(
        &mut self,
        hwnd: HWND,
        notify_msg: u32,
        tx: mpsc::Sender<(u16, bool)>,
    ) -> Result<()> {
        if self.hook.is_some() {
            return Ok(());
        }
        if let Ok(mut g) = LL_HOOK_CTX.lock() {
            *g = Some(HookContext {
                hwnd_raw: hwnd.0 as usize,
                tx,
                notify_hwnd: hwnd.0 as usize,
                notify_msg,
            });
        }
        let hhook = unsafe {
            SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), None, 0)
                .context("SetWindowsHookExW(WH_KEYBOARD_LL)")?
        };
        self.hook = Some(hhook);
        Ok(())
    }

    pub fn uninstall(&mut self) {
        if let Some(hhook) = self.hook.take() {
            unsafe {
                let _ = UnhookWindowsHookEx(hhook);
            }
        }
        if let Ok(mut g) = LL_HOOK_CTX.lock() {
            *g = None;
        }
    }
}

impl Default for LlKeyboardHook {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for LlKeyboardHook {
    fn drop(&mut self) {
        self.uninstall();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_rel_history_packs_redundant_deltas_and_clamps() {
        let mut hist = MouseRelHistory::new();
        assert!(hist.push_delta(0, 0).is_none());

        let r1 = hist.push_delta(5, -3).unwrap();
        assert_eq!(r1.newest_seq, 1);
        assert_eq!(r1.deltas, vec![(5, -3)]);

        let r2 = hist.push_delta(-2, 7).unwrap();
        assert_eq!(r2.newest_seq, 2);
        assert_eq!(r2.deltas, vec![(-2, 7), (5, -3)]);

        let big = hist.push_delta(40_000, -40_000).unwrap();
        assert_eq!(big.deltas[0], (i16::MAX, i16::MIN));

        for i in 0..20 {
            let r = hist.push_delta(1, i).unwrap();
            assert!(r.deltas.len() <= MouseRel::MAX_DELTAS);
        }
    }

    #[test]
    fn rgba_to_hcursor_creates_and_destroys_cleanly() {
        let rgba = vec![255u8; 16 * 16 * 4];
        let hc = rgba_to_hcursor(16, 16, 4, 4, &rgba).expect("rgba_to_hcursor");
        assert!(!hc.is_invalid());
        unsafe {
            let _ = DestroyIcon(HICON(hc.0));
        }
    }

    #[test]
    fn normalize_ll_key_maps_win_and_shift_modifiers_to_hid() {
        let (sc_lwin, ext_lwin) = normalize_ll_key(VK_LWIN.0 as u32, 0x5B, false);
        assert_eq!(win_scancode_to_hid(sc_lwin, ext_lwin), Some(0xE3));

        let (sc_rshift, ext_rshift) = normalize_ll_key(VK_RSHIFT.0 as u32, 0x36, true);
        assert_eq!(win_scancode_to_hid(sc_rshift, ext_rshift), Some(0xE5));

        let (sc_rctrl, ext_rctrl) = normalize_ll_key(VK_RCONTROL.0 as u32, 0x1D, false);
        assert_eq!(win_scancode_to_hid(sc_rctrl, ext_rctrl), Some(0xE4));
    }
}
