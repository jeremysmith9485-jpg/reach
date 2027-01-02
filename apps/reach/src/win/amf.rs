#![allow(unsafe_op_in_unsafe_fn, dead_code)]

use std::ffi::c_void;
use std::ptr::{null_mut, NonNull};
use std::time::Duration;

use anyhow::{bail, Context as _, Result};
use reach_amf_sys::*;
use reach_proto::control::Codec;
use windows::core::{Interface, PCSTR, PCWSTR};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

fn check(r: AMF_RESULT, what: &str) -> Result<()> {
    if r == AMF_RESULT::AMF_OK {
        Ok(())
    } else {
        bail!("{what} failed: AMF_RESULT {}", r.0)
    }
}

macro_rules! vcall {
    ($obj:expr, $method:ident $(, $arg:expr)*) => {{
        let o = $obj;
        ((*(*o).pVtbl).$method.expect(stringify!($method)))(o $(, $arg)*)
    }};
}

unsafe fn props<T>(obj: *mut T) -> *mut AMFPropertyStorage {
    obj.cast()
}

pub fn v_i64(v: i64) -> AMFVariantStruct {
    AMFVariantStruct {
        type_: AMF_VARIANT_TYPE::AMF_VARIANT_INT64,
        __bindgen_anon_1: AMFVariantStruct__bindgen_ty_1 { int64Value: v },
    }
}
pub fn v_bool(v: bool) -> AMFVariantStruct {
    AMFVariantStruct {
        type_: AMF_VARIANT_TYPE::AMF_VARIANT_BOOL,
        __bindgen_anon_1: AMFVariantStruct__bindgen_ty_1 { boolValue: v as amf_bool },
    }
}
pub fn v_size(w: u32, h: u32) -> AMFVariantStruct {
    AMFVariantStruct {
        type_: AMF_VARIANT_TYPE::AMF_VARIANT_SIZE,
        __bindgen_anon_1: AMFVariantStruct__bindgen_ty_1 {
            sizeValue: AMFSize { width: w as i32, height: h as i32 },
        },
    }
}
pub fn v_rate(num: u32, den: u32) -> AMFVariantStruct {
    AMFVariantStruct {
        type_: AMF_VARIANT_TYPE::AMF_VARIANT_RATE,
        __bindgen_anon_1: AMFVariantStruct__bindgen_ty_1 { rateValue: AMFRate { num, den } },
    }
}

unsafe fn set_prop<T>(obj: *mut T, name: &[u16], v: AMFVariantStruct) -> AMF_RESULT {
    let p = props(obj);
    vcall!(p, SetProperty, name.as_ptr(), v)
}

unsafe fn get_i64<T>(obj: *mut T, name: &[u16]) -> Option<i64> {
    let p = props(obj);
    let mut v: AMFVariantStruct = std::mem::zeroed();
    let r = vcall!(p, GetProperty, name.as_ptr(), &mut v);
    if r != AMF_RESULT::AMF_OK {
        return None;
    }
    match v.type_ {
        AMF_VARIANT_TYPE::AMF_VARIANT_INT64 => Some(v.__bindgen_anon_1.int64Value),
        AMF_VARIANT_TYPE::AMF_VARIANT_BOOL => Some(v.__bindgen_anon_1.boolValue as i64),
        _ => None,
    }
}

unsafe fn release<T>(obj: *mut T) {
    let i: *mut AMFInterface = obj.cast();
    vcall!(i, Release);
}

pub struct Runtime {
    factory: NonNull<AMFFactory>,
}

impl Runtime {
    pub fn load() -> Result<Self> {
        unsafe {
            let name: Vec<u16> = AMF_DLL_NAME.encode_utf16().chain(Some(0)).collect();
            let lib = LoadLibraryW(PCWSTR(name.as_ptr())).context("LoadLibrary amfrt64.dll")?;
            let init = GetProcAddress(lib, PCSTR(AMF_INIT_FUNCTION_NAME.as_ptr()))
                .context("AMFInit not exported")?;
            let init: unsafe extern "C" fn(u64, *mut *mut AMFFactory) -> AMF_RESULT =
                std::mem::transmute(init);
            let mut f = null_mut();
            check(init(AMF_FULL_VERSION, &mut f), "AMFInit")?;
            Ok(Self { factory: NonNull::new(f).context("null factory")? })
        }
    }

