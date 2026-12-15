use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::core::Interface;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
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

pub struct WgcCapturer {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub adapter_name: String,
    winrt_device: IDirect3DDevice,
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: SizeInt32,
    pixel_fmt: DirectXPixelFormat,
    dxgi_fmt: DXGI_FORMAT,
    staging: ID3D11Texture2D,
}

impl WgcCapturer {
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
        let mon = mons
            .iter()
            .find(|m| m.entry.device_name == target_device_name)
            .or_else(|| mons.first())
            .context("no active monitors available for WGC")?;

        let (device, context, adapter_name) = create_primary_d3d11_device()?;
        let dxgi_device: IDXGIDevice = device.cast()?;
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)? };
        let winrt_device: IDirect3DDevice = inspectable.cast()?;

        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .context("IGraphicsCaptureItemInterop factory")?;
        let item: GraphicsCaptureItem =
            unsafe { interop.CreateForMonitor(mon.hmonitor) }.context("WGC CreateForMonitor")?;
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
        tracing::info!(
            "WGC started on {} ({}x{}, fmt={dxgi_fmt:?}) via {adapter_name}",
            mon.entry.device_name,
            size.Width,
            size.Height
        );

        Ok(Self {
            device,
            context,
            adapter_name,
            winrt_device,
            _item: item,
            pool,
            session,
            size,
            pixel_fmt,
            dxgi_fmt,
            staging,
        })
    }

    pub fn acquire(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
        loop {
            match self.pool.TryGetNextFrame() {
                Ok(frame) => {
                    let content_size = frame.ContentSize()?;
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
                        self.staging =
                            create_pool_texture(&self.device, self.size.Width as u32, self.size.Height as u32, self.dxgi_fmt)?;
                    }
                    let surface = frame.Surface()?;
                    let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
                    let src_tex: ID3D11Texture2D = unsafe { access.GetInterface()? };
                    let mut src_desc = D3D11_TEXTURE2D_DESC::default();
                    unsafe { src_tex.GetDesc(&mut src_desc) };
                    if src_desc.Format != self.dxgi_fmt && src_desc.Width > 0 && src_desc.Height > 0 {
                        self.dxgi_fmt = src_desc.Format;
                        self.staging =
                            create_pool_texture(&self.device, self.size.Width as u32, self.size.Height as u32, self.dxgi_fmt)?;
                    }
                    // Copy only if sizes match our staging texture (might differ for 1 frame right at resize).
                    if src_desc.Width == self.size.Width as u32
                        && src_desc.Height == self.size.Height as u32
                    {
                        unsafe {
                            self.context.CopyResource(&self.staging, &src_tex);
                        }
                        let _ = frame.Close();
                        return Ok(Some(CapturedFrame {
                            texture: self.staging.clone(),
                            width: src_desc.Width,
                            height: src_desc.Height,
                            dxgi_format: src_desc.Format,
                            is_hdr_surface: is_hdr_dxgi_format(src_desc.Format),
                            pointer_visible: None,
                        }));
                    }
                    let _ = frame.Close();
                    return Ok(None);
                }
                Err(_) => {
                    if Instant::now() >= deadline {
                        return Ok(None);
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }
}

impl Drop for WgcCapturer {
    fn drop(&mut self) {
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
    output: IDXGIOutput,
    dup: IDXGIOutputDuplication,
    pub width: u32,
    pub height: u32,
    prefer_hdr: bool,
    pool_fmt: DXGI_FORMAT,
    pool: Vec<ID3D11Texture2D>,
    next_slot: usize,
    holding: bool,
    pointer_visible: bool,
}

impl DdaCapturer {
    pub fn new(target_device_name: &str) -> Result<Self> {
        Self::new_with_hdr(target_device_name, false)
    }

    pub fn new_with_hdr(target_device_name: &str, prefer_hdr: bool) -> Result<Self> {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let factory: IDXGIFactory1 = CreateDXGIFactory1().context("CreateDXGIFactory1")?;
            let mut match_out: Option<(IDXGIAdapter1, IDXGIOutput)> = None;
            let mut fallback_out: Option<(IDXGIAdapter1, IDXGIOutput)> = None;
            let mut ai = 0;
            while let Ok(adapter) = factory.EnumAdapters1(ai) {
                let mut oi = 0;
                while let Ok(output) = adapter.EnumOutputs(oi) {
                    if fallback_out.is_none() {
                        fallback_out = Some((adapter.clone(), output.clone()));
                    }
                    if let Ok(od) = output.GetDesc() {
                        if from_wide(&od.DeviceName) == target_device_name {
                            match_out = Some((adapter.clone(), output.clone()));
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
            let (adapter, output) = match_out
                .or(fallback_out)
                .with_context(|| format!("no DXGI output found for {target_device_name}"))?;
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
            tracing::info!("DDA started on {target_device_name} ({w}x{h}) via {adapter_name}");

            Ok(Self {
                device,
                context,
                adapter_name,
                output,
                dup,
                width: w,
                height: h,
                prefer_hdr,
                pool_fmt,
                pool,
                next_slot: 0,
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
            let _ = self.dup.ReleaseFrame();
            self.holding = false;
            Ok(Some(CapturedFrame {
                texture: self.pool[slot].clone(),
                width: self.width,
                height: self.height,
                dxgi_format: src_desc.Format,
                is_hdr_surface: is_hdr_dxgi_format(src_desc.Format),
                pointer_visible: Some(self.pointer_visible),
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

    pub fn acquire(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>> {
        match self {
            Self::Wgc(w) => w.acquire(timeout_ms),
            Self::Dda(d) => d.acquire(timeout_ms),
        }
    }
}

pub fn monitor_rect_for_device(target_device_name: &str) -> RECT {
    list_monitors()
        .into_iter()
        .find(|m| m.entry.device_name == target_device_name)
        .map(|m| m.rect)
        .unwrap_or(RECT { left: 0, top: 0, right: 1920, bottom: 1080 })
}
