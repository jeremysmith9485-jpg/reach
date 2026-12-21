//! Zero-copy D3D11 Hardware Media Foundation (`MFT`) low-latency video encoder.
//!
//! Primary hardware encoder backend for NVIDIA (`NVENC` MFT) and Intel (`QuickSync` MFT)
//! GPUs on Windows, and automatic fallback on AMD GPUs when `amfrt64.dll` is unavailable.
//!
//! Pipeline:
//!   `ID3D11Texture2D` (BGRA / RGBA16F / R10G10B10A2)
//!     -> D3D11 `ID3D11VideoProcessor` (zero-copy GPU color conversion to NV12 or P010 ring)
//!     -> `MFCreateDXGISurfaceBuffer` + `IMFDXGIDeviceManager`
//!     -> Hardware `IMFTransform` (async `IMFMediaEventGenerator` or sync)
//!     -> Annex-B / OBU bitstream bytes

#![allow(unsafe_op_in_unsafe_fn, dead_code)]

use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use anyhow::{bail, Context as _, Result};
use reach_proto::control::Codec;
use windows::core::{Interface, GUID};
use windows::Win32::Foundation::{
    E_NOTIMPL, RECT, RPC_E_CHANGED_MODE, VARIANT_BOOL, VARIANT_FALSE, VARIANT_TRUE,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED,
};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4};

use crate::win::amf::EncoderConfig;
use crate::win::capture::{query_adapter_info, GpuAdapterInfo};

const CONVERTER_RING_LEN: usize = 3;
const ASYNC_WAIT_TIMEOUT: Duration = Duration::from_millis(200);
const ASYNC_PRIME_WAIT: Duration = Duration::from_millis(15);

pub const VENDOR_AMD: u32 = 0x1002;
pub const VENDOR_AMD_ALT: u32 = 0x1022;
pub const VENDOR_NVIDIA: u32 = 0x10DE;
pub const VENDOR_INTEL: u32 = 0x8086;

struct MfGuard {
    started: bool,
}

impl MfGuard {
    fn startup() -> Result<Self> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            if hr.is_err() && hr != RPC_E_CHANGED_MODE {
                tracing::debug!("CoInitializeEx returned {hr:?}");
            }
            MFStartup(MF_VERSION, MFSTARTUP_LITE).context("MFStartup")?;
        }
        Ok(Self { started: true })
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        if self.started {
            unsafe {
                let _ = MFShutdown();
            }
        }
    }
}

fn variant_bool(v: bool) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BOOL,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 {
                    boolVal: if v { VARIANT_TRUE } else { VARIANT_FALSE } as VARIANT_BOOL,
                },
            }),
        },
    }
}

fn variant_u32(v: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: v },
            }),
        },
    }
}

fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

fn codec_mf_subtype(codec: Codec) -> GUID {
    match codec {
        Codec::H264 => MFVideoFormat_H264,
        Codec::Hevc => MFVideoFormat_HEVC,
        Codec::Av1 => MFVideoFormat_AV1,
    }
}

fn short_label_for(friendly_name: &str, vendor_id: u32) -> &'static str {
    let lower = friendly_name.to_ascii_lowercase();
    if lower.contains("nvidia") || lower.contains("nvenc") {
        "NVENC-MF"
    } else if lower.contains("intel") || lower.contains("quick sync") || lower.contains("qsv") {
        "QSV-MF"
    } else if lower.contains("amd") || lower.contains("radeon") {
        "AMD-MF"
    } else {
        match vendor_id {
            VENDOR_NVIDIA => "NVENC-MF",
            VENDOR_INTEL => "QSV-MF",
            VENDOR_AMD | VENDOR_AMD_ALT => "AMD-MF",
            _ => "MF-HW",
        }
    }
}

fn vendor_keyword(vendor_id: u32) -> Option<&'static str> {
    match vendor_id {
        VENDOR_NVIDIA => Some("nvidia"),
        VENDOR_INTEL => Some("intel"),
        VENDOR_AMD | VENDOR_AMD_ALT => Some("amd"),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct MfHardwareCandidate {
    pub friendly_name: String,
    pub adapter_luid: Option<u64>,
    pub codec: Codec,
}

/// Rank hardware encoder MFTs so multi-GPU laptops always pick the MFT belonging
/// to the capture device's adapter first:
/// 1. Exact `MFT_ENUM_ADAPTER_LUID` match
/// 2. Friendly name vendor match (`nvidia`, `intel`, `amd`)
/// 3. Remaining hardware MFTs in OS order
pub fn rank_mft_candidates(
    candidates: &[MfHardwareCandidate],
    target_luid: u64,
    vendor_id: u32,
) -> Vec<usize> {
    let kw = vendor_keyword(vendor_id);
    let mut scored: Vec<(u8, usize)> = candidates
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let tier = if target_luid != 0 && c.adapter_luid == Some(target_luid) {
                0
            } else if kw
                .map(|k| c.friendly_name.to_ascii_lowercase().contains(k))
                .unwrap_or(false)
            {
                1
            } else {
                2
            };
            (tier, i)
        })
        .collect();
    scored.sort_by_key(|&(tier, idx)| (tier, idx));
    scored.into_iter().map(|(_, idx)| idx).collect()
}