    pub fn context_dx11(&self, device: &ID3D11Device) -> Result<Ctx> {
        unsafe {
            let f = self.factory.as_ptr();
            let mut ctx = null_mut();
            check(vcall!(f, CreateContext, &mut ctx), "CreateContext")?;
            let ctx = Ctx(NonNull::new(ctx).context("null ctx")?);
            check(
                vcall!(ctx.0.as_ptr(), InitDX11, device.as_raw(), AMF_DX_VERSION::AMF_DX11_1),
                "InitDX11",
            )?;
            Ok(ctx)
        }
    }

    pub fn component(&self, ctx: &Ctx, id: &[u16]) -> Result<Component> {
        unsafe {
            let f = self.factory.as_ptr();
            let mut c = null_mut();
            check(vcall!(f, CreateComponent, ctx.0.as_ptr(), id.as_ptr(), &mut c), "CreateComponent")?;
            Ok(Component(NonNull::new(c).context("null component")?))
        }
    }
}

pub struct Ctx(NonNull<AMFContext>);

impl Ctx {
    pub fn wrap_texture(&self, tex: &ID3D11Texture2D) -> Result<Surface> {
        unsafe {
            let mut s = null_mut();
            check(
                vcall!(self.0.as_ptr(), CreateSurfaceFromDX11Native, tex.as_raw(), &mut s, null_mut()),
                "CreateSurfaceFromDX11Native",
            )?;
            Ok(Surface(NonNull::new(s).context("null surface")?))
        }
    }
}

impl Drop for Ctx {
    fn drop(&mut self) {
        unsafe {
            vcall!(self.0.as_ptr(), Terminate);
            release(self.0.as_ptr());
        }
    }
}

pub struct Surface(NonNull<AMFSurface>);

impl Surface {
    pub fn set_pts(&self, pts: i64) {
        unsafe { vcall!(self.0.as_ptr(), SetPts, pts) }
    }
    pub fn set(&self, name: &[u16], v: AMFVariantStruct) -> Result<()> {
        unsafe { check(set_prop(self.0.as_ptr(), name, v), "surface SetProperty") }
    }
    fn as_data(&self) -> *mut AMFData {
        self.0.as_ptr().cast()
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe { release(self.0.as_ptr()) }
    }
}

pub struct Data(NonNull<AMFData>);

impl Data {
    pub fn get_i64(&self, name: &[u16]) -> Option<i64> {
        unsafe { get_i64(self.0.as_ptr(), name) }
    }
    pub fn into_surface(self) -> Result<Surface> {
        unsafe {
            let mut out: *mut c_void = null_mut();
            let i: *mut AMFInterface = self.0.as_ptr().cast();
            check(vcall!(i, QueryInterface, &iid::AMF_SURFACE, &mut out), "QI AMFSurface")?;
            Ok(Surface(NonNull::new(out.cast()).context("null")?))
        }
    }
    pub fn copy_bitstream(&self, out: &mut Vec<u8>) -> Result<()> {
        unsafe {
            let mut b: *mut c_void = null_mut();
            let i: *mut AMFInterface = self.0.as_ptr().cast();
            check(vcall!(i, QueryInterface, &iid::AMF_BUFFER, &mut b), "QI AMFBuffer")?;
            let b: *mut AMFBuffer = b.cast();
            let size = vcall!(b, GetSize);
            let ptr = vcall!(b, GetNative) as *const u8;
            out.extend_from_slice(std::slice::from_raw_parts(ptr, size));
            release(b);
            Ok(())
        }
    }
}

impl Drop for Data {
    fn drop(&mut self) {
        unsafe { release(self.0.as_ptr()) }
    }
}

pub struct Component(NonNull<AMFComponent>);

