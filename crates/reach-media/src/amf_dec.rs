//! AMD AMF hardware video decoder (H.264 / HEVC / AV1 via `amfrt64.dll`) for Windows.

#![allow(unsafe_op_in_unsafe_fn)]

use std::ffi::c_void;
use std::ptr::{null_mut, NonNull};
use std::time::{Duration, Instant};

use anyhow::{bail, Context as _, Result};
use reach_amf_sys::*;
use reach_proto::control::Codec;
use windows::core::{Interface, PCSTR, PCWSTR};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_1;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

use crate::{
    nv12_to_bgra, p010_to_bgra, BgraFrame, D3D11Nv12Frame, D3D11P010Frame, DecodedFrame,
    Nv12Frame, P010Frame, VideoDecoder,
};

macro_rules! vcall {
    ($obj:expr, $method:ident $(, $arg:expr)*) => {{
        let o = $obj;
        ((*(*o).pVtbl).$method.expect(stringify!($method)))(o $(, $arg)*)
    }};
}

fn check(r: AMF_RESULT, what: &str) -> Result<()> {
    if r == AMF_RESULT::AMF_OK {
        Ok(())
    } else {
        bail!("{what} failed: AMF_RESULT {}", r.0)
    }
}

unsafe fn release<T>(obj: *mut T) {
    let i: *mut AMFInterface = obj.cast();
    vcall!(i, Release);
}

fn v_i64(v: i64) -> AMFVariantStruct {
    AMFVariantStruct {
        type_: AMF_VARIANT_TYPE::AMF_VARIANT_INT64,
        __bindgen_anon_1: AMFVariantStruct__bindgen_ty_1 { int64Value: v },
    }
}

fn v_bool(v: bool) -> AMFVariantStruct {
    AMFVariantStruct {
        type_: AMF_VARIANT_TYPE::AMF_VARIANT_BOOL,
        __bindgen_anon_1: AMFVariantStruct__bindgen_ty_1 { boolValue: v as amf_bool },
    }
}

struct OwnedContext(NonNull<AMFContext>);
impl Drop for OwnedContext {
    fn drop(&mut self) {
        unsafe {
            vcall!(self.0.as_ptr(), Terminate);
            release(self.0.as_ptr());
        }
    }
}

struct OwnedComponent(NonNull<AMFComponent>);
impl Drop for OwnedComponent {
    fn drop(&mut self) {
        unsafe {
            vcall!(self.0.as_ptr(), Terminate);
            release(self.0.as_ptr());
        }
    }
}

struct OwnedData(NonNull<AMFData>);
impl Drop for OwnedData {
    fn drop(&mut self) {
        unsafe { release(self.0.as_ptr()) }
    }
}

struct OwnedSurface(NonNull<AMFSurface>);
impl Drop for OwnedSurface {
    fn drop(&mut self) {
        unsafe { release(self.0.as_ptr()) }
    }
}

struct OwnedBuffer(NonNull<AMFBuffer>);
impl Drop for OwnedBuffer {
    fn drop(&mut self) {
        unsafe { release(self.0.as_ptr()) }
    }
}

fn create_d3d11_device() -> Result<ID3D11Device> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().context("CreateDXGIFactory1")?;
        let mut best_adapter = None;
        let mut i = 0;
        while let Ok(adapter) = factory.EnumAdapters1(i) {
            let desc = adapter.GetDesc1()?;
            // Prefer AMD hardware adapter if present, otherwise first non-software adapter.
            if (desc.Flags & 2) == 0 {
                if best_adapter.is_none() || desc.VendorId == 0x1002 {
                    best_adapter = Some(adapter);
                    if desc.VendorId == 0x1002 {
                        break;
                    }
                }
            }
            i += 1;
        }
        let adapter = best_adapter.context("no hardware DXGI adapter for AMF decode")?;
        let mut device = None;
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .context("D3D11CreateDevice for AMF decoder")?;
        let device = device.context("null D3D11Device")?;
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        Ok(device)
    }
}