unsafe fn activate_friendly_name(act: &IMFActivate) -> String {
    let mut ptr = windows::core::PWSTR::null();
    let mut len = 0u32;
    if act
        .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut ptr, &mut len)
        .is_ok()
        && !ptr.is_null()
    {
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(ptr.0, len as usize));
        CoTaskMemFree(Some(ptr.0.cast()));
        return s.trim().to_string();
    }
    "Hardware Video Encoder MFT".to_string()
}

unsafe fn enumerate_raw_activates(codec: Codec) -> Result<Vec<(IMFActivate, MfHardwareCandidate)>> {
    let out_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: codec_mf_subtype(codec),
    };
    let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
    MFTEnumEx(
        MFT_CATEGORY_VIDEO_ENCODER,
        flags,
        None,
        Some(&out_info),
        &mut activates,
        &mut count,
    )
    .context("MFTEnumEx hardware video encoders")?;

    let mut out = Vec::new();
    if !activates.is_null() && count > 0 {
        let slice = std::slice::from_raw_parts_mut(activates, count as usize);
        for slot in slice.iter_mut() {
            if let Some(act) = slot.take() {
                let friendly_name = activate_friendly_name(&act);
                let adapter_luid = act.GetUINT64(&MFT_ENUM_ADAPTER_LUID).ok();
                out.push((
                    act,
                    MfHardwareCandidate {
                        friendly_name,
                        adapter_luid,
                        codec,
                    },
                ));
            }
        }
        CoTaskMemFree(Some(activates.cast()));
    }
    Ok(out)
}

/// Enumerate hardware-only Media Foundation video encoder MFTs for a codec.
pub fn enumerate_hardware_mft_names(codec: Codec) -> Vec<MfHardwareCandidate> {
    let Ok(_mf) = MfGuard::startup() else {
        return Vec::new();
    };
    unsafe {
        enumerate_raw_activates(codec)
            .map(|v| v.into_iter().map(|(_, info)| info).collect())
            .unwrap_or_default()
    }
}

/// Pure Annex-B keyframe sniffer for H.264 (IDR NAL 5 / SPS 7) and HEVC (BLA..CRA 16..21 / VPS 32).
pub fn bitstream_is_keyframe(codec: Codec, data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    if codec == Codec::Av1 {
        // AV1 OBU keyframe detection: scan for OBU_FRAME / OBU_FRAME_HEADER is non-trivial without
        // full LEB128/bitstream parsing; rely on MFSampleExtension_CleanPoint for AV1.
        return false;
    }
    let mut i = 0;
    while i + 4 < data.len() {
        let start_len = if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else if i + 5 < data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            4
        } else {
            i += 1;
            continue;
        };
        let hdr = data[i + start_len];
        match codec {
            Codec::H264 => {
                let nal = hdr & 0x1F;
                if nal == 5 || nal == 7 {
                    return true;
                }
            }
            Codec::Hevc => {
                let nal = (hdr >> 1) & 0x3F;
                if (16..=21).contains(&nal) || nal == 32 {
                    return true;
                }
            }
            Codec::Av1 => {}
        }
        i += start_len + 1;
    }
    false
}

// ---------------------------------------------------------------------------------------------
// Zero-copy D3D11 VideoProcessor color converter (BGRA/RGBA16F/R10G10B10A2 -> NV12/P010 ring)
// ---------------------------------------------------------------------------------------------

struct D3d11ColorConverter {
    video_dev: ID3D11VideoDevice,
    video_ctx: ID3D11VideoContext,
    video_ctx1: Option<ID3D11VideoContext1>,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    ring_tex: Vec<ID3D11Texture2D>,
    ring_out_views: Vec<ID3D11VideoProcessorOutputView>,
    next_slot: usize,
    width: u32,
    height: u32,
    out_format: DXGI_FORMAT,
    is_10bit: bool,
}

impl D3d11ColorConverter {
    fn new(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        fps: u32,
        is_10bit: bool,
    ) -> Result<Self> {
        let out_format = if is_10bit {
            DXGI_FORMAT_P010
        } else {
            DXGI_FORMAT_NV12
        };
        unsafe {
            let ctx = device.GetImmediateContext().context("GetImmediateContext")?;
            let video_dev: ID3D11VideoDevice = device
                .cast()
                .context("ID3D11VideoDevice (ensure D3D11_CREATE_DEVICE_VIDEO_SUPPORT)")?;
            let video_ctx: ID3D11VideoContext =
                ctx.cast().context("ID3D11VideoContext")?;
            let video_ctx1: Option<ID3D11VideoContext1> = ctx.cast().ok();

            let fps_safe = fps.max(1);
            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: fps_safe,
                    Denominator: 1,
                },
                InputWidth: width,
                InputHeight: height,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: fps_safe,
                    Denominator: 1,
                },
                OutputWidth: width,
                OutputHeight: height,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            let enumerator = video_dev
                .CreateVideoProcessorEnumerator(&content_desc)
                .context("CreateVideoProcessorEnumerator")?;
            let processor = video_dev
                .CreateVideoProcessor(&enumerator, 0)
                .context("CreateVideoProcessor")?;

