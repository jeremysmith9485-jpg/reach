//! Windows file clipboard (`CF_HDROP`) and lazy OLE delayed-rendering
//! (`CFSTR_FILEDESCRIPTORW` + `CFSTR_FILECONTENTS` via `IDataObject`).

use std::ffi::OsStr;
use std::mem::{offset_of, size_of, ManuallyDrop};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use iroh::endpoint::Connection;
use reach_files::{ClipboardFileEntry, ClipboardSyncManager};
use windows::Win32::Foundation::{
    GlobalFree, DV_E_FORMATETC, DV_E_LINDEX, DV_E_TYMED, E_FAIL, E_NOTIMPL, FILETIME, HANDLE,
    HGLOBAL, HWND, OLE_E_ADVISENOTSUPPORTED, POINT, S_OK,
};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
use windows::Win32::System::Com::{
    IDataObject, IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, IStream, DATADIR_GET,
    DVASPECT_CONTENT, FORMATETC, STGMEDIUM, STGMEDIUM_0, STGM_READ, STGM_SHARE_DENY_WRITE,
    TYMED_HGLOBAL, TYMED_ISTREAM,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT};
use windows::Win32::System::Ole::{OleIsCurrentClipboard, OleSetClipboard, CF_HDROP};
use windows::Win32::UI::Shell::{
    DragQueryFileW, SHCreateStdEnumFmtEtc, SHCreateStreamOnFileEx, CFSTR_FILECONTENTS,
    CFSTR_FILEDESCRIPTORW, DROPFILES, FD_FILESIZE, FD_PROGRESSUI, FD_WRITESTIME, FILEDESCRIPTORW,
    FILEGROUPDESCRIPTORW, HDROP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
};
use windows_core::{implement, HRESULT, HSTRING};

/// Unix epoch to Windows FILETIME epoch offset in 100-ns intervals (1601 -> 1970).
const UNIX_TO_FILETIME_SECS: u64 = 11_644_473_600;

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

/// Non-blocking STA message pump so `OleSetClipboard`'s invisible clipboard window serves `IDataObject` calls.
pub fn pump_sta_messages() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Extract regular filesystem paths from an `HDROP`, ignoring Reach's `.clip_cache` directory.
pub fn extract_paths_from_hdrop(hdrop: HDROP, cache_dir: &Path) -> Vec<PathBuf> {
    unsafe {
        let count = DragQueryFileW(hdrop, u32::MAX, None);
        if count == 0 {
            return Vec::new();
        }
        let capped = count.min(reach_files::MAX_CLIPBOARD_FILE_COUNT as u32);
        let mut out = Vec::with_capacity(capped as usize);
        for idx in 0..capped {
            let len = DragQueryFileW(hdrop, idx, None);
            if len == 0 {
                continue;
            }
            let mut buf = vec![0u16; (len as usize) + 1];
            let written = DragQueryFileW(hdrop, idx, Some(&mut buf));
            if written == 0 {
                continue;
            }
            let s = String::from_utf16_lossy(&buf[..written as usize]);
            let p = PathBuf::from(s);
            if p.is_file() && !p.starts_with(cache_dir) {
                out.push(p);
            }
        }
        out
    }
}

/// Read local filesystem paths from Windows `CF_HDROP`, ignoring Reach's own `.clip_cache` staging dir.
pub fn read_windows_clipboard_hdrop(cache_dir: &Path) -> Option<Vec<PathBuf>> {
    unsafe {
        if IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_err() {
            return None;
        }
        if OpenClipboard(None).is_err() {
            return None;
        }
        let _guard = ClipboardGuard;
        let handle = GetClipboardData(CF_HDROP.0 as u32).ok()?;
        let out = extract_paths_from_hdrop(HDROP(handle.0), cache_dir);
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }
}

/// Build raw `DROPFILES` + double-NUL UTF-16LE byte block for `CF_HDROP` clipboard or `IDataObject`.
pub fn build_hdrop_bytes(paths: &[PathBuf]) -> Result<Vec<u8>> {
    let existing: Vec<&PathBuf> = paths.iter().filter(|p| p.is_file()).collect();
    if existing.is_empty() {
        bail!("no existing files to place in DROPFILES block");
    }

    let mut utf16_paths: Vec<u16> = Vec::new();
    for p in existing {
        utf16_paths.extend(OsStr::new(p.as_os_str()).encode_wide());
        utf16_paths.push(0);
    }
    utf16_paths.push(0);

    let header = DROPFILES {
        pFiles: size_of::<DROPFILES>() as u32,
        pt: POINT { x: 0, y: 0 },
        fNC: false.into(),
        fWide: true.into(),
    };

    let mut bytes = Vec::with_capacity(size_of::<DROPFILES>() + utf16_paths.len() * 2);
    let hdr_slice = unsafe {
        std::slice::from_raw_parts((&header as *const DROPFILES).cast::<u8>(), size_of::<DROPFILES>())
    };
    bytes.extend_from_slice(hdr_slice);
    let data_slice = unsafe {
        std::slice::from_raw_parts(utf16_paths.as_ptr().cast::<u8>(), utf16_paths.len() * 2)
    };
    bytes.extend_from_slice(data_slice);
    Ok(bytes)
}