fn load_amf_factory() -> Result<NonNull<AMFFactory>> {
    unsafe {
        let name: Vec<u16> = AMF_DLL_NAME.encode_utf16().chain(Some(0)).collect();
        let lib = LoadLibraryW(PCWSTR(name.as_ptr())).context("LoadLibrary amfrt64.dll")?;
        let init = GetProcAddress(lib, PCSTR(AMF_INIT_FUNCTION_NAME.as_ptr()))
            .context("AMFInit missing")?;
        let init: unsafe extern "C" fn(u64, *mut *mut AMFFactory) -> AMF_RESULT =
            std::mem::transmute(init);
        let mut factory = null_mut();
        check(init(AMF_FULL_VERSION, &mut factory), "AMFInit")?;
        NonNull::new(factory).context("AMFInit returned null factory")
    }
}

fn decoder_id(codec: Codec) -> &'static [u16] {
    match codec {
        Codec::Av1 => props::VIDEO_DECODER_AV1,
        Codec::Hevc => props::VIDEO_DECODER_HEVC,
        Codec::H264 => props::VIDEO_DECODER_H264,
    }
}

pub struct AmfDecoder {
    codec: Codec,
    width: u32,
    height: u32,
    comp: OwnedComponent,
    ctx: OwnedContext,
    d3d11: ID3D11Device,
    d3d11_ctx: ID3D11DeviceContext,
    zero_copy_d3d11: bool,
    is_10bit: bool,
    dx11_ring: [Option<(DXGI_FORMAT, ID3D11Texture2D)>; 2],
    dx11_ring_idx: usize,
}

unsafe impl Send for AmfDecoder {}

impl AmfDecoder {
    pub fn new(codec: Codec, width: u32, height: u32) -> Result<Self> {
        Self::new_hdr(codec, width, height, false)
    }

    pub fn new_hdr(codec: Codec, width: u32, height: u32, hdr_p010: bool) -> Result<Self> {
        let d3d11 = create_d3d11_device()?;
        Self::init_internal(codec, width, height, d3d11, false, hdr_p010)
    }

    /// Initialize AMF hardware decoder sharing `shared_device` for zero-copy D3D11 NV12/P010 output.
    pub fn new_with_device(
        codec: Codec,
        width: u32,
        height: u32,
        shared_device: ID3D11Device,
    ) -> Result<Self> {
        Self::new_with_device_hdr(codec, width, height, shared_device, false)
    }

