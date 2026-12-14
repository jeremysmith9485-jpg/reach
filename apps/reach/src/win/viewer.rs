#![allow(dead_code, unsafe_op_in_unsafe_fn)]

use std::collections::HashSet;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use eframe::egui;
use hdrhistogram::Histogram;
use iroh::{EndpointAddr, EndpointId, RelayUrl, TransportAddr};
use reach_input::win_scancode_to_hid;
use reach_media::audio::{peak_dbfs, AudioOpusDecoder};
use reach_media::presenter_assets::{compute_aspect_fit_rect, render_stats_overlay, StatsOverlayData};
use reach_media::{create_decoder_with_d3d11, supported_client_codecs, DecodedFrame};
use reach_net::fec::Reassembler;
use reach_net::hosts::{PerHostSettings, PresentationMode};
use reach_net::ticket::ConnectionTicket;
use reach_proto::control::{
    encode_frame, ClientCaps, ClientMsg, Codec, DisplayRequest, DragFileMeta, FrameDecoder,
    HostMsg, MouseButton,
};
use reach_proto::datagram::{self, AudioHeader, DatagramKind, MouseAbs};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::Gdi::ValidateRect;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_MENU};
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, DragQueryPoint, HDROP};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::state::SharedHandle;
use crate::win::audio::WasapiPlayer;
use crate::win::d3d11_presenter::D3D11Presenter;
use crate::win::test_card::TestCardController;

const WM_APP_FRAME: u32 = WM_APP + 1;
const WM_APP_STATS: u32 = WM_APP + 2;
const WM_APP_CLOSE: u32 = WM_APP + 3;
const TIMER_TICK_ID: usize = 1;

enum ToNet {
    Ctrl(ClientMsg),
    MouseAbs(MouseAbs),
    MuteSpeakers(bool),
}

#[derive(Clone)]
struct ViewerShared {
    base_title: String,
    is_local_loopback: bool,
    connected: bool,
    error: Option<String>,
    decoder_name: String,
    codec: Option<Codec>,
    stream_size: (u32, u32),
    resize_frozen: bool,
    fps: u64,
    decode_p50_ms: f64,
    decode_p99_ms: f64,
    rtt_ms: f64,
    fec_recovered: u64,
    frames_lost: u64,
    audio_pkts_s: u64,
    audio_peak_dbfs: f32,
    path: crate::net_cfg::PathSummary,
    stats_line: String,
    overlay_dirty: bool,
}

impl Default for ViewerShared {
    fn default() -> Self {
        Self {
            base_title: "Reach Stream Viewer".into(),
            is_local_loopback: false,
            connected: false,
            error: None,
            decoder_name: "init".into(),
            codec: None,
            stream_size: (0, 0),
            resize_frozen: false,
            fps: 0,
            decode_p50_ms: 0.0,
            decode_p99_ms: 0.0,
            rtt_ms: 0.0,
            fec_recovered: 0,
            frames_lost: 0,
            audio_pkts_s: 0,
            audio_peak_dbfs: -120.0,
            path: Default::default(),
            stats_line: "Connecting...".into(),
            overlay_dirty: true,
        }
    }
}

pub struct WinViewerController {
    hwnd_raw: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    to_net: mpsc::Sender<ToNet>,
    win_thread: Option<std::thread::JoinHandle<()>>,
    net_thread: Option<std::thread::JoinHandle<()>>,
}

