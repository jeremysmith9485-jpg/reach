#![allow(unsafe_op_in_unsafe_fn)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::win::capture::monitor_rect_for_device;
use crate::win::vdd::wide;

const WM_REACH_APPLY_MODE: u32 = WM_USER + 1;
const WM_REACH_CLOSE: u32 = WM_USER + 2;

struct SharedCard {
    target_device: String,
    fullscreen: bool,
    hwnd_raw: isize,
    last_rect: RECT,
    start: Instant,
    frames: u64,
}

pub struct TestCardController {
    shared: Arc<Mutex<SharedCard>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TestCardController {
    pub fn start(target_device: String) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let rect = monitor_rect_for_device(&target_device);
        let shared = Arc::new(Mutex::new(SharedCard {
            target_device,
            fullscreen: false,
            hwnd_raw: 0,
            last_rect: rect,
            start: Instant::now(),
            frames: 0,
        }));
        let shared_c = shared.clone();
        let stop_c = stop.clone();
        let thread = std::thread::Builder::new()
            .name("reach-vdd-test-card".into())
            .spawn(move || run_card_window(shared_c, stop_c))
            .ok();
        Self { shared, stop, thread }
    }

    pub fn set_fullscreen(&self, fs: bool) {
        let hwnd_raw = {
            let mut g = self.shared.lock().unwrap();
            if g.fullscreen == fs {
                return;
            }
            g.fullscreen = fs;
            g.hwnd_raw
        };
        if hwnd_raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd_raw as *mut _)),
                    WM_REACH_APPLY_MODE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let hwnd_raw = self.shared.lock().map(|g| g.hwnd_raw).unwrap_or(0);
        if hwnd_raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd_raw as *mut _)),
                    WM_REACH_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for TestCardController {
    fn drop(&mut self) {
        self.stop();
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = &*(lparam.0 as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Mutex<SharedCard>;
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_REACH_CLOSE => {
            let _ = DestroyWindow(hwnd);
            return LRESULT(0);
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        WM_REACH_APPLY_MODE => {
            if !ptr.is_null() {
                apply_placement(hwnd, &*ptr);
            }
            return LRESULT(0);
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if !ptr.is_null() {
                paint_card(hwnd, hdc, &*ptr);
            }
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

unsafe fn apply_placement(hwnd: HWND, shared: &Mutex<SharedCard>) {
    let (fs, rect) = {
        let mut g = shared.lock().unwrap();
        let rect = monitor_rect_for_device(&g.target_device);
        g.last_rect = rect;
        (g.fullscreen, rect)
    };
    let mw = (rect.right - rect.left).max(320);
    let mh = (rect.bottom - rect.top).max(240);

    if fs {
        SetWindowLongW(hwnd, GWL_STYLE, (WS_POPUP | WS_VISIBLE).0 as i32);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            rect.left,
            rect.top,
            mw,
            mh,
            SWP_FRAMECHANGED | SWP_SHOWWINDOW,
        );
        let _ = SetForegroundWindow(hwnd);
    } else {
        let ww = (mw * 3 / 4).clamp(480, 1280);
        let wh = (mh * 3 / 4).clamp(320, 720);
        let wx = rect.left + (mw - ww) / 2;
        let wy = rect.top + (mh - wh) / 2;
        SetWindowLongW(hwnd, GWL_STYLE, (WS_OVERLAPPEDWINDOW | WS_VISIBLE).0 as i32);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            wx,
            wy,
            ww,
            wh,
            SWP_FRAMECHANGED | SWP_SHOWWINDOW | SWP_NOACTIVATE,
        );
    }
}

unsafe fn paint_card(hwnd: HWND, hdc: HDC, shared: &Mutex<SharedCard>) {
    let mut cr = RECT::default();
    if GetClientRect(hwnd, &mut cr).is_err() {
        return;
    }
    let w = (cr.right - cr.left).max(1);
    let h = (cr.bottom - cr.top).max(1);

    let (fs, mon_w, mon_h, frame_no, elapsed_s) = {
        let mut g = shared.lock().unwrap();
        g.frames += 1;
        (
            g.fullscreen,
            g.last_rect.right - g.last_rect.left,
            g.last_rect.bottom - g.last_rect.top,
            g.frames,
            g.start.elapsed().as_secs_f64(),
        )
    };

    let mem_dc = CreateCompatibleDC(Some(hdc));
    let bmp = CreateCompatibleBitmap(hdc, w, h);
    let old = SelectObject(mem_dc, bmp.into());

    let bg = CreateSolidBrush(COLORREF(if fs { 0x00_26_1A_3B } else { 0x00_2B_1F_16 }));
    FillRect(mem_dc, &cr, bg);
    let _ = DeleteObject(bg.into());

    // Moving 60fps test bar so any frame pacing hitch is obvious.
    let bar_w = (w / 7).max(40);
    let pos = (((elapsed_s * 540.0) as i32) % (w + bar_w)) - bar_w;
    let bar_rect = RECT {
        left: pos.max(0),
        top: (h * 2 / 3).min(h - 24),
        right: (pos + bar_w).min(w),
        bottom: ((h * 2 / 3) + 36).min(h),
    };
    let bar_brush = CreateSolidBrush(COLORREF(if fs { 0x00_50_B0_FF } else { 0x00_70_DC_50 }));
    FillRect(mem_dc, &bar_rect, bar_brush);
    let _ = DeleteObject(bar_brush.into());

    SetBkMode(mem_dc, TRANSPARENT);
    SetTextColor(mem_dc, COLORREF(0x00_FF_FF_FF));

    let lines = [
        format!("REACH VIRTUAL DISPLAY TEST CARD  |  {mon_w} x {mon_h}"),
        format!(
            "Mode: {}  |  Card Frame #{frame_no}  |  Time: {elapsed_s:.2}s",
            if fs { "FULLSCREEN GAME SIM (Freeze Active)" } else { "Desktop Window (Live Resize)" }
        ),
        "Resize the Stream Viewer window to verify host mode switching, or toggle Fullscreen Sim.".to_string(),
    ];
    for (idx, line) in lines.iter().enumerate() {
        let mut txt = wide(line);
        txt.pop(); // TextOutW takes slice without NUL
        let _ = TextOutW(mem_dc, 28, 28 + (idx as i32) * 28, &txt);
    }

    let _ = BitBlt(hdc, 0, 0, w, h, Some(mem_dc), 0, 0, SRCCOPY);
    SelectObject(mem_dc, old);
    let _ = DeleteObject(bmp.into());
    let _ = DeleteDC(mem_dc);
}

fn run_card_window(shared: Arc<Mutex<SharedCard>>, stop: Arc<AtomicBool>) {
    unsafe {
        let hinst = GetModuleHandleW(PCWSTR::null()).unwrap_or_default();
        let cls_name = w!("ReachTestCardWnd");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: cls_name,
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);

        let shared_ptr: *const Mutex<SharedCard> = Arc::as_ptr(&shared);
        let mon = shared.lock().unwrap().last_rect;
        let mw = (mon.right - mon.left).max(640);
        let mh = (mon.bottom - mon.top).max(480);
        let ww = (mw * 3 / 4).clamp(480, 1280);
        let wh = (mh * 3 / 4).clamp(320, 720);

        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            cls_name,
            w!("Reach Virtual Display Test Card"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            mon.left + (mw - ww) / 2,
            mon.top + (mh - wh) / 2,
            ww,
            wh,
            None,
            None,
            Some(hinst.into()),
            Some(shared_ptr.cast()),
        ) else {
            tracing::warn!("CreateWindowExW failed for ReachTestCardWnd");
            return;
        };

        shared.lock().unwrap().hwnd_raw = hwnd.0 as isize;
        let mut msg = MSG::default();
        let mut last_rect_check = Instant::now();

        while !stop.load(Ordering::Relaxed) {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if stop.load(Ordering::Relaxed) {
                break;
            }
            if last_rect_check.elapsed() >= Duration::from_millis(500) {
                last_rect_check = Instant::now();
                let (dev, prev, fs) = {
                    let g = shared.lock().unwrap();
                    (g.target_device.clone(), g.last_rect, g.fullscreen)
                };
                let cur = monitor_rect_for_device(&dev);
                if cur != prev || (fs && GetForegroundWindow() != hwnd) {
                    apply_placement(hwnd, &shared);
                }
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
            std::thread::sleep(Duration::from_millis(16));
        }

        if let Ok(mut g) = shared.lock() {
            g.hwnd_raw = 0;
        }
    }
}
