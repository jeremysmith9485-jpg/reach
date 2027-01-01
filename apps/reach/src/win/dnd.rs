//! Windows Host bidirectional OLE Drag-and-Drop bridge:
//! - Drag-In: runs OLE `DoDragDrop` driven by remote pointer motion to drop into specific host apps.
//! - Drag-Out: briefly surfaces an invisible layered topmost `IDropTarget` catcher window when
//!   a dragged pointer leaves the client window, capturing `CF_HDROP` offers lazily over `RCFL`.

use std::mem::ManuallyDrop;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use iroh::endpoint::Connection;
use reach_files::{ClipboardFileEntry, FileTransferManager, FileTransferPurpose};
use reach_proto::control::{DragFileMeta, HostMsg};
use tokio::sync::mpsc::UnboundedSender;
use windows::Win32::Foundation::{
    COLORREF, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, DV_E_FORMATETC,
    DV_E_LINDEX, DV_E_TYMED, E_FAIL, E_NOTIMPL, HWND, LPARAM, LRESULT, OLE_E_ADVISENOTSUPPORTED,
    POINTL, S_OK, WPARAM,
};
use windows::Win32::Graphics::Gdi::HBRUSH;
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
use windows::Win32::System::Com::{
    IDataObject, IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, IStream, DATADIR_GET,
    DVASPECT_CONTENT, FORMATETC, STGMEDIUM, STGMEDIUM_0, STGM_READ, STGM_SHARE_DENY_WRITE,
    TYMED_HGLOBAL, TYMED_ISTREAM,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Ole::{
    DoDragDrop, OleInitialize, OleUninitialize, RegisterDragDrop, ReleaseStgMedium,
    RevokeDragDrop, CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropSource,
    IDropSource_Impl, IDropTarget, IDropTarget_Impl,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP,
    MOUSEEVENTF_LEFTUP, MOUSEINPUT, VK_ESCAPE,
};
use windows::Win32::UI::Shell::{
    SHCreateStdEnumFmtEtc, SHCreateStreamOnFileEx, CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, HDROP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, KillTimer,
    PostMessageW, PostQuitMessage, RegisterClassW, SetCursorPos, SetLayeredWindowAttributes,
    SetTimer, SetWindowPos, ShowWindow, TranslateMessage, HWND_TOPMOST, LWA_ALPHA, MSG,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, WM_DESTROY, WM_TIMER, WM_USER, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows_core::{implement, w, HRESULT, HSTRING};

use super::clip_files::{
    alloc_hglobal, build_file_group_descriptor_bytes, build_hdrop_bytes, extract_paths_from_hdrop,
    set_windows_clipboard_hdrop,
};

const PHASE_IDLE: u8 = 0;
const PHASE_DRAGGING: u8 = 1;
const PHASE_DROP: u8 = 2;
const PHASE_CANCEL: u8 = 3;

const WM_DND_CMD: u32 = WM_USER + 42;
const WM_DND_WAKE: u32 = WM_USER + 43;
const TIMER_DND_POLL: usize = 1;
const TIMER_CATCHER_HIDE: usize = 2;
const DRAG_INACTIVITY_TIMEOUT_MS: u64 = 15_000;

fn now_epoch_ms(epoch: Instant) -> u64 {
    epoch.elapsed().as_millis() as u64
}

pub(crate) fn catcher_nudge_x(sx: i32, mon_left: i32, mon_right: i32) -> i32 {
    if sx > mon_left + 1 {
        sx - 1
    } else if sx + 1 < mon_right {
        sx + 1
    } else {
        sx
    }
}

pub fn norm_to_screen(x_norm: u16, y_norm: u16, mon_rect: (i32, i32, i32, i32)) -> (i32, i32) {
    let (left, top, right, bottom) = mon_rect;
    let w = (right - left).max(1) as f64;
    let h = (bottom - top).max(1) as f64;
    let sx = left + ((x_norm as f64 / 65535.0) * (w - 1.0)).round() as i32;
    let sy = top + ((y_norm as f64 / 65535.0) * (h - 1.0)).round() as i32;
    (sx, sy)
}

pub fn meta_to_clip_entries(files: &[DragFileMeta]) -> Vec<ClipboardFileEntry> {
    files
        .iter()
        .map(|f| ClipboardFileEntry {
            id: f.id,
            name: f.name.clone(),
            size: f.size,
            modified_unix: f.modified_unix,
        })
        .collect()
}

pub fn clip_entries_to_meta(files: &[ClipboardFileEntry]) -> Vec<DragFileMeta> {
    files
        .iter()
        .map(|f| DragFileMeta {
            id: f.id,
            name: f.name.clone(),
            size: f.size,
            modified_unix: f.modified_unix,
        })
        .collect()
}

/// Shared synchronization state between async control stream events and the synchronous `DoDragDrop` modal loop.
#[derive(Debug)]
pub struct DragInState {
    epoch: Instant,
    phase: AtomicU8,
    accepted_last: AtomicU8,
    last_activity_ms: AtomicU64,
    pulled_any: AtomicBool,
}

impl DragInState {
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
            phase: AtomicU8::new(PHASE_IDLE),
            accepted_last: AtomicU8::new(2),
            last_activity_ms: AtomicU64::new(0),
            pulled_any: AtomicBool::new(false),
        }
    }

    pub fn begin(&self) {
        self.pulled_any.store(false, Ordering::Relaxed);
        self.accepted_last.store(2, Ordering::Relaxed);
        self.touch();
        self.phase.store(PHASE_DRAGGING, Ordering::Release);
    }

    pub fn touch(&self) {
        self.last_activity_ms
            .store(now_epoch_ms(self.epoch), Ordering::Relaxed);
    }

    pub fn request_drop(&self) {
        self.touch();
        self.phase.store(PHASE_DROP, Ordering::Release);
    }

    pub fn request_cancel(&self) {
        self.phase.store(PHASE_CANCEL, Ordering::Release);
    }

    pub fn eval_continue(&self, escape_pressed: bool, session_stopped: bool) -> HRESULT {
        if escape_pressed || session_stopped {
            self.phase.store(PHASE_CANCEL, Ordering::Relaxed);
            return DRAGDROP_S_CANCEL;
        }
        match self.phase.load(Ordering::Acquire) {
            PHASE_DROP => DRAGDROP_S_DROP,
            PHASE_CANCEL | PHASE_IDLE => DRAGDROP_S_CANCEL,
            _ => {
                let last = self.last_activity_ms.load(Ordering::Relaxed);
                let now = now_epoch_ms(self.epoch);
                if now.saturating_sub(last) > DRAG_INACTIVITY_TIMEOUT_MS {
                    self.phase.store(PHASE_CANCEL, Ordering::Relaxed);
                    DRAGDROP_S_CANCEL
                } else {
                    S_OK
                }
            }
        }
    }
}

