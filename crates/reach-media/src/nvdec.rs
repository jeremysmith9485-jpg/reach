//! Runtime-loaded NVIDIA NVDEC hardware video decoder (`libcuda` + `libnvcuvid`).
//!
//! Nothing CUDA- or NVIDIA-specific is linked at build time: libraries are opened via `dlopen`
//! / `LoadLibrary` at runtime so the binary runs on any machine and gracefully reports unsupported
//! if NVIDIA drivers are absent.

use std::collections::VecDeque;
use std::ffi::{c_int, c_void, CStr};
use std::ptr::null_mut;

use anyhow::{bail, Context, Result};
use libloading::Library;
use reach_nvdec_sys::*;
use reach_proto::control::Codec;

use crate::{nv12_to_bgra, BgraFrame, VideoDecoder};

const CUDA_SUCCESS: cudaError_enum = cudaError_enum::CUDA_SUCCESS;
const CU_MEMORYTYPE_HOST: CUmemorytype_enum = CUmemorytype_enum::CU_MEMORYTYPE_HOST;
const CU_MEMORYTYPE_DEVICE: CUmemorytype_enum = CUmemorytype_enum::CU_MEMORYTYPE_DEVICE;
const CUVID_PKT_TIMESTAMP: CUvideopacketflags = CUvideopacketflags::CUVID_PKT_TIMESTAMP;
const CUVID_PKT_ENDOFPICTURE: CUvideopacketflags = CUvideopacketflags::CUVID_PKT_ENDOFPICTURE;
const CHROMA_420: cudaVideoChromaFormat = cudaVideoChromaFormat_enum::cudaVideoChromaFormat_420;
const PREFER_CUVID: cudaVideoCreateFlags = cudaVideoCreateFlags_enum::cudaVideoCreate_PreferCUVID;
const FMT_NV12: cudaVideoSurfaceFormat = cudaVideoSurfaceFormat_enum::cudaVideoSurfaceFormat_NV12;
const DEINT_WEAVE: cudaVideoDeinterlaceMode = cudaVideoDeinterlaceMode_enum::cudaVideoDeinterlaceMode_Weave;

#[cfg(target_os = "linux")]
const CUDA_LIB: &str = "libcuda.so.1";
#[cfg(target_os = "linux")]
const CUVID_LIB: &str = "libnvcuvid.so.1";

#[cfg(windows)]
const CUDA_LIB: &str = "nvcuda.dll";
#[cfg(windows)]
const CUVID_LIB: &str = "nvcuvid.dll";

struct Api {
    _cuda: Library,
    _cuvid: Library,
    cu_init: unsafe extern "C" fn(u32) -> CUresult,
    cu_device_get: unsafe extern "C" fn(*mut CUdevice, c_int) -> CUresult,
    cu_device_get_name: unsafe extern "C" fn(*mut std::os::raw::c_char, c_int, CUdevice) -> CUresult,
    cu_ctx_create: unsafe extern "C" fn(*mut CUcontext, u32, CUdevice) -> CUresult,
    cu_ctx_destroy: unsafe extern "C" fn(CUcontext) -> CUresult,
    cu_ctx_push_current: unsafe extern "C" fn(CUcontext) -> CUresult,
    cu_ctx_pop_current: unsafe extern "C" fn(*mut CUcontext) -> CUresult,
    cu_memcpy_2d: unsafe extern "C" fn(*const CUDA_MEMCPY2D) -> CUresult,
    cuvid_get_decoder_caps: unsafe extern "C" fn(*mut CUVIDDECODECAPS) -> CUresult,
    cuvid_create_decoder: unsafe extern "C" fn(*mut CUvideodecoder, *mut CUVIDDECODECREATEINFO) -> CUresult,
    cuvid_destroy_decoder: unsafe extern "C" fn(CUvideodecoder) -> CUresult,
    cuvid_decode_picture: unsafe extern "C" fn(CUvideodecoder, *mut CUVIDPICPARAMS) -> CUresult,
    cuvid_map_video_frame64:
        unsafe extern "C" fn(CUvideodecoder, c_int, *mut u64, *mut u32, *mut CUVIDPROCPARAMS) -> CUresult,
    cuvid_unmap_video_frame64: unsafe extern "C" fn(CUvideodecoder, u64) -> CUresult,
    cuvid_create_video_parser:
        unsafe extern "C" fn(*mut CUvideoparser, *mut CUVIDPARSERPARAMS) -> CUresult,
    cuvid_parse_video_data: unsafe extern "C" fn(CUvideoparser, *mut CUVIDSOURCEDATAPACKET) -> CUresult,
    cuvid_destroy_video_parser: unsafe extern "C" fn(CUvideoparser) -> CUresult,
}