impl Component {
    pub fn set(&self, name: &[u16], v: AMFVariantStruct) -> Result<()> {
        let r = unsafe { set_prop(self.0.as_ptr(), name, v) };
        let n = String::from_utf16_lossy(&name[..name.len() - 1]);
        check(r, &format!("SetProperty {n}"))
    }
    pub fn try_set(&self, name: &[u16], v: AMFVariantStruct) {
        if let Err(e) = self.set(name, v) {
            tracing::debug!("AMF ignored property: {e}");
        }
    }
    pub fn init(&self, format: AMF_SURFACE_FORMAT, w: u32, h: u32) -> Result<()> {
        unsafe { check(vcall!(self.0.as_ptr(), Init, format, w as i32, h as i32), "Component Init") }
    }
    pub fn submit(&self, s: &Surface) -> AMF_RESULT {
        unsafe { vcall!(self.0.as_ptr(), SubmitInput, s.as_data()) }
    }
    pub fn query(&self) -> Result<Option<Data>> {
        unsafe {
            let mut d = null_mut();
            let r = vcall!(self.0.as_ptr(), QueryOutput, &mut d);
            if r == AMF_RESULT::AMF_OK || r == AMF_RESULT::AMF_REPEAT {
                Ok(NonNull::new(d).map(Data))
            } else if r == AMF_RESULT::AMF_NEED_MORE_INPUT || r == AMF_RESULT::AMF_EOF {
                Ok(None)
            } else {
                bail!("QueryOutput: AMF_RESULT {}", r.0)
            }
        }
    }
}

impl Drop for Component {
    fn drop(&mut self) {
        unsafe {
            vcall!(self.0.as_ptr(), Terminate);
            release(self.0.as_ptr());
        }
    }
}

pub struct EncoderConfig {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u64,
    pub hdr_p010: bool,
}

fn vbv_bytes_for(bitrate: u64, fps: u32) -> i64 {
    let div = if fps >= 90 { 16 } else { 8 };
    let floor = if fps >= 90 { 800_000 } else { 1_500_000 };
    (bitrate / div).max(floor) as i64
}

pub fn dxgi_to_amf_surface_format(fmt: DXGI_FORMAT) -> AMF_SURFACE_FORMAT {
    match fmt {
        DXGI_FORMAT_R16G16B16A16_FLOAT => AMF_SURFACE_FORMAT::AMF_SURFACE_RGBA_F16,
        DXGI_FORMAT_R10G10B10A2_UNORM => AMF_SURFACE_FORMAT::AMF_SURFACE_R10G10B10A2,
        _ => AMF_SURFACE_FORMAT::AMF_SURFACE_BGRA,
    }
}

