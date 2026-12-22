//! Runtime-loaded NVIDIA NVDEC hardware video decoder (`libcuda` + `libnvcuvid`).
//!
//! Nothing CUDA- or NVIDIA-specific is linked at build time: libraries are opened via `dlopen`
//! / `LoadLibrary` at runtime so the binary runs on any machine and gracefully reports unsupported
//! if NVIDIA drivers are absent.

use std::collections::VecDeque;
use std::ffi::{c_int, c_void, CStr};
use std::ptr::null_mut;
use std::sync::OnceLock;

use anyhow::{bail, Context, Result};
use libloading::Library;
use reach_nvdec_sys::*;
use reach_proto::control::Codec;

use crate::{nv12_to_bgra, p010_to_bgra, BgraFrame, DecodedFrame, Nv12Frame, P010Frame, VideoDecoder};
#[cfg(target_os = "linux")]
use crate::{ExternalNv12SlotDesc, GpuNv12Slot};

const CUDA_SUCCESS: cudaError_enum = cudaError_enum::CUDA_SUCCESS;
const CU_MEMORYTYPE_HOST: CUmemorytype_enum = CUmemorytype_enum::CU_MEMORYTYPE_HOST;
const CU_MEMORYTYPE_DEVICE: CUmemorytype_enum = CUmemorytype_enum::CU_MEMORYTYPE_DEVICE;
const CUVID_PKT_TIMESTAMP: CUvideopacketflags = CUvideopacketflags::CUVID_PKT_TIMESTAMP;
const CUVID_PKT_ENDOFPICTURE: CUvideopacketflags = CUvideopacketflags::CUVID_PKT_ENDOFPICTURE;
const CHROMA_420: cudaVideoChromaFormat = cudaVideoChromaFormat_enum::cudaVideoChromaFormat_420;
const PREFER_CUVID: cudaVideoCreateFlags = cudaVideoCreateFlags_enum::cudaVideoCreate_PreferCUVID;
const FMT_NV12: cudaVideoSurfaceFormat = cudaVideoSurfaceFormat_enum::cudaVideoSurfaceFormat_NV12;
const FMT_P016: cudaVideoSurfaceFormat = cudaVideoSurfaceFormat_enum::cudaVideoSurfaceFormat_P016;
const DEINT_WEAVE: cudaVideoDeinterlaceMode = cudaVideoDeinterlaceMode_enum::cudaVideoDeinterlaceMode_Weave;

#[cfg(target_os = "linux")]
const CUDA_LIB: &str = "libcuda.so.1";
#[cfg(target_os = "linux")]
const CUVID_LIB: &str = "libnvcuvid.so.1";

#[cfg(windows)]
const CUDA_LIB: &str = "nvcuda.dll";
#[cfg(windows)]
const CUVID_LIB: &str = "nvcuvid.dll";

#[derive(Clone, Copy)]
struct Api {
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
    #[cfg(target_os = "linux")]
    cu_import_external_memory: Option<
        unsafe extern "C" fn(*mut CUexternalMemory, *const CUDA_EXTERNAL_MEMORY_HANDLE_DESC) -> CUresult,
    >,
    #[cfg(target_os = "linux")]
    cu_ext_mem_get_mapped_buffer: Option<
        unsafe extern "C" fn(
            *mut CUdeviceptr,
            CUexternalMemory,
            *const CUDA_EXTERNAL_MEMORY_BUFFER_DESC,
        ) -> CUresult,
    >,
    #[cfg(target_os = "linux")]
    cu_destroy_external_memory: Option<unsafe extern "C" fn(CUexternalMemory) -> CUresult>,
    #[cfg(target_os = "linux")]
    cu_ctx_synchronize: Option<unsafe extern "C" fn() -> CUresult>,
}

static API_CACHE: OnceLock<std::result::Result<Api, String>> = OnceLock::new();
static PROBE_CACHE: OnceLock<NvdecProbeReport> = OnceLock::new();