    /// Initialize AMF hardware decoder sharing `shared_device`, optionally targeting 10-bit P010.
    pub fn new_with_device_hdr(
        codec: Codec,
        width: u32,
        height: u32,
        shared_device: ID3D11Device,
        hdr_p010: bool,
    ) -> Result<Self> {
        unsafe {
            if let Ok(mt) = shared_device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        Self::init_internal(codec, width, height, shared_device, true, hdr_p010)
    }

    fn init_internal(
        codec: Codec,
        width: u32,
        height: u32,
        d3d11: ID3D11Device,
        zero_copy_d3d11: bool,
        hdr_p010: bool,
    ) -> Result<Self> {
        let w = (width & !1).max(64);
        let h = (height & !1).max(64);
        let d3d11_ctx = unsafe { d3d11.GetImmediateContext().context("GetImmediateContext")? };
        let factory = load_amf_factory()?;

        unsafe {
            let mut ctx_ptr = null_mut();
            check(vcall!(factory.as_ptr(), CreateContext, &mut ctx_ptr), "CreateContext")?;
            let ctx = OwnedContext(NonNull::new(ctx_ptr).context("null AMFContext")?);
            check(
                vcall!(ctx.0.as_ptr(), InitDX11, d3d11.as_raw(), AMF_DX_VERSION::AMF_DX11_1),
                "AMFContext::InitDX11",
            )?;

            let mut comp_ptr = null_mut();
            check(
                vcall!(
                    factory.as_ptr(),
                    CreateComponent,
                    ctx.0.as_ptr(),
                    decoder_id(codec).as_ptr(),
                    &mut comp_ptr
                ),
                "CreateComponent(decoder)",
            )?;
            let comp = OwnedComponent(NonNull::new(comp_ptr).context("null decoder component")?);

            let ps: *mut AMFPropertyStorage = comp.0.as_ptr().cast();
            // AMF_VIDEO_DECODER_MODE_LOW_LATENCY = 2
            let _ = vcall!(ps, SetProperty, props::DECODER_REORDER_MODE.as_ptr(), v_i64(2));
            let _ = vcall!(ps, SetProperty, props::DECODER_LOW_LATENCY.as_ptr(), v_bool(true));
            let _ = vcall!(ps, SetProperty, props::DECODER_SURFACE_COPY.as_ptr(), v_bool(true));

            let mut is_10bit = false;
            if hdr_p010 && codec != Codec::H264 {
                if vcall!(comp.0.as_ptr(), Init, AMF_SURFACE_FORMAT::AMF_SURFACE_P010, w as i32, h as i32)
                    == AMF_RESULT::AMF_OK
                {
                    is_10bit = true;
                } else {
                    tracing::warn!("AMF P010 decoder init failed for {codec:?}; falling back to NV12");
                }
            }
            if !is_10bit {
                check(
                    vcall!(comp.0.as_ptr(), Init, AMF_SURFACE_FORMAT::AMF_SURFACE_NV12, w as i32, h as i32),
                    "Decoder Init",
                )?;
            }

            tracing::info!(
                "AMF hardware decoder initialized ({codec:?} {w}x{h}, 10bit={is_10bit}, zero_copy_d3d11={zero_copy_d3d11})",
            );
            Ok(Self {
                codec,
                width: w,
                height: h,
                comp,
                ctx,
                d3d11,
                d3d11_ctx,
                zero_copy_d3d11,
                is_10bit,
                dx11_ring: [None, None],
                dx11_ring_idx: 0,
            })
        }
    }

    fn ensure_dx11_ring_tex(&mut self, w: u32, h: u32, fmt: DXGI_FORMAT) -> Result<ID3D11Texture2D> {
        let slot = self.dx11_ring_idx % self.dx11_ring.len();
        self.dx11_ring_idx = self.dx11_ring_idx.wrapping_add(1);
        let recreate = match &self.dx11_ring[slot] {
            Some((cur_fmt, tex)) => unsafe {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut desc);
                *cur_fmt != fmt || desc.Width != w || desc.Height != h
            },
            None => true,
        };
        if recreate {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: fmt,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            unsafe {
                self.d3d11
                    .CreateTexture2D(&desc, None, Some(&mut tex))
                    .context("CreateTexture2D AMF ring SRV")?;
            }
            self.dx11_ring[slot] = tex.map(|t| (fmt, t));
        }
        self.dx11_ring[slot]
            .as_ref()
            .map(|(_, t)| t.clone())
            .context("AMF D3D11 ring texture missing")
    }

