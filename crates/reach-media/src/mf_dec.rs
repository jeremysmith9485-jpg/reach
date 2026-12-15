//! Windows Media Foundation / D3D11VA hardware decoder & capability probe.
//!
//! Provides `probe_d3d11va` for any `ID3D11Device` and `MfD3D11Decoder` as a universal
//! hardware decoder fallback (Intel QuickSync, generic DXVA2/D3D11VA) yielding
//! zero-copy `DecodedFrame::D3D11Nv12` surfaces when backed by `IMFDXGIBuffer`.

#![allow(unsafe_op_in_unsafe_fn)]

use std::mem::ManuallyDrop;

use anyhow::{bail, Context as _, Result};
use reach_proto::control::Codec;
use windows::core::{Interface, GUID};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;

use crate::{nv12_to_bgra, BgraFrame, D3D11Nv12Frame, DecodedFrame, Nv12Frame, VideoDecoder};

#[derive(Debug, Clone, Default)]
pub struct D3D11VaProbe {
    pub profile_count: u32,
    pub h264: bool,
    pub hevc: bool,
    pub hevc_10bit: bool,
    pub av1: bool,
}

impl D3D11VaProbe {
    pub fn supports(&self, codec: Codec) -> bool {
        match codec {
            Codec::H264 => self.h264,
            Codec::Hevc => self.hevc,
            Codec::Av1 => self.av1,
        }
    }

    pub fn summary(&self) -> String {
        format!(
            "D3D11VA profiles={}: H264={} HEVC={} (Main10={}) AV1={}",
            self.profile_count, self.h264, self.hevc, self.hevc_10bit, self.av1
        )
    }
}

/// Inspect `ID3D11VideoDevice` decoder profiles supporting `DXGI_FORMAT_NV12`.
pub fn probe_d3d11va(device: &ID3D11Device) -> D3D11VaProbe {
    let mut out = D3D11VaProbe::default();
    unsafe {
        let Ok(vdev) = device.cast::<ID3D11VideoDevice>() else {
            return out;
        };
        let count = vdev.GetVideoDecoderProfileCount();
        out.profile_count = count;
        for i in 0..count {
            let Ok(prof) = vdev.GetVideoDecoderProfile(i) else {
                continue;
            };
            let nv12_ok = vdev
                .CheckVideoDecoderFormat(&prof, DXGI_FORMAT_NV12)
                .map(|b| b.as_bool())
                .unwrap_or(false);
            if !nv12_ok {
                continue;
            }
            if prof == D3D11_DECODER_PROFILE_H264_VLD_NOFGT
                || prof == D3D11_DECODER_PROFILE_H264_VLD_FGT
            {
                out.h264 = true;
            } else if prof == D3D11_DECODER_PROFILE_HEVC_VLD_MAIN
                || prof == D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10
            {
                out.hevc = true;
                if prof == D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10 {
                    out.hevc_10bit = true;
                }
            } else if prof == D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0
                || prof == D3D11_DECODER_PROFILE_AV1_VLD_PROFILE1
                || prof == D3D11_DECODER_PROFILE_AV1_VLD_PROFILE2
            {
                out.av1 = true;
            }
        }
    }
    out
}

fn create_temp_d3d11_video_device() -> Result<ID3D11Device> {
    unsafe {
        let mut device = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .context("D3D11CreateDevice for D3D11VA probe")?;
        let dev = device.context("null D3D11Device")?;
        if let Ok(mt) = dev.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        Ok(dev)
    }
}

fn mf_input_subtype(codec: Codec) -> GUID {
    match codec {
        Codec::H264 => MFVideoFormat_H264,
        Codec::Hevc => MFVideoFormat_HEVC,
        Codec::Av1 => MFVideoFormat_AV1,
    }
}

/// Returns codecs supported via D3D11VA + Media Foundation hardware decoder MFTs.
pub fn supported_codecs() -> Vec<Codec> {
    let Ok(dev) = create_temp_d3d11_video_device() else {
        return Vec::new();
    };
    let va = probe_d3d11va(&dev);
    let mut out = Vec::new();
    for codec in [Codec::Av1, Codec::Hevc, Codec::H264] {
        if va.supports(codec) && has_hardware_mft(codec) {
            out.push(codec);
        }
    }
    out
}