            let mut ring_tex = Vec::with_capacity(CONVERTER_RING_LEN);
            let mut ring_out_views = Vec::with_capacity(CONVERTER_RING_LEN);
            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: out_format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            for _ in 0..CONVERTER_RING_LEN {
                let mut tex = None;
                device
                    .CreateTexture2D(&tex_desc, None, Some(&mut tex))
                    .with_context(|| format!("CreateTexture2D {out_format:?} {width}x{height}"))?;
                let tex = tex.context("null converter target texture")?;
                let mut ov = None;
                video_dev
                    .CreateVideoProcessorOutputView(&tex, &enumerator, &ov_desc, Some(&mut ov))
                    .context("CreateVideoProcessorOutputView")?;
                ring_tex.push(tex);
                ring_out_views.push(ov.context("null output view")?);
            }

            Ok(Self {
                video_dev,
                video_ctx,
                video_ctx1,
                enumerator,
                processor,
                ring_tex,
                ring_out_views,
                next_slot: 0,
                width,
                height,
                out_format,
                is_10bit,
            })
        }
    }

    fn convert(&mut self, src: &ID3D11Texture2D, src_format: DXGI_FORMAT) -> Result<ID3D11Texture2D> {
        let slot = self.next_slot;
        self.next_slot = (self.next_slot + 1) % self.ring_tex.len();

        let rect = RECT {
            left: 0,
            top: 0,
            right: self.width as i32,
            bottom: self.height as i32,
        };
        let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        unsafe {
            let mut iv = None;
            self.video_dev
                .CreateVideoProcessorInputView(src, &self.enumerator, &iv_desc, Some(&mut iv))
                .context("CreateVideoProcessorInputView")?;
            let iv = iv.context("null input view")?;

            self.video_ctx
                .VideoProcessorSetStreamFrameFormat(
                    &self.processor,
                    0,
                    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                );
            self.video_ctx
                .VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&rect));
            self.video_ctx
                .VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&rect));
            self.video_ctx
                .VideoProcessorSetOutputTargetRect(&self.processor, true, Some(&rect));

            if let Some(vc1) = &self.video_ctx1 {
                let (in_cs, out_cs) = if self.is_10bit {
                    let in_c = match src_format {
                        DXGI_FORMAT_R16G16B16A16_FLOAT => DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709,
                        DXGI_FORMAT_R10G10B10A2_UNORM => DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
                        _ => DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                    };
                    (in_c, DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020)
                } else {
                    (
                        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                        DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                    )
                };
                vc1.VideoProcessorSetStreamColorSpace1(&self.processor, 0, in_cs);
                vc1.VideoProcessorSetOutputColorSpace1(&self.processor, out_cs);
            }

            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: ManuallyDrop::new(Some(iv)),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            };
            let blt_res = self.video_ctx.VideoProcessorBlt(
                &self.processor,
                &self.ring_out_views[slot],
                0,
                std::slice::from_ref(&stream),
            );
            // Explicitly drop the ManuallyDrop input view COM pointer to avoid leaking per frame.
            ManuallyDrop::drop(&mut stream.pInputSurface);
            ManuallyDrop::drop(&mut stream.pInputSurfaceRight);
            blt_res.context("VideoProcessorBlt")?;
            Ok(self.ring_tex[slot].clone())
        }
    }
}

// ---------------------------------------------------------------------------------------------
// MfHardwareEncoder
// ---------------------------------------------------------------------------------------------

pub struct MfHardwareEncoder {
    _mf: MfGuard,
    _dxgi_mgr: IMFDXGIDeviceManager,
    transform: IMFTransform,
    codec_api: Option<ICodecAPI>,
    event_gen: Option<IMFMediaEventGenerator>,
    converter: D3d11ColorConverter,
    in_stream_id: u32,
    out_stream_id: u32,
    mft_provides_samples: bool,
    out_min_buf_size: u32,
    pending_need_input: u32,
    deferred_output: Option<(Vec<u8>, bool)>,
    frame_count: u64,
    fps: u32,
    codec: Codec,
    pub is_10bit: bool,
    pub capture_format: DXGI_FORMAT,
    pub friendly_name: String,
    pub short_label: &'static str,
}