/// Stage real local files (e.g. received in Inbox after a `WindowDrop`) onto the Windows `CF_HDROP` clipboard.
pub fn set_windows_clipboard_hdrop(paths: &[PathBuf]) -> Result<()> {
    let bytes = build_hdrop_bytes(paths)?;
    let hmem = alloc_hglobal(&bytes).context("allocate DROPFILES HGLOBAL")?;
    unsafe {
        if let Err(e) = OpenClipboard(Some(HWND::default())) {
            let _ = GlobalFree(Some(hmem));
            return Err(anyhow::anyhow!("OpenClipboard failed: {e}"));
        }
        let _guard = ClipboardGuard;
        if let Err(e) = EmptyClipboard() {
            let _ = GlobalFree(Some(hmem));
            return Err(anyhow::anyhow!("EmptyClipboard failed: {e}"));
        }
        if let Err(e) = SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(hmem.0))) {
            let _ = GlobalFree(Some(hmem));
            return Err(anyhow::anyhow!("SetClipboardData(CF_HDROP) failed: {e}"));
        }
    }
    Ok(())
}

/// Build the packed `FILEGROUPDESCRIPTORW` + `FILEDESCRIPTORW[]` memory block for Explorer virtual file clipboard.
pub fn build_file_group_descriptor_bytes(files: &[ClipboardFileEntry]) -> Vec<u8> {
    let header_len = offset_of!(FILEGROUPDESCRIPTORW, fgd);
    let desc_size = size_of::<FILEDESCRIPTORW>();
    let mut out = Vec::with_capacity(header_len + files.len() * desc_size);
    let c_items = (files.len() as u32).to_le_bytes();
    out.extend_from_slice(&c_items);
    while out.len() < header_len {
        out.push(0);
    }

    for entry in files {
        let mut fd = FILEDESCRIPTORW::default();
        fd.dwFlags = (FD_FILESIZE.0 | FD_WRITESTIME.0 | FD_PROGRESSUI.0) as u32;
        fd.nFileSizeHigh = (entry.size >> 32) as u32;
        fd.nFileSizeLow = (entry.size & 0xFFFF_FFFF) as u32;
        if entry.modified_unix > 0 {
            let intervals = entry
                .modified_unix
                .saturating_add(UNIX_TO_FILETIME_SECS)
                .saturating_mul(10_000_000);
            fd.ftLastWriteTime = FILETIME {
                dwLowDateTime: (intervals & 0xFFFF_FFFF) as u32,
                dwHighDateTime: (intervals >> 32) as u32,
            };
        }
        let mut name_buf = [0u16; 260];
        let mut idx = 0usize;
        for unit in entry.name.encode_utf16() {
            if idx + 1 >= name_buf.len() {
                break;
            }
            name_buf[idx] = unit;
            idx += 1;
        }
        name_buf[idx] = 0;
        fd.cFileName = name_buf;

        let raw = unsafe {
            std::slice::from_raw_parts((&fd as *const FILEDESCRIPTORW).cast::<u8>(), desc_size)
        };
        out.extend_from_slice(raw);
    }
    out
}

pub(crate) fn alloc_hglobal(bytes: &[u8]) -> Result<HGLOBAL> {
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len().max(1))
            .context("GlobalAlloc failed")?;
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            let _ = GlobalFree(Some(hmem));
            bail!("GlobalLock returned null");
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
        let _ = GlobalUnlock(hmem);
        Ok(hmem)
    }
}

#[implement(IDataObject)]
struct DelayedFileDataObject {
    cf_descriptor: u16,
    cf_contents: u16,
    offer_id: u64,
    files: Vec<ClipboardFileEntry>,
    clip_mgr: Arc<ClipboardSyncManager>,
    conn: Connection,
    cache_dir: PathBuf,
    rt: tokio::runtime::Handle,
}

