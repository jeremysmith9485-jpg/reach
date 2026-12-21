//! Native cross-platform system tray icon and single-instance wake helper.
//!
//! - Windows: pure Win32 `Shell_NotifyIconW` on a dedicated thread with a hidden top-level window
//!   (supports `TaskbarCreated` Explorer-restart recovery and `FindWindowW` single-instance wake).
//! - Linux: pure-Rust `ksni` 0.3 StatusNotifierItem (`zbus`, zero GTK/AppIndicator/libdbus linkage).

use std::sync::mpsc;

use eframe::egui;

/// Shared 32×32 RGBA app icon generator used for the window icon, Windows `HICON`, and Linux tray pixmap.
pub fn app_icon_rgba() -> (u32, u32, Vec<u8>) {
    let size = 32usize;
    let mut rgba = vec![0u8; size * size * 4];
    for y in 0..size {
        for x in 0..size {
            let idx = (y * size + x) * 4;
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let r = (dx * dx + dy * dy).sqrt();
            if r <= 14.5 {
                let inner = r < 7.0 && dx > -3.0;
                if inner {
                    rgba[idx..idx + 4].copy_from_slice(&[240, 248, 255, 255]);
                } else {
                    rgba[idx..idx + 4].copy_from_slice(&[45, 115, 215, 255]);
                }
            }
        }
    }
    (size as u32, size as u32, rgba)
}

/// Convert packed `[R, G, B, A]` pixels to network-byte-order `[A, R, G, B]` for StatusNotifierItem.
#[allow(dead_code)]
pub fn rgba_to_argb_network_order(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len());
    for px in rgba.chunks_exact(4) {
        out.push(px[3]);
        out.push(px[0]);
        out.push(px[1]);
        out.push(px[2]);
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    ShowWindow,
    ToggleHosting,
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayStatus {
    pub hosting: bool,
    pub service_running: bool,
    pub peer_connected: bool,
    pub status_label: String,
}

impl TrayStatus {
    pub fn tooltip(&self) -> String {
        let ver = env!("CARGO_PKG_VERSION");
        if self.service_running {
            format!("Reach v{ver} — Background Service Active")
        } else if self.peer_connected {
            format!("Reach v{ver} — Connected ({})", self.status_label)
        } else if self.hosting {
            format!("Reach v{ver} — Hosting (Ready)")
        } else {
            format!("Reach v{ver} — {}", self.status_label)
        }
    }

    pub fn host_menu_label(&self) -> &'static str {
        if self.service_running {
            "Background Service Active"
        } else if self.hosting {
            "Stop Hosting"
        } else {
            "Start Hosting"
        }
    }
}

/// Immediately ask `eframe` to restore, un-minimize, and focus the root window.
fn wake_show_window(ctx: &egui::Context) {
    ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Visible(true));
    ctx.send_viewport_cmd_to(
        egui::ViewportId::ROOT,
        egui::ViewportCommand::Minimized(false),
    );
    ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Focus);
    ctx.request_repaint();
}