impl MfHardwareEncoder {
    pub fn open(
        device: &ID3D11Device,
        cfg: &EncoderConfig,
        capture_format: DXGI_FORMAT,
    ) -> Result<Self> {
        let adapter = query_adapter_info(device).unwrap_or(GpuAdapterInfo {
            name: "Unknown GPU".into(),
            vendor_id: 0,
            luid_u64: 0,
        });
        let mf = MfGuard::startup()?;
        let activates = unsafe { enumerate_raw_activates(cfg.codec)? };
        if activates.is_empty() {
            bail!(
                "no hardware Media Foundation encoder MFT found for {:?}",
                cfg.codec
            );
        }
        let infos: Vec<MfHardwareCandidate> = activates.iter().map(|(_, i)| i.clone()).collect();
        let order = rank_mft_candidates(&infos, adapter.luid_u64, adapter.vendor_id);

        let mut last_err = None;
        for idx in order {
            let (act, info) = &activates[idx];
            match Self::try_open_activate(act, &info.friendly_name, &adapter, device, cfg, capture_format) {
                Ok((
                    dxgi_mgr,
                    transform,
                    codec_api,
                    event_gen,
                    converter,
                    in_stream_id,
                    out_stream_id,
                    mft_provides_samples,
                    out_min_buf_size,
                    is_10bit,
                )) => {
                    let short_label = short_label_for(&info.friendly_name, adapter.vendor_id);
                    tracing::info!(
                        "MF hardware encoder opened: {short_label} ({}) {:?} {}x{}@{}fps {} bps ({}) async={}",
                        info.friendly_name,
                        cfg.codec,
                        cfg.width,
                        cfg.height,
                        cfg.fps,
                        cfg.bitrate,
                        if is_10bit { "P010" } else { "NV12" },
                        event_gen.is_some(),
                    );
                    return Ok(Self {
                        _mf: mf,
                        _dxgi_mgr: dxgi_mgr,
                        transform,
                        codec_api,
                        event_gen,
                        converter,
                        in_stream_id,
                        out_stream_id,
                        mft_provides_samples,
                        out_min_buf_size,
                        pending_need_input: 0,
                        deferred_output: None,
                        frame_count: 0,
                        fps: cfg.fps.max(1),
                        codec: cfg.codec,
                        is_10bit,
                        capture_format,
                        friendly_name: info.friendly_name.clone(),
                        short_label,
                    });
                }
                Err(e) => {
                    tracing::debug!(
                        "MF hardware encoder candidate '{}' failed for {:?}: {e:#}",
                        info.friendly_name,
                        cfg.codec
                    );
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("all hardware MFT candidates failed")))
    }

    #[allow(clippy::too_many_arguments)]
    fn try_open_activate(
        act: &IMFActivate,
        friendly_name: &str,
        _adapter: &GpuAdapterInfo,
        device: &ID3D11Device,
        cfg: &EncoderConfig,
        _capture_format: DXGI_FORMAT,
    ) -> Result<(
        IMFDXGIDeviceManager,
        IMFTransform,
        Option<ICodecAPI>,
        Option<IMFMediaEventGenerator>,
        D3d11ColorConverter,
        u32,
        u32,
        bool,
        u32,
        bool,
    )> {
        unsafe {
            let transform: IMFTransform = act
                .ActivateObject()
                .with_context(|| format!("ActivateObject {friendly_name}"))?;

            let mut event_gen: Option<IMFMediaEventGenerator> = None;
            if let Ok(attrs) = transform.GetAttributes() {
                let is_async = attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0;
                if is_async {
                    attrs
                        .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                        .context("set MF_TRANSFORM_ASYNC_UNLOCK")?;
                    event_gen = Some(
                        transform
                            .cast()
                            .context("cast IMFMediaEventGenerator for async MFT")?,
                    );
                }
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }

            let mut reset_token = 0u32;
            let mut dxgi_mgr: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_mgr)
                .context("MFCreateDXGIDeviceManager")?;
            let dxgi_mgr = dxgi_mgr.context("null IMFDXGIDeviceManager")?;
            dxgi_mgr
                .ResetDevice(device, reset_token)
                .context("IMFDXGIDeviceManager::ResetDevice")?;
            transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, dxgi_mgr.as_raw() as usize)
                .context("MFT_MESSAGE_SET_D3D_MANAGER")?;

            let mut in_ids = [0u32; 1];
            let mut out_ids = [0u32; 1];
            let (in_stream_id, out_stream_id) = match transform.GetStreamIDs(&mut in_ids, &mut out_ids) {
                Ok(()) => (in_ids[0], out_ids[0]),
                Err(e) if e.code() == E_NOTIMPL => (0, 0),
                Err(_) => (0, 0),
            };

            let codec_api: Option<ICodecAPI> = transform.cast().ok();
            let bitrate_u32 = cfg.bitrate.clamp(500_000, u32::MAX as u64) as u32;
            apply_codec_api_low_latency(codec_api.as_ref(), bitrate_u32);

            let want_10bit = cfg.hdr_p010 && cfg.codec != Codec::H264;
            let mut is_10bit = false;

            // Output type FIRST (required by MF video encoders).
            let out_configured = if want_10bit {
                if configure_output_type(&transform, out_stream_id, cfg, true).is_ok() {
                    is_10bit = true;
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if !out_configured {
                configure_output_type(&transform, out_stream_id, cfg, false)
                    .context("SetOutputType (8-bit)")?;
                is_10bit = false;
            }

            // Input type SECOND.
            let in_ok = if is_10bit {
                if configure_input_type(&transform, in_stream_id, cfg, true).is_ok() {
                    true
                } else {
                    // Fallback to 8-bit NV12 if driver rejected P010 input.
                    is_10bit = false;
                    configure_output_type(&transform, out_stream_id, cfg, false)?;
                    configure_input_type(&transform, in_stream_id, cfg, false).is_ok()
                }
            } else {
                configure_input_type(&transform, in_stream_id, cfg, false).is_ok()
            };
            if !in_ok {
                bail!("SetInputType failed for NV12/P010 {}x{}", cfg.width, cfg.height);
            }

            // Re-apply low-latency properties in case the driver reset them after type negotiation.
            apply_codec_api_low_latency(codec_api.as_ref(), bitrate_u32);

            let out_info = transform
                .GetOutputStreamInfo(out_stream_id)
                .context("GetOutputStreamInfo")?;
            let mft_provides_samples = (out_info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
                != 0;
            let out_min_buf_size = out_info.cbSize.max(1024 * 1024);

            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .context("MFT_MESSAGE_NOTIFY_START_OF_STREAM")?;

            let converter =
                D3d11ColorConverter::new(device, cfg.width, cfg.height, cfg.fps.max(1), is_10bit)
                    .context("D3d11ColorConverter::new")?;

            Ok((
                dxgi_mgr,
                transform,
                codec_api,
                event_gen,
                converter,
                in_stream_id,
                out_stream_id,
                mft_provides_samples,
                out_min_buf_size,
                is_10bit,
            ))
        }
    }

    pub fn set_bitrate(&mut self, bitrate: u64) {
        if let Some(api) = &self.codec_api {
            let br = variant_u32(bitrate.clamp(500_000, u32::MAX as u64) as u32);
            unsafe {
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &br);
            }
        }
    }

    pub fn encode_texture(
        &mut self,
        tex: &ID3D11Texture2D,
        force_keyframe: bool,
        out_bits: &mut Vec<u8>,
    ) -> Result<bool> {
        out_bits.clear();
        let converted = self.converter.convert(tex, self.capture_format)?;
        unsafe {
            let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &converted, 0, false)
                .context("MFCreateDXGISurfaceBuffer")?;
            if let Ok(b2d) = buf.cast::<IMF2DBuffer>() {
                if let Ok(len) = b2d.GetContiguousLength() {
                    let _ = buf.SetCurrentLength(len);
                }
            }
            let sample = MFCreateSample().context("MFCreateSample")?;
            sample.AddBuffer(&buf).context("IMFSample::AddBuffer")?;

            let dur = 10_000_000i64 / (self.fps.max(1) as i64);
            let pts = (self.frame_count as i64) * dur;
            sample.SetSampleTime(pts).context("SetSampleTime")?;
            sample.SetSampleDuration(dur).context("SetSampleDuration")?;

            if self.frame_count == 0 || force_keyframe {
                if let Some(api) = &self.codec_api {
                    let one = variant_u32(1);
                    let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &one);
                }
            }

            if self.event_gen.is_some() {
                // Step A: ensure MFT has requested input.
                let deadline = Instant::now() + ASYNC_WAIT_TIMEOUT;
                while self.pending_need_input == 0 {
                    match self.poll_event_nonblocking()? {
                        Some(ev) if ev == METransformNeedInput => self.pending_need_input += 1,
                        Some(ev) if ev == METransformHaveOutput => {
                            let mut tmp = Vec::new();
                            if let Some(kf) = self.pull_output_sample(&mut tmp)? {
                                if !tmp.is_empty() {
                                    self.deferred_output = Some((tmp, kf));
                                }
                            }
                        }
                        Some(_) => {}
                        None => {
                            if Instant::now() >= deadline {
                                bail!("async MFT timeout waiting for METransformNeedInput");
                            }
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    }
                }

                self.transform
                    .ProcessInput(self.in_stream_id, &sample, 0)
                    .context("async ProcessInput")?;
                self.pending_need_input = self.pending_need_input.saturating_sub(1);
                self.frame_count += 1;

                if let Some((saved, kf)) = self.deferred_output.take() {
                    out_bits.extend_from_slice(&saved);
                    return Ok(kf || bitstream_is_keyframe(self.codec, out_bits));
                }

                // Step B: wait for encoded output (bounded prime wait if MFT asks for another input first).
                let out_deadline = Instant::now() + ASYNC_WAIT_TIMEOUT;
                let mut saw_extra_need_input_at: Option<Instant> = None;
                loop {
                    match self.poll_event_nonblocking()? {
                        Some(ev) if ev == METransformHaveOutput => {
                            if let Some(kf) = self.pull_output_sample(out_bits)? {
                                return Ok(kf || bitstream_is_keyframe(self.codec, out_bits));
                            }
                        }
                        Some(ev) if ev == METransformNeedInput => {
                            self.pending_need_input += 1;
                            if saw_extra_need_input_at.is_none() {
                                saw_extra_need_input_at = Some(Instant::now());
                            }
                        }
                        Some(_) => {}
                        None => {
                            if let Some(t) = saw_extra_need_input_at {
                                if t.elapsed() >= ASYNC_PRIME_WAIT {
                                    // Initial pipeline priming frame; caller skips empty `out_bits`.
                                    return Ok(false);
                                }
                            }
                            if Instant::now() >= out_deadline {
                                bail!("async MFT timeout waiting for METransformHaveOutput");
                            }
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    }
                }
            } else {
                // Synchronous MFT path.
                let res = self.transform.ProcessInput(self.in_stream_id, &sample, 0);
                if let Err(e) = res {
                    if e.code() == MF_E_NOTACCEPTING {
                        let _ = self.pull_output_sample(out_bits)?;
                        self.transform
                            .ProcessInput(self.in_stream_id, &sample, 0)
                            .context("sync ProcessInput retry")?;
                    } else {
                        return Err(e).context("sync ProcessInput");
                    }
                }
                self.frame_count += 1;
                if !out_bits.is_empty() {
                    return Ok(bitstream_is_keyframe(self.codec, out_bits));
                }
                if let Some(kf) = self.pull_output_sample(out_bits)? {
                    return Ok(kf || bitstream_is_keyframe(self.codec, out_bits));
                }
                Ok(false)
            }
        }
    }

    unsafe fn poll_event_nonblocking(&self) -> Result<Option<MF_EVENT_TYPE>> {
        let Some(gen) = &self.event_gen else {
            return Ok(None);
        };
        match gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
            Ok(ev) => {
                let ty = ev.GetType().context("IMFMediaEvent::GetType")?;
                Ok(Some(MF_EVENT_TYPE(ty as i32)))
            }
            Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => Ok(None),
            Err(e) => Err(e).context("IMFMediaEventGenerator::GetEvent"),
        }
    }

