//! Video decoders for Reach (hardware NVDEC via runtime `dlopen`, plus software OpenH264 fallback).

#[cfg(windows)]
pub mod amf_dec;
pub mod audio;
pub mod h264_enc;
pub mod h264_sw;
#[cfg(windows)]
pub mod mf_dec;
pub mod nvdec;
pub mod presenter_assets;

#[cfg(windows)]
use windows::core::Interface;
#[cfg(windows)]
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
#[cfg(windows)]
use windows::Win32::Graphics::Dxgi::IDXGIDevice;

use anyhow::Result;
use reach_proto::control::Codec;

/// Decoded frame in little-endian BGRA8 layout (`[B, G, R, A]` bytes per pixel).
///
/// Matches both Windows `DXGI_FORMAT_B8G8R8A8_UNORM` and Wayland `wl_shm::Format::Xrgb8888`.
#[derive(Clone)]
pub struct BgraFrame {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub data: Vec<u8>,
}

impl BgraFrame {
    /// Convert little-endian BGRA8 into tightly-packed RGBA8 (alpha forced opaque).
    pub fn to_rgba_bytes(&self, out: &mut Vec<u8>) {
        let w = self.width as usize;
        let h = self.height as usize;
        out.resize(w * h * 4, 255);
        for y in 0..h {
            let src_row = &self.data[y * self.stride..y * self.stride + w * 4];
            let dst_row = &mut out[y * w * 4..(y + 1) * w * 4];
            for (src, dst) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
                dst[3] = 255;
            }
        }
    }
}

/// Decoded frame in semi-planar NV12 4:2:0 format (BT.709 limited range).
///
/// Used on Linux so GPU presenters upload 1.5 bytes/px directly and convert YUV->RGB in shaders.
#[derive(Clone)]
pub struct Nv12Frame {
    pub width: u32,
    pub height: u32,
    pub y_stride: u32,
    pub uv_stride: u32,
    pub y: Vec<u8>,
    pub uv: Vec<u8>,
}

impl Nv12Frame {
    /// Convert this NV12 frame into tightly-packed little-endian BGRA8.
    pub fn to_bgra(&self) -> Result<BgraFrame> {
        nv12_to_bgra(&self.y, self.y_stride, &self.uv, self.uv_stride, self.width, self.height)
    }
}

/// Metadata identifying a decoded NV12 frame sitting directly inside a shared CUDA/Vulkan GPU slot.
#[derive(Debug, Clone, Copy)]
pub struct GpuNv12Slot {
    pub slot_index: usize,
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub y_stride: u32,
    pub uv_offset: u64,
    pub uv_stride: u32,
}

/// Decoded NV12 frame resident directly on a Windows `ID3D11Texture2D`.
#[cfg(windows)]
#[derive(Clone)]
pub struct D3D11Nv12Frame {
    pub texture: ID3D11Texture2D,
    pub subresource_index: u32,
    pub width: u32,
    pub height: u32,
}

#[cfg(windows)]
unsafe impl Send for D3D11Nv12Frame {}

/// Decoded video frame yielded by [`VideoDecoder::decode_raw`].
#[derive(Clone)]
pub enum DecodedFrame {
    Bgra(BgraFrame),
    Nv12(Nv12Frame),
    GpuNv12(GpuNv12Slot),
    #[cfg(windows)]
    D3D11Nv12(D3D11Nv12Frame),
}

impl DecodedFrame {
    pub fn width(&self) -> u32 {
        match self {
            Self::Bgra(f) => f.width,
            Self::Nv12(f) => f.width,
            Self::GpuNv12(s) => s.width,
            #[cfg(windows)]
            Self::D3D11Nv12(f) => f.width,
        }
    }

    pub fn height(&self) -> u32 {
        match self {
            Self::Bgra(f) => f.height,
            Self::Nv12(f) => f.height,
            Self::GpuNv12(s) => s.height,
            #[cfg(windows)]
            Self::D3D11Nv12(f) => f.height,
        }
    }

    pub fn into_bgra(self) -> Result<BgraFrame> {
        match self {
            Self::Bgra(f) => Ok(f),
            Self::Nv12(f) => f.to_bgra(),
            Self::GpuNv12(_) => {
                anyhow::bail!("cannot convert GPU-resident GpuNv12 frame directly to CPU BgraFrame")
            }
            #[cfg(windows)]
            Self::D3D11Nv12(_) => {
                anyhow::bail!("cannot convert GPU-resident D3D11Nv12 frame directly to CPU BgraFrame")
            }
        }
    }
}