impl Api {
    fn load() -> Result<Self> {
        unsafe {
            let cuda = Library::new(CUDA_LIB).with_context(|| format!("load {CUDA_LIB}"))?;
            let cuvid = Library::new(CUVID_LIB).with_context(|| format!("load {CUVID_LIB}"))?;

            macro_rules! sym {
                ($lib:expr, $name:literal) => {
                    *$lib
                        .get($name)
                        .with_context(|| format!("missing symbol {}", std::str::from_utf8($name).unwrap_or("?")))?
                };
            }

            Ok(Self {
                cu_init: sym!(cuda, b"cuInit\0"),
                cu_device_get: sym!(cuda, b"cuDeviceGet\0"),
                cu_device_get_name: sym!(cuda, b"cuDeviceGetName\0"),
                cu_ctx_create: sym!(cuda, b"cuCtxCreate_v2\0"),
                cu_ctx_destroy: sym!(cuda, b"cuCtxDestroy_v2\0"),
                cu_ctx_push_current: sym!(cuda, b"cuCtxPushCurrent_v2\0"),
                cu_ctx_pop_current: sym!(cuda, b"cuCtxPopCurrent_v2\0"),
                cu_memcpy_2d: sym!(cuda, b"cuMemcpy2D_v2\0"),
                cuvid_get_decoder_caps: sym!(cuvid, b"cuvidGetDecoderCaps\0"),
                cuvid_create_decoder: sym!(cuvid, b"cuvidCreateDecoder\0"),
                cuvid_destroy_decoder: sym!(cuvid, b"cuvidDestroyDecoder\0"),
                cuvid_decode_picture: sym!(cuvid, b"cuvidDecodePicture\0"),
                cuvid_map_video_frame64: sym!(cuvid, b"cuvidMapVideoFrame64\0"),
                cuvid_unmap_video_frame64: sym!(cuvid, b"cuvidUnmapVideoFrame64\0"),
                cuvid_create_video_parser: sym!(cuvid, b"cuvidCreateVideoParser\0"),
                cuvid_parse_video_data: sym!(cuvid, b"cuvidParseVideoData\0"),
                cuvid_destroy_video_parser: sym!(cuvid, b"cuvidDestroyVideoParser\0"),
                _cuda: cuda,
                _cuvid: cuvid,
            })
        }
    }
}

fn cu_ok(r: CUresult, what: &str) -> Result<()> {
    if r == CUDA_SUCCESS {
        Ok(())
    } else {
        bail!("{what} failed: CUresult {}", r.0)
    }
}

fn to_cuda_codec(c: Codec) -> cudaVideoCodec {
    match c {
        Codec::H264 => cudaVideoCodec_enum::cudaVideoCodec_H264,
        Codec::Hevc => cudaVideoCodec_enum::cudaVideoCodec_HEVC,
        Codec::Av1 => cudaVideoCodec_enum::cudaVideoCodec_AV1,
    }
}

#[derive(Debug, Clone)]
pub struct NvdecCodecCaps {
    pub codec: Codec,
    pub supported: bool,
    pub max_width: u32,
    pub max_height: u32,
    pub num_nvdecs: u8,
}

#[derive(Debug, Clone)]
pub struct NvdecProbeReport {
    pub available: bool,
    pub gpu_name: Option<String>,
    pub codecs: Vec<NvdecCodecCaps>,
    pub error: Option<String>,
}