impl Default for DragInState {
    fn default() -> Self {
        Self::new()
    }
}

#[implement(IDropSource)]
struct RemoteDropSource {
    state: Arc<DragInState>,
    session_stop: Arc<AtomicBool>,
    msg_tx: UnboundedSender<HostMsg>,
}

#[allow(non_snake_case)]
impl IDropSource_Impl for RemoteDropSource_Impl {
    fn QueryContinueDrag(
        &self,
        fescapepressed: windows_core::BOOL,
        _grfkeystate: MODIFIERKEYS_FLAGS,
    ) -> HRESULT {
        self.state.eval_continue(
            fescapepressed.as_bool(),
            self.session_stop.load(Ordering::Relaxed),
        )
    }

    fn GiveFeedback(&self, dweffect: DROPEFFECT) -> HRESULT {
        let accepted = (dweffect.0 & DROPEFFECT_COPY.0) != 0;
        let next = if accepted { 1u8 } else { 0u8 };
        let prev = self.state.accepted_last.swap(next, Ordering::Relaxed);
        if prev != next {
            let _ = self.msg_tx.send(HostMsg::DragInState { accepted });
        }
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

#[implement(IDataObject)]
struct RemoteDragDataObject {
    cf_descriptor: u16,
    cf_contents: u16,
    offer_id: u64,
    files: Vec<ClipboardFileEntry>,
    file_mgr: Arc<FileTransferManager>,
    conn: Connection,
    cache_dir: PathBuf,
    rt: tokio::runtime::Handle,
    drag_state: Arc<DragInState>,
}

impl RemoteDragDataObject {
    fn format_hdrop() -> FORMATETC {
        FORMATETC {
            cfFormat: CF_HDROP.0 as u16,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        }
    }

    fn format_descriptor(&self) -> FORMATETC {
        FORMATETC {
            cfFormat: self.cf_descriptor,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        }
    }

    fn format_contents(&self) -> FORMATETC {
        FORMATETC {
            cfFormat: self.cf_contents,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: 0,
            tymed: TYMED_ISTREAM.0 as u32,
        }
    }

    fn validate_format(&self, fmt: &FORMATETC) -> HRESULT {
        if fmt.dwAspect != DVASPECT_CONTENT.0 {
            return DV_E_FORMATETC;
        }
        if fmt.cfFormat == CF_HDROP.0 as u16 {
            if fmt.lindex != -1 && fmt.lindex != 0 {
                return DV_E_LINDEX;
            }
            if (fmt.tymed & (TYMED_HGLOBAL.0 as u32)) == 0 {
                return DV_E_TYMED;
            }
            return S_OK;
        }
        if self.cf_descriptor != 0 && fmt.cfFormat == self.cf_descriptor {
            if fmt.lindex != -1 && fmt.lindex != 0 {
                return DV_E_LINDEX;
            }
            if (fmt.tymed & (TYMED_HGLOBAL.0 as u32)) == 0 {
                return DV_E_TYMED;
            }
            return S_OK;
        }
        if self.cf_contents != 0 && fmt.cfFormat == self.cf_contents {
            if fmt.lindex < 0 || (fmt.lindex as usize) >= self.files.len() {
                return DV_E_LINDEX;
            }
            if (fmt.tymed & (TYMED_ISTREAM.0 as u32)) == 0 {
                return DV_E_TYMED;
            }
            return S_OK;
        }
        DV_E_FORMATETC
    }

    fn pull_all_to_cache(&self) -> Result<Vec<PathBuf>> {
        let mut paths = Vec::with_capacity(self.files.len());
        for entry in &self.files {
            let p = self.rt.block_on(self.file_mgr.clipboard().fetch_remote_file_to_cache(
                &self.conn,
                self.offer_id,
                entry.id,
                &entry.name,
                &self.cache_dir,
            ))?;
            paths.push(p);
        }
        Ok(paths)
    }
}

#[allow(non_snake_case)]
impl IDataObject_Impl for RemoteDragDataObject_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> windows_core::Result<STGMEDIUM> {
        if pformatetcin.is_null() {
            return Err(windows_core::Error::from_hresult(DV_E_FORMATETC));
        }
        let fmt = unsafe { &*pformatetcin };
        let hr = self.validate_format(fmt);
        if hr != S_OK {
            return Err(windows_core::Error::from_hresult(hr));
        }

        if fmt.cfFormat == CF_HDROP.0 as u16 {
            let paths = self.pull_all_to_cache().map_err(|e| {
                tracing::warn!("OLE DoDragDrop CF_HDROP pull failed: {e:#}");
                windows_core::Error::from_hresult(E_FAIL)
            })?;
            let bytes = build_hdrop_bytes(&paths).map_err(|_| windows_core::Error::from_hresult(E_FAIL))?;
            let hmem = alloc_hglobal(&bytes).map_err(|_| windows_core::Error::from_hresult(E_FAIL))?;
            self.drag_state.pulled_any.store(true, Ordering::Relaxed);
            return Ok(STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: hmem },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }

        if self.cf_descriptor != 0 && fmt.cfFormat == self.cf_descriptor {
            let bytes = build_file_group_descriptor_bytes(&self.files);
            let hmem = alloc_hglobal(&bytes).map_err(|_| windows_core::Error::from_hresult(E_FAIL))?;
            return Ok(STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: hmem },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }

        if self.cf_contents != 0 && fmt.cfFormat == self.cf_contents {
            let entry = &self.files[fmt.lindex as usize];
            let pulled = self
                .rt
                .block_on(self.file_mgr.clipboard().fetch_remote_file_to_cache(
                    &self.conn,
                    self.offer_id,
                    entry.id,
                    &entry.name,
                    &self.cache_dir,
                ))
                .map_err(|e| {
                    tracing::warn!("OLE DoDragDrop FileContents pull failed ({}): {e:#}", entry.name);
                    windows_core::Error::from_hresult(E_FAIL)
                })?;
            self.drag_state.pulled_any.store(true, Ordering::Relaxed);
            let wide_path = HSTRING::from(pulled.as_os_str());
            let stream = unsafe {
                SHCreateStreamOnFileEx(
                    &wide_path,
                    STGM_READ.0 | STGM_SHARE_DENY_WRITE.0,
                    FILE_ATTRIBUTE_NORMAL.0,
                    false,
                    None::<&IStream>,
                )?
            };
            return Ok(STGMEDIUM {
                tymed: TYMED_ISTREAM.0 as u32,
                u: STGMEDIUM_0 {
                    pstm: ManuallyDrop::new(Some(stream)),
                },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }

        Err(windows_core::Error::from_hresult(DV_E_FORMATETC))
    }

    fn GetDataHere(&self, _pformatetc: *const FORMATETC, _pmedium: *mut STGMEDIUM) -> windows_core::Result<()> {
        Err(windows_core::Error::from_hresult(E_NOTIMPL))
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        if pformatetc.is_null() {
            return DV_E_FORMATETC;
        }
        unsafe { self.validate_format(&*pformatetc) }
    }

    fn GetCanonicalFormatEtc(
        &self,
        _pformatectin: *const FORMATETC,
        _pformatetcout: *mut FORMATETC,
    ) -> HRESULT {
        E_NOTIMPL
    }

    fn SetData(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *const STGMEDIUM,
        _frelease: windows_core::BOOL,
    ) -> windows_core::Result<()> {
        Err(windows_core::Error::from_hresult(E_NOTIMPL))
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> windows_core::Result<IEnumFORMATETC> {
        if dwdirection != DATADIR_GET.0 as u32 {
            return Err(windows_core::Error::from_hresult(E_NOTIMPL));
        }
        let mut fmts = vec![RemoteDragDataObject::format_hdrop()];
        if self.cf_descriptor != 0 {
            fmts.push(self.format_descriptor());
        }
        if self.cf_contents != 0 {
            fmts.push(self.format_contents());
        }
        unsafe { SHCreateStdEnumFmtEtc(&fmts) }
    }

    fn DAdvise(
        &self,
        _pformatetc: *const FORMATETC,
        _advf: u32,
        _padvsink: windows_core::Ref<windows::Win32::System::Com::IAdviseSink>,
    ) -> windows_core::Result<u32> {
        Err(windows_core::Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
    }

    fn DUnadvise(&self, _dwconnection: u32) -> windows_core::Result<()> {
        Err(windows_core::Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
    }

    fn EnumDAdvise(&self) -> windows_core::Result<IEnumSTATDATA> {
        Err(windows_core::Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
    }
}

/// Topmost invisible catcher window's `IDropTarget` that intercepts OS drags leaving the remote desktop.
#[implement(IDropTarget)]
struct HostDragOutTarget {
    hwnd_raw: usize,
    file_mgr: Arc<FileTransferManager>,
    msg_tx: UnboundedSender<HostMsg>,
    cache_dir: PathBuf,
    drag_out_active_on_host: Arc<AtomicBool>,
}

impl HostDragOutTarget {
    fn read_paths_from_data_object(&self, pdataobj: &IDataObject) -> Vec<PathBuf> {
        let fmt = RemoteDragDataObject::format_hdrop();
        let Ok(mut medium) = (unsafe { pdataobj.GetData(&fmt) }) else {
            return Vec::new();
        };
        let paths = if (medium.tymed & (TYMED_HGLOBAL.0 as u32)) != 0 {
            let hglobal = unsafe { medium.u.hGlobal };
            if hglobal.0.is_null() {
                Vec::new()
            } else {
                extract_paths_from_hdrop(HDROP(hglobal.0), &self.cache_dir)
            }
        } else {
            Vec::new()
        };
        unsafe { ReleaseStgMedium(&mut medium) };
        paths
    }
}

#[allow(non_snake_case)]
impl IDropTarget_Impl for HostDragOutTarget_Impl {
    fn DragEnter(
        &self,
        pdataobj: windows_core::Ref<IDataObject>,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        _pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows_core::Result<()> {
        let Some(data_obj) = pdataobj.as_ref() else {
            if !pdweffect.is_null() {
                unsafe { *pdweffect = DROPEFFECT_NONE };
            }
            return Ok(());
        };
        let paths = self.read_paths_from_data_object(data_obj);
        if let Some((offer_id, entries)) = self.file_mgr.clipboard().register_local_file_offer(&paths) {
            if !pdweffect.is_null() {
                unsafe { *pdweffect = DROPEFFECT_NONE };
            }
            self.drag_out_active_on_host.store(true, Ordering::Release);
            tracing::info!(
                "Drag-out catcher detected {} file(s) (offer_id={offer_id})",
                entries.len()
            );
            let _ = self.msg_tx.send(HostMsg::DragOutOffer {
                offer_id,
                files: clip_entries_to_meta(&entries),
            });
            let hwnd = HWND(self.hwnd_raw as *mut core::ffi::c_void);
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_CATCHER_HIDE);
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        } else if !pdweffect.is_null() {
            unsafe { *pdweffect = DROPEFFECT_NONE };
        }
        Ok(())
    }

    fn DragOver(
        &self,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        _pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows_core::Result<()> {
        if !pdweffect.is_null() {
            unsafe { *pdweffect = DROPEFFECT_COPY };
        }
        Ok(())
    }

    fn DragLeave(&self) -> windows_core::Result<()> {
        Ok(())
    }

    fn Drop(
        &self,
        _pdataobj: windows_core::Ref<IDataObject>,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        _pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows_core::Result<()> {
        if !pdweffect.is_null() {
            unsafe { *pdweffect = DROPEFFECT_COPY };
        }
        let hwnd = HWND(self.hwnd_raw as *mut core::ffi::c_void);
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        Ok(())
    }
}

unsafe fn send_cancel_drag_inputs() {
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_ESCAPE,
                    ..Default::default()
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_ESCAPE,
                    dwFlags: KEYEVENTF_KEYUP,
                    ..Default::default()
                },
            },
        },
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dwFlags: MOUSEEVENTF_LEFTUP,
                    ..Default::default()
                },
            },
        },
    ];
    unsafe {
        let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

enum DndCmd {
    StartDragIn {
        offer_id: u64,
        files: Vec<ClipboardFileEntry>,
        sx: i32,
        sy: i32,
    },
    ShowCatcher {
        sx: i32,
        sy: i32,
        mon_left: i32,
        mon_right: i32,
    },
    HideCatcher,
    Stop,
}

/// Manages Windows Host OLE `DoDragDrop` (remote -> host app) and the invisible topmost `IDropTarget` catcher.
pub struct HostDndBridge {
    cmd_tx: mpsc::Sender<DndCmd>,
    hwnd_raw: usize,
    drag_state: Arc<DragInState>,
    drag_out_active_on_host: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    worker: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl HostDndBridge {
    pub fn start(
        file_mgr: Arc<FileTransferManager>,
        conn: Connection,
        msg_tx: UnboundedSender<HostMsg>,
        session_stop: Arc<AtomicBool>,
        rt: tokio::runtime::Handle,
    ) -> Option<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<usize>>(1);
        let drag_state = Arc::new(DragInState::new());
        let drag_state_w = Arc::clone(&drag_state);
        let drag_out_active_on_host = Arc::new(AtomicBool::new(false));
        let drag_out_active_w = Arc::clone(&drag_out_active_on_host);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_w = Arc::clone(&stop);

        let worker = std::thread::Builder::new()
            .name("reach-host-dnd".into())
            .spawn(move || {
                run_dnd_sta_thread(
                    cmd_rx,
                    ready_tx,
                    file_mgr,
                    conn,
                    msg_tx,
                    drag_state_w,
                    drag_out_active_w,
                    stop_w,
                    session_stop,
                    rt,
                );
            })
            .ok()?;

        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(hwnd_raw)) => Some(Self {
                cmd_tx,
                hwnd_raw,
                drag_state,
                drag_out_active_on_host,
                stop,
                worker: std::sync::Mutex::new(Some(worker)),
            }),
            Ok(Err(e)) => {
                tracing::warn!("HostDndBridge STA init failed: {e:#}");
                let _ = worker.join();
                None
            }
            Err(_) => {
                tracing::warn!("HostDndBridge STA init timed out");
                None
            }
        }
    }

    fn wake(&self) {
        if self.hwnd_raw != 0 {
            let hwnd = HWND(self.hwnd_raw as *mut core::ffi::c_void);
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_DND_WAKE, WPARAM(0), LPARAM(0));
            }
        }
    }

