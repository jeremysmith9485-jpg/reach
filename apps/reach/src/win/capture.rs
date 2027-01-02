use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use windows::core::{IInspectable, Interface, BOOL, PWSTR};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{CloseHandle, HMODULE, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumWindows, GetWindowLongW, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, IsZoomed,
    SetForegroundWindow, SetWindowPos, ShowWindow, GWL_EXSTYLE, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOZORDER, SW_RESTORE, WS_EX_TOOLWINDOW,
};

use crate::state::CaptureBackend;
use crate::win::vdd::{from_wide, list_monitors};

#[allow(dead_code)]
pub struct CapturedFrame {
    pub texture: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    pub dxgi_format: DXGI_FORMAT,
    pub is_hdr_surface: bool,
    pub pointer_visible: Option<bool>,
    pub capture_us: u32,
}

fn wgc_capture_latency_us(sys_rel_100ns: Option<i64>, fallback_elapsed: Duration) -> u32 {
    if let Some(sys_rel) = sys_rel_100ns {
        if sys_rel > 0 {
            let (mut qpc, mut qpf) = (0i64, 0i64);
            let ok = unsafe {
                windows::Win32::System::Performance::QueryPerformanceCounter(&mut qpc).is_ok()
                    && windows::Win32::System::Performance::QueryPerformanceFrequency(&mut qpf)
                        .is_ok()
                    && qpf > 0
            };
            if ok {
                let now_100ns = (qpc as i128 * 10_000_000 / qpf as i128) as i64;
                if now_100ns >= sys_rel && (now_100ns - sys_rel) < 2_500_000 {
                    return ((now_100ns - sys_rel) / 10).max(1) as u32;
                }
            }
        }
    }
    fallback_elapsed.as_micros().clamp(1, 250_000) as u32
}

#[allow(dead_code)]
pub struct GpuAdapterInfo {
    pub name: String,
    pub vendor_id: u32,
    pub luid_u64: u64,
}

pub fn query_adapter_info(device: &ID3D11Device) -> Result<GpuAdapterInfo> {
    unsafe {
        let dxgi_dev: IDXGIDevice = device.cast().context("cast IDXGIDevice")?;
        let adapter: IDXGIAdapter = dxgi_dev.GetAdapter().context("IDXGIDevice::GetAdapter")?;
        let desc = adapter.GetDesc().context("IDXGIAdapter::GetDesc")?;
        let luid_u64 =
            (desc.AdapterLuid.LowPart as u64) | ((desc.AdapterLuid.HighPart as u32 as u64) << 32);
        Ok(GpuAdapterInfo {
            name: from_wide(&desc.Description),
            vendor_id: desc.VendorId,
            luid_u64,
        })
    }
}

pub fn create_primary_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext, String)> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().context("CreateDXGIFactory1")?;
        let mut best_adapter = None;
        let mut best_name = String::new();
        let mut ai = 0;
        while let Ok(adapter) = factory.EnumAdapters1(ai) {
            let desc = adapter.GetDesc1()?;
            // Skip software Microsoft Basic Render Driver (DXGI_ADAPTER_FLAG_SOFTWARE = 2).
            if (desc.Flags & 2) == 0 {
                best_name = from_wide(&desc.Description);
                best_adapter = Some(adapter);
                break;
            }
            ai += 1;
        }
        let adapter = best_adapter.context("no hardware DXGI adapter found")?;
        let mut device = None;
        let mut context = None;
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .context("D3D11CreateDevice")?;
        let device = device.unwrap();
        let context = context.unwrap();
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        Ok((device, context, best_name))
    }
}

fn create_pool_texture(device: &ID3D11Device, w: u32, h: u32, format: DXGI_FORMAT) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex))? };
    Ok(tex.unwrap())
}

fn is_hdr_dxgi_format(fmt: DXGI_FORMAT) -> bool {
    fmt == DXGI_FORMAT_R16G16B16A16_FLOAT || fmt == DXGI_FORMAT_R10G10B10A2_UNORM
}

// ---------------------------------------------------------------------------------------------
// Windows.Graphics.Capture (WGC)
// ---------------------------------------------------------------------------------------------

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct HostWindowEntry {
    pub hwnd: u64,
    pub pid: u32,
    pub title: String,
    pub app_name: String,
    pub width: u32,
    pub height: u32,
    pub rect: RECT,
}