/// Exported Vulkan opaque-FD buffer target offered to a Linux GPU decoder for zero-copy writes.
#[cfg(target_os = "linux")]
pub struct ExternalNv12SlotDesc {
    pub slot_index: usize,
    pub fd: i32,
    pub mem_size: u64,
    pub width: u32,
    pub height: u32,
    pub y_stride: u32,
    pub uv_offset: u64,
    pub uv_stride: u32,
}

pub trait VideoDecoder: Send {
    fn name(&self) -> &'static str;
    fn codec(&self) -> Codec;
    /// Feed one complete encoded frame (Annex B for H.264/HEVC, OBU for AV1).
    fn decode(&mut self, packet: &[u8], pts_us: u64) -> Result<Option<BgraFrame>>;

    /// Decode and return a raw native frame (`GpuNv12` / `Nv12` / `Bgra`) when supported.
    fn decode_raw(&mut self, packet: &[u8], pts_us: u64) -> Result<Option<DecodedFrame>> {
        Ok(self.decode(packet, pts_us)?.map(DecodedFrame::Bgra))
    }

    /// Register exported Vulkan opaque-FD buffers so NVDEC copies decoded NV12 device-to-device.
    ///
    /// Returns `Ok(true)` if imported and active, `Ok(false)` if unsupported (caller closes FDs).
    #[cfg(target_os = "linux")]
    fn configure_external_nv12(
        &mut self,
        _generation: u64,
        _slots: Vec<ExternalNv12SlotDesc>,
        _free_slot_rx: std::sync::mpsc::Receiver<usize>,
    ) -> Result<bool> {
        Ok(false)
    }
}

/// Create the best available Windows decoder sharing `d3d11_device` when supplied.
#[cfg(windows)]
pub fn create_decoder_with_d3d11(
    codec: Codec,
    width: u32,
    height: u32,
    d3d11_device: Option<ID3D11Device>,
) -> Result<Box<dyn VideoDecoder>> {
    let vendor_id = d3d11_device.as_ref().and_then(|dev| unsafe {
        let dxgi_dev = dev.cast::<IDXGIDevice>().ok()?;
        let adapter = dxgi_dev.GetAdapter().ok()?;
        let desc = adapter.GetDesc().ok()?;
        Some(desc.VendorId)
    });

    // Prefer AMD AMF zero-copy on AMD GPUs before trying nvcuvid.dll.
    if vendor_id == Some(0x1002) {
        if let Some(dev) = d3d11_device.clone() {
            match amf_dec::AmfDecoder::new_with_device(codec, width, height, dev) {
                Ok(dec) => return Ok(Box::new(dec)),
                Err(e) => tracing::debug!("AMF zero-copy init failed for {codec:?}: {e:#}"),
            }
        }
    }

    match nvdec::NvdecDecoder::new(codec) {
        Ok(dec) => return Ok(Box::new(dec)),
        Err(e) => {
            tracing::debug!("NVDEC unavailable for {codec:?}: {e:#}");
        }
    }

    if let Some(dev) = d3d11_device.clone() {
        match amf_dec::AmfDecoder::new_with_device(codec, width, height, dev) {
            Ok(dec) => return Ok(Box::new(dec)),
            Err(e) => tracing::debug!("AMF zero-copy unavailable for {codec:?}: {e:#}"),
        }
    } else {
        match amf_dec::AmfDecoder::new(codec, width, height) {
            Ok(dec) => return Ok(Box::new(dec)),
            Err(e) => tracing::debug!("AMF decoder unavailable for {codec:?}: {e:#}"),
        }
    }

    match mf_dec::MfD3D11Decoder::new(codec, width, height, d3d11_device) {
        Ok(dec) => return Ok(Box::new(dec)),
        Err(e) => {
            tracing::warn!("Windows D3D11VA/MF decoder unavailable for {codec:?}: {e:#}");
        }
    }

    if codec == Codec::H264 {
        let dec = h264_sw::OpenH264Decoder::new()?;
        tracing::info!("using software OpenH264 fallback decoder");
        return Ok(Box::new(dec));
    }
    anyhow::bail!(
        "no hardware or software decoder available for {codec:?} (fallback only supports H264)"
    )
}