impl Api {
    fn load() -> Result<Self> {
        let cached = API_CACHE.get_or_init(|| unsafe {
            let cuda = match Library::new(CUDA_LIB).with_context(|| format!("load {CUDA_LIB}")) {
                Ok(l) => l,
                Err(e) => return Err(format!("{e:#}")),
            };
            let cuvid = match Library::new(CUVID_LIB).with_context(|| format!("load {CUVID_LIB}")) {
                Ok(l) => l,
                Err(e) => return Err(format!("{e:#}")),
            };

            macro_rules! sym {
                ($lib:expr, $name:literal) => {
                    match $lib
                        .get($name)
                        .with_context(|| format!("missing symbol {}", std::str::from_utf8($name).unwrap_or("?")))
                    {
                        Ok(s) => *s,
                        Err(e) => return Err(format!("{e:#}")),
                    }
                };
            }

            let api = Self {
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
                #[cfg(target_os = "linux")]
                cu_import_external_memory: cuda.get(b"cuImportExternalMemory\0").ok().map(|s| *s),
                #[cfg(target_os = "linux")]
                cu_ext_mem_get_mapped_buffer: cuda
                    .get(b"cuExternalMemoryGetMappedBuffer\0")
                    .ok()
                    .map(|s| *s),
                #[cfg(target_os = "linux")]
                cu_destroy_external_memory: cuda.get(b"cuDestroyExternalMemory\0").ok().map(|s| *s),
                #[cfg(target_os = "linux")]
                cu_ctx_synchronize: cuda.get(b"cuCtxSynchronize\0").ok().map(|s| *s),
            };
            // Keep NVIDIA CUDA/CUVID shared libraries loaded for process lifetime so driver
            // worker threads/TLS never race with dlclose().
            std::mem::forget(cuda);
            std::mem::forget(cuvid);
            Ok(api)
        });
        match cached {
            Ok(api) => Ok(*api),
            Err(msg) => Err(anyhow::anyhow!("{msg}")),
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
    pub supports_10bit: bool,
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
                    "  {:?}: supported (max {}x{}, {} engine(s), 10bit={})",
                    c.codec, c.max_width, c.max_height, c.num_nvdecs, c.supports_10bit
                ));
            } else {
                lines.push(format!("  {:?}: NOT supported", c.codec));
            }
        }
        lines.join("\n")
    }
}

/// Non-destructively probe CUDA + NVDEC availability and codec caps (cached per process).
pub fn probe() -> NvdecProbeReport {
    PROBE_CACHE.get_or_init(probe_uncached).clone()
}

fn probe_uncached() -> NvdecProbeReport {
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
            let mut caps10: CUVIDDECODECAPS = std::mem::zeroed();
            caps10.eCodecType = to_cuda_codec(codec);
            caps10.eChromaFormat = CHROMA_420;
            caps10.nBitDepthMinus8 = 2;
            let ok_10 = codec != Codec::H264
                && (api.cuvid_get_decoder_caps)(&mut caps10) == CUDA_SUCCESS
                && caps10.bIsSupported != 0;
            codecs.push(NvdecCodecCaps {
                codec,
                supported: ok,
                supports_10bit: ok_10,
                max_width: caps.nMaxWidth,
                max_height: caps.nMaxHeight,
                num_nvdecs: caps.nNumNVDECs,
            });
        }
        let _ = (api.cu_ctx_destroy)(ctx);
        NvdecProbeReport { available: true, gpu_name, codecs, error: None }
    }
}

#[cfg(target_os = "linux")]
struct CudaImportedSlot {
    ext_mem: CUexternalMemory,
    dev_ptr: CUdeviceptr,
    width: u32,
    height: u32,
    y_stride: u32,
    uv_offset: u64,
    uv_stride: u32,
}

#[cfg(target_os = "linux")]
struct CudaExternalRing {
    generation: u64,
    slots: Vec<CudaImportedSlot>,
    free_slot_rx: std::sync::mpsc::Receiver<usize>,
}

struct NvState {
    api: Api,
    ctx: CUcontext,
    decoder: CUvideodecoder,
    coded_w: u32,
    coded_h: u32,
    visible_w: u32,
    visible_h: u32,
    is_10bit: bool,
    y_buf: Vec<u8>,
    uv_buf: Vec<u8>,
    want_raw: bool,
    frames: VecDeque<BgraFrame>,
    raw_frames: VecDeque<DecodedFrame>,
    #[cfg(target_os = "linux")]
    ext_ring: Option<CudaExternalRing>,
    last_error: Option<String>,
}