impl WinViewerController {
    pub fn start(
        ticket: ConnectionTicket,
        is_local_loopback: bool,
        prefs: PerHostSettings,
        target_device: String,
        shared: SharedHandle,
        ctx: egui::Context,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let hwnd_raw = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel::<ToNet>();
        let latest_frame: Arc<Mutex<Option<DecodedFrame>>> = Arc::new(Mutex::new(None));
        let (dev_tx, dev_rx) = mpsc::sync_channel::<Option<ID3D11Device>>(1);

        let base_title = if is_local_loopback {
            format!("Reach Local Test Viewer — {}", ticket.host_name)
        } else {
            format!("Reach — {}", ticket.host_name)
        };

        let v_shared = Arc::new(Mutex::new(ViewerShared {
            base_title: base_title.clone(),
            is_local_loopback,
            ..Default::default()
        }));

        if let Ok(mut g) = shared.lock() {
            g.viewer_open = true;
            g.streaming_client = true;
            g.client_status_line = format!("Connecting to {}...", ticket.host_name);
        }

        let mute_initial = is_local_loopback || !prefs.audio_enabled;
        let test_card = if is_local_loopback {
            Some(TestCardController::start(target_device))
        } else {
            None
        };

        let stop_win = stop.clone();
        let closed_win = closed.clone();
        let vs_win = v_shared.clone();
        let shared_win = shared.clone();
        let to_net_win = tx.clone();
        let latest_win = latest_frame.clone();
        let hwnd_win = hwnd_raw.clone();
        let ctx_win = ctx.clone();
        let prefs_win = prefs.clone();

        let win_thread = std::thread::Builder::new()
            .name("reach-win-d3d11-window".into())
            .spawn(move || {
                if let Err(e) = run_d3d11_window(
                    base_title,
                    is_local_loopback,
                    prefs_win,
                    mute_initial,
                    test_card,
                    stop_win.clone(),
                    closed_win.clone(),
                    vs_win.clone(),
                    shared_win.clone(),
                    to_net_win,
                    latest_win,
                    hwnd_win,
                    dev_tx,
                    ctx_win.clone(),
                ) {
                    tracing::error!("D3D11 viewer window failed: {e:#}");
                    if let Ok(mut sg) = shared_win.lock() {
                        sg.client_status_line = format!("D3D11 viewer error: {e:#}");
                    }
                }
                stop_win.store(true, Ordering::Relaxed);
                closed_win.store(true, Ordering::Relaxed);
                if let Ok(mut sg) = shared_win.lock() {
                    sg.viewer_open = false;
                    sg.streaming_client = false;
                }
                ctx_win.request_repaint();
            })
            .ok();

        let stop_net = stop.clone();
        let closed_net = closed.clone();
        let vs_net = v_shared.clone();
        let shared_net = shared.clone();
        let hwnd_net = hwnd_raw.clone();
        let latest_net = latest_frame.clone();
        let ctx_net = ctx.clone();

        let net_thread = std::thread::Builder::new()
            .name("reach-win-viewer".into())
            .spawn(move || {
                let rt = match tokio::runtime::Runtime::new() {
                    Ok(r) => r,
                    Err(e) => {
                        if let Ok(mut g) = vs_net.lock() {
                            g.error = Some(format!("{e:#}"));
                        }
                        closed_net.store(true, Ordering::Relaxed);
                        return;
                    }
                };
                if let Err(e) = rt.block_on(run_viewer_client(
                    ticket,
                    is_local_loopback,
                    prefs,
                    mute_initial,
                    rx,
                    dev_rx,
                    latest_net,
                    hwnd_net.clone(),
                    stop_net.clone(),
                    closed_net.clone(),
                    vs_net.clone(),
                    shared_net.clone(),
                    ctx_net.clone(),
                )) {
                    tracing::warn!("Windows viewer exited: {e:#}");
                    if let Ok(mut g) = vs_net.lock() {
                        g.error = Some(format!("{e:#}"));
                        g.stats_line = format!("Disconnected: {e}");
                        g.overlay_dirty = true;
                    }
                    if let Ok(mut sg) = shared_net.lock() {
                        sg.client_status_line = format!("Viewer disconnected: {e}");
                    }
                }
                let raw = hwnd_net.load(Ordering::Relaxed);
                if raw != 0 {
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(raw as *mut c_void)),
                            WM_APP_CLOSE,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
                if let Ok(mut sg) = shared_net.lock() {
                    sg.streaming_client = false;
                    sg.viewer_open = false;
                }
                ctx_net.request_repaint();
            })
            .ok();

        Self {
            hwnd_raw,
            stop,
            closed,
            to_net: tx,
            win_thread,
            net_thread,
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.closed.store(true, Ordering::Relaxed);
        let _ = self.to_net.send(ToNet::Ctrl(ClientMsg::ReleaseAll));
        let _ = self.to_net.send(ToNet::Ctrl(ClientMsg::Goodbye));
        let raw = self.hwnd_raw.load(Ordering::Relaxed);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(raw as *mut c_void)),
                    WM_APP_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
        if let Some(t) = self.win_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.net_thread.take() {
            let _ = t.join();
        }
    }

    /// Native Win32 window runs its own D3D11 loop; nothing to draw inside `egui`.
    pub fn show_viewport(&mut self, _ctx: &egui::Context, _shared: &SharedHandle) {}
}

impl Drop for WinViewerController {
    fn drop(&mut self) {
        self.stop();
    }
}

struct WindowState {
    hwnd: HWND,
    presenter: D3D11Presenter,
    stop: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    vs: Arc<Mutex<ViewerShared>>,
    shared: SharedHandle,
    to_net: mpsc::Sender<ToNet>,
    latest_frame: Arc<Mutex<Option<DecodedFrame>>>,
    is_local_loopback: bool,
    live_resize: bool,
    forward_input: bool,
    mute_speakers: bool,
    show_overlay: bool,
    simulate_fullscreen: bool,
    test_card: Option<TestCardController>,
    last_phys: (u32, u32),
    last_sent_req: Option<DisplayRequest>,
    last_resize_at: Option<Instant>,
    abs_seq: u32,
    held_keys: HashSet<u16>,
    last_title: String,
    egui_ctx: egui::Context,
}

impl WindowState {
    fn sync_overlay_and_title(&mut self, force_overlay: bool) {
        let Ok(mut g) = self.vs.lock() else { return };
        let need_ov = force_overlay || g.overlay_dirty;
        let snap = g.clone();
        if need_ov {
            g.overlay_dirty = false;
        }
        drop(g);

        let mode_lbl = self.presenter.present_mode_label();
        let color_lbl = self.presenter.color_path_label();
        let new_title = format!(
            "{} | {} | {} | {} fps | {}{}  (Ctrl+Alt: S=stats P=tearing I/Z=input A=mute R=resize)",
            snap.base_title,
            mode_lbl,
            color_lbl,
            snap.fps,
            if self.forward_input { "Input:ON" } else { "Input:OFF" },
            if self.mute_speakers { " [Muted]" } else { "" },
        );
        if new_title != self.last_title {
            self.last_title = new_title.clone();
            let wide: Vec<u16> = new_title.encode_utf16().chain(Some(0)).collect();
            unsafe {
                let _ = SetWindowTextW(self.hwnd, PCWSTR(wide.as_ptr()));
            }
        }

        if need_ov {
            let path_label = if let Some(err) = &snap.error {
                format!("ERR: {err}")
            } else if snap.path.is_known() {
                snap.path.short_badge.clone()
            } else if snap.connected {
                "CONNECTED".into()
            } else {
                "CONNECTING".into()
            };
            let audio_label = if self.mute_speakers {
                "Muted (Ctrl+Alt+A)".into()
            } else {
                format!("{} pkt/s ({:.1} dBFS)", snap.audio_pkts_s, snap.audio_peak_dbfs)
            };
            let ov_data = StatsOverlayData {
                path_label,
                is_direct: matches!(snap.path.kind, crate::net_cfg::PathKind::Direct),
                presenter_label: "D3D11".into(),
                present_mode_label: mode_lbl.into(),
                low_latency_mode: self.presenter.presentation_mode() == PresentationMode::LowestLatency,
                color_path_label: color_lbl.into(),
                decoder_name: snap.decoder_name.clone(),
                codec_label: snap
                    .codec
                    .map(|c| format!("{c:?}").to_uppercase())
                    .unwrap_or_else(|| "--".into()),
                width: snap.stream_size.0,
                height: snap.stream_size.1,
                fps: snap.fps as u32,
                dec_p50_ms: snap.decode_p50_ms,
                dec_p99_ms: snap.decode_p99_ms,
                rtt_ms: snap.rtt_ms,
                fec_recovered: snap.fec_recovered,
                fec_lost: snap.frames_lost,
                audio_label,
                mouse_mode_label: if self.forward_input {
                    "Abs (Input ON)".into()
                } else {
                    "Paused (Ctrl+Alt+I)".into()
                },
                resize_frozen: snap.resize_frozen,
            };
            let surf = render_stats_overlay(&ov_data);
            let _ = self.presenter.update_overlay(&surf);
        }
    }