    fn send_cmd(&self, cmd: DndCmd) {
        let _ = self.cmd_tx.send(cmd);
        if self.hwnd_raw != 0 {
            let hwnd = HWND(self.hwnd_raw as *mut core::ffi::c_void);
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_DND_CMD, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn on_drag_in_enter(
        &self,
        offer_id: u64,
        files: Vec<DragFileMeta>,
        x_norm: u16,
        y_norm: u16,
        mon_rect: (i32, i32, i32, i32),
    ) {
        if files.is_empty() {
            return;
        }
        let (sx, sy) = norm_to_screen(x_norm, y_norm, mon_rect);
        unsafe {
            let _ = SetCursorPos(sx, sy);
        }
        self.drag_state.begin();
        self.send_cmd(DndCmd::StartDragIn {
            offer_id,
            files: meta_to_clip_entries(&files),
            sx,
            sy,
        });
    }

    pub fn on_drag_in_move(&self, x_norm: u16, y_norm: u16, mon_rect: (i32, i32, i32, i32)) {
        let (sx, sy) = norm_to_screen(x_norm, y_norm, mon_rect);
        unsafe {
            let _ = SetCursorPos(sx, sy);
        }
        self.drag_state.touch();
        self.wake();
    }

    pub fn on_drag_in_drop(&self, x_norm: u16, y_norm: u16, mon_rect: (i32, i32, i32, i32)) {
        let (sx, sy) = norm_to_screen(x_norm, y_norm, mon_rect);
        unsafe {
            let _ = SetCursorPos(sx, sy);
        }
        self.drag_state.request_drop();
        self.wake();
    }

    pub fn on_drag_in_leave(&self) {
        self.drag_state.request_cancel();
        self.wake();
    }

    pub fn on_drag_out_probe(&self, x_norm: u16, y_norm: u16, mon_rect: (i32, i32, i32, i32)) {
        let (sx, sy) = norm_to_screen(x_norm, y_norm, mon_rect);
        self.send_cmd(DndCmd::ShowCatcher {
            sx,
            sy,
            mon_left: mon_rect.0,
            mon_right: mon_rect.2,
        });
    }

    pub fn clear_drag_out_active(&self) {
        self.drag_out_active_on_host.store(false, Ordering::Release);
    }

    pub fn on_drag_out_cancel(&self) {
        self.send_cmd(DndCmd::HideCatcher);
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.drag_state.request_cancel();
        self.send_cmd(DndCmd::Stop);
        self.wake();
        if let Some(w) = self.worker.lock().unwrap().take() {
            let _ = w.join();
        }
    }
}

unsafe extern "system" fn dnd_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TIMER if wparam.0 == TIMER_CATCHER_HIDE => unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_CATCHER_HIDE);
            let _ = ShowWindow(hwnd, SW_HIDE);
            LRESULT(0)
        },
        WM_DESTROY => unsafe {
            PostQuitMessage(0);
            LRESULT(0)
        },
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Create and register a borderless invisible layered topmost `IDropTarget` catcher window.
/// Caller must run on an STA thread with `OleInitialize` active.
pub(crate) fn create_and_register_catcher_window(target: &IDropTarget) -> Result<HWND> {
    unsafe {
        let cls_name = w!("ReachDndCatcherWnd");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(dnd_wnd_proc),
            lpszClassName: cls_name,
            hbrBackground: HBRUSH::default(),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            cls_name,
            w!("Reach DnD Catcher"),
            WS_POPUP,
            -32000,
            -32000,
            48,
            48,
            None,
            None,
            None,
            None,
        )
        .context("CreateWindowExW for DnD catcher")?;

        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 1, LWA_ALPHA);
        RegisterDragDrop(hwnd, target).context("RegisterDragDrop on DnD catcher")?;
        Ok(hwnd)
    }
}