fn create_encoder_with_fmt(
    rt: &Runtime,
    ctx: &Ctx,
    cfg: &EncoderConfig,
    input: AMF_SURFACE_FORMAT,
    is_10bit: bool,
) -> Result<Component> {
    use reach_amf_sys::props::*;
    let vbv = vbv_bytes_for(cfg.bitrate, cfg.fps);
    let peak = (cfg.bitrate.saturating_mul(12) / 10) as i64;
    match cfg.codec {
        Codec::H264 => {
            let e = rt.component(ctx, VIDEO_ENCODER_AVC)?;
            e.set(
                AVC_USAGE,
                v_i64(AMF_VIDEO_ENCODER_USAGE_ENUM::AMF_VIDEO_ENCODER_USAGE_ULTRA_LOW_LATENCY.0 as i64),
            )?;
            e.set(AVC_FRAMESIZE, v_size(cfg.width, cfg.height))?;
            e.set(AVC_FRAMERATE, v_rate(cfg.fps, 1))?;
            e.try_set(
                AVC_QUALITY_PRESET,
                v_i64(AMF_VIDEO_ENCODER_QUALITY_PRESET_ENUM::AMF_VIDEO_ENCODER_QUALITY_PRESET_SPEED.0 as i64),
            );
            e.try_set(AVC_LOWLATENCY_MODE, v_bool(true));
            e.try_set(
                AVC_RATE_CONTROL_METHOD,
                v_i64(AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD_ENUM::AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD_CBR.0 as i64),
            );
            e.try_set(AVC_TARGET_BITRATE, v_i64(cfg.bitrate as i64));
            e.try_set(AVC_PEAK_BITRATE, v_i64(peak));
            e.try_set(AVC_VBV_BUFFER_SIZE, v_i64(vbv));
            e.try_set(AVC_ENFORCE_HRD, v_bool(false));
            e.try_set(AVC_FILLER_DATA_ENABLE, v_bool(false));
            e.try_set(AVC_PREENCODE_ENABLE, v_i64(0));
            e.try_set(AVC_B_PIC_PATTERN, v_i64(0));
            e.try_set(AVC_IDR_PERIOD, v_i64(0));
            e.try_set(AVC_HEADER_INSERTION_SPACING, v_i64(0));
            e.try_set(AVC_MAX_NUM_REFRAMES, v_i64(1));
            e.try_set(AVC_QUERY_TIMEOUT, v_i64(50));
            e.init(input, cfg.width, cfg.height)?;
            Ok(e)
        }
        Codec::Hevc => {
            let e = rt.component(ctx, VIDEO_ENCODER_HEVC)?;
            e.set(
                HEVC_USAGE,
                v_i64(AMF_VIDEO_ENCODER_HEVC_USAGE_ENUM::AMF_VIDEO_ENCODER_HEVC_USAGE_ULTRA_LOW_LATENCY.0 as i64),
            )?;
            if is_10bit {
                e.try_set(
                    HEVC_PROFILE,
                    v_i64(AMF_VIDEO_ENCODER_HEVC_PROFILE_ENUM::AMF_VIDEO_ENCODER_HEVC_PROFILE_MAIN_10.0 as i64),
                );
                e.try_set(
                    HEVC_COLOR_BIT_DEPTH,
                    v_i64(AMF_COLOR_BIT_DEPTH_ENUM::AMF_COLOR_BIT_DEPTH_10.0 as i64),
                );
                e.try_set(
                    HEVC_IN_COLOR_PRIMARIES,
                    v_i64(AMF_COLOR_PRIMARIES_ENUM::AMF_COLOR_PRIMARIES_BT2020.0 as i64),
                );
                e.try_set(
                    HEVC_OUT_COLOR_PRIMARIES,
                    v_i64(AMF_COLOR_PRIMARIES_ENUM::AMF_COLOR_PRIMARIES_BT2020.0 as i64),
                );
                e.try_set(
                    HEVC_IN_TRANSFER_CHAR,
                    v_i64(AMF_COLOR_TRANSFER_CHARACTERISTIC_ENUM::AMF_COLOR_TRANSFER_CHARACTERISTIC_SMPTE2084.0 as i64),
                );
                e.try_set(
                    HEVC_OUT_TRANSFER_CHAR,
                    v_i64(AMF_COLOR_TRANSFER_CHARACTERISTIC_ENUM::AMF_COLOR_TRANSFER_CHARACTERISTIC_SMPTE2084.0 as i64),
                );
            }
            e.set(HEVC_FRAMESIZE, v_size(cfg.width, cfg.height))?;
            e.set(HEVC_FRAMERATE, v_rate(cfg.fps, 1))?;
            e.try_set(
                HEVC_QUALITY_PRESET,
                v_i64(AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET_ENUM::AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET_SPEED.0 as i64),
            );
            e.try_set(HEVC_LOWLATENCY_MODE, v_bool(true));
            e.try_set(
                HEVC_RATE_CONTROL_METHOD,
                v_i64(AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD_ENUM::AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD_CBR.0 as i64),
            );
            e.try_set(HEVC_TARGET_BITRATE, v_i64(cfg.bitrate as i64));
            e.try_set(HEVC_PEAK_BITRATE, v_i64(peak));
            e.try_set(HEVC_VBV_BUFFER_SIZE, v_i64(vbv));
            e.try_set(HEVC_ENFORCE_HRD, v_bool(false));
            e.try_set(HEVC_FILLER_DATA_ENABLE, v_bool(false));
            e.try_set(HEVC_PREENCODE_ENABLE, v_bool(false));
            e.try_set(HEVC_GOP_SIZE, v_i64(0));
            e.try_set(HEVC_NUM_GOPS_PER_IDR, v_i64(0));
            e.try_set(
                HEVC_HEADER_INSERTION_MODE,
                v_i64(AMF_VIDEO_ENCODER_HEVC_HEADER_INSERTION_MODE_ENUM::AMF_VIDEO_ENCODER_HEVC_HEADER_INSERTION_MODE_IDR_ALIGNED.0 as i64),
            );
            e.try_set(HEVC_MAX_NUM_REFRAMES, v_i64(1));
            e.try_set(HEVC_QUERY_TIMEOUT, v_i64(50));
            e.try_set(HEVC_INPUT_QUEUE_SIZE, v_i64(1));
            e.init(input, cfg.width, cfg.height)?;
            Ok(e)
        }
        Codec::Av1 => {
            let e = rt.component(ctx, VIDEO_ENCODER_AV1)?;
            e.set(
                AV1_USAGE,
                v_i64(AMF_VIDEO_ENCODER_AV1_USAGE_ENUM::AMF_VIDEO_ENCODER_AV1_USAGE_ULTRA_LOW_LATENCY.0 as i64),
            )?;
            if is_10bit {
                e.try_set(
                    AV1_PROFILE,
                    v_i64(AMF_VIDEO_ENCODER_AV1_PROFILE_ENUM::AMF_VIDEO_ENCODER_AV1_PROFILE_MAIN.0 as i64),
                );
                e.try_set(
                    AV1_COLOR_BIT_DEPTH,
                    v_i64(AMF_COLOR_BIT_DEPTH_ENUM::AMF_COLOR_BIT_DEPTH_10.0 as i64),
                );
                e.try_set(
                    AV1_IN_COLOR_PRIMARIES,
                    v_i64(AMF_COLOR_PRIMARIES_ENUM::AMF_COLOR_PRIMARIES_BT2020.0 as i64),
                );
                e.try_set(
                    AV1_OUT_COLOR_PRIMARIES,
                    v_i64(AMF_COLOR_PRIMARIES_ENUM::AMF_COLOR_PRIMARIES_BT2020.0 as i64),
                );
                e.try_set(
                    AV1_IN_TRANSFER_CHAR,
                    v_i64(AMF_COLOR_TRANSFER_CHARACTERISTIC_ENUM::AMF_COLOR_TRANSFER_CHARACTERISTIC_SMPTE2084.0 as i64),
                );
                e.try_set(
                    AV1_OUT_TRANSFER_CHAR,
                    v_i64(AMF_COLOR_TRANSFER_CHARACTERISTIC_ENUM::AMF_COLOR_TRANSFER_CHARACTERISTIC_SMPTE2084.0 as i64),
                );
            }
            e.set(AV1_FRAMESIZE, v_size(cfg.width, cfg.height))?;
            e.set(AV1_FRAMERATE, v_rate(cfg.fps, 1))?;
            e.try_set(
                AV1_ALIGNMENT_MODE,
                v_i64(AMF_VIDEO_ENCODER_AV1_ALIGNMENT_MODE_ENUM::AMF_VIDEO_ENCODER_AV1_ALIGNMENT_MODE_NO_RESTRICTIONS.0 as i64),
            );
            e.try_set(
                AV1_ENCODING_LATENCY_MODE,
                v_i64(AMF_VIDEO_ENCODER_AV1_ENCODING_LATENCY_MODE_ENUM::AMF_VIDEO_ENCODER_AV1_ENCODING_LATENCY_MODE_LOWEST_LATENCY.0 as i64),
            );
            e.try_set(
                AV1_QUALITY_PRESET,
                v_i64(AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET_ENUM::AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET_SPEED.0 as i64),
            );
            e.try_set(
                AV1_RATE_CONTROL_METHOD,
                v_i64(AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD_ENUM::AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD_CBR.0 as i64),
            );
            e.try_set(AV1_TARGET_BITRATE, v_i64(cfg.bitrate as i64));
            e.try_set(AV1_PEAK_BITRATE, v_i64(peak));
            e.try_set(AV1_VBV_BUFFER_SIZE, v_i64(vbv));
            e.try_set(AV1_ENFORCE_HRD, v_bool(false));
            e.try_set(AV1_FILLER_DATA, v_bool(false));
            e.try_set(AV1_GOP_SIZE, v_i64(0));
            e.try_set(
                AV1_HEADER_INSERTION_MODE,
                v_i64(AMF_VIDEO_ENCODER_AV1_HEADER_INSERTION_MODE_ENUM::AMF_VIDEO_ENCODER_AV1_HEADER_INSERTION_MODE_KEY_FRAME_ALIGNED.0 as i64),
            );
            e.try_set(AV1_MAX_NUM_REFRAMES, v_i64(1));
            e.try_set(AV1_QUERY_TIMEOUT, v_i64(50));
            e.try_set(AV1_INPUT_QUEUE_SIZE, v_i64(1));
            e.init(input, cfg.width, cfg.height)?;
            Ok(e)
        }
    }
}