fn has_hardware_mft(codec: Codec) -> bool {
    unsafe {
        if MFStartup(MF_VERSION, MFSTARTUP_LITE).is_err() {
            return false;
        }
        let in_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: mf_input_subtype(codec),
        };
        let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
        let ok = MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            flags,
            Some(&in_info),
            None,
            &mut activates,
            &mut count,
        )
        .is_ok()
            && count > 0;
        if !activates.is_null() {
            let slice = std::slice::from_raw_parts_mut(activates, count as usize);
            for a in slice.iter_mut() {
                drop(a.take());
            }
            CoTaskMemFree(Some(activates.cast()));
        }
        let _ = MFShutdown();
        ok
    }
}

struct MfGuard;
impl Drop for MfGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

/// Windows Media Foundation hardware video decoder (`IMFDXGIDeviceManager` + D3D11VA).
pub struct MfD3D11Decoder {
    codec: Codec,
    width: u32,
    height: u32,
    transform: IMFTransform,
    _dxgi_mgr: IMFDXGIDeviceManager,
    d3d11: ID3D11Device,
    d3d11_ctx: ID3D11DeviceContext,
    out_ring: [Option<ID3D11Texture2D>; 2],
    ring_idx: usize,
    provides_samples: bool,
    min_out_size: u32,
    _mf: MfGuard,
}

unsafe impl Send for MfD3D11Decoder {}

impl MfD3D11Decoder {
    pub fn new(
        codec: Codec,
        width: u32,
        height: u32,
        shared_device: Option<ID3D11Device>,
    ) -> Result<Self> {
        let w = (width & !1).max(64);
        let h = (height & !1).max(64);
        let d3d11 = match shared_device {
            Some(d) => {
                unsafe {
                    if let Ok(mt) = d.cast::<ID3D11Multithread>() {
                        let _ = mt.SetMultithreadProtected(true);
                    }
                }
                d
            }
            None => create_temp_d3d11_video_device()?,
        };
        let va = probe_d3d11va(&d3d11);
        if !va.supports(codec) {
            bail!("D3D11VA GPU adapter does not support NV12 profile for {codec:?}");
        }
        let d3d11_ctx = unsafe { d3d11.GetImmediateContext().context("GetImmediateContext")? };

        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_LITE).context("MFStartup")?;
            let mf_guard = MfGuard;