    fn preserve_aspect(&self) -> bool {
        self.vs.lock().map(|g| g.resize_frozen).unwrap_or(false)
    }

    fn video_rect_px(&self) -> (f32, f32, f32, f32) {
        let (ww, wh) = self.presenter.size();
        let (sw, sh) = self.vs.lock().map(|g| g.stream_size).unwrap_or((ww, wh));
        let r = compute_aspect_fit_rect(sw, sh, ww, wh, self.preserve_aspect());
        let fw = ww.max(1) as f32;
        let fh = wh.max(1) as f32;
        let left = r[0] * fw;
        let top = r[1] * fh;
        let w = ((r[2] - r[0]) * fw).max(1.0);
        let h = ((r[3] - r[1]) * fh).max(1.0);
        (left, top, w, h)
    }

    fn map_point_norm(&self, x: i32, y: i32) -> (u16, u16) {
        let (l, t, w, h) = self.video_rect_px();
        let nx = ((x as f32 - l) / w).clamp(0.0, 1.0);
        let ny = ((y as f32 - t) / h).clamp(0.0, 1.0);
        ((nx * 65535.0) as u16, (ny * 65535.0) as u16)
    }

    fn release_held(&mut self) {
        if !self.held_keys.is_empty() {
            self.held_keys.clear();
            let _ = self.to_net.send(ToNet::Ctrl(ClientMsg::ReleaseAll));
        }
    }

    fn present_now(&mut self) {
        self.sync_overlay_and_title(false);
        let _ = self.presenter.present(self.preserve_aspect(), self.show_overlay);
    }
}

fn run_d3d11_window(
    base_title: String,
    is_local_loopback: bool,
    prefs: PerHostSettings,
    mute_initial: bool,
    test_card: Option<TestCardController>,
    stop: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    vs: Arc<Mutex<ViewerShared>>,
    shared: SharedHandle,
    to_net: mpsc::Sender<ToNet>,
    latest_frame: Arc<Mutex<Option<DecodedFrame>>>,
    hwnd_raw: Arc<AtomicUsize>,
    dev_tx: mpsc::SyncSender<Option<ID3D11Device>>,
    egui_ctx: egui::Context,
) -> Result<()> {
    let class_name = w!("ReachD3D11ViewerWindow");
    let hinstance = unsafe { HINSTANCE(GetModuleHandleW(None)?.0) };
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW)? };
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW | CS_OWNDC,
        lpfnWndProc: Some(viewer_wnd_proc),
        hInstance: hinstance,
        hCursor: cursor,
        lpszClassName: class_name,
        ..Default::default()
    };
    unsafe {
        RegisterClassExW(&wc);
    }

    let style = WS_OVERLAPPEDWINDOW | WS_VISIBLE;
    let init_w = 1280i32;
    let init_h = 720i32;
    let title_w: Vec<u16> = base_title.encode_utf16().chain(Some(0)).collect();
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class_name,
            PCWSTR(title_w.as_ptr()),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            init_w,
            init_h,
            None,
            None,
            Some(hinstance),
            None,
        )
        .context("CreateWindowExW for D3D11 viewer")?
    };

    // Adjust outer frame size using actual monitor DPI so client area starts near 1280x720.
    unsafe {
        let dpi = GetDpiForWindow(hwnd).max(96);
        let mut rc = RECT { left: 0, top: 0, right: init_w, bottom: init_h };
        if AdjustWindowRectExForDpi(&mut rc, style, false, WINDOW_EX_STYLE::default(), dpi).is_ok() {
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                rc.right - rc.left,
                rc.bottom - rc.top,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        DragAcceptFiles(hwnd, true);
    }

    let mut cr = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut cr);
    }
    let cw = (cr.right - cr.left).max(64) as u32;
    let ch = (cr.bottom - cr.top).max(64) as u32;

    let presenter = match D3D11Presenter::new(hwnd, cw, ch, prefs.presentation) {
        Ok(p) => p,
        Err(e) => {
            let _ = dev_tx.try_send(None);
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return Err(e);
        }
    };
    let _ = dev_tx.try_send(Some(presenter.device()));

    let mut state = Box::new(WindowState {
        hwnd,
        presenter,
        stop: stop.clone(),
        closed: closed.clone(),
        vs,
        shared,
        to_net,
        latest_frame,
        is_local_loopback,
        live_resize: prefs.live_resize,
        forward_input: !is_local_loopback,
        mute_speakers: mute_initial,
        show_overlay: true,
        simulate_fullscreen: false,
        test_card,
        last_phys: (cw, ch),
        last_sent_req: None,
        last_resize_at: None,
        abs_seq: 0,
        held_keys: HashSet::new(),
        last_title: String::new(),
        egui_ctx,
    });
    state.sync_overlay_and_title(true);
    let _ = state.presenter.present(false, true);

    let state_ptr = Box::into_raw(state);
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
        hwnd_raw.store(hwnd.0 as usize, Ordering::Relaxed);
        SetTimer(Some(hwnd), TIMER_TICK_ID, 50, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = KillTimer(Some(hwnd), TIMER_TICK_ID);
        hwnd_raw.store(0, Ordering::Relaxed);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let mut boxed = Box::from_raw(state_ptr);
        if let Some(mut tc) = boxed.test_card.take() {
            tc.stop();
        }
        drop(boxed);
    }
    Ok(())
}