    unsafe fn pull_output_sample(&mut self, out_bits: &mut Vec<u8>) -> Result<Option<bool>> {
        for attempt in 0..2 {
            let out_sample = if self.mft_provides_samples {
                None
            } else {
                let s = MFCreateSample().context("MFCreateSample output")?;
                let b = MFCreateMemoryBuffer(self.out_min_buf_size)
                    .context("MFCreateMemoryBuffer output")?;
                s.AddBuffer(&b)?;
                Some(s)
            };

            let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: self.out_stream_id,
                pSample: ManuallyDrop::new(out_sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0u32;
            let res = self.transform.ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status);

            let taken_sample = ManuallyDrop::take(&mut out_buf.pSample);
            let _ = ManuallyDrop::take(&mut out_buf.pEvents);

            match res {
                Ok(()) => {
                    let Some(s) = taken_sample else {
                        return Ok(Some(false));
                    };
                    let clean_point = s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
                    let buf = s
                        .ConvertToContiguousBuffer()
                        .context("ConvertToContiguousBuffer")?;
                    let mut ptr = std::ptr::null_mut();
                    let mut cur_len = 0u32;
                    buf.Lock(&mut ptr, None, Some(&mut cur_len))
                        .context("output buffer Lock")?;
                    if !ptr.is_null() && cur_len > 0 {
                        out_bits.extend_from_slice(std::slice::from_raw_parts(ptr, cur_len as usize));
                    }
                    let _ = buf.Unlock();
                    return Ok(Some(clean_point));
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE && attempt == 0 => {
                    if let Ok(mt) = self.transform.GetOutputAvailableType(self.out_stream_id, 0) {
                        let _ = self.transform.SetOutputType(self.out_stream_id, &mt, 0);
                    }
                    continue;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) => return Err(e).context("ProcessOutput"),
            }
        }
        Ok(None)
    }
}

impl Drop for MfHardwareEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }
}