    fn try_query_raw_frame(&mut self, allow_d3d11: bool) -> Result<Option<DecodedFrame>> {
        unsafe {
            let mut data_ptr = null_mut();
            let r = vcall!(self.comp.0.as_ptr(), QueryOutput, &mut data_ptr);
            if r == AMF_RESULT::AMF_NEED_MORE_INPUT || r == AMF_RESULT::AMF_EOF {
                return Ok(None);
            }
            if r == AMF_RESULT::AMF_REPEAT {
                if let Some(nn) = NonNull::new(data_ptr) {
                    let _drop_data = OwnedData(nn);
                }
                return Ok(None);
            }
            if r != AMF_RESULT::AMF_OK {
                bail!("AMF decoder QueryOutput failed: AMF_RESULT {}", r.0);
            }
            let Some(nn_data) = NonNull::new(data_ptr) else {
                return Ok(None);
            };
            let data = OwnedData(nn_data);

            // Fast path: keep AMF output in AMF_MEMORY_DX11 and CopySubresourceRegion on GPU.
            if allow_d3d11 && self.zero_copy_d3d11 {
                let mut surf_ptr: *mut c_void = null_mut();
                let iface: *mut AMFInterface = data.0.as_ptr().cast();
                if vcall!(iface, QueryInterface, &iid::AMF_SURFACE, &mut surf_ptr)
                    == AMF_RESULT::AMF_OK
                {
                    if let Some(nn_surf) = NonNull::new(surf_ptr.cast::<AMFSurface>()) {
                        let surf = OwnedSurface(nn_surf);
                        let p0 = vcall!(surf.0.as_ptr(), GetPlaneAt, 0);
                        if !p0.is_null() {
                            let nat = vcall!(p0, GetNative);
                            let y_w = vcall!(p0, GetWidth).max(0) as u32;
                            let y_h = vcall!(p0, GetHeight).max(0) as u32;
                            let off_x = vcall!(p0, GetOffsetX).max(0) as u32;
                            let off_y = vcall!(p0, GetOffsetY).max(0) as u32;
                            if !nat.is_null() {
                                if let Some(src_tex) = ID3D11Texture2D::from_raw_borrowed(&nat) {
                                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                                    src_tex.GetDesc(&mut desc);
                                    let w = (y_w & !1).max(2);
                                    let h = (y_h & !1).max(2);
                                    if (desc.Format == DXGI_FORMAT_NV12 || desc.Format == DXGI_FORMAT_P010)
                                        && desc.ArraySize == 1
                                        && off_x + w <= desc.Width
                                        && off_y + h <= desc.Height
                                    {
                                        let dst_tex = self.ensure_dx11_ring_tex(w, h, desc.Format)?;
                                        let src_box = D3D11_BOX {
                                            left: off_x,
                                            top: off_y,
                                            front: 0,
                                            right: off_x + w,
                                            bottom: off_y + h,
                                            back: 1,
                                        };
                                        self.d3d11_ctx.CopySubresourceRegion(
                                            &dst_tex,
                                            0,
                                            0,
                                            0,
                                            0,
                                            src_tex,
                                            0,
                                            Some(&src_box),
                                        );
                                        if desc.Format == DXGI_FORMAT_P010 {
                                            return Ok(Some(DecodedFrame::D3D11P010(D3D11P010Frame {
                                                texture: dst_tex,
                                                subresource_index: 0,
                                                width: w,
                                                height: h,
                                                is_hdr_pq: self.is_10bit,
                                            })));
                                        }
                                        return Ok(Some(DecodedFrame::D3D11Nv12(D3D11Nv12Frame {
                                            texture: dst_tex,
                                            subresource_index: 0,
                                            width: w,
                                            height: h,
                                        })));
                                    }
                                }
                            }
                        }
                    }
                }
            }

            let conv = vcall!(data.0.as_ptr(), Convert, AMF_MEMORY_TYPE::AMF_MEMORY_HOST);
            if conv != AMF_RESULT::AMF_OK {
                bail!("AMFSurface Convert(HOST) failed: AMF_RESULT {}", conv.0);
            }

            let mut surf_ptr: *mut c_void = null_mut();
            let iface: *mut AMFInterface = data.0.as_ptr().cast();
            check(vcall!(iface, QueryInterface, &iid::AMF_SURFACE, &mut surf_ptr), "QI AMFSurface")?;
            let surf = OwnedSurface(NonNull::new(surf_ptr.cast()).context("null AMFSurface")?);

            if vcall!(surf.0.as_ptr(), GetPlanesCount) < 2 {
                bail!("AMF decoder output has < 2 planes");
            }
            let p_y = vcall!(surf.0.as_ptr(), GetPlaneAt, 0);
            let p_uv = vcall!(surf.0.as_ptr(), GetPlaneAt, 1);
            if p_y.is_null() || p_uv.is_null() {
                bail!("AMF decoder returned null NV12 plane");
            }

            let y_w = vcall!(p_y, GetWidth).max(0) as u32;
            let y_h = vcall!(p_y, GetHeight).max(0) as u32;
            let y_pitch = vcall!(p_y, GetHPitch).max(0) as usize;
            let y_off_x = vcall!(p_y, GetOffsetX).max(0) as usize;
            let y_off_y = vcall!(p_y, GetOffsetY).max(0) as usize;
            let y_nat = vcall!(p_y, GetNative) as *const u8;

            let uv_h = vcall!(p_uv, GetHeight).max(0) as u32;
            let uv_pitch = vcall!(p_uv, GetHPitch).max(0) as usize;
            let uv_off_x = vcall!(p_uv, GetOffsetX).max(0) as usize;
            let uv_off_y = vcall!(p_uv, GetOffsetY).max(0) as usize;
            let uv_nat = vcall!(p_uv, GetNative) as *const u8;

            if y_nat.is_null() || uv_nat.is_null() || y_pitch == 0 || uv_pitch == 0 {
                bail!("AMF decoder returned unmapped NV12 plane");
            }

            let w = (y_w & !1).max(2);
            let h = (y_h.min(uv_h.saturating_mul(2)) & !1).max(2);

            let y_len = y_pitch * h as usize;
            let uv_len = uv_pitch * (h as usize / 2);
            let pix_bytes = if self.is_10bit { 2usize } else { 1usize };
            let y_ptr = y_nat.add(y_off_y * y_pitch + y_off_x * pix_bytes);
            let uv_ptr = uv_nat.add(uv_off_y * uv_pitch + uv_off_x * pix_bytes);
            let y_slice = std::slice::from_raw_parts(y_ptr, y_len);
            let uv_slice = std::slice::from_raw_parts(uv_ptr, uv_len);

            if self.is_10bit {
                Ok(Some(DecodedFrame::P010(P010Frame {
                    width: w,
                    height: h,
                    y_stride: y_pitch as u32,
                    uv_stride: uv_pitch as u32,
                    y: y_slice.to_vec(),
                    uv: uv_slice.to_vec(),
                    is_hdr_pq: true,
                })))
            } else {
                Ok(Some(DecodedFrame::Nv12(Nv12Frame {
                    width: w,
                    height: h,
                    y_stride: y_pitch as u32,
                    uv_stride: uv_pitch as u32,
                    y: y_slice.to_vec(),
                    uv: uv_slice.to_vec(),
                })))
            }
        }
    }