/// RAII handle holding the OS single-instance lock for the GUI process.
pub struct SingleInstanceGuard(#[allow(dead_code)] platform::SingleInstanceHandle);

/// Acquire the process-wide single-instance guard before running startup probes.
/// If another instance is already running, focuses it (unless `minimized`) and returns `None`.
pub fn acquire_single_instance_guard(minimized: bool) -> Option<SingleInstanceGuard> {
    platform::acquire_single_instance_guard(minimized).map(SingleInstanceGuard)
}

pub struct TrayHandle {
    rx: mpsc::Receiver<TrayCommand>,
    inner: platform::PlatformTray,
}

impl TrayHandle {
    /// Attempt to start the native system tray icon. Returns `None` if unavailable on this desktop.
    pub fn spawn(ctx: egui::Context, initial_status: TrayStatus) -> Option<Self> {
        let (tx, rx) = mpsc::channel();
        let inner = platform::PlatformTray::spawn(tx, ctx, initial_status)?;
        Some(Self { rx, inner })
    }

    pub fn poll_command(&self) -> Option<TrayCommand> {
        self.rx.try_recv().ok()
    }

    pub fn update_status(&self, status: TrayStatus) {
        self.inner.update_status(status);
    }
}

#[cfg(windows)]
mod platform {
    #![allow(unsafe_op_in_unsafe_fn)]

    use super::*;
    use std::ffi::c_void;
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, ERROR_CLASS_ALREADY_EXISTS, GetLastError, HANDLE, HWND,
        LPARAM, LRESULT, POINT, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{
        CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPV5HEADER, BI_BITFIELDS,
        DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
        NOTIFYICONDATAW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos,
        GetMessageW, GetWindowLongPtrW, PostMessageW, PostQuitMessage, RegisterClassW,
        RegisterWindowMessageW, SetForegroundWindow, SetWindowLongPtrW, TrackPopupMenu,
        TranslateMessage, CW_USEDEFAULT, GWLP_USERDATA, HICON, HMENU, ICONINFO, MF_GRAYED,
        MF_SEPARATOR, MF_STRING, MSG, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
        WINDOW_EX_STYLE, WM_APP, WM_CONTEXTMENU, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NCDESTROY,
        WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
    };

    const TRAY_CLASS_NAME: PCWSTR = w!("ReachTrayHelperWindow_v1");
    const SINGLE_INSTANCE_MUTEX: PCWSTR = w!("Local\\ReachDesktopAppSingleInstance_v1");
    const TRAY_ICON_ID: u32 = 1;
    const WM_REACH_TRAY_CB: u32 = WM_APP + 1;
    const WM_REACH_SHOW_WINDOW: u32 = WM_APP + 2;
    const WM_REACH_UPDATE_TIP: u32 = WM_APP + 3;
    const WM_REACH_DESTROY: u32 = WM_APP + 4;

    const MENU_ID_SHOW: usize = 1001;
    const MENU_ID_TOGGLE_HOST: usize = 1002;
    const MENU_ID_QUIT: usize = 1003;

    struct TrayWindowState {
        tx: mpsc::Sender<TrayCommand>,
        ctx: egui::Context,
        status: Arc<Mutex<TrayStatus>>,
        hicon: HICON,
        wm_taskbar_created: u32,
        nid: NOTIFYICONDATAW,
        nid_added: bool,
    }

    pub struct SingleInstanceHandle(HANDLE);

    impl Drop for SingleInstanceHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
                self.0 = HANDLE::default();
            }
        }
    }

    pub fn acquire_single_instance_guard(minimized: bool) -> Option<SingleInstanceHandle> {
        unsafe {
            let Ok(handle) = CreateMutexW(None, false, SINGLE_INSTANCE_MUTEX) else {
                return Some(SingleInstanceHandle(HANDLE::default()));
            };
            if GetLastError() == ERROR_ALREADY_EXISTS {
                if !minimized {
                    // Retry briefly in case the primary instance is still running startup probes.
                    for _ in 0..10 {
                        if let Ok(hwnd) = FindWindowW(TRAY_CLASS_NAME, PCWSTR::null()) {
                            if !hwnd.is_invalid() {
                                let _ = PostMessageW(
                                    Some(hwnd),
                                    WM_REACH_SHOW_WINDOW,
                                    WPARAM(0),
                                    LPARAM(0),
                                );
                                break;
                            }
                        }
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                }
                let _ = CloseHandle(handle);
                return None;
            }
            Some(SingleInstanceHandle(handle))
        }
    }

    fn write_tip(buf: &mut [u16; 128], text: &str) {
        buf.fill(0);
        for (dst, ch) in buf.iter_mut().take(127).zip(text.encode_utf16()) {
            *dst = ch;
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe fn create_app_hicon() -> Option<HICON> {
        let (width, height, rgba) = app_icon_rgba();
        let w = width as i32;
        let h = height as i32;
        let mut bi = BITMAPV5HEADER {
            bV5Size: std::mem::size_of::<BITMAPV5HEADER>() as u32,
            bV5Width: w,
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
        .ok()?;
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ(color_bmp.0));
            return None;
        }
        let px_count = (width as usize) * (height as usize);
        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, px_count * 4);
        for (src_px, dst_px) in rgba.chunks_exact(4).take(px_count).zip(dst.chunks_exact_mut(4)) {
            dst_px[0] = src_px[2]; // B
            dst_px[1] = src_px[1]; // G
            dst_px[2] = src_px[0]; // R
            dst_px[3] = src_px[3]; // A
        }
        let stride = (((width as usize) + 15) / 16) * 2;
        let mask_bytes = vec![0u8; stride * (height as usize)];
        let mask_bmp: HBITMAP = CreateBitmap(w, h, 1, 1, Some(mask_bytes.as_ptr().cast()));
        if mask_bmp.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(color_bmp.0));
            return None;
        }
        let icon_info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&icon_info).ok();
        let _ = DeleteObject(HGDIOBJ(color_bmp.0));
        let _ = DeleteObject(HGDIOBJ(mask_bmp.0));
        icon
    }

    unsafe fn show_context_menu(hwnd: HWND, st: &TrayWindowState) {
        let Ok(hmenu): Result<HMENU, _> = CreatePopupMenu() else {
            return;
        };
        let snap = st.status.lock().map(|g| g.clone()).unwrap_or(TrayStatus {
            hosting: false,
            service_running: false,
            peer_connected: false,
            status_label: "Idle".into(),
        });

        let header_w = wide(&format!(
            "Reach v{} — {}",
            env!("CARGO_PKG_VERSION"),
            snap.status_label
        ));
        let open_w = wide("Open Reach");
        let host_w = wide(snap.host_menu_label());
        let quit_w = wide("Quit Reach");

        let _ = AppendMenuW(hmenu, MF_STRING | MF_GRAYED, 0, PCWSTR(header_w.as_ptr()));
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(hmenu, MF_STRING, MENU_ID_SHOW, PCWSTR(open_w.as_ptr()));
        let host_flags = if snap.service_running {
            MF_STRING | MF_GRAYED
        } else {
            MF_STRING
        };
        let _ = AppendMenuW(hmenu, host_flags, MENU_ID_TOGGLE_HOST, PCWSTR(host_w.as_ptr()));
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(hmenu, MF_STRING, MENU_ID_QUIT, PCWSTR(quit_w.as_ptr()));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            hmenu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
            pt.x,
            pt.y,
            Some(0),
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(hmenu);

        match cmd.0 as usize {
            MENU_ID_SHOW => {
                let _ = st.tx.send(TrayCommand::ShowWindow);
                wake_show_window(&st.ctx);
            }
            MENU_ID_TOGGLE_HOST => {
                let _ = st.tx.send(TrayCommand::ToggleHosting);
                st.ctx.request_repaint();
            }
            MENU_ID_QUIT => {
                let _ = st.tx.send(TrayCommand::Quit);
                st.ctx.request_repaint();
            }
            _ => {}
        }
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayWindowState;
        if !ptr.is_null() {
            let st = &mut *ptr;
            if msg == st.wm_taskbar_created && st.wm_taskbar_created != 0 {
                st.nid_added = Shell_NotifyIconW(NIM_ADD, &st.nid).as_bool();
                return LRESULT(0);
            }
            match msg {
                WM_REACH_TRAY_CB => {
                    let evt = (lparam.0 as u32) & 0xFFFF;
                    if evt == WM_LBUTTONUP || evt == WM_LBUTTONDBLCLK {
                        let _ = st.tx.send(TrayCommand::ShowWindow);
                        wake_show_window(&st.ctx);
                    } else if evt == WM_RBUTTONUP || evt == WM_CONTEXTMENU {
                        show_context_menu(hwnd, st);
                    }
                    return LRESULT(0);
                }
                WM_REACH_SHOW_WINDOW => {
                    let _ = st.tx.send(TrayCommand::ShowWindow);
                    wake_show_window(&st.ctx);
                    return LRESULT(0);
                }
                WM_REACH_UPDATE_TIP => {
                    if let Ok(snap) = st.status.lock() {
                        write_tip(&mut st.nid.szTip, &snap.tooltip());
                        if st.nid_added {
                            let _ = Shell_NotifyIconW(NIM_MODIFY, &st.nid);
                        } else {
                            st.nid_added = Shell_NotifyIconW(NIM_ADD, &st.nid).as_bool();
                        }
                    }
                    return LRESULT(0);
                }
                WM_REACH_DESTROY => {
                    if st.nid_added {
                        let _ = Shell_NotifyIconW(NIM_DELETE, &st.nid);
                        st.nid_added = false;
                    }
                    let _ = DestroyWindow(hwnd);
                    PostQuitMessage(0);
                    return LRESULT(0);
                }
                WM_NCDESTROY => {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    let boxed = Box::from_raw(ptr);
                    if !boxed.hicon.is_invalid() {
                        let _ = DestroyIcon(boxed.hicon);
                    }
                    drop(boxed);
                    return LRESULT(0);
                }
                _ => {}
            }
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    pub struct PlatformTray {
        hwnd_raw: usize,
        status: Arc<Mutex<TrayStatus>>,
        thread: Option<JoinHandle<()>>,
    }

    impl PlatformTray {
        pub fn spawn(
            tx: mpsc::Sender<TrayCommand>,
            ctx: egui::Context,
            initial_status: TrayStatus,
        ) -> Option<Self> {
            let status = Arc::new(Mutex::new(initial_status));
            let status_t = status.clone();
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Option<usize>>(1);

            let thread = std::thread::Builder::new()
                .name("reach-win-tray".into())
                .spawn(move || unsafe {
                    let Ok(hinstance) = GetModuleHandleW(PCWSTR::null()) else {
                        let _ = ready_tx.send(None);
                        return;
                    };
                    let wc = WNDCLASSW {
                        lpfnWndProc: Some(tray_wnd_proc),
                        hInstance: hinstance.into(),
                        lpszClassName: TRAY_CLASS_NAME,
                        ..Default::default()
                    };
                    let atom = RegisterClassW(&wc);
                    if atom == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                        tracing::warn!("tray RegisterClassW failed: {:?}", GetLastError());
                        let _ = ready_tx.send(None);
                        return;
                    }
                    let title_w = wide("ReachTrayHelper");
                    // Hidden top-level window (NOT HWND_MESSAGE) so FindWindowW and TaskbarCreated work.
                    let Ok(hwnd) = CreateWindowExW(
                        WINDOW_EX_STYLE(0),
                        TRAY_CLASS_NAME,
                        PCWSTR(title_w.as_ptr()),
                        WS_OVERLAPPED,
                        CW_USEDEFAULT,
                        CW_USEDEFAULT,
                        0,
                        0,
                        None,
                        None,
                        Some(hinstance.into()),
                        None,
                    ) else {
                        tracing::warn!("tray CreateWindowExW failed: {:?}", GetLastError());
                        let _ = ready_tx.send(None);
                        return;
                    };

                    let hicon = create_app_hicon().unwrap_or_default();
                    let wm_taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
                    let mut nid = NOTIFYICONDATAW {
                        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                        hWnd: hwnd,
                        uID: TRAY_ICON_ID,
                        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
                        uCallbackMessage: WM_REACH_TRAY_CB,
                        hIcon: hicon,
                        ..Default::default()
                    };
                    if let Ok(snap) = status_t.lock() {
                        write_tip(&mut nid.szTip, &snap.tooltip());
                    }

                    let nid_added = Shell_NotifyIconW(NIM_ADD, &nid).as_bool();
                    if !nid_added {
                        tracing::warn!(
                            "Shell_NotifyIconW(NIM_ADD) failed; keeping helper window alive for single-instance wake"
                        );
                    }

                    let state = Box::new(TrayWindowState {
                        tx,
                        ctx,
                        status: status_t,
                        hicon,
                        wm_taskbar_created,
                        nid,
                        nid_added,
                    });
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
                    let _ = ready_tx.send(Some(hwnd.0 as usize));

                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                })
                .ok()?;

            match ready_rx.recv().ok().flatten() {
                Some(hwnd_raw) => Some(Self {
                    hwnd_raw,
                    status,
                    thread: Some(thread),
                }),
                None => {
                    let _ = thread.join();
                    None
                }
            }
        }

        pub fn update_status(&self, status: TrayStatus) {
            if let Ok(mut g) = self.status.lock() {
                *g = status;
            }
            unsafe {
                let hwnd = HWND(self.hwnd_raw as *mut c_void);
                let _ = PostMessageW(Some(hwnd), WM_REACH_UPDATE_TIP, WPARAM(0), LPARAM(0));
            }
        }
    }

    impl Drop for PlatformTray {
        fn drop(&mut self) {
            if self.hwnd_raw != 0 {
                unsafe {
                    let hwnd = HWND(self.hwnd_raw as *mut c_void);
                    let _ = PostMessageW(Some(hwnd), WM_REACH_DESTROY, WPARAM(0), LPARAM(0));
                }
                self.hwnd_raw = 0;
            }
            if let Some(t) = self.thread.take() {
                if t.thread().id() != std::thread::current().id() {
                    let _ = t.join();
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use ksni::blocking::TrayMethods;
    use ksni::{Icon, MenuItem, ToolTip, Tray};

    pub struct SingleInstanceHandle;

    pub fn acquire_single_instance_guard(_minimized: bool) -> Option<SingleInstanceHandle> {
        Some(SingleInstanceHandle)
    }

    struct LinuxReachTray {
        status: TrayStatus,
        tx: mpsc::Sender<TrayCommand>,
        ctx: egui::Context,
        icon_w: i32,
        icon_h: i32,
        icon_argb: Vec<u8>,
    }

    impl Tray for LinuxReachTray {
        fn id(&self) -> String {
            "dev.reach.client".into()
        }

        fn title(&self) -> String {
            "Reach".into()
        }

        fn icon_pixmap(&self) -> Vec<Icon> {
            vec![Icon {
                width: self.icon_w,
                height: self.icon_h,
                data: self.icon_argb.clone(),
            }]
        }

        fn tool_tip(&self) -> ToolTip {
            ToolTip {
                title: "Reach".into(),
                description: self.status.tooltip(),
                ..Default::default()
            }
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            let _ = self.tx.send(TrayCommand::ShowWindow);
            wake_show_window(&self.ctx);
        }

        fn menu(&self) -> Vec<MenuItem<Self>> {
            use ksni::menu::StandardItem;
            let header = format!(
                "Reach v{} — {}",
                env!("CARGO_PKG_VERSION"),
                self.status.status_label
            );
            let host_label = self.status.host_menu_label().to_string();
            let service_running = self.status.service_running;
            vec![
                StandardItem {
                    label: header,
                    enabled: false,
                    ..Default::default()
                }
                .into(),
                MenuItem::Separator,
                StandardItem {
                    label: "Open Reach".into(),
                    activate: Box::new(|this: &mut Self| {
                        let _ = this.tx.send(TrayCommand::ShowWindow);
                        wake_show_window(&this.ctx);
                    }),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: host_label,
                    enabled: !service_running,
                    activate: Box::new(|this: &mut Self| {
                        let _ = this.tx.send(TrayCommand::ToggleHosting);
                        this.ctx.request_repaint();
                    }),
                    ..Default::default()
                }
                .into(),
                MenuItem::Separator,
                StandardItem {
                    label: "Quit Reach".into(),
                    activate: Box::new(|this: &mut Self| {
                        let _ = this.tx.send(TrayCommand::Quit);
                        this.ctx.request_repaint();
                    }),
                    ..Default::default()
                }
                .into(),
            ]
        }
    }

    pub struct PlatformTray {
        handle: ksni::blocking::Handle<LinuxReachTray>,
    }

    impl PlatformTray {
        pub fn spawn(
            tx: mpsc::Sender<TrayCommand>,
            ctx: egui::Context,
            initial_status: TrayStatus,
        ) -> Option<Self> {
            let (w, h, rgba) = app_icon_rgba();
            let tray = LinuxReachTray {
                status: initial_status,
                tx,
                ctx,
                icon_w: w as i32,
                icon_h: h as i32,
                icon_argb: rgba_to_argb_network_order(&rgba),
            };
            match tray.spawn() {
                Ok(handle) => Some(Self { handle }),
                Err(e) => {
                    tracing::warn!(
                        "Linux StatusNotifierItem tray unavailable (window will close normally): {e}"
                    );
                    None
                }
            }
        }

        pub fn update_status(&self, status: TrayStatus) {
            let _ = self.handle.update(|t| {
                t.status = status;
            });
        }
    }

    impl Drop for PlatformTray {
        fn drop(&mut self) {
            let _ = self.handle.shutdown();
        }
    }
}

#[cfg(all(not(windows), not(target_os = "linux")))]
mod platform {
    use super::*;

    pub struct SingleInstanceHandle;

    pub fn acquire_single_instance_guard(_minimized: bool) -> Option<SingleInstanceHandle> {
        Some(SingleInstanceHandle)
    }

    pub struct PlatformTray;

    impl PlatformTray {
        pub fn spawn(
            _tx: mpsc::Sender<TrayCommand>,
            _ctx: egui::Context,
            _initial_status: TrayStatus,
        ) -> Option<Self> {
            None
        }

        pub fn update_status(&self, _status: TrayStatus) {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba_to_argb_network_order_converts_pixels() {
        let rgba = [10u8, 20, 30, 255, 1, 2, 3, 128];
        let argb = rgba_to_argb_network_order(&rgba);
        assert_eq!(argb, vec![255, 10, 20, 30, 128, 1, 2, 3]);
    }

    #[test]
    fn app_icon_rgba_has_expected_dimensions() {
        let (w, h, data) = app_icon_rgba();
        assert_eq!((w, h), (32, 32));
        assert_eq!(data.len(), 32 * 32 * 4);
    }

    #[test]
    fn tray_status_labels_and_tooltips() {
        let idle = TrayStatus {
            hosting: false,
            service_running: false,
            peer_connected: false,
            status_label: "Idle".into(),
        };
        assert_eq!(idle.host_menu_label(), "Start Hosting");
        assert!(idle.tooltip().contains("Idle"));

        let hosting = TrayStatus {
            hosting: true,
            service_running: false,
            peer_connected: false,
            status_label: "Hosting".into(),
        };
        assert_eq!(hosting.host_menu_label(), "Stop Hosting");
        assert!(hosting.tooltip().contains("Hosting (Ready)"));

        let svc = TrayStatus {
            hosting: false,
            service_running: true,
            peer_connected: false,
            status_label: "Service".into(),
        };
        assert_eq!(svc.host_menu_label(), "Background Service Active");
        assert!(svc.tooltip().contains("Background Service Active"));
    }
}