extern "system" fn viewer_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowState;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let st = &mut *ptr;

        match msg {
            WM_APP_FRAME => {
                let frame = st.latest_frame.lock().ok().and_then(|mut g| g.take());
                if let Some(f) = frame {
                    if let Err(e) = st.presenter.upload_frame(&f) {
                        tracing::warn!("D3D11 upload_frame error: {e:#}");
                    }
                    st.present_now();
                }
                LRESULT(0)
            }
            WM_APP_STATS => {
                st.sync_overlay_and_title(true);
                st.present_now();
                LRESULT(0)
            }
            WM_APP_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let _ = ValidateRect(Some(hwnd), None);
                st.present_now();
                LRESULT(0)
            }
            WM_SIZE => {
                // SIZE_MINIMIZED == 1
                if wparam.0 != 1 {
                    let w = (lparam.0 & 0xFFFF) as u32;
                    let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
                    let cw = (w & !1).clamp(320, 7680);
                    let ch = (h & !1).clamp(240, 4320);
                    if st.presenter.resize(cw, ch).is_ok() {
                        if st.live_resize && (cw, ch) != st.last_phys {
                            st.last_phys = (cw, ch);
                            st.last_resize_at = Some(Instant::now());
                        }
                        st.present_now();
                    }
                }
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let rect = &*(lparam.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                LRESULT(0)
            }
            WM_TIMER => {
                if st.stop.load(Ordering::Relaxed) {
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }
                if let Some(at) = st.last_resize_at {
                    if at.elapsed() >= Duration::from_millis(250) {
                        st.last_resize_at = None;
                        let dpi = GetDpiForWindow(hwnd).max(96);
                        let scale_permille = ((dpi as f32 / 96.0) * 1000.0).round() as u16;
                        let req = DisplayRequest {
                            width: st.last_phys.0,
                            height: st.last_phys.1,
                            scale_permille,
                            refresh_mhz: 60_000,
                        };
                        if st.last_sent_req != Some(req) {
                            st.last_sent_req = Some(req);
                            let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::Resize(req)));
                        }
                    }
                }
                LRESULT(0)
            }
            WM_KILLFOCUS => {
                st.release_held();
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                if st.forward_input {
                    let x = (lparam.0 & 0xFFFF) as i16 as i32;
                    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                    let (nx, ny) = st.map_point_norm(x, y);
                    st.abs_seq = st.abs_seq.wrapping_add(1);
                    let _ = st.to_net.send(ToNet::MouseAbs(MouseAbs {
                        seq: st.abs_seq,
                        x: nx,
                        y: ny,
                    }));
                }
                LRESULT(0)
            }
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
            | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
                if st.forward_input {
                    let (btn, down) = match msg {
                        WM_LBUTTONDOWN => (MouseButton::Left, true),
                        WM_LBUTTONUP => (MouseButton::Left, false),
                        WM_RBUTTONDOWN => (MouseButton::Right, true),
                        WM_RBUTTONUP => (MouseButton::Right, false),
                        WM_MBUTTONDOWN => (MouseButton::Middle, true),
                        WM_MBUTTONUP => (MouseButton::Middle, false),
                        WM_XBUTTONDOWN | WM_XBUTTONUP => {
                            let xb = (wparam.0 >> 16) & 0xFFFF;
                            let b = if xb == 1 { MouseButton::Back } else { MouseButton::Forward };
                            (b, msg == WM_XBUTTONDOWN)
                        }
                        _ => unreachable!(),
                    };
                    let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::Button { button: btn, down }));
                }
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                if st.forward_input {
                    let dy = ((wparam.0 >> 16) as u16 as i16) as i32;
                    if dy != 0 {
                        let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::Scroll { dx: 0, dy }));
                    }
                }
                LRESULT(0)
            }
            WM_MOUSEHWHEEL => {
                if st.forward_input {
                    let dx = ((wparam.0 >> 16) as u16 as i16) as i32;
                    if dx != 0 {
                        let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::Scroll { dx, dy: 0 }));
                    }
                }
                LRESULT(0)
            }
            WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
                let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
                let repeat = down && ((lparam.0 >> 30) & 1) != 0;
                let vk = wparam.0 as u32;
                let sc = ((lparam.0 >> 16) & 0xFF) as u16;
                let ext = ((lparam.0 >> 24) & 1) != 0;

                let ctrl_down = GetKeyState(VK_CONTROL.0 as i32) < 0;
                let alt_down = GetKeyState(VK_MENU.0 as i32) < 0;
                if ctrl_down && alt_down && down && !repeat {
                    let handled = match vk {
                        0x53 => {
                            // Ctrl+Alt+S -> Stats Overlay
                            st.show_overlay = !st.show_overlay;
                            st.present_now();
                            true
                        }
                        0x50 => {
                            // Ctrl+Alt+P -> PresentationMode (Tearing / VSync)
                            let next = match st.presenter.presentation_mode() {
                                PresentationMode::LowestLatency => PresentationMode::Smooth,
                                PresentationMode::Smooth => PresentationMode::LowestLatency,
                            };
                            st.presenter.set_presentation_mode(next);
                            st.sync_overlay_and_title(true);
                            st.present_now();
                            true
                        }
                        0x49 => {
                            // Ctrl+Alt+I -> Toggle input forwarding
                            st.forward_input = !st.forward_input;
                            if !st.forward_input {
                                st.release_held();
                            }
                            st.sync_overlay_and_title(true);
                            st.present_now();
                            true
                        }
                        0x5A => {
                            // Ctrl+Alt+Z -> Pause input & release all keys
                            st.forward_input = false;
                            st.release_held();
                            st.sync_overlay_and_title(true);
                            st.present_now();
                            true
                        }
                        0x41 => {
                            // Ctrl+Alt+A -> Mute/Unmute speakers
                            st.mute_speakers = !st.mute_speakers;
                            let _ = st.to_net.send(ToNet::MuteSpeakers(st.mute_speakers));
                            st.sync_overlay_and_title(true);
                            st.present_now();
                            true
                        }
                        0x52 => {
                            // Ctrl+Alt+R -> Force Resize
                            let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::ForceResize));
                            true
                        }
                        0x46 if st.is_local_loopback => {
                            // Ctrl+Alt+F -> Simulate Fullscreen Game on Test Card
                            st.simulate_fullscreen = !st.simulate_fullscreen;
                            if let Some(tc) = &st.test_card {
                                tc.set_fullscreen(st.simulate_fullscreen);
                            }
                            true
                        }
                        _ => false,
                    };
                    if handled {
                        st.release_held();
                        return LRESULT(0);
                    }
                }

                if st.forward_input && !repeat {
                    if let Some(hid) = win_scancode_to_hid(sc, ext) {
                        if down {
                            st.held_keys.insert(hid);
                        } else {
                            st.held_keys.remove(&hid);
                        }
                        let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::Key { usage: hid, down }));
                    }
                    return LRESULT(0);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_DROPFILES => {
                let hdrop = HDROP(wparam.0 as *mut c_void);
                let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None);
                let mut pt = POINT::default();
                let _ = DragQueryPoint(hdrop, &mut pt);
                let mut files = Vec::new();
                for i in 0..count {
                    let len = DragQueryFileW(hdrop, i, None);
                    if len > 0 {
                        let mut buf = vec![0u16; (len as usize) + 1];
                        let copied = DragQueryFileW(hdrop, i, Some(&mut buf));
                        if copied > 0 {
                            let p = PathBuf::from(String::from_utf16_lossy(&buf[..copied as usize]));
                            if p.is_file() {
                                files.push(p);
                            }
                        }
                    }
                }
                DragFinish(hdrop);

                if !files.is_empty() {
                    if !st.is_local_loopback {
                        if let Some(mgr) = st.shared.lock().ok().and_then(|sg| sg.file_mgr.clone()) {
                            if let Some((offer_id, entries)) =
                                mgr.clipboard().register_local_file_offer(&files)
                            {
                                let (x_norm, y_norm) = st.map_point_norm(pt.x, pt.y);
                                let drag_files = entries
                                    .into_iter()
                                    .map(|e| DragFileMeta {
                                        id: e.id,
                                        name: e.name,
                                        size: e.size,
                                        modified_unix: e.modified_unix,
                                    })
                                    .collect();
                                let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::DragInEnter {
                                    offer_id,
                                    files: drag_files,
                                    x_norm,
                                    y_norm,
                                }));
                                let _ = st.to_net.send(ToNet::Ctrl(ClientMsg::DragInDrop {
                                    x_norm,
                                    y_norm,
                                }));
                            }
                        }
                    } else if let Some(ftx) =
                        st.shared.lock().ok().and_then(|sg| sg.client_file_tx.clone())
                    {
                        for path in files {
                            let _ = ftx.send(crate::net_cfg::OutboundFileRequest {
                                path,
                                purpose: reach_files::FileTransferPurpose::WindowDrop,
                            });
                        }
                    }
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                st.release_held();
                st.stop.store(true, Ordering::Relaxed);
                st.closed.store(true, Ordering::Relaxed);
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                st.stop.store(true, Ordering::Relaxed);
                st.closed.store(true, Ordering::Relaxed);
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