impl NvdecProbeReport {
    pub fn supports(&self, codec: Codec) -> bool {
        self.available && self.codecs.iter().any(|c| c.codec == codec && c.supported)
    }

    pub fn summary(&self) -> String {
        if !self.available {
            return format!(
                "NVDEC unavailable: {}",
                self.error.as_deref().unwrap_or("unknown error")
            );
        }
        let mut lines = vec![format!(
            "NVDEC GPU: {}",
            self.gpu_name.as_deref().unwrap_or("unknown")
        )];
        for c in &self.codecs {
            if c.supported {
                lines.push(format!(
                    "  {:?}: supported (max {}x{}, {} engine(s))",
                    c.codec, c.max_width, c.max_height, c.num_nvdecs
                ));
            } else {
                lines.push(format!("  {:?}: NOT supported", c.codec));
            }
        }
        lines.join("\n")
    }
}

/// Non-destructively probe CUDA + NVDEC availability and codec caps.
pub fn probe() -> NvdecProbeReport {
    let api = match Api::load() {
        Ok(a) => a,
        Err(e) => {
            return NvdecProbeReport {
                available: false,
                gpu_name: None,
                codecs: Vec::new(),
                error: Some(format!("{e:#}")),
            };
        }
    };
    unsafe {
        if let Err(e) = cu_ok((api.cu_init)(0), "cuInit") {
            return NvdecProbeReport {
                available: false,
                gpu_name: None,
                codecs: Vec::new(),
                error: Some(format!("{e:#}")),
            };
        }
        let mut dev: CUdevice = 0;
        if let Err(e) = cu_ok((api.cu_device_get)(&mut dev, 0), "cuDeviceGet(0)") {
            return NvdecProbeReport {
                available: false,
                gpu_name: None,
                codecs: Vec::new(),
                error: Some(format!("{e:#}")),
            };
        }
        let mut name_buf = [0 as std::os::raw::c_char; 128];
        let gpu_name = if (api.cu_device_get_name)(name_buf.as_mut_ptr(), 128, dev) == CUDA_SUCCESS {
            Some(CStr::from_ptr(name_buf.as_ptr()).to_string_lossy().trim().to_string())
        } else {
            None
        };
        let mut ctx: CUcontext = null_mut();
        if let Err(e) = cu_ok((api.cu_ctx_create)(&mut ctx, 0, dev), "cuCtxCreate") {
            return NvdecProbeReport {
                available: false,
                gpu_name,
                codecs: Vec::new(),
                error: Some(format!("{e:#}")),
            };
        }
        let mut codecs = Vec::new();
        for codec in [Codec::Av1, Codec::Hevc, Codec::H264] {
            let mut caps: CUVIDDECODECAPS = std::mem::zeroed();
            caps.eCodecType = to_cuda_codec(codec);
            caps.eChromaFormat = CHROMA_420;
            caps.nBitDepthMinus8 = 0;
            let ok = (api.cuvid_get_decoder_caps)(&mut caps) == CUDA_SUCCESS && caps.bIsSupported != 0;
            codecs.push(NvdecCodecCaps {
                codec,
                supported: ok,
                max_width: caps.nMaxWidth,
                max_height: caps.nMaxHeight,
                num_nvdecs: caps.nNumNVDECs,
            });
        }
        let _ = (api.cu_ctx_destroy)(ctx);
        NvdecProbeReport { available: true, gpu_name, codecs, error: None }
    }
}

struct NvState {
    api: Api,
    ctx: CUcontext,
    decoder: CUvideodecoder,
    coded_w: u32,
    coded_h: u32,
    visible_w: u32,
    visible_h: u32,
    y_buf: Vec<u8>,
    uv_buf: Vec<u8>,
    frames: VecDeque<BgraFrame>,
    last_error: Option<String>,
}

struct CtxGuard<'a> {
    api: &'a Api,
}

impl<'a> CtxGuard<'a> {
    unsafe fn push(api: &'a Api, ctx: CUcontext) -> Result<Self> {
        cu_ok(unsafe { (api.cu_ctx_push_current)(ctx) }, "cuCtxPushCurrent")?;
        Ok(Self { api })
    }
}