impl DelayedFileDataObject {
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
        if fmt.cfFormat == self.cf_descriptor {
            if fmt.lindex != -1 && fmt.lindex != 0 {
                return DV_E_LINDEX;
            }
            if (fmt.tymed & (TYMED_HGLOBAL.0 as u32)) == 0 {
                return DV_E_TYMED;
            }
            return S_OK;
        }
        if fmt.cfFormat == self.cf_contents {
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
}

#[allow(non_snake_case)]
impl IDataObject_Impl for DelayedFileDataObject_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> windows_core::Result<STGMEDIUM> {
        if pformatetcin.is_null() {
            return Err(windows_core::Error::from_hresult(DV_E_FORMATETC));
        }
        let fmt = unsafe { &*pformatetcin };
        let hr = self.validate_format(fmt);
        if hr != S_OK {
            return Err(windows_core::Error::from_hresult(hr));
        }

        if fmt.cfFormat == self.cf_descriptor {
            let bytes = build_file_group_descriptor_bytes(&self.files);
            let hmem = alloc_hglobal(&bytes).map_err(|e| {
                tracing::warn!("delayed descriptor GlobalAlloc failed: {e:#}");
                windows_core::Error::from_hresult(E_FAIL)
            })?;
            return Ok(STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: hmem },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }

        if fmt.cfFormat == self.cf_contents {
            let entry = &self.files[fmt.lindex as usize];
            let pulled = self
                .rt
                .block_on(self.clip_mgr.fetch_remote_file_to_cache(
                    &self.conn,
                    self.offer_id,
                    entry.id,
                    &entry.name,
                    &self.cache_dir,
                ))
                .map_err(|e| {
                    tracing::warn!("lazy CFSTR_FILECONTENTS pull failed ({}): {e:#}", entry.name);
                    windows_core::Error::from_hresult(E_FAIL)
                })?;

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
        let formats = [self.format_descriptor(), self.format_contents()];
        unsafe { SHCreateStdEnumFmtEtc(&formats) }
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

/// Expose remote clipboard files to Windows Explorer via OLE delayed rendering (`CFSTR_FILEDESCRIPTORW` / `CFSTR_FILECONTENTS`).
pub fn set_windows_delayed_file_offer(
    offer_id: u64,
    files: Vec<ClipboardFileEntry>,
    clip_mgr: Arc<ClipboardSyncManager>,
    conn: Connection,
    cache_dir: PathBuf,
    rt: tokio::runtime::Handle,
) -> Result<IDataObject> {
    if files.is_empty() {
        bail!("cannot set empty delayed file offer");
    }
    let cf_descriptor = unsafe { RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW) } as u16;
    let cf_contents = unsafe { RegisterClipboardFormatW(CFSTR_FILECONTENTS) } as u16;
    if cf_descriptor == 0 || cf_contents == 0 {
        bail!("RegisterClipboardFormatW failed for FileGroupDescriptorW / FileContents");
    }

    let obj: IDataObject = DelayedFileDataObject {
        cf_descriptor,
        cf_contents,
        offer_id,
        files,
        clip_mgr,
        conn,
        cache_dir,
        rt,
    }
    .into();

    unsafe { OleSetClipboard(&obj) }.context("OleSetClipboard(DelayedFileDataObject) failed")?;
    Ok(obj)
}

/// Returns `true` if `obj` is still the active owner of the Windows OLE clipboard.
pub fn is_current_ole_clipboard(obj: &IDataObject) -> bool {
    unsafe { OleIsCurrentClipboard(obj).is_ok() }
}

/// Clear the OLE clipboard cleanly if Reach still owns it before STA teardown.
pub fn clear_ole_clipboard_if_owned(obj: &IDataObject) {
    if is_current_ole_clipboard(obj) {
        let _ = unsafe { OleSetClipboard(None::<&IDataObject>) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_file_group_descriptor_binary_layout() {
        let files = vec![
            ClipboardFileEntry {
                id: 1,
                name: "screenshot #1.png".into(),
                size: 0x0000_0001_2345_6789,
                modified_unix: 1_700_000_000,
            },
            ClipboardFileEntry {
                id: 2,
                name: "readme.txt".into(),
                size: 42,
                modified_unix: 0,
            },
        ];
        let bytes = build_file_group_descriptor_bytes(&files);
        let hdr_len = offset_of!(FILEGROUPDESCRIPTORW, fgd);
        let item_len = size_of::<FILEDESCRIPTORW>();
        assert_eq!(bytes.len(), hdr_len + 2 * item_len);
        assert_eq!(u32::from_le_bytes(bytes[0..4].try_into().unwrap()), 2);

        let first =
            unsafe { std::ptr::read_unaligned(bytes[hdr_len..].as_ptr().cast::<FILEDESCRIPTORW>()) };
        let hi = first.nFileSizeHigh;
        let lo = first.nFileSizeLow;
        let c_name = first.cFileName;
        assert_eq!(hi, 1);
        assert_eq!(lo, 0x2345_6789);
        let name_end = c_name
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(c_name.len());
        assert_eq!(
            String::from_utf16_lossy(&c_name[..name_end]),
            "screenshot #1.png"
        );
    }
}