#[allow(clippy::too_many_arguments)]
fn run_dnd_sta_thread(
    cmd_rx: mpsc::Receiver<DndCmd>,
    ready_tx: mpsc::SyncSender<Result<usize>>,
    file_mgr: Arc<FileTransferManager>,
    conn: Connection,
    msg_tx: UnboundedSender<HostMsg>,
    drag_state: Arc<DragInState>,
    drag_out_active_on_host: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    session_stop: Arc<AtomicBool>,
    rt: tokio::runtime::Handle,
) {
    let ole_ok = unsafe { OleInitialize(None).is_ok() };
    if !ole_ok {
        let _ = ready_tx.send(Err(anyhow::anyhow!("OleInitialize failed on DnD thread")));
        return;
    }

    let dummy_hwnd = match unsafe {
        let cls_name = w!("ReachDndCatcherWnd");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(dnd_wnd_proc),
            lpszClassName: cls_name,
            hbrBackground: HBRUSH::default(),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            cls_name,
            w!("Reach DnD Catcher"),
            WS_POPUP,
            -32000,
            -32000,
            48,
            48,
            None,
            None,
            None,
            None,
        )
    } {
        Ok(h) => h,
        Err(e) => {
            let _ = ready_tx.send(Err(anyhow::anyhow!("CreateWindowExW failed: {e}")));
            unsafe { OleUninitialize() };
            return;
        }
    };

    unsafe {
        let _ = SetLayeredWindowAttributes(dummy_hwnd, COLORREF(0), 1, LWA_ALPHA);
    }

    let drop_target: IDropTarget = HostDragOutTarget {
        hwnd_raw: dummy_hwnd.0 as usize,
        file_mgr: Arc::clone(&file_mgr),
        msg_tx: msg_tx.clone(),
        cache_dir: file_mgr.clip_cache_dir(),
        drag_out_active_on_host: Arc::clone(&drag_out_active_on_host),
    }
    .into();

    if let Err(e) = unsafe { RegisterDragDrop(dummy_hwnd, &drop_target) } {
        let _ = unsafe { DestroyWindow(dummy_hwnd) };
        unsafe { OleUninitialize() };
        let _ = ready_tx.send(Err(anyhow::anyhow!("RegisterDragDrop failed: {e}")));
        return;
    }

    let _ = ready_tx.send(Ok(dummy_hwnd.0 as usize));

    let mut msg = MSG::default();
    loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                DndCmd::StartDragIn {
                    offer_id,
                    files,
                    sx,
                    sy,
                } => {
                    execute_remote_ole_drag(
                        dummy_hwnd,
                        offer_id,
                        files,
                        sx,
                        sy,
                        &file_mgr,
                        &conn,
                        &msg_tx,
                        &drag_state,
                        &session_stop,
                        &rt,
                    );
                }
                DndCmd::ShowCatcher {
                    sx,
                    sy,
                    mon_left,
                    mon_right,
                } => unsafe {
                    let _ = SetWindowPos(
                        dummy_hwnd,
                        Some(HWND_TOPMOST),
                        sx - 32,
                        sy - 32,
                        64,
                        64,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                    let jx = catcher_nudge_x(sx, mon_left, mon_right);
                    let _ = SetCursorPos(jx, sy);
                    let _ = SetTimer(Some(dummy_hwnd), TIMER_CATCHER_HIDE, 80, None);
                },
                DndCmd::HideCatcher => unsafe {
                    let _ = KillTimer(Some(dummy_hwnd), TIMER_CATCHER_HIDE);
                    let _ = ShowWindow(dummy_hwnd, SW_HIDE);
                    if drag_out_active_on_host.swap(false, Ordering::AcqRel) {
                        send_cancel_drag_inputs();
                        tracing::info!("Cancelled host OLE drag after client drag-out hand-off");
                    }
                },
                DndCmd::Stop => {
                    let _ = unsafe { DestroyWindow(dummy_hwnd) };
                }
            }
        }

        if stop.load(Ordering::Relaxed) || session_stop.load(Ordering::Relaxed) {
            break;
        }
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if !ret.as_bool() {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    unsafe {
        let _ = RevokeDragDrop(dummy_hwnd);
        let _ = DestroyWindow(dummy_hwnd);
        OleUninitialize();
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_remote_ole_drag(
    timer_hwnd: HWND,
    offer_id: u64,
    files: Vec<ClipboardFileEntry>,
    sx: i32,
    sy: i32,
    file_mgr: &Arc<FileTransferManager>,
    conn: &Connection,
    msg_tx: &UnboundedSender<HostMsg>,
    drag_state: &Arc<DragInState>,
    session_stop: &Arc<AtomicBool>,
    rt: &tokio::runtime::Handle,
) {
    let data_obj = build_remote_drag_data_object(
        offer_id,
        files.clone(),
        Arc::clone(file_mgr),
        conn.clone(),
        Arc::clone(drag_state),
        rt.clone(),
    );
    let drop_source: IDropSource = RemoteDropSource {
        state: Arc::clone(drag_state),
        session_stop: Arc::clone(session_stop),
        msg_tx: msg_tx.clone(),
    }
    .into();

    unsafe {
        let _ = SetCursorPos(sx, sy);
        let _ = SetTimer(Some(timer_hwnd), TIMER_DND_POLL, 20, None);
    }
    let mut effect = DROPEFFECT_NONE;
    let hr = unsafe { DoDragDrop(&data_obj, &drop_source, DROPEFFECT_COPY, &mut effect) };
    unsafe {
        let _ = KillTimer(Some(timer_hwnd), TIMER_DND_POLL);
    }

    let dropped = hr == DRAGDROP_S_DROP;
    let pulled = drag_state.pulled_any.load(Ordering::Relaxed);
    tracing::info!(
        "OLE DoDragDrop finished: hr=0x{:08x} effect={} pulled_by_target={pulled}",
        hr.0 as u32,
        effect.0
    );

    // Fallback: if user released over a non-OLE area (or effect was NONE on drop), save directly into Inbox + CF_HDROP.
    if (dropped || drag_state.phase.load(Ordering::Relaxed) == PHASE_DROP) && !pulled {
        let file_mgr_c = Arc::clone(file_mgr);
        let conn_c = conn.clone();
        let inbox = file_mgr.inbox_dir();
        rt.spawn(async move {
            let mut saved = Vec::new();
            for entry in files {
                match file_mgr_c
                    .clipboard()
                    .fetch_remote_file_to_dir(&conn_c, offer_id, entry.id, &entry.name, &inbox)
                    .await
                {
                    Ok(p) => saved.push(p),
                    Err(e) => tracing::warn!("DoDragDrop fallback Inbox pull failed: {e:#}"),
                }
            }
            if !saved.is_empty() {
                if let Some((h, _)) = reach_files::inspect_files_for_clipboard(&saved) {
                    file_mgr_c.clipboard().record_known_hash(h, None);
                }
                tracing::info!("staged {} DragIn fallback file(s) into Inbox", saved.len());
                let _ = FileTransferPurpose::WindowDrop;
                let _ = set_windows_clipboard_hdrop(&saved);
            }
        });
    }

    drag_state.phase.store(PHASE_IDLE, Ordering::Relaxed);
    let _ = msg_tx.send(HostMsg::DragInState { accepted: false });
}

pub(crate) fn build_remote_drag_data_object(
    offer_id: u64,
    files: Vec<ClipboardFileEntry>,
    file_mgr: Arc<FileTransferManager>,
    conn: Connection,
    drag_state: Arc<DragInState>,
    rt: tokio::runtime::Handle,
) -> IDataObject {
    let cf_descriptor = unsafe { RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW) } as u16;
    let cf_contents = unsafe { RegisterClipboardFormatW(CFSTR_FILECONTENTS) } as u16;
    RemoteDragDataObject {
        cf_descriptor,
        cf_contents,
        offer_id,
        files,
        cache_dir: file_mgr.clip_cache_dir().join("drag_in"),
        file_mgr,
        conn,
        rt,
        drag_state,
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_drop_source_state_machine_controls_continue_drop_and_cancel() {
        let st = DragInState::new();
        st.begin();
        assert_eq!(st.eval_continue(false, false), S_OK);
        assert_eq!(st.eval_continue(false, true), DRAGDROP_S_CANCEL);

        st.begin();
        st.request_drop();
        assert_eq!(st.eval_continue(false, false), DRAGDROP_S_DROP);

        st.begin();
        assert_eq!(st.eval_continue(true, false), DRAGDROP_S_CANCEL);

        st.begin();
        st.request_cancel();
        assert_eq!(st.eval_continue(false, false), DRAGDROP_S_CANCEL);
    }

    #[test]
    fn hdrop_bytes_build_and_extract_roundtrip() {
        let root = std::env::temp_dir().join(format!(
            "reach-hdrop-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let f1 = root.join("one #1.txt");
        let f2 = root.join("two.bin");
        std::fs::write(&f1, b"1").unwrap();
        std::fs::write(&f2, b"2").unwrap();

        let bytes = build_hdrop_bytes(&[f1.clone(), f2.clone()]).unwrap();
        let hmem = alloc_hglobal(&bytes).unwrap();
        let extracted = extract_paths_from_hdrop(HDROP(hmem.0), &root.join(".clip_cache"));
        unsafe {
            let _ = windows::Win32::Foundation::GlobalFree(Some(hmem));
        }
        assert_eq!(extracted, vec![f1, f2]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn catcher_nudge_stays_within_monitor_bounds() {
        assert_eq!(catcher_nudge_x(0, 0, 1920), 1);
        assert_eq!(catcher_nudge_x(1, 0, 1920), 2);
        assert_eq!(catcher_nudge_x(500, 0, 1920), 499);
        assert_eq!(catcher_nudge_x(1919, 0, 1920), 1918);
        assert_eq!(catcher_nudge_x(3440, 3440, 5360), 3441);
        assert_eq!(catcher_nudge_x(5359, 3440, 5360), 5358);
    }
}