unsafe fn apply_codec_api_low_latency(codec_api: Option<&ICodecAPI>, bitrate_u32: u32) {
    let Some(api) = codec_api else {
        return;
    };
    let ll = variant_bool(true);
    let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &ll);
    let rc = variant_u32(eAVEncCommonRateControlMode_CBR.0 as u32);
    let _ = api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &rc);
    let br = variant_u32(bitrate_u32);
    let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &br);
    let bf = variant_u32(0);
    let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &bf);
    let qvs = variant_u32(0);
    let _ = api.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &qvs);
}

unsafe fn configure_output_type(
    transform: &IMFTransform,
    out_stream_id: u32,
    cfg: &EncoderConfig,
    is_10bit: bool,
) -> Result<()> {
    let mt = MFCreateMediaType().context("MFCreateMediaType output")?;
    mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    mt.SetGUID(&MF_MT_SUBTYPE, &codec_mf_subtype(cfg.codec))?;
    mt.SetUINT32(&MF_MT_AVG_BITRATE, cfg.bitrate.clamp(500_000, u32::MAX as u64) as u32)?;
    mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(cfg.width, cfg.height))?;
    mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(cfg.fps.max(1), 1))?;
    mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;

    match cfg.codec {
        Codec::H264 => {
            let _ = mt.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32);
        }
        Codec::Hevc => {
            let prof = if is_10bit {
                eAVEncH265VProfile_Main_420_10.0 as u32
            } else {
                eAVEncH265VProfile_Main_420_8.0 as u32
            };
            let _ = mt.SetUINT32(&MF_MT_MPEG2_PROFILE, prof);
            if is_10bit {
                let _ = mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT2020.0 as u32);
                let _ = mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_2084.0 as u32);
                let _ = mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT2020_10.0 as u32);
            }
        }
        Codec::Av1 => {
            if is_10bit {
                let _ = mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT2020.0 as u32);
                let _ = mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_2084.0 as u32);
                let _ = mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT2020_10.0 as u32);
            }
        }
    }

    transform
        .SetOutputType(out_stream_id, &mt, 0)
        .context("IMFTransform::SetOutputType")
}