#[cfg(target_os = "linux")]
unsafe fn destroy_external_ring(api: &Api, ring: Option<CudaExternalRing>) {
    if let Some(ring) = ring {
        if let Some(sync_fn) = api.cu_ctx_synchronize {
            let _ = unsafe { sync_fn() };
        }
        if let Some(destroy_fn) = api.cu_destroy_external_memory {
            for slot in ring.slots {
                let _ = unsafe { destroy_fn(slot.ext_mem) };
            }
        }
    }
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
                is_10bit: false,
                y_buf: Vec::new(),
                uv_buf: Vec::new(),
                want_raw: false,
                frames: VecDeque::new(),
                raw_frames: VecDeque::new(),
                #[cfg(target_os = "linux")]
                ext_ring: None,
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
            let state = &mut *self.state;
            let _g = CtxGuard::push(&state.api, state.ctx);
            #[cfg(target_os = "linux")]
            destroy_external_ring(&state.api, state.ext_ring.take());
            if !self.parser.is_null() {
                let _ = (state.api.cuvid_destroy_video_parser)(self.parser);
            }
            if !state.decoder.is_null() {
                let _ = (state.api.cuvid_destroy_decoder)(state.decoder);
            }
        }
        unsafe {
            let _ = (self.state.api.cu_ctx_destroy)(self.state.ctx);
        }
    }
}

impl NvdecDecoder {
    fn feed_packet(&mut self, packet: &[u8], pts_us: u64) -> Result<()> {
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
        Ok(())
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
        self.state.want_raw = false;
        self.feed_packet(packet, pts_us)?;
        // Return the newest decoded frame if any (drop stale queued ones if multiple arrived).
        let mut latest = None;
        while let Some(f) = self.state.frames.pop_front() {
            latest = Some(f);
        }
        Ok(latest)
    }

    fn decode_raw(&mut self, packet: &[u8], pts_us: u64) -> Result<Option<DecodedFrame>> {
        self.state.want_raw = true;
        self.feed_packet(packet, pts_us)?;
        let mut latest = None;
        while let Some(f) = self.state.raw_frames.pop_front() {
            latest = Some(f);
        }
        Ok(latest)
    }

    #[cfg(target_os = "linux")]
    fn configure_external_nv12(
        &mut self,
        generation: u64,
        slots: Vec<ExternalNv12SlotDesc>,
        free_slot_rx: std::sync::mpsc::Receiver<usize>,
    ) -> Result<bool> {
        let (Some(import_fn), Some(map_fn), Some(destroy_fn), Some(_sync_fn)) = (
            self.state.api.cu_import_external_memory,
            self.state.api.cu_ext_mem_get_mapped_buffer,
            self.state.api.cu_destroy_external_memory,
            self.state.api.cu_ctx_synchronize,
        ) else {
            return Ok(false);
        };

        unsafe {
            let state = &mut *self.state;
            let _g = CtxGuard::push(&state.api, state.ctx)?;
            destroy_external_ring(&state.api, state.ext_ring.take());

            let mut imported: Vec<CudaImportedSlot> = Vec::with_capacity(slots.len());
            let mut slot_iter = slots.into_iter();
            while let Some(slot) = slot_iter.next() {
                let mut h_desc: CUDA_EXTERNAL_MEMORY_HANDLE_DESC = std::mem::zeroed();
                h_desc.type_ = CUexternalMemoryHandleType_enum::CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD;
                h_desc.handle.fd = slot.fd;
                h_desc.size = slot.mem_size;
                h_desc.flags = 0;

                let mut ext_mem: CUexternalMemory = null_mut();
                if let Err(e) = cu_ok(import_fn(&mut ext_mem, &h_desc), "cuImportExternalMemory") {
                    for prev in imported {
                        let _ = destroy_fn(prev.ext_mem);
                    }
                    // Close un-imported FDs so none leak (`slot.fd` failed import, so close it + rest).
                    use std::os::fd::FromRawFd;
                    drop(std::os::fd::OwnedFd::from_raw_fd(slot.fd));
                    for rem in slot_iter {
                        drop(std::os::fd::OwnedFd::from_raw_fd(rem.fd));
                    }
                    return Err(e);
                }

                let mut b_desc: CUDA_EXTERNAL_MEMORY_BUFFER_DESC = std::mem::zeroed();
                b_desc.offset = 0;
                b_desc.size = slot.mem_size;
                b_desc.flags = 0;
                let mut dev_ptr: CUdeviceptr = 0;
                if let Err(e) = cu_ok(
                    map_fn(&mut dev_ptr, ext_mem, &b_desc),
                    "cuExternalMemoryGetMappedBuffer",
                ) {
                    let _ = destroy_fn(ext_mem);
                    for prev in imported {
                        let _ = destroy_fn(prev.ext_mem);
                    }
                    use std::os::fd::FromRawFd;
                    for rem in slot_iter {
                        drop(std::os::fd::OwnedFd::from_raw_fd(rem.fd));
                    }
                    return Err(e);
                }

                imported.push(CudaImportedSlot {
                    ext_mem,
                    dev_ptr,
                    width: slot.width,
                    height: slot.height,
                    y_stride: slot.y_stride,
                    uv_offset: slot.uv_offset,
                    uv_stride: slot.uv_stride,
                });
            }

            state.ext_ring = Some(CudaExternalRing {
                generation,
                slots: imported,
                free_slot_rx,
            });
        }
        Ok(true)
    }
}