impl Drop for CtxGuard<'_> {
    fn drop(&mut self) {
        let mut popped: CUcontext = null_mut();
        unsafe {
            let _ = (self.api.cu_ctx_pop_current)(&mut popped);
        }
    }
}

pub struct NvdecDecoder {
    codec: Codec,
    parser: CUvideoparser,
    state: Box<NvState>,
}

// CUVID handles are used exclusively on the thread owning `&mut NvdecDecoder` and context is pushed per call.
unsafe impl Send for NvdecDecoder {}

impl NvdecDecoder {
    pub fn new(codec: Codec) -> Result<Self> {
        let api = Api::load()?;
        unsafe {
            cu_ok((api.cu_init)(0), "cuInit")?;
            let mut dev: CUdevice = 0;
            cu_ok((api.cu_device_get)(&mut dev, 0), "cuDeviceGet(0)")?;
            let mut ctx: CUcontext = null_mut();
            cu_ok((api.cu_ctx_create)(&mut ctx, 0, dev), "cuCtxCreate")?;

            // Verify codec is supported before setting up parser.
            {
                let _g = CtxGuard::push(&api, ctx)?;
                let mut caps: CUVIDDECODECAPS = std::mem::zeroed();
                caps.eCodecType = to_cuda_codec(codec);
                caps.eChromaFormat = CHROMA_420;
                cu_ok((api.cuvid_get_decoder_caps)(&mut caps), "cuvidGetDecoderCaps")?;
                if caps.bIsSupported == 0 {
                    let _ = (api.cu_ctx_destroy)(ctx);
                    bail!("NVIDIA GPU does not support {codec:?} hardware decoding");
                }
            }

            let mut state = Box::new(NvState {
                api,
                ctx,
                decoder: null_mut(),
                coded_w: 0,
                coded_h: 0,
                visible_w: 0,
                visible_h: 0,
                y_buf: Vec::new(),
                uv_buf: Vec::new(),
                frames: VecDeque::new(),
                last_error: None,
            });

            let mut params: CUVIDPARSERPARAMS = std::mem::zeroed();
            params.CodecType = to_cuda_codec(codec);
            params.ulMaxNumDecodeSurfaces = 8;
            params.ulMaxDisplayDelay = 0; // zero frame-reordering latency
            params.pUserData = (&mut *state as *mut NvState).cast();
            params.pfnSequenceCallback = Some(seq_callback);
            params.pfnDecodePicture = Some(decode_callback);
            params.pfnDisplayPicture = Some(display_callback);

            let mut parser: CUvideoparser = null_mut();
            let res = {
                let _g = CtxGuard::push(&state.api, state.ctx)?;
                (state.api.cuvid_create_video_parser)(&mut parser, &mut params)
            };
            if res != CUDA_SUCCESS || parser.is_null() {
                let _ = (state.api.cu_ctx_destroy)(state.ctx);
                bail!("cuvidCreateVideoParser failed: CUresult {}", res.0);
            }

            Ok(Self { codec, parser, state })
        }
    }
}

impl Drop for NvdecDecoder {
    fn drop(&mut self) {
        unsafe {
            let _g = CtxGuard::push(&self.state.api, self.state.ctx);
            if !self.parser.is_null() {
                let _ = (self.state.api.cuvid_destroy_video_parser)(self.parser);
            }
            if !self.state.decoder.is_null() {
                let _ = (self.state.api.cuvid_destroy_decoder)(self.state.decoder);
            }
        }
        unsafe {
            let _ = (self.state.api.cu_ctx_destroy)(self.state.ctx);
        }
    }
}