            let in_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: mf_input_subtype(codec),
            };
            let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_DECODER,
                flags,
                Some(&in_info),
                None,
                &mut activates,
                &mut count,
            )
            .context("MFTEnumEx video decoder")?;

            let mut activated: Option<IMFTransform> = None;
            if !activates.is_null() {
                let slice = std::slice::from_raw_parts_mut(activates, count as usize);
                for item in slice.iter_mut() {
                    if activated.is_none() {
                        if let Some(act) = item.as_ref() {
                            if let Ok(t) = act.ActivateObject::<IMFTransform>() {
                                activated = Some(t);
                            }
                        }
                    }
                    drop(item.take());
                }
                CoTaskMemFree(Some(activates.cast()));
            }
            let transform = activated
                .with_context(|| format!("no hardware MF D3D11VA decoder MFT for {codec:?}"))?;

            if let Ok(attrs) = transform.GetAttributes() {
                if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
                }
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }

            let mut token = 0u32;
            let mut mgr = None;
            MFCreateDXGIDeviceManager(&mut token, &mut mgr)
                .context("MFCreateDXGIDeviceManager")?;
            let dxgi_mgr = mgr.context("null IMFDXGIDeviceManager")?;
            dxgi_mgr
                .ResetDevice(&d3d11, token)
                .context("IMFDXGIDeviceManager::ResetDevice")?;

            transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, dxgi_mgr.as_raw() as usize)
                .context("MFT_MESSAGE_SET_D3D_MANAGER")?;

            let in_type = MFCreateMediaType().context("MFCreateMediaType input")?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &mf_input_subtype(codec))?;
            let frame_size = ((w as u64) << 32) | (h as u64);
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            transform
                .SetInputType(0, &in_type, 0)
                .context("MFT SetInputType")?;

            select_nv12_output_type(&transform, w, h)?;

            let out_info = transform
                .GetOutputStreamInfo(0)
                .context("MFT GetOutputStreamInfo")?;
            let provides_samples =
                (out_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;
            let min_out_size = out_info.cbSize.max((w * h * 3) / 2);

            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .context("MFT BEGIN_STREAMING")?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .context("MFT START_OF_STREAM")?;

            tracing::info!("Windows D3D11VA/MF decoder initialized ({codec:?} {w}x{h})");
            Ok(Self {
                codec,
                width: w,
                height: h,
                transform,
                _dxgi_mgr: dxgi_mgr,
                d3d11,
                d3d11_ctx,
                out_ring: [None, None],
                ring_idx: 0,
                provides_samples,
                min_out_size,
                _mf: mf_guard,
            })
        }
    }

    fn ensure_ring_tex(&mut self, w: u32, h: u32) -> Result<ID3D11Texture2D> {
        let slot = self.ring_idx % self.out_ring.len();
        self.ring_idx = self.ring_idx.wrapping_add(1);
        let recreate = match &self.out_ring[slot] {
            Some(tex) => unsafe {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut desc);
                desc.Width != w || desc.Height != h
            },
            None => true,
        };
        if recreate {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            unsafe {
                self.d3d11
                    .CreateTexture2D(&desc, None, Some(&mut tex))
                    .context("CreateTexture2D MF NV12 SRV")?;
            }
            self.out_ring[slot] = tex;
        }
        self.out_ring[slot]
            .clone()
            .context("MF NV12 ring texture missing")
    }

    fn drain_outputs(&mut self) -> Result<Option<DecodedFrame>> {
        let mut latest: Option<DecodedFrame> = None;
        for _ in 0..8 {
            unsafe {
                let pre_sample = if self.provides_samples {
                    None
                } else {
                    let s = MFCreateSample()?;
                    let b = MFCreateMemoryBuffer(self.min_out_size)?;
                    s.AddBuffer(&b)?;
                    Some(s)
                };
                let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(pre_sample),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let res = self.transform.ProcessOutput(0, &mut out_buf, &mut status);
                let out_sample = ManuallyDrop::take(&mut out_buf[0].pSample);
                let _out_events = ManuallyDrop::take(&mut out_buf[0].pEvents);

                match res {
                    Ok(()) => {
                        if let Some(sample) = out_sample {
                            if let Ok(Some(f)) = self.extract_sample(&sample) {
                                latest = Some(f);
                            }
                        }
                        if (out_buf[0].dwStatus & (MFT_OUTPUT_DATA_BUFFER_INCOMPLETE.0 as u32)) == 0
                            && latest.is_some()
                        {
                            // Keep draining in case low-latency decoded multiple frames,
                            // break when NEED_MORE_INPUT arrives.
                            continue;
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        select_nv12_output_type(&self.transform, self.width, self.height)?;
                        continue;
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) => bail!("MF ProcessOutput failed: {e:?}"),
                }
            }
        }
        Ok(latest)
    }

    unsafe fn extract_sample(&mut self, sample: &IMFSample) -> Result<Option<DecodedFrame>> {
        let buf = sample.ConvertToContiguousBuffer().ok();
        let first_buf = if sample.GetBufferCount().unwrap_or(0) > 0 {
            sample.GetBufferByIndex(0).ok()
        } else {
            None
        };
        let mbuf = first_buf.or(buf).context("MF sample has no buffer")?;

        let (mut w, mut h) = ((self.width & !1).max(2), (self.height & !1).max(2));
        if let Ok(out_mt) = self.transform.GetOutputCurrentType(0) {
            if let Ok(fs) = out_mt.GetUINT64(&MF_MT_FRAME_SIZE) {
                let mw = ((fs >> 32) as u32) & !1;
                let mh = (fs as u32) & !1;
                if mw >= 2 && mh >= 2 {
                    w = mw;
                    h = mh;
                }
            }
        }

        if let Ok(dxgi_buf) = mbuf.cast::<IMFDXGIBuffer>() {
            let mut raw_tex: *mut std::ffi::c_void = std::ptr::null_mut();
            if dxgi_buf
                .GetResource(&ID3D11Texture2D::IID, &mut raw_tex)
                .is_ok()
                && !raw_tex.is_null()
            {
                let src_tex = ID3D11Texture2D::from_raw(raw_tex);
                let sub = dxgi_buf.GetSubresourceIndex().unwrap_or(0);
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                src_tex.GetDesc(&mut desc);
                if desc.Format == DXGI_FORMAT_NV12 {
                    let cw = w.min(desc.Width) & !1;
                    let ch = h.min(desc.Height) & !1;
                    if cw >= 2 && ch >= 2 {
                        let dst_tex = self.ensure_ring_tex(cw, ch)?;
                        let src_box = D3D11_BOX {
                            left: 0,
                            top: 0,
                            front: 0,
                            right: cw,
                            bottom: ch,
                            back: 1,
                        };
                        self.d3d11_ctx.CopySubresourceRegion(
                            &dst_tex,
                            0,
                            0,
                            0,
                            0,
                            &src_tex,
                            sub,
                            Some(&src_box),
                        );
                        return Ok(Some(DecodedFrame::D3D11Nv12(D3D11Nv12Frame {
                            texture: dst_tex,
                            subresource_index: 0,
                            width: cw,
                            height: ch,
                        })));
                    }
                }
            }
        }

        // Software memory buffer fallback (tightly packed NV12).
        let mut ptr = std::ptr::null_mut();
        let mut cur_len = 0u32;
        mbuf.Lock(&mut ptr, None, Some(&mut cur_len))?;
        let need_y = (w * h) as usize;
        let need_uv = (w * h / 2) as usize;
        let res = if !ptr.is_null() && (cur_len as usize) >= need_y + need_uv {
            let slice = std::slice::from_raw_parts(ptr, need_y + need_uv);
            Ok(Some(DecodedFrame::Nv12(Nv12Frame {
                width: w,
                height: h,
                y_stride: w,
                uv_stride: w,
                y: slice[..need_y].to_vec(),
                uv: slice[need_y..need_y + need_uv].to_vec(),
            })))
        } else {
            Ok(None)
        };
        let _ = mbuf.Unlock();
        res
    }
}