/// Pure helper: compute outer `SetWindowPos` `(width, height)` so the visible DWM frame
/// (`DWMWA_EXTENDED_FRAME_BOUNDS`) matches `(target_w, target_h)` pixel-for-pixel.
pub fn compute_dwm_compensated_outer_size(
    target_w: u32,
    target_h: u32,
    outer_rect: (i32, i32, i32, i32),
    vis_rect: (i32, i32, i32, i32),
) -> (i32, i32) {
    let w = target_w.clamp(320, 7680) as i32;
    let ht = target_h.clamp(240, 4320) as i32;
    let pad_w = ((outer_rect.2 - outer_rect.0) - (vis_rect.2 - vis_rect.0)).clamp(0, 64);
    let pad_h = ((outer_rect.3 - outer_rect.1) - (vis_rect.3 - vis_rect.1)).clamp(0, 64);
    (w + pad_w, ht + pad_h)
}

pub fn is_window_alive(hwnd: u64) -> bool {
    if hwnd == 0 {
        return false;
    }
    unsafe { IsWindow(Some(HWND(hwnd as *mut c_void))).as_bool() }
}

pub fn window_capture_rect(hwnd: u64) -> Option<RECT> {
    if !is_window_alive(hwnd) {
        return None;
    }
    let h = HWND(hwnd as *mut c_void);
    let mut rect = RECT::default();
    unsafe {
        if DwmGetWindowAttribute(
            h,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
            && rect.right > rect.left
            && rect.bottom > rect.top
        {
            return Some(rect);
        }
        if GetWindowRect(h, &mut rect).is_ok()
            && rect.right > rect.left
            && rect.bottom > rect.top
        {
            return Some(rect);
        }
    }
    None
}

pub fn focus_host_window(hwnd: u64) {
    if !is_window_alive(hwnd) {
        return;
    }
    let h = HWND(hwnd as *mut c_void);
    unsafe {
        if IsIconic(h).as_bool() {
            let _ = ShowWindow(h, SW_RESTORE);
        }
        let _ = BringWindowToTop(h);
        let _ = SetForegroundWindow(h);
    }
}

pub fn resize_host_window(hwnd: u64, width: u32, height: u32) -> bool {
    if !is_window_alive(hwnd) {
        return false;
    }
    let h = HWND(hwnd as *mut c_void);
    let mut outer = RECT::default();
    let mut vis = RECT::default();
    unsafe {
        if IsZoomed(h).as_bool() {
            let _ = ShowWindow(h, SW_RESTORE);
        }
        let has_outer = GetWindowRect(h, &mut outer).is_ok();
        let has_vis = DwmGetWindowAttribute(
            h,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut vis as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok();
        let (w, ht) = if has_outer && has_vis {
            compute_dwm_compensated_outer_size(
                width,
                height,
                (outer.left, outer.top, outer.right, outer.bottom),
                (vis.left, vis.top, vis.right, vis.bottom),
            )
        } else {
            (width.clamp(320, 7680) as i32, height.clamp(240, 4320) as i32)
        };
        SetWindowPos(
            h,
            None,
            0,
            0,
            w,
            ht,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
        .is_ok()
    }
}

fn process_basename_for_hwnd(hwnd: HWND) -> String {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return String::new();
        }
        let Ok(proc_handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            proc_handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(proc_handle);
        if !ok || len == 0 {
            return String::new();
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        std::path::Path::new(&path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default()
    }
}

unsafe extern "system" fn enum_window_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        let ctx = &mut *(lparam.0 as *mut (u32, Vec<HostWindowEntry>));
        let own_pid = ctx.0;

        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return BOOL(1);
        }
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            return BOOL(1);
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return BOOL(1);
        }

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == own_pid {
            return BOOL(1);
        }

        let tlen = GetWindowTextLengthW(hwnd);
        if tlen <= 0 {
            return BOOL(1);
        }
        let mut tbuf = vec![0u16; (tlen as usize) + 1];
        let got = GetWindowTextW(hwnd, &mut tbuf);
        if got <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&tbuf[..got as usize]).trim().to_string();
        if title.is_empty() || title == "Program Manager" {
            return BOOL(1);
        }

        let hwnd_u64 = hwnd.0 as usize as u64;
        let Some(rect) = window_capture_rect(hwnd_u64) else {
            return BOOL(1);
        };
        let w = (rect.right - rect.left).max(0) as u32;
        let h = (rect.bottom - rect.top).max(0) as u32;
        if w < 120 || h < 80 {
            return BOOL(1);
        }

        let app_name = process_basename_for_hwnd(hwnd);
        ctx.1.push(HostWindowEntry {
            hwnd: hwnd_u64,
            pid,
            title,
            app_name,
            width: w,
            height: h,
            rect,
        });
        BOOL(1)
    }
}