impl VideoDecoder for NvdecDecoder {
    fn name(&self) -> &'static str {
        "NVDEC (GPU)"
    }

    fn codec(&self) -> Codec {
        self.codec
    }

    fn decode(&mut self, packet: &[u8], pts_us: u64) -> Result<Option<BgraFrame>> {
        self.state.last_error = None;
        unsafe {
            let _g = CtxGuard::push(&self.state.api, self.state.ctx)?;
            let mut pkt: CUVIDSOURCEDATAPACKET = std::mem::zeroed();
            pkt.flags = (CUVID_PKT_ENDOFPICTURE.0 | CUVID_PKT_TIMESTAMP.0) as _;
            pkt.payload_size = packet.len() as _;
            pkt.payload = packet.as_ptr();
            pkt.timestamp = pts_us as _;
            cu_ok(
                (self.state.api.cuvid_parse_video_data)(self.parser, &mut pkt),
                "cuvidParseVideoData",
            )?;
        }
        if let Some(err) = self.state.last_error.take() {
            bail!("{err}");
        }
        // Return the newest decoded frame if any (drop stale queued ones if multiple arrived).
        let mut latest = None;
        while let Some(f) = self.state.frames.pop_front() {
            latest = Some(f);
        }
        Ok(latest)
    }
}

unsafe extern "C" fn seq_callback(user: *mut c_void, fmt: *mut CUVIDEOFORMAT) -> c_int {
    let state = unsafe { &mut *(user as *mut NvState) };
    let fmt = unsafe { &*fmt };
    let vis_w = (fmt.display_area.right - fmt.display_area.left).max(2) as u32;
    let vis_h = (fmt.display_area.bottom - fmt.display_area.top).max(2) as u32;
    let num_surfs = (fmt.min_num_decode_surfaces as u32).max(8);

    // If dimensions and decoder exist unchanged, keep the existing decoder.
    if !state.decoder.is_null()
        && state.coded_w == fmt.coded_width
        && state.coded_h == fmt.coded_height
        && state.visible_w == vis_w
        && state.visible_h == vis_h
    {
        return num_surfs as c_int;
    }

    unsafe {
        let Ok(_g) = CtxGuard::push(&state.api, state.ctx) else {
            state.last_error = Some("seq_callback: cuCtxPushCurrent failed".into());
            return 0;
        };
        if !state.decoder.is_null() {
            let _ = (state.api.cuvid_destroy_decoder)(state.decoder);
            state.decoder = null_mut();
        }
        let mut info: CUVIDDECODECREATEINFO = std::mem::zeroed();
        info.ulWidth = fmt.coded_width as _;
        info.ulHeight = fmt.coded_height as _;
        info.ulNumDecodeSurfaces = num_surfs as _;
        info.CodecType = fmt.codec;
        info.ChromaFormat = fmt.chroma_format;
        info.ulCreationFlags = PREFER_CUVID.0 as _;
        info.bitDepthMinus8 = fmt.bit_depth_luma_minus8 as _;
        info.OutputFormat = FMT_NV12;
        info.DeinterlaceMode = DEINT_WEAVE;
        // Keep target == coded dimensions so non-macroblock-aligned resolutions work cleanly;
        // we crop to (visible_w, visible_h) when copying from CUDA memory.
        info.ulTargetWidth = fmt.coded_width as _;
        info.ulTargetHeight = fmt.coded_height as _;
        info.ulNumOutputSurfaces = 2;

        let mut dec: CUvideodecoder = null_mut();
        let r = (state.api.cuvid_create_decoder)(&mut dec, &mut info);
        if r != CUDA_SUCCESS || dec.is_null() {
            state.last_error = Some(format!(
                "cuvidCreateDecoder({}x{}, vis {}x{}) failed: CUresult {}",
                fmt.coded_width, fmt.coded_height, vis_w, vis_h, r.0
            ));
            return 0;
        }
        state.decoder = dec;
        state.coded_w = fmt.coded_width;
        state.coded_h = fmt.coded_height;
        state.visible_w = vis_w;
        state.visible_h = vis_h;
        tracing::info!(
            "NVDEC configured: coded {}x{}, visible {}x{}, surfs={}",
            state.coded_w, state.coded_h, state.visible_w, state.visible_h, num_surfs
        );
    }
    // CUVID requires returning the number of decode surfaces (>0) on success; 0 means error!
    num_surfs as c_int
}