pub fn create_converter_fmt(
    rt: &Runtime,
    ctx: &Ctx,
    w: u32,
    h: u32,
    in_fmt: AMF_SURFACE_FORMAT,
    out_p010: bool,
) -> Result<Component> {
    use reach_amf_sys::props::*;
    let c = rt.component(ctx, VIDEO_CONVERTER)?;
    let out_fmt = if out_p010 {
        AMF_SURFACE_FORMAT::AMF_SURFACE_P010
    } else {
        AMF_SURFACE_FORMAT::AMF_SURFACE_NV12
    };
    c.set(CONVERTER_OUTPUT_FORMAT, v_i64(out_fmt.0 as i64))?;
    c.set(CONVERTER_MEMORY_TYPE, v_i64(AMF_MEMORY_TYPE::AMF_MEMORY_DX11.0 as i64))?;
    c.set(CONVERTER_OUTPUT_SIZE, v_size(w, h))?;
    if out_p010 {
        c.try_set(
            CONVERTER_COLOR_PROFILE,
            v_i64(AMF_VIDEO_CONVERTER_COLOR_PROFILE_ENUM::AMF_VIDEO_CONVERTER_COLOR_PROFILE_2020.0 as i64),
        );
        c.try_set(
            CONVERTER_OUTPUT_COLOR_PRIMARIES,
            v_i64(AMF_COLOR_PRIMARIES_ENUM::AMF_COLOR_PRIMARIES_BT2020.0 as i64),
        );
        c.try_set(
            CONVERTER_OUTPUT_TRANSFER_CHAR,
            v_i64(AMF_COLOR_TRANSFER_CHARACTERISTIC_ENUM::AMF_COLOR_TRANSFER_CHARACTERISTIC_SMPTE2084.0 as i64),
        );
    } else {
        c.try_set(
            CONVERTER_COLOR_PROFILE,
            v_i64(AMF_VIDEO_CONVERTER_COLOR_PROFILE_ENUM::AMF_VIDEO_CONVERTER_COLOR_PROFILE_709.0 as i64),
        );
    }
    c.init(in_fmt, w, h)?;
    Ok(c)
}