pub fn list_capturable_windows() -> Vec<HostWindowEntry> {
    unsafe {
        let mut ctx = (GetCurrentProcessId(), Vec::<HostWindowEntry>::new());
        let _ = EnumWindows(Some(enum_window_cb), LPARAM(&mut ctx as *mut _ as isize));
        ctx.1.truncate(48);
        ctx.1
    }
}

/// Find the best visible top-level capturable window for a launched app, preferring an exact
/// PID match first and then a case-insensitive executable basename match.
pub fn find_capturable_window_for_launch(
    pid: Option<u32>,
    exe_basename: &str,
) -> Option<(u64, String)> {
    let wins = list_capturable_windows();
    if let Some(target_pid) = pid.filter(|&p| p != 0) {
        if let Some(w) = wins.iter().find(|w| w.pid == target_pid) {
            return Some((w.hwnd, w.title.clone()));
        }
    }
    let needle = exe_basename.trim().to_ascii_lowercase();
    if !needle.is_empty() {
        if let Some(w) = wins
            .iter()
            .find(|w| w.app_name.eq_ignore_ascii_case(&needle))
        {
            return Some((w.hwnd, w.title.clone()));
        }
    }
    None
}

pub struct WgcCapturer {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub adapter_name: String,
    pub device_name: String,
    winrt_device: IDirect3DDevice,
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: SizeInt32,
    pixel_fmt: DirectXPixelFormat,
    dxgi_fmt: DXGI_FORMAT,
    staging: ID3D11Texture2D,
    staging_size: (u32, u32),
    has_captured_frame: bool,
    item_closed: Arc<AtomicBool>,
    closed_token: Option<i64>,
    frame_signal: Arc<(Mutex<bool>, Condvar)>,
    frame_arrived_token: Option<i64>,
    window_hwnd: Option<u64>,
}

fn attach_closed_handler(item: &GraphicsCaptureItem, flag: &Arc<AtomicBool>) -> Option<i64> {
    flag.store(false, Ordering::Release);
    let flag_c = flag.clone();
    let handler = TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
        flag_c.store(true, Ordering::Release);
        Ok(())
    });
    item.Closed(&handler).ok()
}

fn attach_frame_arrived_handler(
    pool: &Direct3D11CaptureFramePool,
    signal: &Arc<(Mutex<bool>, Condvar)>,
) -> Option<i64> {
    if let Ok(mut g) = signal.0.lock() {
        *g = false;
    }
    let signal_c = signal.clone();
    let handler = TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |_, _| {
        let (lock, cv) = &*signal_c;
        if let Ok(mut g) = lock.lock() {
            *g = true;
            cv.notify_one();
        }
        Ok(())
    });
    pool.FrameArrived(&handler).ok()
}

impl WgcCapturer {
    #[allow(dead_code)]
    pub fn new(target_device_name: &str, capture_cursor: bool) -> Result<Self> {
        Self::new_with_hdr(target_device_name, capture_cursor, false)
    }

    pub fn new_with_hdr(target_device_name: &str, capture_cursor: bool, prefer_hdr: bool) -> Result<Self> {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            // Ignore RPC_E_CHANGED_MODE if eframe already initialized COM as STA on this thread.
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }

        let mons = list_monitors();
        let mon = if target_device_name.is_empty() {
            mons.first().context("no active monitors available for WGC")?
        } else {
            mons.iter()
                .find(|m| m.entry.device_name.eq_ignore_ascii_case(target_device_name))
                .with_context(|| format!("requested monitor '{target_device_name}' is not active"))?
        };

        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .context("IGraphicsCaptureItemInterop factory")?;
        let item: GraphicsCaptureItem =
            unsafe { interop.CreateForMonitor(mon.hmonitor) }.context("WGC CreateForMonitor")?;
        Self::from_item(item, &mon.entry.device_name, None, capture_cursor, prefer_hdr)
    }

    pub fn new_for_window(hwnd: u64, capture_cursor: bool, prefer_hdr: bool) -> Result<Self> {
        anyhow::ensure!(is_window_alive(hwnd), "target window 0x{hwnd:x} no longer exists");
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .context("IGraphicsCaptureItemInterop factory")?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(HWND(hwnd as *mut c_void)) }
            .with_context(|| format!("WGC CreateForWindow(0x{hwnd:x})"))?;
        Self::from_item(
            item,
            &format!("window:0x{hwnd:x}"),
            Some(hwnd),
            capture_cursor,
            prefer_hdr,
        )
    }

    fn from_item(
        item: GraphicsCaptureItem,
        label: &str,
        window_hwnd: Option<u64>,
        capture_cursor: bool,
        prefer_hdr: bool,
    ) -> Result<Self> {
        let (device, context, adapter_name) = create_primary_d3d11_device()?;
        let dxgi_device: IDXGIDevice = device.cast()?;
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)? };
        let winrt_device: IDirect3DDevice = inspectable.cast()?;

        let size = item.Size()?;
        anyhow::ensure!(size.Width > 0 && size.Height > 0, "WGC item has zero size");

        let (pixel_fmt, dxgi_fmt, pool) = if prefer_hdr {
            match Direct3D11CaptureFramePool::CreateFreeThreaded(
                &winrt_device,
                DirectXPixelFormat::R16G16B16A16Float,
                2,
                size,
            ) {
                Ok(p) => (
                    DirectXPixelFormat::R16G16B16A16Float,
                    DXGI_FORMAT_R16G16B16A16_FLOAT,
                    p,
                ),
                Err(_) => (
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    Direct3D11CaptureFramePool::CreateFreeThreaded(
                        &winrt_device,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        2,
                        size,
                    )
                    .context("Direct3D11CaptureFramePool::CreateFreeThreaded")?,
                ),
            }
        } else {
            (
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                Direct3D11CaptureFramePool::CreateFreeThreaded(
                    &winrt_device,
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    2,
                    size,
                )
                .context("Direct3D11CaptureFramePool::CreateFreeThreaded")?,
            )
        };
        let session = pool.CreateCaptureSession(&item).context("CreateCaptureSession")?;
        let _ = session.SetIsCursorCaptureEnabled(capture_cursor);
        let _ = session.SetIsBorderRequired(false);
        session.StartCapture().context("StartCapture")?;

        let staging = create_pool_texture(&device, size.Width as u32, size.Height as u32, dxgi_fmt)?;
        let item_closed = Arc::new(AtomicBool::new(false));
        let closed_token = attach_closed_handler(&item, &item_closed);
        let frame_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let frame_arrived_token = attach_frame_arrived_handler(&pool, &frame_signal);
        tracing::info!(
            "WGC started on {label} ({}x{}, fmt={dxgi_fmt:?}) via {adapter_name}",
            size.Width,
            size.Height
        );

        Ok(Self {
            device,
            context,
            adapter_name,
            device_name: label.to_string(),
            winrt_device,
            _item: item,
            pool,
            session,
            size,
            pixel_fmt,
            dxgi_fmt,
            staging,
            staging_size: (size.Width as u32, size.Height as u32),
            has_captured_frame: false,
            item_closed,
            closed_token,
            frame_signal,
            frame_arrived_token,
            window_hwnd,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.item_closed.load(Ordering::Acquire)
    }

    pub fn reopen_monitor(&mut self, capture_cursor: bool, prefer_hdr: bool) -> Result<(u32, u32)> {
        anyhow::ensure!(self.window_hwnd.is_none(), "reopen_monitor called on window capture");
        if let Some(tok) = self.frame_arrived_token.take() {
            let _ = self.pool.RemoveFrameArrived(tok);
        }
        if let Some(tok) = self.closed_token.take() {
            let _ = self._item.RemoveClosed(tok);
        }
        let _ = self.session.Close();
        let _ = self.pool.Close();

        let mons = list_monitors();
        let mon = mons
            .iter()
            .find(|m| m.entry.device_name.eq_ignore_ascii_case(&self.device_name))
            .or_else(|| {
                if crate::win::vdd::is_device_virtual(&self.device_name) {
                    mons.iter().find(|m| m.entry.is_virtual)
                } else {
                    None
                }
            })
            .with_context(|| format!("requested monitor '{}' is not active", self.device_name))?;
        let resolved_name = mon.entry.device_name.clone();
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .context("IGraphicsCaptureItemInterop factory")?;
        let item: GraphicsCaptureItem =
            unsafe { interop.CreateForMonitor(mon.hmonitor) }.context("WGC CreateForMonitor")?;
        let closed_token = attach_closed_handler(&item, &self.item_closed);
        let size = item.Size()?;
        anyhow::ensure!(size.Width > 0 && size.Height > 0, "WGC item has zero size");

        let (pixel_fmt, dxgi_fmt, pool) = if prefer_hdr {
            match Direct3D11CaptureFramePool::CreateFreeThreaded(
                &self.winrt_device,
                DirectXPixelFormat::R16G16B16A16Float,
                2,
                size,
            ) {
                Ok(p) => (
                    DirectXPixelFormat::R16G16B16A16Float,
                    DXGI_FORMAT_R16G16B16A16_FLOAT,
                    p,
                ),
                Err(_) => (
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    Direct3D11CaptureFramePool::CreateFreeThreaded(
                        &self.winrt_device,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        2,
                        size,
                    )
                    .context("Direct3D11CaptureFramePool::CreateFreeThreaded")?,
                ),
            }
        } else {
            (
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                Direct3D11CaptureFramePool::CreateFreeThreaded(
                    &self.winrt_device,
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    2,
                    size,
                )
                .context("Direct3D11CaptureFramePool::CreateFreeThreaded")?,
            )
        };
        let frame_arrived_token = attach_frame_arrived_handler(&pool, &self.frame_signal);
        let session = pool.CreateCaptureSession(&item).context("CreateCaptureSession")?;
        let _ = session.SetIsCursorCaptureEnabled(capture_cursor);
        let _ = session.SetIsBorderRequired(false);
        session.StartCapture().context("StartCapture")?;

        let (sw, sh) = (size.Width as u32, size.Height as u32);
        self.staging = create_pool_texture(&self.device, sw, sh, dxgi_fmt)?;
        self.staging_size = (sw, sh);
        self.has_captured_frame = false;
        self.device_name = resolved_name;
        self._item = item;
        self.pool = pool;
        self.session = session;
        self.size = size;
        self.pixel_fmt = pixel_fmt;
        self.dxgi_fmt = dxgi_fmt;
        self.closed_token = closed_token;
        self.frame_arrived_token = frame_arrived_token;
        tracing::info!("WGC reopened on {} ({sw}x{sh})", self.device_name);
        Ok((sw, sh))
    }

    pub fn set_capture_cursor(&mut self, capture_cursor: bool) {
        let _ = self.session.SetIsCursorCaptureEnabled(capture_cursor);
    }

    pub fn acquire(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>> {
        if let Some(hwnd) = self.window_hwnd {
            if !is_window_alive(hwnd) || self.is_closed() {
                return Err(anyhow!("captured window 0x{hwnd:x} closed"));
            }
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
        loop {
            // Drain the pool and keep only the newest frame to minimize latency & jitter.
            let mut latest_frame = None;
            while let Ok(f) = self.pool.TryGetNextFrame() {
                if let Some(prev) = latest_frame.replace(f) {
                    let _ = prev.Close();
                }
            }
            if let Some(frame) = latest_frame {
                let t_copy = Instant::now();
                let sys_rel = frame.SystemRelativeTime().ok().map(|ts| ts.duration);
                let content_size = frame.ContentSize()?;
                let surface = frame.Surface()?;
                let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
                let src_tex: ID3D11Texture2D = unsafe { access.GetInterface()? };
                let mut src_desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { src_tex.GetDesc(&mut src_desc) };

                let copied = if src_desc.Width > 0 && src_desc.Height > 0 {
                    if self.staging_size != (src_desc.Width, src_desc.Height)
                        || src_desc.Format != self.dxgi_fmt
                    {
                        self.dxgi_fmt = src_desc.Format;
                        self.staging = create_pool_texture(
                            &self.device,
                            src_desc.Width,
                            src_desc.Height,
                            self.dxgi_fmt,
                        )?;
                        self.staging_size = (src_desc.Width, src_desc.Height);
                    }
                    unsafe {
                        self.context.CopyResource(&self.staging, &src_tex);
                    }
                    self.has_captured_frame = true;
                    true
                } else {
                    false
                };
                let capture_us = wgc_capture_latency_us(sys_rel, t_copy.elapsed());

                // Always close and release the acquired frame before calling pool.Recreate().
                drop(src_tex);
                drop(access);
                drop(surface);
                let _ = frame.Close();
                drop(frame);

                if content_size != self.size && content_size.Width > 0 && content_size.Height > 0 {
                    tracing::info!(
                        "WGC content resized {}x{} -> {}x{}",
                        self.size.Width,
                        self.size.Height,
                        content_size.Width,
                        content_size.Height
                    );
                    self.size = content_size;
                    self.pool.Recreate(
                        &self.winrt_device,
                        self.pixel_fmt,
                        2,
                        self.size,
                    )?;
                }
                if copied {
                    return Ok(Some(CapturedFrame {
                        texture: self.staging.clone(),
                        width: src_desc.Width,
                        height: src_desc.Height,
                        dxgi_format: src_desc.Format,
                        is_hdr_surface: is_hdr_dxgi_format(src_desc.Format),
                        pointer_visible: None,
                        capture_us,
                    }));
                }
                return Ok(None);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            if self.frame_arrived_token.is_some() {
                let (lock, cv) = &*self.frame_signal;
                if let Ok(mut g) = lock.lock() {
                    if !*g {
                        let wait_dur = (deadline - now).min(Duration::from_millis(timeout_ms.max(1) as u64));
                        if let Ok((ng, _)) = cv.wait_timeout(g, wait_dur) {
                            g = ng;
                            *g = false;
                        }
                    } else {
                        *g = false;
                    }
                }
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

impl Drop for WgcCapturer {
    fn drop(&mut self) {
        if let Some(tok) = self.frame_arrived_token.take() {
            let _ = self.pool.RemoveFrameArrived(tok);
        }
        if let Some(tok) = self.closed_token.take() {
            let _ = self._item.RemoveClosed(tok);
        }
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

// ---------------------------------------------------------------------------------------------
// DXGI Desktop Duplication (DDA) — multi-adapter aware
// ---------------------------------------------------------------------------------------------

pub struct DdaCapturer {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub adapter_name: String,
    pub device_name: String,
    output: IDXGIOutput,
    dup: IDXGIOutputDuplication,
    pub width: u32,
    pub height: u32,
    prefer_hdr: bool,
    pool_fmt: DXGI_FORMAT,
    pool: Vec<ID3D11Texture2D>,
    next_slot: usize,
    has_captured_frame: bool,
    holding: bool,
    pointer_visible: bool,
}

impl DdaCapturer {
    #[allow(dead_code)]
    pub fn new(target_device_name: &str) -> Result<Self> {
        Self::new_with_hdr(target_device_name, false)
    }

    pub fn new_with_hdr(target_device_name: &str, prefer_hdr: bool) -> Result<Self> {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let factory: IDXGIFactory1 = CreateDXGIFactory1().context("CreateDXGIFactory1")?;
            let mut match_out: Option<(IDXGIAdapter1, IDXGIOutput, String)> = None;
            let mut fallback_out: Option<(IDXGIAdapter1, IDXGIOutput, String)> = None;
            let mut ai = 0;
            while let Ok(adapter) = factory.EnumAdapters1(ai) {
                let mut oi = 0;
                while let Ok(output) = adapter.EnumOutputs(oi) {
                    if let Ok(od) = output.GetDesc() {
                        let out_name = from_wide(&od.DeviceName);
                        if fallback_out.is_none() {
                            fallback_out = Some((adapter.clone(), output.clone(), out_name.clone()));
                        }
                        if !target_device_name.is_empty()
                            && out_name.eq_ignore_ascii_case(target_device_name)
                        {
                            match_out = Some((adapter.clone(), output.clone(), out_name));
                            break;
                        }
                    }
                    oi += 1;
                }
                if match_out.is_some() {
                    break;
                }
                ai += 1;
            }
            let (adapter, output, opened_name) = if target_device_name.is_empty() {
                fallback_out.context("no DXGI output available for DDA")?
            } else {
                match_out.with_context(|| {
                    format!("requested DXGI output '{target_device_name}' is not active")
                })?
            };
            let adesc = adapter.GetDesc1()?;
            let adapter_name = from_wide(&adesc.Description);

            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("D3D11CreateDevice")?;
            let device = device.unwrap();
            let context = context.unwrap();
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }

            let dup = open_dup(&device, &output, prefer_hdr)?;
            let desc = dup.GetDesc();
            let (w, h) = (desc.ModeDesc.Width, desc.ModeDesc.Height);
            let pool_fmt = if prefer_hdr {
                DXGI_FORMAT_R16G16B16A16_FLOAT
            } else {
                DXGI_FORMAT_B8G8R8A8_UNORM
            };
            let mut pool = Vec::with_capacity(4);
            for _ in 0..4 {
                pool.push(create_pool_texture(&device, w, h, pool_fmt)?);
            }
            tracing::info!("DDA started on {opened_name} ({w}x{h}) via {adapter_name}");

            Ok(Self {
                device,
                context,
                adapter_name,
                device_name: opened_name,
                output,
                dup,
                width: w,
                height: h,
                prefer_hdr,
                pool_fmt,
                pool,
                next_slot: 0,
                has_captured_frame: false,
                holding: false,
                pointer_visible: true,
            })
        }
    }

    pub fn recreate(&mut self) -> Result<()> {
        self.holding = false;
        let mut last_err = None;
        for _ in 0..40 {
            match open_dup(&self.device, &self.output, self.prefer_hdr) {
                Ok(d) => {
                    let desc = unsafe { d.GetDesc() };
                    let (w, h) = (desc.ModeDesc.Width, desc.ModeDesc.Height);
                    if (w, h) != (self.width, self.height) && w > 0 && h > 0 {
                        self.width = w;
                        self.height = h;
                        self.has_captured_frame = false;
                        for t in &mut self.pool {
                            *t = create_pool_texture(&self.device, w, h, self.pool_fmt)?;
                        }
                    }
                    self.dup = d;
                    return Ok(());
                }
                Err(e) => {
                    last_err = Some(e);
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
        Err(last_err.unwrap()).context("re-create DXGI duplication")
    }

    pub fn acquire(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>> {
        unsafe {
            if self.holding {
                let _ = self.dup.ReleaseFrame();
                self.holding = false;
            }
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            match self.dup.AcquireNextFrame(timeout_ms, &mut info, &mut resource) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    tracing::warn!("DDA access lost ({e}); recreating duplication");
                    self.recreate()?;
                    return Ok(None);
                }
                Err(e) => return Err(e).context("AcquireNextFrame"),
            }
            self.holding = true;
            if info.LastMouseUpdateTime != 0 {
                self.pointer_visible = info.PointerPosition.Visible.as_bool();
            }
            if info.LastPresentTime == 0 {
                let _ = self.dup.ReleaseFrame();
                self.holding = false;
                return Ok(None);
            }
            let t0 = Instant::now();
            let tex: ID3D11Texture2D = resource.context("missing resource")?.cast()?;
            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut src_desc);
            if src_desc.Format != self.pool_fmt && src_desc.Width > 0 && src_desc.Height > 0 {
                self.pool_fmt = src_desc.Format;
                for t in &mut self.pool {
                    *t = create_pool_texture(&self.device, self.width, self.height, self.pool_fmt)?;
                }
            }
            let slot = self.next_slot;
            self.next_slot = (self.next_slot + 1) % self.pool.len();
            self.context.CopyResource(&self.pool[slot], &tex);
            self.has_captured_frame = true;
            let _ = self.dup.ReleaseFrame();
            self.holding = false;
            Ok(Some(CapturedFrame {
                texture: self.pool[slot].clone(),
                width: self.width,
                height: self.height,
                dxgi_format: src_desc.Format,
                is_hdr_surface: is_hdr_dxgi_format(src_desc.Format),
                pointer_visible: Some(self.pointer_visible),
                capture_us: t0.elapsed().as_micros().clamp(1, 250_000) as u32,
            }))
        }
    }
}

fn open_dup(device: &ID3D11Device, output: &IDXGIOutput, prefer_hdr: bool) -> Result<IDXGIOutputDuplication> {
    unsafe {
        if let Ok(o5) = output.cast::<IDXGIOutput5>() {
            let formats: &[DXGI_FORMAT] = if prefer_hdr {
                &[
                    DXGI_FORMAT_R16G16B16A16_FLOAT,
                    DXGI_FORMAT_R10G10B10A2_UNORM,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                ]
            } else {
                &[DXGI_FORMAT_B8G8R8A8_UNORM]
            };
            if let Ok(d) = o5.DuplicateOutput1(device, 0, formats) {
                return Ok(d);
            }
        }
        let o1: IDXGIOutput1 = output.cast()?;
        o1.DuplicateOutput(device).context("DuplicateOutput")
    }
}

pub enum Capturer {
    Wgc(WgcCapturer),
    Dda(DdaCapturer),
}

#[allow(dead_code)]
impl Capturer {
    pub fn open(
        backend: CaptureBackend,
        target_device_name: &str,
        capture_cursor: bool,
    ) -> Result<Self> {
        Self::open_with_hdr(backend, target_device_name, capture_cursor, false)
    }

    pub fn open_with_hdr(
        backend: CaptureBackend,
        target_device_name: &str,
        capture_cursor: bool,
        prefer_hdr: bool,
    ) -> Result<Self> {
        match backend {
            CaptureBackend::Wgc => Ok(Self::Wgc(WgcCapturer::new_with_hdr(
                target_device_name,
                capture_cursor,
                prefer_hdr,
            )?)),
            CaptureBackend::Dda => Ok(Self::Dda(DdaCapturer::new_with_hdr(
                target_device_name,
                prefer_hdr,
            )?)),
        }
    }

    pub fn open_window_with_hdr(
        hwnd: u64,
        capture_cursor: bool,
        prefer_hdr: bool,
    ) -> Result<Self> {
        Ok(Self::Wgc(WgcCapturer::new_for_window(
            hwnd,
            capture_cursor,
            prefer_hdr,
        )?))
    }

    pub fn dxgi_format(&self) -> DXGI_FORMAT {
        match self {
            Self::Wgc(w) => w.dxgi_fmt,
            Self::Dda(d) => d.pool_fmt,
        }
    }

    pub fn device(&self) -> &ID3D11Device {
        match self {
            Self::Wgc(w) => &w.device,
            Self::Dda(d) => &d.device,
        }
    }

    pub fn context(&self) -> &ID3D11DeviceContext {
        match self {
            Self::Wgc(w) => &w.context,
            Self::Dda(d) => &d.context,
        }
    }

    pub fn size(&self) -> (u32, u32) {
        match self {
            Self::Wgc(w) => (w.size.Width.max(2) as u32, w.size.Height.max(2) as u32),
            Self::Dda(d) => (d.width.max(2), d.height.max(2)),
        }
    }

    pub fn adapter_name(&self) -> &str {
        match self {
            Self::Wgc(w) => &w.adapter_name,
            Self::Dda(d) => &d.adapter_name,
        }
    }

    pub fn device_name(&self) -> &str {
        match self {
            Self::Wgc(w) => &w.device_name,
            Self::Dda(d) => &d.device_name,
        }
    }

    pub fn set_capture_cursor(&mut self, capture_cursor: bool) {
        if let Self::Wgc(w) = self {
            w.set_capture_cursor(capture_cursor);
        }
    }

    pub fn acquire(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>> {
        match self {
            Self::Wgc(w) => w.acquire(timeout_ms),
            Self::Dda(d) => d.acquire(timeout_ms),
        }
    }

    pub fn is_closed(&self) -> bool {
        match self {
            Self::Wgc(w) => w.is_closed(),
            Self::Dda(_) => false,
        }
    }

    pub fn reopen_monitor(&mut self, capture_cursor: bool, prefer_hdr: bool) -> Result<(u32, u32)> {
        match self {
            Self::Wgc(w) => w.reopen_monitor(capture_cursor, prefer_hdr),
            Self::Dda(d) => {
                d.recreate()?;
                Ok((d.width.max(2), d.height.max(2)))
            }
        }
    }

    pub fn last_frame(&self) -> Option<CapturedFrame> {
        match self {
            Self::Wgc(w) if w.has_captured_frame => Some(CapturedFrame {
                texture: w.staging.clone(),
                width: w.staging_size.0,
                height: w.staging_size.1,
                dxgi_format: w.dxgi_fmt,
                is_hdr_surface: is_hdr_dxgi_format(w.dxgi_fmt),
                pointer_visible: None,
                capture_us: 50,
            }),
            Self::Dda(d) if d.has_captured_frame => {
                let last_slot = (d.next_slot + d.pool.len() - 1) % d.pool.len();
                Some(CapturedFrame {
                    texture: d.pool[last_slot].clone(),
                    width: d.width,
                    height: d.height,
                    dxgi_format: d.pool_fmt,
                    is_hdr_surface: is_hdr_dxgi_format(d.pool_fmt),
                    pointer_visible: Some(d.pointer_visible),
                    capture_us: 50,
                })
            }
            _ => None,
        }
    }
}

pub fn monitor_rect_for_device(target_device_name: &str) -> RECT {
    let mons = list_monitors();
    if let Some(m) = mons
        .iter()
        .find(|m| m.entry.device_name.eq_ignore_ascii_case(target_device_name))
        .or_else(|| mons.first())
    {
        return m.rect;
    }
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN,
        };
        let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        RECT { left, top, right: left + w, bottom: top + h }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_capturable_windows_filters_invalid_and_tiny() {
        assert!(!is_window_alive(0));
        assert!(window_capture_rect(0).is_none());
        let wins = list_capturable_windows();
        for w in &wins {
            assert_ne!(w.hwnd, 0);
            assert!(!w.title.is_empty());
            assert!(w.width >= 120 && w.height >= 80);
        }
    }

    #[test]
    fn dwm_frame_compensation_adds_invisible_shadow_margins() {
        // 1280x720 visible frame inside a 1294x727 outer window (14px horiz, 7px vert shadows).
        assert_eq!(
            compute_dwm_compensated_outer_size(1280, 720, (100, 100, 1394, 827), (107, 100, 1387, 820)),
            (1294, 727)
        );
        // Clamps negative or absurd padding safely.
        assert_eq!(
            compute_dwm_compensated_outer_size(1000, 600, (0, 0, 900, 500), (0, 0, 1000, 600)),
            (1000, 600)
        );
        assert_eq!(
            compute_dwm_compensated_outer_size(1000, 600, (0, 0, 1200, 800), (0, 0, 1000, 600)),
            (1064, 664)
        );
    }
}
