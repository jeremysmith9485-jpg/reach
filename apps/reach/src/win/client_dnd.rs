//! Windows client-side bidirectional OLE Drag-and-Drop:
//! - `ViewerDropTarget` (`IDropTarget` registered on viewer `HWND`): forwards real Windows
//!   Explorer / desktop drags (`DragInEnter`/`DragInMove`/`DragInLeave`/`DragInDrop`) to host apps.
//! - `ClientDropSource` (`IDropSource`) + `run_client_drag_out`: runs OLE `DoDragDrop` locally on
//!   the client STA thread when `HostMsg::DragOutOffer` arrives, fetching files lazily over `RCFL`.

#![allow(dead_code, unsafe_op_in_unsafe_fn)]

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use iroh::endpoint::Connection;
use reach_files::FileTransferManager;
use reach_proto::control::{ClientMsg, DragFileMeta};
use windows::Win32::Foundation::{
    DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, HWND, POINT, POINTL, S_OK,
};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Com::{IDataObject, TYMED_HGLOBAL};
use windows::Win32::System::Ole::{
    ReleaseStgMedium, CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropSource,
    IDropSource_Impl, IDropTarget, IDropTarget_Impl,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Shell::HDROP;
use windows_core::{implement, HRESULT};

use super::clip_files::extract_paths_from_hdrop;
use super::dnd::{build_remote_drag_data_object, meta_to_clip_entries, DragInState};

/// MK_LBUTTON bit in OLE `grfKeyState` (`MODIFIERKEYS_FLAGS`).
const MK_LBUTTON_MASK: u32 = 0x0001;

#[derive(Debug, Clone)]
pub enum DropTargetEvent {
    Enter {
        files: Vec<PathBuf>,
        x_px: i32,
        y_px: i32,
    },
    Move {
        x_px: i32,
        y_px: i32,
    },
    Leave,
    Drop {
        files: Vec<PathBuf>,
        x_px: i32,
        y_px: i32,
    },
}

/// Viewer-side `IDropTarget` registered via `RegisterDragDrop(hwnd, ...)`.
#[implement(IDropTarget)]
pub struct ViewerDropTarget {
    hwnd_raw: usize,
    cache_dir: PathBuf,
    accepted_by_host: Arc<AtomicBool>,
    callback: Arc<dyn Fn(DropTargetEvent) + Send + Sync>,
    active_files: std::sync::Mutex<Vec<PathBuf>>,
    last_move_sent: std::sync::Mutex<Instant>,
}

impl ViewerDropTarget {
    pub fn new(
        hwnd: HWND,
        cache_dir: PathBuf,
        accepted_by_host: Arc<AtomicBool>,
        callback: Arc<dyn Fn(DropTargetEvent) + Send + Sync>,
    ) -> Self {
        Self {
            hwnd_raw: hwnd.0 as usize,
            cache_dir,
            accepted_by_host,
            callback,
            active_files: std::sync::Mutex::new(Vec::new()),
            last_move_sent: std::sync::Mutex::new(Instant::now()),
        }
    }

    fn screen_to_client_px(&self, pt: &POINTL) -> (i32, i32) {
        let mut p = POINT { x: pt.x, y: pt.y };
        unsafe {
            let _ = ScreenToClient(HWND(self.hwnd_raw as *mut c_void), &mut p);
        }
        (p.x, p.y)
    }

    fn read_hdrop_files(&self, pdataobj: &IDataObject) -> Vec<PathBuf> {
        let fmt = windows::Win32::System::Com::FORMATETC {
            cfFormat: CF_HDROP.0 as u16,
            ptd: std::ptr::null_mut(),
            dwAspect: windows::Win32::System::Com::DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        let Ok(mut medium) = (unsafe { pdataobj.GetData(&fmt) }) else {
            return Vec::new();
        };
        let paths = if (medium.tymed & (TYMED_HGLOBAL.0 as u32)) != 0 {
            let hglobal = unsafe { medium.u.hGlobal };
            if hglobal.0.is_null() {
                Vec::new()
            } else {
                extract_paths_from_hdrop(HDROP(hglobal.0), &self.cache_dir)
                    .into_iter()
                    .filter(|p| p.is_file())
                    .collect()
            }
        } else {
            Vec::new()
        };
        unsafe { ReleaseStgMedium(&mut medium) };
        paths
    }
}

#[allow(non_snake_case)]
impl IDropTarget_Impl for ViewerDropTarget_Impl {
    fn DragEnter(
        &self,
        pdataobj: windows_core::Ref<IDataObject>,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows_core::Result<()> {
        let files = pdataobj
            .as_ref()
            .map(|o| self.read_hdrop_files(o))
            .unwrap_or_default();
        if let Ok(mut g) = self.active_files.lock() {
            *g = files.clone();
        }
        if files.is_empty() {
            if !pdweffect.is_null() {
                unsafe { *pdweffect = DROPEFFECT_NONE };
            }
            return Ok(());
        }
        self.accepted_by_host.store(true, Ordering::Relaxed);
        let (x_px, y_px) = self.screen_to_client_px(pt);
        (self.callback)(DropTargetEvent::Enter { files, x_px, y_px });
        if !pdweffect.is_null() {
            unsafe { *pdweffect = DROPEFFECT_COPY };
        }
        Ok(())
    }

    fn DragOver(
        &self,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows_core::Result<()> {
        let has_files = self
            .active_files
            .lock()
            .map(|g| !g.is_empty())
            .unwrap_or(false);
        if !has_files {
            if !pdweffect.is_null() {
                unsafe { *pdweffect = DROPEFFECT_NONE };
            }
            return Ok(());
        }
        if let Ok(mut last) = self.last_move_sent.lock() {
            if last.elapsed().as_millis() >= 16 {
                *last = Instant::now();
                let (x_px, y_px) = self.screen_to_client_px(pt);
                (self.callback)(DropTargetEvent::Move { x_px, y_px });
            }
        }
        let eff = if self.accepted_by_host.load(Ordering::Relaxed) {
            DROPEFFECT_COPY
        } else {
            DROPEFFECT_NONE
        };
        if !pdweffect.is_null() {
            unsafe { *pdweffect = eff };
        }
        Ok(())
    }

    fn DragLeave(&self) -> windows_core::Result<()> {
        if let Ok(mut g) = self.active_files.lock() {
            g.clear();
        }
        (self.callback)(DropTargetEvent::Leave);
        Ok(())
    }

    fn Drop(
        &self,
        pdataobj: windows_core::Ref<IDataObject>,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows_core::Result<()> {
        let files = pdataobj
            .as_ref()
            .map(|o| self.read_hdrop_files(o))
            .filter(|v| !v.is_empty())
            .or_else(|| self.active_files.lock().ok().map(|mut g| std::mem::take(&mut *g)))
            .unwrap_or_default();
        if files.is_empty() {
            if !pdweffect.is_null() {
                unsafe { *pdweffect = DROPEFFECT_NONE };
            }
            return Ok(());
        }
        let (x_px, y_px) = self.screen_to_client_px(pt);
        (self.callback)(DropTargetEvent::Drop { files, x_px, y_px });
        if !pdweffect.is_null() {
            unsafe { *pdweffect = DROPEFFECT_COPY };
        }
        Ok(())
    }
}

/// Evaluate `IDropSource::QueryContinueDrag` for local Windows client drag-out.
pub fn eval_client_drop_source_continue(
    escape_pressed: bool,
    session_stopped: bool,
    key_state_flags: u32,
) -> HRESULT {
    if escape_pressed || session_stopped {
        return DRAGDROP_S_CANCEL;
    }
    if (key_state_flags & MK_LBUTTON_MASK) == 0 {
        return DRAGDROP_S_DROP;
    }
    S_OK
}

#[implement(IDropSource)]
struct ClientDropSource {
    session_stop: Arc<AtomicBool>,
}

#[allow(non_snake_case)]
impl IDropSource_Impl for ClientDropSource_Impl {
    fn QueryContinueDrag(
        &self,
        fescapepressed: windows_core::BOOL,
        grfkeystate: MODIFIERKEYS_FLAGS,
    ) -> HRESULT {
        eval_client_drop_source_continue(
            fescapepressed.as_bool(),
            self.session_stop.load(Ordering::Relaxed),
            grfkeystate.0,
        )
    }

    fn GiveFeedback(&self, _dweffect: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// Run OLE `DoDragDrop` on the viewer's STA thread when the host sends `HostMsg::DragOutOffer`.
pub fn run_client_drag_out(
    offer_id: u64,
    files: Vec<DragFileMeta>,
    file_mgr: Arc<FileTransferManager>,
    conn: Connection,
    session_stop: Arc<AtomicBool>,
    rt: tokio::runtime::Handle,
    send_ctrl: &dyn Fn(ClientMsg),
) {
    let entries = meta_to_clip_entries(&files);
    if entries.is_empty() {
        return;
    }
    let state = Arc::new(DragInState::new());
    state.begin();
    let data_obj = build_remote_drag_data_object(
        offer_id,
        entries,
        file_mgr,
        conn,
        Arc::clone(&state),
        rt,
    );
    let source: IDropSource = ClientDropSource { session_stop }.into();
    let mut effect = DROPEFFECT_NONE;
    let hr = unsafe {
        windows::Win32::System::Ole::DoDragDrop(&data_obj, &source, DROPEFFECT_COPY, &mut effect)
    };
    tracing::info!(
        "Client OLE Drag-Out finished: offer_id={offer_id} hr=0x{:08x} effect={}",
        hr.0 as u32,
        effect.0
    );
    send_ctrl(ClientMsg::DragOutCancel);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_drop_source_continue_tracks_lbutton_and_escape() {
        assert_eq!(eval_client_drop_source_continue(false, false, MK_LBUTTON_MASK), S_OK);
        assert_eq!(eval_client_drop_source_continue(false, false, 0), DRAGDROP_S_DROP);
        assert_eq!(eval_client_drop_source_continue(true, false, MK_LBUTTON_MASK), DRAGDROP_S_CANCEL);
        assert_eq!(eval_client_drop_source_continue(false, true, MK_LBUTTON_MASK), DRAGDROP_S_CANCEL);
    }
}