async fn run_viewer_client(
    ticket: ConnectionTicket,
    is_local_loopback: bool,
    prefs: PerHostSettings,
    mute_initial: bool,
    from_ui: mpsc::Receiver<ToNet>,
    dev_rx: mpsc::Receiver<Option<ID3D11Device>>,
    latest_frame: Arc<Mutex<Option<DecodedFrame>>>,
    hwnd_raw: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    vs: Arc<Mutex<ViewerShared>>,
    shared: SharedHandle,
    egui_ctx: egui::Context,
) -> Result<()> {
    let codecs = prefs.codec.apply_to_supported(&supported_client_codecs());
    tracing::info!(
        "Windows viewer advertising codecs: {codecs:?} ({})",
        prefs.presentation.short_tag()
    );

    let d3d11_device = dev_rx.recv_timeout(Duration::from_secs(3)).ok().flatten();

    let client_key =
        crate::identity::client_secret_key_for_target(&ticket.endpoint_id, is_local_loopback);
    let (builder, relay_label) = crate::net_cfg::endpoint_builder(false);
    tracing::info!("Windows viewer relay mode: {relay_label}");
    let ep = builder
        .secret_key(client_key)
        .alpns(vec![reach_proto::ALPN.to_vec()])
        .bind()
        .await
        .context("bind viewer iroh endpoint")?;
    let _ = tokio::time::timeout(Duration::from_secs(3), ep.online()).await;

    let ticket_for_auth = ticket.clone();
    let id: EndpointId = ticket.endpoint_id.parse().context("parse host endpoint_id")?;
    let mut t_addrs: Vec<TransportAddr> = ticket.addrs.into_iter().map(TransportAddr::Ip).collect();
    if let Some(r) = ticket.relay_url.and_then(|s| s.parse::<RelayUrl>().ok()) {
        t_addrs.push(TransportAddr::Relay(r));
    }
    let target = if t_addrs.is_empty() {
        EndpointAddr::from(id)
    } else {
        EndpointAddr::from_parts(id, t_addrs)
    };

    let conn = ep.connect(target, reach_proto::ALPN).await.context("connect to host")?;
    let initial_path = crate::net_cfg::describe_connection_path(&conn);
    if let Ok(mut g) = vs.lock() {
        g.connected = true;
        g.path = initial_path.clone();
        g.stats_line = format!(
            "Connected to {} ({}) — waiting for stream...",
            ticket.host_name, initial_path.label
        );
        g.overlay_dirty = true;
    }
    if let Ok(mut sg) = shared.lock() {
        sg.client_path = initial_path;
        sg.client_status_line = format!("Viewer connected to {}", ticket.host_name);
    }

    let (mut send_stream, mut recv_stream) = conn.open_bi().await.context("open_bi control")?;
    let hello = ClientMsg::Hello {
        version: reach_proto::PROTOCOL_VERSION,
        caps: ClientCaps {
            codecs,
            max_width: 7680,
            max_height: 4320,
            cursor_forwarding: false,
            relative_mouse: false,
        },
        display: DisplayRequest {
            width: 1280,
            height: 720,
            scale_permille: 1000,
            refresh_mhz: 60_000,
        },
    };
    let mut wire = Vec::new();
    encode_frame(&hello, &mut wire)?;
    encode_frame(
        &ClientMsg::SetStreamPrefs {
            max_bitrate_mbps: prefs.max_bitrate_mbps,
            live_resize: prefs.live_resize,
        },
        &mut wire,
    )?;
    send_stream.write_all(&wire).await?;

    let epoch = Instant::now();
    let rtt_us = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let fec_rec_atomic = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let fec_lost_atomic = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let audio_pkts_atomic = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let audio_peak_bits = Arc::new(std::sync::atomic::AtomicU32::new((-120.0f32).to_bits()));

    // WASAPI speaker player (started muted in local loopback mode so there's no echo).
    let player = Arc::new(WasapiPlayer::start(mute_initial).ok());
    let (ctrl_tx, mut ctrl_rx) = tokio::sync::mpsc::unbounded_channel::<ClientMsg>();
    let file_bridge = shared
        .lock()
        .ok()
        .and_then(|g| g.file_mgr.clone())
        .map(|mgr| {
            mgr.set_allow_incoming(prefs.allow_files);
            mgr.clipboard().set_enabled(prefs.allow_clipboard);
            let (tx, bridge) = crate::net_cfg::FileSessionBridge::start(
                mgr,
                conn.clone(),
                stop.clone(),
                Some(egui_ctx.clone()),
                !is_local_loopback,
            );
            if let Ok(mut sg) = shared.lock() {
                sg.client_file_tx = Some(tx);
            }
            bridge
        });

    // Outbound UI -> net thread.
    let stop_tx = stop.clone();
    let conn_tx = conn.clone();
    let ctrl_tx_c = ctrl_tx.clone();
    let player_mute = player.clone();
    std::thread::Builder::new()
        .name("reach-viewer-tx".into())
        .spawn(move || {
            let mut dgram = Vec::with_capacity(64);
            while !stop_tx.load(Ordering::Relaxed) {
                match from_ui.recv_timeout(Duration::from_millis(50)) {
                    Ok(ToNet::Ctrl(m)) => {
                        let _ = ctrl_tx_c.send(m);
                    }
                    Ok(ToNet::MouseAbs(m)) => {
                        dgram.clear();
                        m.encode(&mut dgram);
                        let _ = conn_tx.send_datagram(Bytes::copy_from_slice(&dgram));
                    }
                    Ok(ToNet::MuteSpeakers(muted)) => {
                        if let Some(p) = player_mute.as_ref() {
                            p.set_muted(muted);
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })?;

    // Control stream writer + 1s RTT Ping.
    let stop_writer = stop.clone();
    let ctrl_ping = ctrl_tx.clone();
    tokio::spawn(async move {
        let mut wire = Vec::with_capacity(512);
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let _ = ctrl_ping.send(ClientMsg::Ping { client_ts_us: epoch.elapsed().as_micros() as u64 });
                }
                msg = ctrl_rx.recv() => {
                    let Some(m) = msg else { break };
                    wire.clear();
                    if encode_frame(&m, &mut wire).is_ok() && send_stream.write_all(&wire).await.is_err() {
                        break;
                    }
                }
            }
            if stop_writer.load(Ordering::Relaxed) {
                break;
            }
        }
    });

    // Video decode thread: outputs zero-copy D3D11Nv12 / Nv12 directly to D3D11Presenter.
    let (vframe_tx, vframe_rx) = mpsc::channel::<(Vec<u8>, u64)>();
    let (vcodec_tx, vcodec_rx) = mpsc::channel::<(Codec, u32, u32)>();
    let stop_vdec = stop.clone();
    let vs_vdec = vs.clone();
    let shared_vdec = shared.clone();
    let ctx_vdec = egui_ctx.clone();
    let rtt_c = rtt_us.clone();
    let fec_rec_c = fec_rec_atomic.clone();
    let fec_lost_c = fec_lost_atomic.clone();
    let apkt_c = audio_pkts_atomic.clone();
    let apeak_c = audio_peak_bits.clone();
    let ctrl_kf = ctrl_tx.clone();
    let conn_vdec = conn.clone();
    let hwnd_vdec = hwnd_raw.clone();

    let vdec_thread = std::thread::Builder::new()
        .name("reach-viewer-vdec".into())
        .spawn(move || {
            let mut dec: Option<Box<dyn reach_media::VideoDecoder>> = None;
            let mut cur_dim = (0u32, 0u32);
            let mut hist = Histogram::<u64>::new_with_bounds(1, 10_000_000, 3).unwrap();
            let mut fps = 0u64;
            let mut last_rep = Instant::now();
            let mut last_kf_req = Instant::now() - Duration::from_secs(1);

            while !stop_vdec.load(Ordering::Relaxed) {
                while let Ok((c, w, h)) = vcodec_rx.try_recv() {
                    if dec.as_ref().map(|d| d.codec()) != Some(c) || cur_dim != (w, h) {
                        match create_decoder_with_d3d11(c, w, h, d3d11_device.clone()) {
                            Ok(d) => {
                                tracing::info!(
                                    "Windows D3D11 viewer decoder: {} ({c:?} {w}x{h})",
                                    d.name()
                                );
                                cur_dim = (w, h);
                                if let Ok(mut g) = vs_vdec.lock() {
                                    g.decoder_name = d.name().to_string();
                                    g.codec = Some(c);
                                    g.stream_size = (w, h);
                                    g.overlay_dirty = true;
                                }
                                dec = Some(d);
                                let _ = ctrl_kf.send(ClientMsg::RequestKeyframe);
                                last_kf_req = Instant::now();
                            }
                            Err(e) => {
                                tracing::error!("viewer decoder init failed ({c:?}): {e:#}");
                                if let Ok(mut g) = vs_vdec.lock() {
                                    g.error = Some(format!("{e:#}"));
                                    g.overlay_dirty = true;
                                }
                                stop_vdec.store(true, Ordering::Relaxed);
                                return;
                            }
                        }
                    }
                }

                match vframe_rx.recv_timeout(Duration::from_millis(25)) {
                    Ok((data, pts_us)) => {
                        let Some(d) = dec.as_mut() else { continue };
                        let t0 = Instant::now();
                        match d.decode_raw(&data, pts_us) {
                            Ok(Some(raw_frame)) => {
                                let _ = hist.record(t0.elapsed().as_micros().max(1) as u64);
                                let fw = raw_frame.width();
                                let fh = raw_frame.height();
                                if let Ok(mut g) = latest_frame.lock() {
                                    *g = Some(raw_frame);
                                }
                                if let Ok(mut g) = vs_vdec.lock() {
                                    if g.stream_size != (fw, fh) {
                                        g.stream_size = (fw, fh);
                                        g.overlay_dirty = true;
                                    }
                                }
                                let raw = hwnd_vdec.load(Ordering::Relaxed);
                                if raw != 0 {
                                    unsafe {
                                        let _ = PostMessageW(
                                            Some(HWND(raw as *mut c_void)),
                                            WM_APP_FRAME,
                                            WPARAM(0),
                                            LPARAM(0),
                                        );
                                    }
                                }
                                fps += 1;
                            }
                            Ok(None) => {}
                            Err(e) => {
                                tracing::warn!("viewer decode error: {e:#}");
                                if last_kf_req.elapsed() >= Duration::from_millis(500) {
                                    let _ = ctrl_kf.send(ClientMsg::RequestKeyframe);
                                    last_kf_req = Instant::now();
                                }
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }

                if last_rep.elapsed() >= Duration::from_secs(1) {
                    let dec_name = dec.as_ref().map(|d| d.name()).unwrap_or("none");
                    let p50 = hist.value_at_quantile(0.5) as f64 / 1e3;
                    let p99 = hist.value_at_quantile(0.99) as f64 / 1e3;
                    let rtt = rtt_c.load(Ordering::Relaxed) as f64 / 1e3;
                    let fec_r = fec_rec_c.load(Ordering::Relaxed);
                    let fec_l = fec_lost_c.load(Ordering::Relaxed);
                    let apkts = apkt_c.swap(0, Ordering::Relaxed);
                    let apeak = f32::from_bits(apeak_c.swap((-120.0f32).to_bits(), Ordering::Relaxed));
                    let path = crate::net_cfg::describe_connection_path(&conn_vdec);

                    let line = format!(
                        "[{p_lbl}] {dec_name} {}x{} | {fps} fps | dec {p50:.2}/{p99:.2}ms | rtt {rtt:.1}ms | audio {apkts} pkt/s ({apeak:.1} dBFS) | {}",
                        cur_dim.0,
                        cur_dim.1,
                        prefs.presentation.short_tag(),
                        p_lbl = path.label,
                    );
                    reach_log::set_section("Windows Stream Viewer", &line);
                    if let Ok(mut g) = vs_vdec.lock() {
                        g.fps = fps;
                        g.decode_p50_ms = p50;
                        g.decode_p99_ms = p99;
                        g.rtt_ms = rtt;
                        g.fec_recovered = fec_r;
                        g.frames_lost = fec_l;
                        g.audio_pkts_s = apkts;
                        g.audio_peak_dbfs = apeak;
                        g.path = path.clone();
                        g.stats_line = line.clone();
                        g.overlay_dirty = true;
                    }
                    if let Ok(mut sg) = shared_vdec.lock() {
                        sg.client_path = path;
                        sg.client_status_line = line;
                    }
                    let raw = hwnd_vdec.load(Ordering::Relaxed);
                    if raw != 0 {
                        unsafe {
                            let _ = PostMessageW(
                                Some(HWND(raw as *mut c_void)),
                                WM_APP_STATS,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                    ctx_vdec.request_repaint();
                    fps = 0;
                    hist.reset();
                    last_rep = Instant::now();
                }
            }
        })?;

    // Audio decode thread.
    let (a_tx, a_rx) = mpsc::channel::<(u32, Vec<u8>)>();
    let stop_adec = stop.clone();
    let player_c = player.clone();
    let apkt_a = audio_pkts_atomic.clone();
    let apeak_a = audio_peak_bits.clone();
    let adec_thread = std::thread::Builder::new()
        .name("reach-viewer-adec".into())
        .spawn(move || {
            let Ok(mut opus) = AudioOpusDecoder::new() else { return };
            let mut pcm = Vec::with_capacity(2048);
            while !stop_adec.load(Ordering::Relaxed) {
                match a_rx.recv_timeout(Duration::from_millis(25)) {
                    Ok((seq, bytes)) => {
                        pcm.clear();
                        if opus.decode_packet(seq, &bytes, &mut pcm).is_ok() && !pcm.is_empty() {
                            let pk = peak_dbfs(&pcm);
                            let prev = f32::from_bits(apeak_a.load(Ordering::Relaxed));
                            if pk > prev {
                                apeak_a.store(pk.to_bits(), Ordering::Relaxed);
                            }
                            apkt_a.fetch_add(1, Ordering::Relaxed);
                            if let Some(p) = player_c.as_ref() {
                                p.push_samples(&pcm);
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })?;

    // Reader loop: control + video/audio datagrams.
    let mut dec_ctrl = FrameDecoder::new();
    let mut ctrl_buf = [0u8; 8192];
    let mut reasm = Reassembler::new();
    let mut last_lost = 0u64;

    while !stop.load(Ordering::Relaxed) {
        tokio::select! {
            r = recv_stream.read(&mut ctrl_buf) => {
                match r {
                    Ok(Some(n)) => {
                        dec_ctrl.push(&ctrl_buf[..n]);
                        while let Ok(Some(msg)) = dec_ctrl.next::<HostMsg>() {
                            match msg {
                                HostMsg::StreamStart { codec, width, height, .. } => {
                                    let _ = vcodec_tx.send((codec, width, height));
                                }
                                HostMsg::ResizeFrozen(frozen) => {
                                    if let Ok(mut g) = vs.lock() {
                                        g.resize_frozen = frozen;
                                        g.overlay_dirty = true;
                                    }
                                    let raw = hwnd_raw.load(Ordering::Relaxed);
                                    if raw != 0 {
                                        unsafe {
                                            let _ = PostMessageW(
                                                Some(HWND(raw as *mut c_void)),
                                                WM_APP_STATS,
                                                WPARAM(0),
                                                LPARAM(0),
                                            );
                                        }
                                    }
                                }
                                HostMsg::Pong { client_ts_us, .. } => {
                                    let now_us = epoch.elapsed().as_micros() as u64;
                                    rtt_us.store(now_us.saturating_sub(client_ts_us), Ordering::Relaxed);
                                }
                                HostMsg::TakenOver => {
                                    tracing::info!("session taken over by another device");
                                    if let Ok(mut g) = vs.lock() {
                                        g.error = Some("Session taken over by another device.".into());
                                        g.stats_line = "Taken over by another device".into();
                                        g.overlay_dirty = true;
                                    }
                                    if let Ok(mut sg) = shared.lock() {
                                        sg.client_status_line =
                                            "Session taken over by another device".into();
                                    }
                                    stop.store(true, Ordering::Relaxed);
                                    egui_ctx.request_repaint();
                                }
                                HostMsg::AuthRequired { host_name, pairing_open, message } => {
                                    tracing::info!("host requires pairing: {message}");
                                    if let Ok(mut sg) = shared.lock() {
                                        sg.auth_prompt = Some(crate::state::AuthPromptState {
                                            ticket: ticket_for_auth.clone(),
                                            host_name,
                                            pairing_open,
                                            message: message.clone(),
                                            prefilled_pin: String::new(),
                                        });
                                        sg.client_status_line = format!("Pairing required: {message}");
                                    }
                                    closed.store(true, Ordering::Relaxed);
                                    stop.store(true, Ordering::Relaxed);
                                    egui_ctx.request_repaint();
                                }
                                HostMsg::Error { message } => {
                                    if let Ok(mut g) = vs.lock() {
                                        g.error = Some(message.clone());
                                        g.stats_line = format!("Host error: {message}");
                                        g.overlay_dirty = true;
                                    }
                                    if let Ok(mut sg) = shared.lock() {
                                        sg.client_status_line = format!("Host error: {message}");
                                    }
                                    stop.store(true, Ordering::Relaxed);
                                    egui_ctx.request_repaint();
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => break,
                }
            }
            d = conn.read_datagram() => {
                match d {
                    Ok(bytes) => match datagram::kind_of(&bytes) {
                        Ok(DatagramKind::Video) => {
                            if let Some(frame) = reasm.push(&bytes) {
                                let stats = reasm.stats();
                                fec_rec_atomic.store(stats.frames_recovered, Ordering::Relaxed);
                                fec_lost_atomic.store(stats.frames_lost, Ordering::Relaxed);
                                if stats.frames_lost > last_lost {
                                    last_lost = stats.frames_lost;
                                    let _ = ctrl_tx.send(ClientMsg::RequestKeyframe);
                                }
                                let _ = vframe_tx.send((frame.data, frame.capture_ts_us));
                            }
                        }
                        Ok(DatagramKind::Audio) => {
                            if let Ok((hdr, opus_bytes)) = AudioHeader::decode(&bytes) {
                                let _ = a_tx.send((hdr.seq, opus_bytes.to_vec()));
                            }
                        }
                        _ => {}
                    },
                    Err(_) => break,
                }
            }
        }
    }

    stop.store(true, Ordering::Relaxed);
    drop(vframe_tx);
    drop(a_tx);
    let _ = tokio::task::spawn_blocking(move || {
        let _ = vdec_thread.join();
        let _ = adec_thread.join();
    })
    .await;
    if let Some(fb) = file_bridge {
        fb.stop();
    }
    if let Ok(mut sg) = shared.lock() {
        sg.client_file_tx = None;
        sg.client_path = Default::default();
    }
    ep.close().await;
    Ok(())
}
