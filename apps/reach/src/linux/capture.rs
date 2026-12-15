//! Linux screen capture via Wayland `zwlr_screencopy_manager_v1` with optional
//! `zwp_linux_dmabuf_v1` + runtime-loaded `libgbm.so.1` zero-copy buffer allocation,
//! automatic `wl_shm` (`memfd_create`) fallback, and safe headless probing.

#![allow(dead_code)]

use std::ffi::{c_int, c_uint, c_void, CString};
use std::fs::{File, OpenOptions};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::ptr;

use anyhow::{bail, Context, Result};
use libloading::Library;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_v1,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
};

use super::encode::CapturedLinuxFrame;

const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
const DRM_FORMAT_ABGR8888: u32 = u32::from_le_bytes(*b"AB24");
const DRM_FORMAT_XBGR8888: u32 = u32::from_le_bytes(*b"XB24");

const GBM_BO_USE_RENDERING: u32 = 1 << 2; // 0x04
const GBM_BO_USE_LINEAR: u32 = 1 << 4; // 0x10
const GBM_BO_TRANSFER_READ: u32 = 1 << 0; // 0x01

// ---------------------------------------------------------------------------
// Runtime GBM allocator (libgbm.so.1 loaded strictly via dlopen / libloading)
// ---------------------------------------------------------------------------

type GbmCreateDeviceFn = unsafe extern "C" fn(c_int) -> *mut c_void;
type GbmDeviceDestroyFn = unsafe extern "C" fn(*mut c_void);
type GbmBoCreateFn = unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32) -> *mut c_void;
type GbmBoGetFdFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type GbmBoGetStrideFn = unsafe extern "C" fn(*mut c_void) -> u32;
type GbmBoGetModifierFn = unsafe extern "C" fn(*mut c_void) -> u64;
type GbmBoMapFn =
    unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32, u32, *mut u32, *mut *mut c_void) -> *mut c_void;
type GbmBoUnmapFn = unsafe extern "C" fn(*mut c_void, *mut c_void);
type GbmBoDestroyFn = unsafe extern "C" fn(*mut c_void);

pub struct GbmAllocator {
    _lib: Library,
    _drm_file: File,
    gbm_dev: *mut c_void,
    render_node: String,
    bo_create: GbmBoCreateFn,
    bo_get_fd: GbmBoGetFdFn,
    bo_get_stride: GbmBoGetStrideFn,
    bo_get_modifier: Option<GbmBoGetModifierFn>,
    bo_map: GbmBoMapFn,
    bo_unmap: GbmBoUnmapFn,
    bo_destroy: GbmBoDestroyFn,
    device_destroy: GbmDeviceDestroyFn,
}

unsafe impl Send for GbmAllocator {}

struct GbmBo {
    ptr: *mut c_void,
    fd: OwnedFd,
    stride: u32,
    modifier: u64,
}

impl GbmAllocator {
    pub fn open() -> Result<Self> {
        let lib = unsafe { Library::new("libgbm.so.1") }.context("load libgbm.so.1")?;
        let create_device: GbmCreateDeviceFn =
            *unsafe { lib.get(b"gbm_create_device\0") }.context("gbm_create_device")?;
        let device_destroy: GbmDeviceDestroyFn =
            *unsafe { lib.get(b"gbm_device_destroy\0") }.context("gbm_device_destroy")?;
        let bo_create: GbmBoCreateFn =
            *unsafe { lib.get(b"gbm_bo_create\0") }.context("gbm_bo_create")?;
        let bo_get_fd: GbmBoGetFdFn =
            *unsafe { lib.get(b"gbm_bo_get_fd\0") }.context("gbm_bo_get_fd")?;
        let bo_get_stride: GbmBoGetStrideFn =
            *unsafe { lib.get(b"gbm_bo_get_stride\0") }.context("gbm_bo_get_stride")?;
        let bo_get_modifier: Option<GbmBoGetModifierFn> = unsafe {
            lib.get::<GbmBoGetModifierFn>(b"gbm_bo_get_modifier\0")
                .ok()
                .map(|s| *s)
        };
        let bo_map: GbmBoMapFn = *unsafe { lib.get(b"gbm_bo_map\0") }.context("gbm_bo_map")?;
        let bo_unmap: GbmBoUnmapFn =
            *unsafe { lib.get(b"gbm_bo_unmap\0") }.context("gbm_bo_unmap")?;
        let bo_destroy: GbmBoDestroyFn =
            *unsafe { lib.get(b"gbm_bo_destroy\0") }.context("gbm_bo_destroy")?;

        for n in 128..136 {
            let node = format!("/dev/dri/renderD{n}");
            if !Path::new(&node).exists() {
                continue;
            }
            let Ok(file) = OpenOptions::new().read(true).write(true).open(&node) else {
                continue;
            };
            let gbm_dev = unsafe { create_device(file.as_raw_fd()) };
            if !gbm_dev.is_null() {
                return Ok(Self {
                    _lib: lib,
                    _drm_file: file,
                    gbm_dev,
                    render_node: node,
                    bo_create,
                    bo_get_fd,
                    bo_get_stride,
                    bo_get_modifier,
                    bo_map,
                    bo_unmap,
                    bo_destroy,
                    device_destroy,
                });
            }
        }
        bail!("no usable /dev/dri/renderD* node for gbm_create_device")
    }