pub fn create_converter(rt: &Runtime, ctx: &Ctx, w: u32, h: u32) -> Result<Component> {
    create_converter_fmt(rt, ctx, w, h, AMF_SURFACE_FORMAT::AMF_SURFACE_BGRA, false)
}

/// Complete encoding pipeline bound to one D3D11 device + resolution.
/// Drop order matters: encoder and converter must terminate before `ctx`.
pub struct AmfEncoder {
    enc: Component,
    conv: Option<Component>,
    ctx: Ctx,
    codec: Codec,
    pub fps: u32,
    pub bgra_direct: bool,
    pub is_10bit: bool,
    pub capture_format: DXGI_FORMAT,
    pts: i64,
}

impl AmfEncoder {
    pub fn new(rt: &Runtime, device: &ID3D11Device, cfg: &EncoderConfig, prefer_bgra_direct: bool) -> Result<Self> {
        Self::new_with_input_format(rt, device, cfg, prefer_bgra_direct, DXGI_FORMAT_B8G8R8A8_UNORM)
    }

    pub fn new_with_input_format(
        rt: &Runtime,
        device: &ID3D11Device,
        cfg: &EncoderConfig,
        prefer_bgra_direct: bool,
        capture_format: DXGI_FORMAT,
    ) -> Result<Self> {
        let ctx = rt.context_dx11(device)?;
        let in_surf_fmt = dxgi_to_amf_surface_format(capture_format);

        // Try 10-bit P010 HDR10 first when requested on HEVC/AV1.
        if cfg.hdr_p010 && cfg.codec != Codec::H264 {
            if let Ok(conv) = create_converter_fmt(rt, &ctx, cfg.width, cfg.height, in_surf_fmt, true) {
                if let Ok(enc) = create_encoder_with_fmt(rt, &ctx, cfg, AMF_SURFACE_FORMAT::AMF_SURFACE_P010, true) {
                    tracing::info!(
                        "AMF 10-bit P010 HDR10 encoder active ({:?} {}x{}@{}Hz, in={in_surf_fmt:?})",
                        cfg.codec, cfg.width, cfg.height, cfg.fps
                    );
                    return Ok(Self {
                        enc,
                        conv: Some(conv),
                        ctx,
                        codec: cfg.codec,
                        fps: cfg.fps,
                        bgra_direct: false,
                        is_10bit: true,
                        capture_format,
                        pts: 0,
                    });
                }
            }
            tracing::warn!(
                "AMF 10-bit P010 init unavailable for {:?} {}x{}, falling back to 8-bit SDR",
                cfg.codec, cfg.width, cfg.height
            );
        }

        if prefer_bgra_direct && in_surf_fmt == AMF_SURFACE_FORMAT::AMF_SURFACE_BGRA {
            if let Ok(enc) = create_encoder_with_fmt(rt, &ctx, cfg, AMF_SURFACE_FORMAT::AMF_SURFACE_BGRA, false) {
                return Ok(Self {
                    enc,
                    conv: None,
                    ctx,
                    codec: cfg.codec,
                    fps: cfg.fps,
                    bgra_direct: true,
                    is_10bit: false,
                    capture_format,
                    pts: 0,
                });
            }
            tracing::info!("AMF BGRA-direct unavailable for {:?} {}x{}, falling back to NV12 converter", cfg.codec, cfg.width, cfg.height);
        }
        let conv = create_converter_fmt(rt, &ctx, cfg.width, cfg.height, in_surf_fmt, false)?;
        let enc = create_encoder_with_fmt(rt, &ctx, cfg, AMF_SURFACE_FORMAT::AMF_SURFACE_NV12, false)?;
        Ok(Self {
            enc,
            conv: Some(conv),
            ctx,
            codec: cfg.codec,
            fps: cfg.fps,
            bgra_direct: false,
            is_10bit: false,
            capture_format,
            pts: 0,
        })
    }