unsafe fn configure_input_type(
    transform: &IMFTransform,
    in_stream_id: u32,
    cfg: &EncoderConfig,
    is_10bit: bool,
) -> Result<()> {
    let want_sub = if is_10bit {
        MFVideoFormat_P010
    } else {
        MFVideoFormat_NV12
    };

    // First try matching an available input type from the driver (most reliable across NVENC/QSV/AMD).
    let mut i = 0u32;
    while let Ok(mt) = transform.GetInputAvailableType(in_stream_id, i) {
        if let Ok(sub) = mt.GetGUID(&MF_MT_SUBTYPE) {
            if sub == want_sub {
                let _ = mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
                let _ = mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(cfg.width, cfg.height));
                let _ = mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(cfg.fps.max(1), 1));
                let _ = mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1));
                if is_10bit {
                    let _ = mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT2020.0 as u32);
                    let _ = mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_2084.0 as u32);
                    let _ = mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT2020_10.0 as u32);
                } else {
                    let _ = mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
                    let _ = mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
                    let _ = mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
                }
                if transform.SetInputType(in_stream_id, &mt, 0).is_ok() {
                    return Ok(());
                }
            }
        }
        i += 1;
        if i > 64 {
            break;
        }
    }

    // Direct media type fallback.
    let mt = MFCreateMediaType().context("MFCreateMediaType input")?;
    mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    mt.SetGUID(&MF_MT_SUBTYPE, &want_sub)?;
    mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(cfg.width, cfg.height))?;
    mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(cfg.fps.max(1), 1))?;
    mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
    transform
        .SetInputType(in_stream_id, &mt, 0)
        .context("IMFTransform::SetInputType")
}

// ---------------------------------------------------------------------------------------------
// Diagnostics Probe
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct MfProbeSummary {
    pub found_names: Vec<String>,
    pub av1_ok: bool,
    pub hevc_ok: bool,
    pub h264_ok: bool,
    pub hevc_10bit_ok: bool,
    pub av1_10bit_ok: bool,
    pub lines: Vec<String>,
}

impl MfProbeSummary {
    pub fn any_available(&self) -> bool {
        !self.found_names.is_empty() || self.av1_ok || self.hevc_ok || self.h264_ok
    }
}