    pub fn render_node(&self) -> &str {
        &self.render_node
    }

    fn alloc_bo(&self, width: u32, height: u32, fourcc: u32) -> Result<GbmBo> {
        let mut bo = unsafe {
            (self.bo_create)(
                self.gbm_dev,
                width,
                height,
                fourcc,
                GBM_BO_USE_RENDERING | GBM_BO_USE_LINEAR,
            )
        };
        if bo.is_null() {
            bo = unsafe { (self.bo_create)(self.gbm_dev, width, height, fourcc, GBM_BO_USE_RENDERING) };
        }
        if bo.is_null() {
            bail!("gbm_bo_create failed for {width}x{height} fourcc=0x{fourcc:08x}");
        }
        let raw_fd = unsafe { (self.bo_get_fd)(bo) };
        if raw_fd < 0 {
            unsafe { (self.bo_destroy)(bo) };
            bail!("gbm_bo_get_fd failed");
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let stride = unsafe { (self.bo_get_stride)(bo) };
        let modifier = self
            .bo_get_modifier
            .map(|f| unsafe { f(bo) })
            .unwrap_or(0);
        Ok(GbmBo {
            ptr: bo,
            fd,
            stride,
            modifier,
        })
    }

    fn read_bo_to_bgra(&self, bo: &GbmBo, width: u32, height: u32, fourcc: u32) -> Result<Vec<u8>> {
        let mut map_stride: u32 = 0;
        let mut map_data: *mut c_void = ptr::null_mut();
        let mapped = unsafe {
            (self.bo_map)(
                bo.ptr,
                0,
                0,
                width,
                height,
                GBM_BO_TRANSFER_READ,
                &mut map_stride,
                &mut map_data,
            )
        };
        if mapped.is_null() || map_data.is_null() {
            bail!("gbm_bo_map failed");
        }
        let row_bytes = (width as usize) * 4;
        let eff_stride = if map_stride > 0 {
            map_stride as usize
        } else {
            bo.stride as usize
        };
        if eff_stride < row_bytes {
            unsafe { (self.bo_unmap)(bo.ptr, map_data) };
            bail!("gbm_bo_map returned invalid stride {eff_stride} < {row_bytes}");
        }

        let total_src = eff_stride * height as usize;
        let src = unsafe { std::slice::from_raw_parts(mapped as *const u8, total_src) };
        let mut out = vec![0u8; row_bytes * height as usize];
        let swap_rb = fourcc == DRM_FORMAT_ABGR8888 || fourcc == DRM_FORMAT_XBGR8888;
        copy_pixels_to_bgra(src, eff_stride, width, height, swap_rb, &mut out);
        unsafe { (self.bo_unmap)(bo.ptr, map_data) };
        Ok(out)
    }

    fn destroy_bo(&self, bo: GbmBo) {
        if !bo.ptr.is_null() {
            unsafe { (self.bo_destroy)(bo.ptr) };
        }
    }
}

impl Drop for GbmAllocator {
    fn drop(&mut self) {
        if !self.gbm_dev.is_null() {
            unsafe { (self.device_destroy)(self.gbm_dev) };
            self.gbm_dev = ptr::null_mut();
        }
    }
}

// ---------------------------------------------------------------------------
// Wayland screencopy + optional DMA-BUF capturer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct WaylandCaptureProbe {
    pub wayland_ok: bool,
    pub screencopy_ok: bool,
    pub linux_dmabuf_ok: bool,
    pub gbm_render_node: Option<String>,
    pub outputs: Vec<String>,
    pub summary: String,
}