    pub fn set_bitrate(&mut self, bitrate: u64) {
        use reach_amf_sys::props::*;
        let peak = bitrate.saturating_mul(12) / 10;
        let vbv = vbv_bytes_for(bitrate, self.fps) as u64;
        match self.codec {
            Codec::H264 => {
                self.enc.try_set(AVC_TARGET_BITRATE, v_i64(bitrate as i64));
                self.enc.try_set(AVC_PEAK_BITRATE, v_i64(peak as i64));
                self.enc.try_set(AVC_VBV_BUFFER_SIZE, v_i64(vbv as i64));
            }
            Codec::Hevc => {
                self.enc.try_set(HEVC_TARGET_BITRATE, v_i64(bitrate as i64));
                self.enc.try_set(HEVC_PEAK_BITRATE, v_i64(peak as i64));
                self.enc.try_set(HEVC_VBV_BUFFER_SIZE, v_i64(vbv as i64));
            }
            Codec::Av1 => {
                self.enc.try_set(AV1_TARGET_BITRATE, v_i64(bitrate as i64));
                self.enc.try_set(AV1_PEAK_BITRATE, v_i64(peak as i64));
                self.enc.try_set(AV1_VBV_BUFFER_SIZE, v_i64(vbv as i64));
            }
        }
    }