unsafe extern "C" fn decode_callback(user: *mut c_void, pic: *mut CUVIDPICPARAMS) -> c_int {
    let state = unsafe { &mut *(user as *mut NvState) };
    if state.decoder.is_null() {
        return 0;
    }
    unsafe {
        let Ok(_g) = CtxGuard::push(&state.api, state.ctx) else {
            return 0;
        };
        let r = (state.api.cuvid_decode_picture)(state.decoder, pic);
        if r != CUDA_SUCCESS {
            state.last_error = Some(format!("cuvidDecodePicture failed: CUresult {}", r.0));
            return 0;
        }
    }
    1
}

unsafe extern "C" fn display_callback(user: *mut c_void, disp: *mut CUVIDPARSERDISPINFO) -> c_int {
    let state = unsafe { &mut *(user as *mut NvState) };
    let disp = unsafe { &*disp };
    if state.decoder.is_null() {
        return 0;
    }
    unsafe {
        let Ok(_g) = CtxGuard::push(&state.api, state.ctx) else {
            return 0;
        };
        let mut proc_params: CUVIDPROCPARAMS = std::mem::zeroed();
        proc_params.progressive_frame = disp.progressive_frame;
        proc_params.second_field = 0;
        proc_params.top_field_first = disp.top_field_first;
        proc_params.unpaired_field = 0;

        let mut dev_ptr: u64 = 0;
        let mut pitch: u32 = 0;
        let r = (state.api.cuvid_map_video_frame64)(
            state.decoder,
            disp.picture_index,
            &mut dev_ptr,
            &mut pitch,
            &mut proc_params,
        );
        if r != CUDA_SUCCESS {
            state.last_error = Some(format!("cuvidMapVideoFrame64 failed: CUresult {}", r.0));
            return 0;
        }

        let w = state.visible_w as usize;
        let h = state.visible_h as usize;
        let uv_h = h / 2;
        state.y_buf.resize(w * h, 0);
        state.uv_buf.resize(w * uv_h, 0);

        let mut cp_y: CUDA_MEMCPY2D = std::mem::zeroed();
        cp_y.srcMemoryType = CU_MEMORYTYPE_DEVICE;
        cp_y.srcDevice = dev_ptr;
        cp_y.srcPitch = pitch as usize;
        cp_y.dstMemoryType = CU_MEMORYTYPE_HOST;
        cp_y.dstHost = state.y_buf.as_mut_ptr().cast();
        cp_y.dstPitch = w;
        cp_y.WidthInBytes = w;
        cp_y.Height = h;

        let mut cp_uv: CUDA_MEMCPY2D = std::mem::zeroed();
        cp_uv.srcMemoryType = CU_MEMORYTYPE_DEVICE;
        cp_uv.srcDevice = dev_ptr + (pitch as u64 * state.coded_h as u64);
        cp_uv.srcPitch = pitch as usize;
        cp_uv.dstMemoryType = CU_MEMORYTYPE_HOST;
        cp_uv.dstHost = state.uv_buf.as_mut_ptr().cast();
        cp_uv.dstPitch = w;
        cp_uv.WidthInBytes = w;
        cp_uv.Height = uv_h;

        let r1 = (state.api.cu_memcpy_2d)(&cp_y);
        let r2 = (state.api.cu_memcpy_2d)(&cp_uv);
        let _ = (state.api.cuvid_unmap_video_frame64)(state.decoder, dev_ptr);

        if r1 != CUDA_SUCCESS || r2 != CUDA_SUCCESS {
            state.last_error = Some(format!("cuMemcpy2D_v2 failed: {}/{}", r1.0, r2.0));
            return 0;
        }

        match nv12_to_bgra(
            &state.y_buf,
            state.visible_w,
            &state.uv_buf,
            state.visible_w,
            state.visible_w,
            state.visible_h,
        ) {
            Ok(frame) => state.frames.push_back(frame),
            Err(e) => {
                state.last_error = Some(format!("{e:#}"));
                return 0;
            }
        }
    }
    1
}