pub fn probe_mf_hardware_encoders(device: &ID3D11Device, run_init_check: bool) -> MfProbeSummary {
    let mut out = MfProbeSummary::default();
    for codec in [Codec::Av1, Codec::Hevc, Codec::H264] {
        let cands = enumerate_hardware_mft_names(codec);
        if cands.is_empty() {
            out.lines.push(format!("MF HW {codec:?}: none enumerated"));
            continue;
        }
        let names: Vec<String> = cands.iter().map(|c| c.friendly_name.clone()).collect();
        for n in &names {
            if !out.found_names.contains(n) {
                out.found_names.push(n.clone());
            }
        }
        if run_init_check {
            let ok = MfHardwareEncoder::open(
                device,
                &EncoderConfig {
                    codec,
                    width: 1920,
                    height: 1080,
                    fps: 60,
                    bitrate: 20_000_000,
                    hdr_p010: false,
                },
                DXGI_FORMAT_B8G8R8A8_UNORM,
            )
            .is_ok();
            match codec {
                Codec::Av1 => out.av1_ok = ok,
                Codec::Hevc => out.hevc_ok = ok,
                Codec::H264 => out.h264_ok = ok,
            }
            out.lines.push(format!(
                "MF HW {codec:?} 1080p60: {} [{}]",
                if ok { "OK" } else { "init failed" },
                names.join(", ")
            ));
        } else {
            match codec {
                Codec::Av1 => out.av1_ok = true,
                Codec::Hevc => out.hevc_ok = true,
                Codec::H264 => out.h264_ok = true,
            }
            out.lines.push(format!(
                "MF HW {codec:?}: {} enumerated",
                names.join(", ")
            ));
        }
    }
    if run_init_check {
        if out.hevc_ok {
            out.hevc_10bit_ok = MfHardwareEncoder::open(
                device,
                &EncoderConfig {
                    codec: Codec::Hevc,
                    width: 1920,
                    height: 1080,
                    fps: 60,
                    bitrate: 20_000_000,
                    hdr_p010: true,
                },
                DXGI_FORMAT_R16G16B16A16_FLOAT,
            )
            .map(|e| e.is_10bit)
            .unwrap_or(false);
        }
        if out.av1_ok {
            out.av1_10bit_ok = MfHardwareEncoder::open(
                device,
                &EncoderConfig {
                    codec: Codec::Av1,
                    width: 1920,
                    height: 1080,
                    fps: 60,
                    bitrate: 20_000_000,
                    hdr_p010: true,
                },
                DXGI_FORMAT_R16G16B16A16_FLOAT,
            )
            .map(|e| e.is_10bit)
            .unwrap_or(false);
        }
        out.lines.push(format!(
            "MF HW P010 10-bit: HEVC={} AV1={}",
            out.hevc_10bit_ok, out.av1_10bit_ok
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mft_candidate_ranking_prefers_matching_luid_then_vendor() {
        let cands = vec![
            MfHardwareCandidate {
                friendly_name: "AMDh264Encoder".into(),
                adapter_luid: Some(0x1111),
                codec: Codec::H264,
            },
            MfHardwareCandidate {
                friendly_name: "NVIDIA H.264 Encoder MFT".into(),
                adapter_luid: Some(0x2222),
                codec: Codec::H264,
            },
            MfHardwareCandidate {
                friendly_name: "Intel Quick Sync Video H.264 Encoder MFT".into(),
                adapter_luid: Some(0x3333),
                codec: Codec::H264,
            },
        ];
        // Exact LUID match wins even if order is different.
        assert_eq!(rank_mft_candidates(&cands, 0x3333, VENDOR_NVIDIA), vec![2, 1, 0]);
        // When LUID doesn't match, vendor name match wins.
        assert_eq!(rank_mft_candidates(&cands, 0x9999, VENDOR_NVIDIA), vec![1, 0, 2]);
        assert_eq!(rank_mft_candidates(&cands, 0x9999, VENDOR_INTEL), vec![2, 0, 1]);
        assert_eq!(rank_mft_candidates(&cands, 0x9999, VENDOR_AMD), vec![0, 1, 2]);
    }

    #[test]
    fn bitstream_keyframe_sniff_detects_h264_and_hevc_idr() {
        // H.264 SPS (NAL 7) + IDR (NAL 5)
        let h264_idr = [0, 0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x65, 0x88];
        let h264_p = [0, 0, 0, 1, 0x41, 0x9A, 0x24];
        assert!(bitstream_is_keyframe(Codec::H264, &h264_idr));
        assert!(!bitstream_is_keyframe(Codec::H264, &h264_p));

        // HEVC VPS (NAL 32 -> hdr 0x40) + IDR_W_RADL (NAL 19 -> hdr 0x26)
        let hevc_idr = [0, 0, 0, 1, 0x40, 0x01, 0, 0, 1, 0x26, 0x01];
        let hevc_trail = [0, 0, 0, 1, 0x02, 0x01, 0xAA];
        assert!(bitstream_is_keyframe(Codec::Hevc, &hevc_idr));
        assert!(!bitstream_is_keyframe(Codec::Hevc, &hevc_trail));
    }

    #[test]
    fn mf_hardware_encoder_live_probe_and_synthetic_encode() {
        let Ok((dev, _ctx, adapter_name)) = crate::win::capture::create_primary_d3d11_device()
        else {
            return;
        };
        let (w, h) = (640u32, 360u32);
        let mut chosen = None;
        for codec in [Codec::H264, Codec::Hevc] {
            if let Ok(enc) = MfHardwareEncoder::open(
                &dev,
                &EncoderConfig {
                    codec,
                    width: w,
                    height: h,
                    fps: 60,
                    bitrate: 8_000_000,
                    hdr_p010: false,
                },
                DXGI_FORMAT_B8G8R8A8_UNORM,
            ) {
                chosen = Some((codec, enc));
                break;
            }
        }
        let Some((codec, mut enc)) = chosen else {
            eprintln!("SKIP: no usable hardware MF encoder MFT on {adapter_name}");
            return;
        };
        eprintln!("Testing MF HW encoder {} ({}) {:?} on {adapter_name}", enc.short_label, enc.friendly_name, codec);

        let pixels = vec![0x60u8; (w * h * 4) as usize];
        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let sub = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex = None;
        unsafe { dev.CreateTexture2D(&tex_desc, Some(&sub), Some(&mut tex)).unwrap() };
        let tex = tex.unwrap();

        let mut bits = Vec::new();
        let mut produced = 0u32;
        let mut keyframes = 0u32;
        for i in 0..10u32 {
            if i == 5 {
                enc.set_bitrate(12_000_000);
            }
            let kf = enc
                .encode_texture(&tex, i == 0, &mut bits)
                .expect("encode_texture");
            if !bits.is_empty() {
                produced += 1;
                if kf {
                    keyframes += 1;
                }
            }
        }
        assert!(produced > 0, "expected at least 1 encoded frame from {}", enc.friendly_name);
        assert!(keyframes > 0, "expected at least 1 keyframe from {}", enc.friendly_name);
    }
}