unsafe extern "C" fn seq_callback(user: *mut c_void, fmt: *mut CUVIDEOFORMAT) -> c_int {
    let state = unsafe { &mut *(user as *mut NvState) };
    let fmt = unsafe { &*fmt };
    let vis_w = (fmt.display_area.right - fmt.display_area.left).max(2) as u32;
    let vis_h = (fmt.display_area.bottom - fmt.display_area.top).max(2) as u32;
    let num_surfs = (fmt.min_num_decode_surfaces as u32).max(8);

    let is_10bit = fmt.bit_depth_luma_minus8 > 0;
    if !state.decoder.is_null()
        && state.coded_w == fmt.coded_width
        && state.coded_h == fmt.coded_height
        && state.visible_w == vis_w
        && state.visible_h == vis_h
        && state.is_10bit == is_10bit
    {
        return num_surfs as c_int;
    }

    unsafe {
        let Ok(_g) = CtxGuard::push(&state.api, state.ctx) else {
            state.last_error = Some("seq_callback: cuCtxPushCurrent failed".into());
            return 0;
        };
        #[cfg(target_os = "linux")]
        if state
            .ext_ring
            .as_ref()
            .and_then(|r| r.slots.first())
            .is_some_and(|s| s.width != vis_w || s.height != vis_h || is_10bit)
        {
            destroy_external_ring(&state.api, state.ext_ring.take());
        }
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
        info.OutputFormat = if is_10bit { FMT_P016 } else { FMT_NV12 };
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
        state.is_10bit = is_10bit;
        tracing::info!(
            "NVDEC configured: coded {}x{}, visible {}x{}, 10bit={}, surfs={}",
            state.coded_w, state.coded_h, state.visible_w, state.visible_h, state.is_10bit, num_surfs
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

        #[cfg(target_os = "linux")]
        if state.want_raw && !state.is_10bit {
            if let (Some(ring), Some(sync_fn)) =
                (state.ext_ring.as_ref(), state.api.cu_ctx_synchronize)
            {
                let dims_match = ring
                    .slots
                    .first()
                    .is_some_and(|s| s.width == state.visible_w && s.height == state.visible_h);
                if dims_match {
                    if let Ok(slot_idx) = ring.free_slot_rx.try_recv() {
                        if let Some(slot) = ring.slots.get(slot_idx) {
                            let mut cp_y: CUDA_MEMCPY2D = std::mem::zeroed();
                            cp_y.srcMemoryType = CU_MEMORYTYPE_DEVICE;
                            cp_y.srcDevice = dev_ptr;
                            cp_y.srcPitch = pitch as usize;
                            cp_y.dstMemoryType = CU_MEMORYTYPE_DEVICE;
                            cp_y.dstDevice = slot.dev_ptr;
                            cp_y.dstPitch = slot.y_stride as usize;
                            cp_y.WidthInBytes = w;
                            cp_y.Height = h;

                            let mut cp_uv: CUDA_MEMCPY2D = std::mem::zeroed();
                            cp_uv.srcMemoryType = CU_MEMORYTYPE_DEVICE;
                            cp_uv.srcDevice = dev_ptr + (pitch as u64 * state.coded_h as u64);
                            cp_uv.srcPitch = pitch as usize;
                            cp_uv.dstMemoryType = CU_MEMORYTYPE_DEVICE;
                            cp_uv.dstDevice = slot.dev_ptr + slot.uv_offset;
                            cp_uv.dstPitch = slot.uv_stride as usize;
                            cp_uv.WidthInBytes = w;
                            cp_uv.Height = uv_h;

                            let r1 = (state.api.cu_memcpy_2d)(&cp_y);
                            let r2 = (state.api.cu_memcpy_2d)(&cp_uv);
                            let r3 = if r1 == CUDA_SUCCESS && r2 == CUDA_SUCCESS {
                                sync_fn()
                            } else {
                                CUDA_SUCCESS
                            };
                            let _ = (state.api.cuvid_unmap_video_frame64)(state.decoder, dev_ptr);

                            if r1 == CUDA_SUCCESS && r2 == CUDA_SUCCESS && r3 == CUDA_SUCCESS {
                                state.raw_frames.push_back(DecodedFrame::GpuNv12(GpuNv12Slot {
                                    slot_index: slot_idx,
                                    generation: ring.generation,
                                    width: slot.width,
                                    height: slot.height,
                                    y_stride: slot.y_stride,
                                    uv_offset: slot.uv_offset,
                                    uv_stride: slot.uv_stride,
                                }));
                                return 1;
                            }
                            state.last_error = Some(format!(
                                "D2D cuMemcpy2D_v2/sync failed: {}/{}/{}",
                                r1.0, r2.0, r3.0
                            ));
                            return 0;
                        }
                    }
                }
            }
        }

        let bpp = if state.is_10bit { 2usize } else { 1usize };
        let row_bytes = w * bpp;
        state.y_buf.resize(row_bytes * h, 0);
        state.uv_buf.resize(row_bytes * uv_h, 0);

        let mut cp_y: CUDA_MEMCPY2D = std::mem::zeroed();
        cp_y.srcMemoryType = CU_MEMORYTYPE_DEVICE;
        cp_y.srcDevice = dev_ptr;
        cp_y.srcPitch = pitch as usize;
        cp_y.dstMemoryType = CU_MEMORYTYPE_HOST;
        cp_y.dstHost = state.y_buf.as_mut_ptr().cast();
        cp_y.dstPitch = row_bytes;
        cp_y.WidthInBytes = row_bytes;
        cp_y.Height = h;

        let mut cp_uv: CUDA_MEMCPY2D = std::mem::zeroed();
        cp_uv.srcMemoryType = CU_MEMORYTYPE_DEVICE;
        cp_uv.srcDevice = dev_ptr + (pitch as u64 * state.coded_h as u64);
        cp_uv.srcPitch = pitch as usize;
        cp_uv.dstMemoryType = CU_MEMORYTYPE_HOST;
        cp_uv.dstHost = state.uv_buf.as_mut_ptr().cast();
        cp_uv.dstPitch = row_bytes;
        cp_uv.WidthInBytes = row_bytes;
        cp_uv.Height = uv_h;

        let r1 = (state.api.cu_memcpy_2d)(&cp_y);
        let r2 = (state.api.cu_memcpy_2d)(&cp_uv);
        let _ = (state.api.cuvid_unmap_video_frame64)(state.decoder, dev_ptr);

        if r1 != CUDA_SUCCESS || r2 != CUDA_SUCCESS {
            state.last_error = Some(format!("cuMemcpy2D_v2 failed: {}/{}", r1.0, r2.0));
            return 0;
        }

        if state.is_10bit {
            let stride = row_bytes as u32;
            if state.want_raw {
                state.raw_frames.push_back(DecodedFrame::P010(P010Frame {
                    width: state.visible_w,
                    height: state.visible_h,
                    y_stride: stride,
                    uv_stride: stride,
                    y: state.y_buf.clone(),
                    uv: state.uv_buf.clone(),
                    is_hdr_pq: true,
                }));
                return 1;
            }
            match p010_to_bgra(
                &state.y_buf,
                stride,
                &state.uv_buf,
                stride,
                state.visible_w,
                state.visible_h,
                true,
            ) {
                Ok(frame) => state.frames.push_back(frame),
                Err(e) => {
                    state.last_error = Some(format!("{e:#}"));
                    return 0;
                }
            }
            return 1;
        }

        if state.want_raw {
            state.raw_frames.push_back(DecodedFrame::Nv12(Nv12Frame {
                width: state.visible_w,
                height: state.visible_h,
                y_stride: state.visible_w,
                uv_stride: state.visible_w,
                y: state.y_buf.clone(),
                uv: state.uv_buf.clone(),
            }));
            return 1;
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