unsafe fn select_nv12_output_type(transform: &IMFTransform, w: u32, h: u32) -> Result<()> {
    for i in 0..32u32 {
        let Ok(mt) = transform.GetOutputAvailableType(0, i) else {
            break;
        };
        if mt.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
            if transform.SetOutputType(0, &mt, 0).is_ok() {
                return Ok(());
            }
        }
    }
    let mt = MFCreateMediaType()?;
    mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
    mt.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | (h as u64))?;
    transform
        .SetOutputType(0, &mt, 0)
        .context("MFT SetOutputType(NV12)")
}

impl VideoDecoder for MfD3D11Decoder {
    fn name(&self) -> &'static str {
        "Windows D3D11VA (MF)"
    }

    fn codec(&self) -> Codec {
        self.codec
    }

    fn decode_raw(&mut self, packet: &[u8], pts_us: u64) -> Result<Option<DecodedFrame>> {
        if packet.is_empty() {
            return Ok(None);
        }
        unsafe {
            let buf = MFCreateMemoryBuffer(packet.len() as u32)?;
            let mut ptr = std::ptr::null_mut();
            let lock_res = buf.Lock(&mut ptr, None, None);
            if lock_res.is_ok() && !ptr.is_null() {
                std::ptr::copy_nonoverlapping(packet.as_ptr(), ptr, packet.len());
                let _ = buf.Unlock();
                let _ = buf.SetCurrentLength(packet.len() as u32);
            } else {
                bail!("MF input buffer Lock failed");
            }
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime((pts_us * 10) as i64)?;

            let mut pre_frame = None;
            if let Err(e) = self.transform.ProcessInput(0, &sample, 0) {
                if e.code() == MF_E_NOTACCEPTING {
                    pre_frame = self.drain_outputs()?;
                    self.transform
                        .ProcessInput(0, &sample, 0)
                        .context("MF ProcessInput retry")?;
                } else {
                    bail!("MF ProcessInput failed: {e:?}");
                }
            }
            let post = self.drain_outputs()?;
            Ok(post.or(pre_frame))
        }
    }

    fn decode(&mut self, packet: &[u8], pts_us: u64) -> Result<Option<BgraFrame>> {
        match self.decode_raw(packet, pts_us)? {
            Some(DecodedFrame::Nv12(nv)) => Ok(Some(nv12_to_bgra(
                &nv.y,
                nv.y_stride,
                &nv.uv,
                nv.uv_stride,
                nv.width,
                nv.height,
            )?)),
            Some(DecodedFrame::Bgra(b)) => Ok(Some(b)),
            _ => Ok(None),
        }
    }
}