    fn decode_internal(
        &mut self,
        packet: &[u8],
        pts_us: u64,
        allow_d3d11: bool,
    ) -> Result<Option<DecodedFrame>> {
        if packet.is_empty() {
            return Ok(None);
        }
        unsafe {
            let mut buf_ptr: *mut AMFBuffer = null_mut();
            check(
                vcall!(
                    self.ctx.0.as_ptr(),
                    AllocBuffer,
                    AMF_MEMORY_TYPE::AMF_MEMORY_HOST,
                    packet.len(),
                    &mut buf_ptr
                ),
                "AMFContext::AllocBuffer",
            )?;
            let buf = OwnedBuffer(NonNull::new(buf_ptr).context("null AMFBuffer")?);
            let dst = vcall!(buf.0.as_ptr(), GetNative) as *mut u8;
            if dst.is_null() {
                bail!("AMFBuffer GetNative null");
            }
            std::ptr::copy_nonoverlapping(packet.as_ptr(), dst, packet.len());
            vcall!(buf.0.as_ptr(), SetPts, pts_us as i64);

            let mut latest: Option<DecodedFrame> = None;
            let data_ptr: *mut AMFData = buf.0.as_ptr().cast();
            let submit_deadline = Instant::now() + Duration::from_millis(20);
            loop {
                let r = vcall!(self.comp.0.as_ptr(), SubmitInput, data_ptr);
                if r == AMF_RESULT::AMF_OK {
                    break;
                } else if r == AMF_RESULT::AMF_INPUT_FULL
                    || r == AMF_RESULT::AMF_DECODER_NO_FREE_SURFACES
                {
                    if let Ok(Some(f)) = self.try_query_raw_frame(allow_d3d11) {
                        latest = Some(f);
                    }
                    if Instant::now() >= submit_deadline {
                        bail!("AMF decoder SubmitInput stalled: AMF_RESULT {}", r.0);
                    }
                    std::thread::yield_now();
                } else if r == AMF_RESULT::AMF_RESOLUTION_CHANGED
                    || r == AMF_RESULT::AMF_RESOLUTION_UPDATED
                {
                    check(
                        vcall!(self.comp.0.as_ptr(), ReInit, self.width as i32, self.height as i32),
                        "AMF decoder ReInit",
                    )?;
                } else {
                    bail!("AMF decoder SubmitInput failed: AMF_RESULT {}", r.0);
                }
            }

            // Poll for zero-delay output without tripping Windows' 15.6ms default sleep timer.
            let query_start = Instant::now();
            let spin_end = query_start + Duration::from_millis(5);
            let query_deadline = query_start + Duration::from_millis(20);
            loop {
                match self.try_query_raw_frame(allow_d3d11)? {
                    Some(f) => latest = Some(f),
                    None => {
                        if latest.is_some() || Instant::now() >= query_deadline {
                            break;
                        }
                        if Instant::now() < spin_end {
                            std::thread::yield_now();
                        } else {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    }
                }
            }

            Ok(latest)
        }
    }
}

impl VideoDecoder for AmfDecoder {
    fn name(&self) -> &'static str {
        if self.zero_copy_d3d11 {
            "AMD AMF (D3D11 Zero-Copy)"
        } else {
            "AMD AMF (GPU)"
        }
    }