/// Create the best available decoder for `codec`, hinting stream dimensions for AMF/MF.
pub fn create_decoder_with_size(
    codec: Codec,
    width: u32,
    height: u32,
) -> Result<Box<dyn VideoDecoder>> {
    #[cfg(windows)]
    {
        return create_decoder_with_d3d11(codec, width, height, None);
    }
    #[cfg(not(windows))]
    {
        let _ = (width, height);
        match nvdec::NvdecDecoder::new(codec) {
            Ok(dec) => return Ok(Box::new(dec)),
            Err(e) => {
                tracing::debug!("NVDEC unavailable for {codec:?}: {e:#}");
            }
        }
        if codec == Codec::H264 {
            let dec = h264_sw::OpenH264Decoder::new()?;
            tracing::info!("using software OpenH264 fallback decoder");
            return Ok(Box::new(dec));
        }
        anyhow::bail!(
            "no hardware or software decoder available for {codec:?} (fallback only supports H264)"
        )
    }
}

/// Create the best available decoder for `codec` (NVDEC -> AMF -> MF D3D11VA -> OpenH264 fallback).
pub fn create_decoder(codec: Codec) -> Result<Box<dyn VideoDecoder>> {
    create_decoder_with_size(codec, 1920, 1080)
}

/// Probe locally decodable codecs in preference order `[Av1, Hevc, H264]`.
pub fn supported_client_codecs() -> Vec<Codec> {
    let nv = nvdec::probe();
    #[cfg(windows)]
    let (amf, mf) = (amf_dec::supported_codecs(), mf_dec::supported_codecs());
    #[cfg(not(windows))]
    let (amf, mf): (Vec<Codec>, Vec<Codec>) = (Vec::new(), Vec::new());

    let mut codecs = Vec::new();
    for c in [Codec::Av1, Codec::Hevc, Codec::H264] {
        if nv.supports(c) || amf.contains(&c) || mf.contains(&c) || c == Codec::H264 {
            codecs.push(c);
        }
    }
    codecs
}

/// Convert an NV12 image (BT.709 limited range) into `BgraFrame`.
pub fn nv12_to_bgra(
    y_plane: &[u8],
    y_stride: u32,
    uv_plane: &[u8],
    uv_stride: u32,
    width: u32,
    height: u32,
) -> Result<BgraFrame> {
    let img = yuv::YuvBiPlanarImage {
        y_plane,
        y_stride,
        uv_plane,
        uv_stride,
        width,
        height,
    };
    let bgra_stride = width as usize * 4;
    let mut data = vec![0u8; bgra_stride * height as usize];
    yuv::yuv_nv12_to_bgra(
        &img,
        &mut data,
        bgra_stride as u32,
        yuv::YuvRange::Limited,
        yuv::YuvStandardMatrix::Bt709,
        yuv::YuvConversionMode::Balanced,
    )
    .map_err(|e| anyhow::anyhow!("yuv_nv12_to_bgra failed: {e:?}"))?;
    Ok(BgraFrame { width, height, stride: bgra_stride, data })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_to_bgra_produces_expected_dimensions_and_opaque_alpha() {
        let (w, h) = (64u32, 32u32);
        let y = vec![16u8; (w * h) as usize]; // black in limited range
        let uv = vec![128u8; (w * h / 2) as usize];
        let frame = nv12_to_bgra(&y, w, &uv, w, w, h).unwrap();
        assert_eq!(frame.width, w);
        assert_eq!(frame.height, h);
        assert_eq!(frame.stride, (w * 4) as usize);
        assert_eq!(frame.data.len(), (w * h * 4) as usize);
        // Alpha should be 255 and RGB near 0.
        assert_eq!(frame.data[3], 255);
        assert!(frame.data[0] <= 2 && frame.data[1] <= 2 && frame.data[2] <= 2);
    }

    #[test]
    fn nv12_frame_to_bgra_roundtrip() {
        let (w, h) = (32u32, 16u32);
        let nv12 = Nv12Frame {
            width: w,
            height: h,
            y_stride: w,
            uv_stride: w,
            y: vec![235u8; (w * h) as usize], // white in limited range
            uv: vec![128u8; (w * h / 2) as usize],
        };
        let dec = DecodedFrame::Nv12(nv12);
        assert_eq!(dec.width(), w);
        assert_eq!(dec.height(), h);
        let bgra = dec.into_bgra().unwrap();
        assert_eq!(bgra.data[3], 255);
        assert!(bgra.data[0] >= 253 && bgra.data[1] >= 253 && bgra.data[2] >= 253);
    }
}