    pub fn encode_texture(
        &mut self,
        tex: &ID3D11Texture2D,
        force_keyframe: bool,
        out_bits: &mut Vec<u8>,
    ) -> Result<bool> {
        use reach_amf_sys::props::*;
        let surface = self.ctx.wrap_texture(tex)?;
        surface.set_pts(self.pts);
        if self.pts == 0 || force_keyframe {
            match self.codec {
                Codec::H264 => {
                    let _ = surface.set(
                        AVC_FORCE_PICTURE_TYPE,
                        v_i64(AMF_VIDEO_ENCODER_PICTURE_TYPE_ENUM::AMF_VIDEO_ENCODER_PICTURE_TYPE_IDR.0 as i64),
                    );
                    let _ = surface.set(AVC_INSERT_SPS, v_bool(true));
                    let _ = surface.set(AVC_INSERT_PPS, v_bool(true));
                }
                Codec::Hevc => {
                    let _ = surface.set(
                        HEVC_FORCE_PICTURE_TYPE,
                        v_i64(AMF_VIDEO_ENCODER_HEVC_PICTURE_TYPE_ENUM::AMF_VIDEO_ENCODER_HEVC_PICTURE_TYPE_IDR.0 as i64),
                    );
                    let _ = surface.set(HEVC_INSERT_HEADER, v_bool(true));
                }
                Codec::Av1 => {
                    let _ = surface.set(
                        AV1_FORCE_FRAME_TYPE,
                        v_i64(AMF_VIDEO_ENCODER_AV1_FORCE_FRAME_TYPE_ENUM::AMF_VIDEO_ENCODER_AV1_FORCE_FRAME_TYPE_KEY.0 as i64),
                    );
                    let _ = surface.set(AV1_FORCE_INSERT_SEQUENCE_HEADER, v_bool(true));
                }
            }
        }
        self.pts += 1;

        let enc_in = match &self.conv {
            Some(c) => {
                let r = c.submit(&surface);
                anyhow::ensure!(r == AMF_RESULT::AMF_OK, "converter submit: {}", r.0);
                let mut d = None;
                for i in 0..200 {
                    d = c.query()?;
                    if d.is_some() {
                        break;
                    }
                    if i < 10 {
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(Duration::from_micros(500));
                    }
                }
                d.context("converter produced no output")?.into_surface()?
            }
            None => surface,
        };

        let mut submitted = false;
        for _ in 0..40 {
            let r = self.enc.submit(&enc_in);
            if r == AMF_RESULT::AMF_OK {
                submitted = true;
                break;
            }
            anyhow::ensure!(r == AMF_RESULT::AMF_INPUT_FULL, "encoder submit: {}", r.0);
            if self.enc.query()?.is_none() {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        anyhow::ensure!(submitted, "AMF encoder input queue wedged (AMF_INPUT_FULL)");
        let mut got = None;
        for i in 0..60 {
            got = self.enc.query()?;
            if got.is_some() {
                break;
            }
            if i >= 10 {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let data = got.context("encoder produced no output within timeout")?;
        out_bits.clear();
        data.copy_bitstream(out_bits)?;
        Ok(is_keyframe(self.codec, &data))
    }
}

pub fn is_keyframe(codec: Codec, d: &Data) -> bool {
    use reach_amf_sys::props::*;
    match codec {
        Codec::H264 => d.get_i64(AVC_OUTPUT_DATA_TYPE)
            == Some(AMF_VIDEO_ENCODER_OUTPUT_DATA_TYPE_ENUM::AMF_VIDEO_ENCODER_OUTPUT_DATA_TYPE_IDR.0 as i64),
        Codec::Hevc => d.get_i64(HEVC_OUTPUT_DATA_TYPE)
            == Some(AMF_VIDEO_ENCODER_HEVC_OUTPUT_DATA_TYPE_ENUM::AMF_VIDEO_ENCODER_HEVC_OUTPUT_DATA_TYPE_IDR.0 as i64),
        Codec::Av1 => d.get_i64(AV1_OUTPUT_FRAME_TYPE)
            == Some(AMF_VIDEO_ENCODER_AV1_OUTPUT_FRAME_TYPE_ENUM::AMF_VIDEO_ENCODER_AV1_OUTPUT_FRAME_TYPE_KEY.0 as i64),
    }
}

pub fn probe_10bit_p010(rt: &Runtime, device: &ID3D11Device) -> (bool, bool) {
    let check = |codec: Codec| -> bool {
        AmfEncoder::new(
            rt,
            device,
            &EncoderConfig {
                codec,
                width: 1920,
                height: 1080,
                fps: 60,
                bitrate: 20_000_000,
                hdr_p010: true,
            },
            false,
        )
        .map(|e| e.is_10bit)
        .unwrap_or(false)
    };
    (check(Codec::Hevc), check(Codec::Av1))
}