    fn codec(&self) -> Codec {
        self.codec
    }

    fn decode_raw(&mut self, packet: &[u8], pts_us: u64) -> Result<Option<DecodedFrame>> {
        self.decode_internal(packet, pts_us, true)
    }

    fn decode(&mut self, packet: &[u8], pts_us: u64) -> Result<Option<BgraFrame>> {
        let Some(frame) = self.decode_internal(packet, pts_us, false)? else {
            return Ok(None);
        };
        match frame {
            DecodedFrame::Nv12(nv) => Ok(Some(nv12_to_bgra(
                &nv.y,
                nv.y_stride,
                &nv.uv,
                nv.uv_stride,
                nv.width,
                nv.height,
            )?)),
            DecodedFrame::P010(p) => Ok(Some(p010_to_bgra(
                &p.y,
                p.y_stride,
                &p.uv,
                p.uv_stride,
                p.width,
                p.height,
                p.is_hdr_pq,
            )?)),
            DecodedFrame::Bgra(b) => Ok(Some(b)),
            DecodedFrame::D3D11Nv12(_) | DecodedFrame::D3D11P010(_) | DecodedFrame::GpuNv12(_) => {
                Ok(None)
            }
        }
    }
}

/// Returns which codecs can initialize a 1080p AMF hardware decoder on this GPU.
pub fn supported_codecs() -> Vec<Codec> {
    let mut out = Vec::new();
    for codec in [Codec::Av1, Codec::Hevc, Codec::H264] {
        if AmfDecoder::new(codec, 1920, 1080).is_ok() {
            out.push(codec);
        }
    }
    out
}

/// Human-readable AMF hardware decode capability summary for logs and `--self-check`.
pub fn probe() -> String {
    let mut lines = Vec::new();
    for codec in [Codec::Av1, Codec::Hevc, Codec::H264] {
        match AmfDecoder::new(codec, 1920, 1080) {
            Ok(_) => lines.push(format!("AMF Decoder {codec:?} 1080p: OK")),
            Err(e) => lines.push(format!("AMF Decoder {codec:?} 1080p: unavailable ({e:#})")),
        }
    }
    lines.join("\n")
}