#[derive(Clone, Debug)]
struct DiscoveredOutput {
    wl: wl_output::WlOutput,
    name: String,
    width: u32,
    height: u32,
    refresh_mhz: u32,
}

#[derive(Default)]
struct CaptureWlState {
    shm: Option<wl_shm::WlShm>,
    screencopy: Option<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1>,
    dmabuf: Option<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1>,
    outputs: Vec<DiscoveredOutput>,

    // Per-frame screencopy callback state
    frame_shm: Option<(wl_shm::Format, u32, u32, u32)>,
    frame_dmabuf: Option<(u32, u32, u32)>,
    frame_buffer_done: bool,
    frame_y_inverted: bool,
    frame_ready: bool,
    frame_failed: bool,
}

impl CaptureWlState {
    fn reset_frame(&mut self) {
        self.frame_shm = None;
        self.frame_dmabuf = None;
        self.frame_buffer_done = false;
        self.frame_y_inverted = false;
        self.frame_ready = false;
        self.frame_failed = false;
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for CaptureWlState {
    fn event(
        state: &mut Self,
        reg: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            if interface == wl_shm::WlShm::interface().name {
                state.shm = Some(reg.bind(name, version.min(1), qh, ()));
            } else if interface == zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1::interface().name {
                state.screencopy = Some(reg.bind(name, version.min(3), qh, ()));
            } else if interface == zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1::interface().name {
                state.dmabuf = Some(reg.bind(name, version.min(4), qh, ()));
            } else if interface == wl_output::WlOutput::interface().name {
                let idx = state.outputs.len();
                let wl = reg.bind(name, version.min(4), qh, idx);
                state.outputs.push(DiscoveredOutput {
                    wl,
                    name: format!("WL-OUTPUT-{idx}"),
                    width: 0,
                    height: 0,
                    refresh_mhz: 60_000,
                });
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, usize> for CaptureWlState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        &idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(out) = state.outputs.get_mut(idx) else {
            return;
        };
        match event {
            wl_output::Event::Name { name } => {
                out.name = name;
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                refresh,
            } => {
                let is_cur = matches!(flags, WEnum::Value(f) if f.contains(wl_output::Mode::Current));
                if is_cur || out.width == 0 {
                    out.width = width.max(0) as u32;
                    out.height = height.max(0) as u32;
                    out.refresh_mhz = if refresh > 0 { refresh as u32 } else { 60_000 };
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for CaptureWlState {
    fn event(_: &mut Self, _: &wl_shm::WlShm, _: wl_shm::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for CaptureWlState {
    fn event(_: &mut Self, _: &wl_shm_pool::WlShmPool, _: wl_shm_pool::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_buffer::WlBuffer, ()> for CaptureWlState {
    fn event(_: &mut Self, _: &wl_buffer::WlBuffer, _: wl_buffer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1, ()> for CaptureWlState {
    fn event(
        _: &mut Self,
        _: &zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
        _: zwlr_screencopy_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, ()> for CaptureWlState {
    fn event(
        _: &mut Self,
        _: &zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        _: zwp_linux_dmabuf_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, ()> for CaptureWlState {
    fn event(
        _: &mut Self,
        _: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
        _: zwp_linux_buffer_params_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, ()> for CaptureWlState {
    fn event(
        state: &mut Self,
        _: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                if let WEnum::Value(fmt) = format {
                    let chosen = match fmt {
                        wl_shm::Format::Argb8888
                        | wl_shm::Format::Xrgb8888
                        | wl_shm::Format::Abgr8888
                        | wl_shm::Format::Xbgr8888 => Some(fmt),
                        _ => None,
                    };
                    if let Some(f) = chosen {
                        if state.frame_shm.is_none() || f == wl_shm::Format::Argb8888 || f == wl_shm::Format::Xrgb8888 {
                            state.frame_shm = Some((f, width, height, stride));
                        }
                    }
                }
            }
            zwlr_screencopy_frame_v1::Event::LinuxDmabuf {
                format,
                width,
                height,
            } => {
                if matches!(
                    format,
                    DRM_FORMAT_ARGB8888 | DRM_FORMAT_XRGB8888 | DRM_FORMAT_ABGR8888 | DRM_FORMAT_XBGR8888
                ) && state.frame_dmabuf.is_none()
                {
                    state.frame_dmabuf = Some((format, width, height));
                }
            }
            zwlr_screencopy_frame_v1::Event::BufferDone => {
                state.frame_buffer_done = true;
            }
            zwlr_screencopy_frame_v1::Event::Flags { flags } => {
                state.frame_y_inverted = matches!(
                    flags,
                    WEnum::Value(f) if f.contains(zwlr_screencopy_frame_v1::Flags::YInvert)
                );
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => {
                state.frame_ready = true;
            }
            zwlr_screencopy_frame_v1::Event::Failed => {
                state.frame_failed = true;
            }
            _ => {}
        }
    }
}

pub struct WaylandCapturer {
    _conn: Connection,
    eq: wayland_client::EventQueue<CaptureWlState>,
    qh: QueueHandle<CaptureWlState>,
    state: CaptureWlState,
    output_idx: usize,
    overlay_cursor: bool,
    prefer_dmabuf: bool,
    gbm: Option<GbmAllocator>,
    dmabuf_disabled_after_fail: bool,
}

impl WaylandCapturer {
    pub fn open(
        target_output_name: Option<&str>,
        overlay_cursor: bool,
        prefer_dmabuf: bool,
    ) -> Result<Self> {
        let conn = Connection::connect_to_env().context("connect to Wayland display")?;
        let (globals, mut eq) =
            registry_queue_init::<CaptureWlState>(&conn).context("init Wayland registry")?;
        let qh = eq.handle();
        let mut state = CaptureWlState::default();
        let _ = globals.registry();
        // Second roundtrip populates globals + wl_output names/modes.
        eq.roundtrip(&mut state).context("Wayland registry roundtrip")?;
        eq.roundtrip(&mut state).context("Wayland output info roundtrip")?;

        if state.screencopy.is_none() {
            bail!("compositor does not expose zwlr_screencopy_manager_v1");
        }
        if state.shm.is_none() && state.dmabuf.is_none() {
            bail!("compositor exposes neither wl_shm nor zwp_linux_dmabuf_v1");
        }
        if state.outputs.is_empty() {
            bail!("Wayland compositor reported zero wl_outputs");
        }

        let output_idx = if let Some(target) = target_output_name.filter(|s| !s.is_empty()) {
            state
                .outputs
                .iter()
                .position(|o| o.name == target)
                .unwrap_or(0)
        } else {
            0
        };

        let gbm = if prefer_dmabuf && state.dmabuf.is_some() {
            match GbmAllocator::open() {
                Ok(g) => Some(g),
                Err(e) => {
                    tracing::debug!("GBM DMA-BUF allocator unavailable, using wl_shm fallback: {e:#}");
                    None
                }
            }
        } else {
            None
        };

        Ok(Self {
            _conn: conn,
            eq,
            qh,
            state,
            output_idx,
            overlay_cursor,
            prefer_dmabuf,
            gbm,
            dmabuf_disabled_after_fail: false,
        })
    }

    pub fn output_name(&self) -> &str {
        self.state
            .outputs
            .get(self.output_idx)
            .map(|o| o.name.as_str())
            .unwrap_or("")
    }

    pub fn uses_dmabuf(&self) -> bool {
        self.prefer_dmabuf
            && !self.dmabuf_disabled_after_fail
            && self.gbm.is_some()
            && self.state.dmabuf.is_some()
    }

    pub fn capture_frame(&mut self) -> Result<CapturedLinuxFrame> {
        // Prefer DMA-BUF zero-copy allocation via GBM when supported by both compositor & host.
        if self.uses_dmabuf() {
            match self.capture_dmabuf_once() {
                Ok(frame) => return Ok(frame),
                Err(e) => {
                    tracing::warn!(
                        "DMA-BUF screencopy failed ({e:#}); falling back to wl_shm capture"
                    );
                    self.dmabuf_disabled_after_fail = true;
                }
            }
        }
        self.capture_shm_once()
    }

    fn begin_screencopy_frame(
        &mut self,
    ) -> Result<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1> {
        let mgr = self
            .state
            .screencopy
            .as_ref()
            .context("screencopy manager missing")?;
        let out = &self
            .state
            .outputs
            .get(self.output_idx)
            .context("selected wl_output missing")?
            .wl;

        self.state.reset_frame();
        let frame = mgr.capture_output(
            if self.overlay_cursor { 1 } else { 0 },
            out,
            &self.qh,
            (),
        );

        let screencopy_v3 = mgr.version() >= 3;
        while !self.state.frame_failed {
            self.eq
                .blocking_dispatch(&mut self.state)
                .context("dispatch Wayland screencopy buffer info")?;
            if screencopy_v3 {
                if self.state.frame_buffer_done {
                    break;
                }
            } else if self.state.frame_shm.is_some() || self.state.frame_dmabuf.is_some() {
                break;
            }
        }
        if self.state.frame_failed {
            frame.destroy();
            bail!("zwlr_screencopy_frame_v1 reported Failed before buffer copy");
        }
        Ok(frame)
    }

    fn capture_dmabuf_once(&mut self) -> Result<CapturedLinuxFrame> {
        let frame = self.begin_screencopy_frame()?;
        let (fourcc, width, height) = match self.state.frame_dmabuf {
            Some(info) => info,
            None => {
                frame.destroy();
                bail!("compositor offered no supported LinuxDmabuf format");
            }
        };

        let bo = match self.gbm.as_ref() {
            Some(gbm) => gbm.alloc_bo(width, height, fourcc)?,
            None => {
                frame.destroy();
                bail!("GBM allocator missing");
            }
        };

        let dmabuf_mgr = self
            .state
            .dmabuf
            .as_ref()
            .context("zwp_linux_dmabuf_v1 missing")?;
        let params = dmabuf_mgr.create_params(&self.qh, ());
        params.add(
            bo.fd.as_fd(),
            0,
            0,
            bo.stride,
            (bo.modifier >> 32) as u32,
            bo.modifier as u32,
        );
        let wl_buf = params.create_immed(
            width as i32,
            height as i32,
            fourcc,
            zwp_linux_buffer_params_v1::Flags::empty(),
            &self.qh,
            (),
        );
        params.destroy();

        frame.copy(&wl_buf);
        while !self.state.frame_ready && !self.state.frame_failed {
            if let Err(e) = self.eq.blocking_dispatch(&mut self.state) {
                wl_buf.destroy();
                frame.destroy();
                if let Some(gbm) = self.gbm.as_ref() {
                    gbm.destroy_bo(bo);
                }
                return Err(e).context("dispatch Wayland DMA-BUF copy");
            }
        }

        let failed = self.state.frame_failed;
        let y_inv = self.state.frame_y_inverted;
        wl_buf.destroy();
        frame.destroy();

        if failed {
            if let Some(gbm) = self.gbm.as_ref() {
                gbm.destroy_bo(bo);
            }
            bail!("zwlr_screencopy DMA-BUF copy Failed");
        }

        let bgra = {
            let gbm = self.gbm.as_ref().context("GBM missing")?;
            let res = gbm.read_bo_to_bgra(&bo, width, height, fourcc);
            let modifier = bo.modifier;
            let fd = bo.fd;
            // Drop BO handle before moving fd out; bo_destroy unrefs kernel GEM handle without closing fd.
            let raw_bo = bo.ptr;
            if !raw_bo.is_null() {
                unsafe { (gbm.bo_destroy)(raw_bo) };
            }
            let bgra = res?;
            return Ok(CapturedLinuxFrame {
                width,
                height,
                stride: (width as usize) * 4,
                y_inverted: y_inv,
                bgra,
                dmabuf_fd: Some(fd),
                drm_fourcc: fourcc,
                drm_modifier: modifier,
                capture_path: "dmabuf-gbm",
            });
        };
        #[allow(unreachable_code)]
        Ok(bgra)
    }

    fn capture_shm_once(&mut self) -> Result<CapturedLinuxFrame> {
        let frame = self.begin_screencopy_frame()?;
        let (fmt, width, height, stride) = match self.state.frame_shm {
            Some(info) => info,
            None => {
                frame.destroy();
                bail!("compositor offered no supported wl_shm format");
            }
        };

        let shm = self.state.shm.as_ref().context("wl_shm missing")?;
        let byte_size = (stride as usize) * (height as usize);
        let memfd = create_memfd(byte_size)?;

        let pool = shm.create_pool(memfd.as_fd(), byte_size as i32, &self.qh, ());
        let wl_buf = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            fmt,
            &self.qh,
            (),
        );

        frame.copy(&wl_buf);
        while !self.state.frame_ready && !self.state.frame_failed {
            if let Err(e) = self.eq.blocking_dispatch(&mut self.state) {
                wl_buf.destroy();
                pool.destroy();
                frame.destroy();
                return Err(e).context("dispatch Wayland wl_shm copy");
            }
        }

        let failed = self.state.frame_failed;
        let y_inv = self.state.frame_y_inverted;
        wl_buf.destroy();
        pool.destroy();
        frame.destroy();

        if failed {
            bail!("zwlr_screencopy wl_shm copy Failed");
        }

        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                byte_size,
                libc::PROT_READ,
                libc::MAP_SHARED,
                memfd.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            bail!("mmap wl_shm memfd failed");
        }

        let src = unsafe { std::slice::from_raw_parts(mapped as *const u8, byte_size) };
        let dst_stride = (width as usize) * 4;
        let mut bgra = vec![0u8; dst_stride * height as usize];
        let swap_rb = matches!(fmt, wl_shm::Format::Abgr8888 | wl_shm::Format::Xbgr8888);
        copy_pixels_to_bgra(src, stride as usize, width, height, swap_rb, &mut bgra);
        unsafe { libc::munmap(mapped, byte_size) };

        let fourcc = if swap_rb {
            DRM_FORMAT_ABGR8888
        } else {
            DRM_FORMAT_XRGB8888
        };

        Ok(CapturedLinuxFrame {
            width,
            height,
            stride: dst_stride,
            y_inverted: y_inv,
            bgra,
            dmabuf_fd: None,
            drm_fourcc: fourcc,
            drm_modifier: 0,
            capture_path: "wl_shm",
        })
    }
}

fn create_memfd(size: usize) -> Result<OwnedFd> {
    let name = CString::new("reach-screencopy").unwrap();
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC as c_uint) };
    if fd < 0 {
        bail!("memfd_create failed: {}", std::io::Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let rc = unsafe { libc::ftruncate(owned.as_raw_fd(), size as libc::off_t) };
    if rc != 0 {
        bail!("ftruncate memfd failed: {}", std::io::Error::last_os_error());
    }
    Ok(owned)
}

fn copy_pixels_to_bgra(
    src: &[u8],
    src_stride: usize,
    width: u32,
    height: u32,
    swap_rb: bool,
    dst: &mut [u8],
) {
    let row_bytes = (width as usize) * 4;
    for y in 0..height as usize {
        let s_row = &src[y * src_stride..y * src_stride + row_bytes];
        let d_row = &mut dst[y * row_bytes..(y + 1) * row_bytes];
        if !swap_rb {
            d_row.copy_from_slice(s_row);
        } else {
            for (sp, dp) in s_row.chunks_exact(4).zip(d_row.chunks_exact_mut(4)) {
                dp[0] = sp[2];
                dp[1] = sp[1];
                dp[2] = sp[0];
                dp[3] = sp[3];
            }
        }
    }
}

/// Safe diagnostics probe for Wayland screencopy (`zwlr_screencopy_manager_v1`),
/// `zwp_linux_dmabuf_v1`, and runtime `libgbm.so.1`. Never panics when headless.
pub fn probe_wayland_capture() -> WaylandCaptureProbe {
    let gbm_node = GbmAllocator::open().ok().map(|g| g.render_node().to_string());
    let Ok(conn) = Connection::connect_to_env() else {
        return WaylandCaptureProbe {
            wayland_ok: false,
            screencopy_ok: false,
            linux_dmabuf_ok: false,
            gbm_render_node: gbm_node.clone(),
            outputs: Vec::new(),
            summary: format!(
                "Linux Wayland Capture Probe:\n  Wayland display: not connected (headless or WAYLAND_DISPLAY unset)\n  GBM render node: {}",
                gbm_node.as_deref().unwrap_or("none")
            ),
        };
    };

    let Ok((_globals, mut eq)) = registry_queue_init::<CaptureWlState>(&conn) else {
        return WaylandCaptureProbe {
            wayland_ok: false,
            screencopy_ok: false,
            linux_dmabuf_ok: false,
            gbm_render_node: gbm_node.clone(),
            outputs: Vec::new(),
            summary: "Linux Wayland Capture Probe:\n  registry_queue_init failed".into(),
        };
    };

    let mut state = CaptureWlState::default();
    let _ = eq.roundtrip(&mut state);
    let _ = eq.roundtrip(&mut state);

    let outputs: Vec<String> = state
        .outputs
        .iter()
        .map(|o| format!("{} ({}x{}@{}Hz)", o.name, o.width, o.height, o.refresh_mhz / 1000))
        .collect();
    let screencopy_ok = state.screencopy.is_some();
    let linux_dmabuf_ok = state.dmabuf.is_some();

    let mode = if screencopy_ok && linux_dmabuf_ok && gbm_node.is_some() {
        "DMA-BUF zero-copy (zwlr_screencopy + zwp_linux_dmabuf + GBM)"
    } else if screencopy_ok && state.shm.is_some() {
        "wl_shm CPU shared-memory screencopy (DMA-BUF unavailable)"
    } else {
        "Unavailable (missing zwlr_screencopy_manager_v1)"
    };

    let summary = format!(
        "Linux Wayland Capture Probe:\n  active path: {mode}\n  zwlr_screencopy_manager_v1: {screencopy_ok}\n  zwp_linux_dmabuf_v1: {linux_dmabuf_ok}\n  GBM render node: {}\n  wl_outputs: {:?}",
        gbm_node.as_deref().unwrap_or("unavailable"),
        outputs
    );

    WaylandCaptureProbe {
        wayland_ok: true,
        screencopy_ok,
        linux_dmabuf_ok,
        gbm_render_node: gbm_node,
        outputs,
        summary,
    }
}

/// Generate a moving BGRA test frame (for headless CI E2E tests and offline benchmarks).
pub fn synthesize_test_frame(width: u32, height: u32, frame_idx: u32) -> CapturedLinuxFrame {
    let w = (width & !1).max(64);
    let h = (height & !1).max(64);
    let stride = (w as usize) * 4;
    let mut bgra = vec![0u8; stride * h as usize];
    let shift = (frame_idx.wrapping_mul(7)) & 0xff;
    for y in 0..h as usize {
        let row = &mut bgra[y * stride..(y + 1) * stride];
        for (x, px) in row.chunks_exact_mut(4).enumerate() {
            px[0] = ((x + shift as usize) & 0xff) as u8;
            px[1] = ((y + shift as usize) & 0xff) as u8;
            px[2] = (((x ^ y) + frame_idx as usize * 3) & 0xff) as u8;
            px[3] = 255;
        }
    }
    CapturedLinuxFrame {
        width: w,
        height: h,
        stride,
        y_inverted: false,
        bgra,
        dmabuf_fd: None,
        drm_fourcc: DRM_FORMAT_XRGB8888,
        drm_modifier: 0,
        capture_path: "synthetic",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_wayland_capture_never_panics_headless() {
        let rep = probe_wayland_capture();
        assert!(!rep.summary.is_empty());
    }

    #[test]
    fn synthesize_test_frame_dimensions_are_consistent() {
        let f = synthesize_test_frame(320, 240, 2);
        assert_eq!(f.width, 320);
        assert_eq!(f.height, 240);
        assert_eq!(f.stride, 320 * 4);
        assert_eq!(f.bgra.len(), 320 * 240 * 4);
        assert_eq!(f.capture_path, "synthetic");
    }
}
