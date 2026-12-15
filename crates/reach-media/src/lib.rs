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

/// Decoded frame in semi-planar P010 10-bit 4:2:0 format (little-endian `u16` per sample,
/// 10 MSBs aligned in upper bits `[15:6]`).
#[derive(Clone)]
pub struct P010Frame {
    pub width: u32,
    pub height: u32,
    pub y_stride: u32,
    pub uv_stride: u32,
    pub y: Vec<u8>,
    pub uv: Vec<u8>,
    pub is_hdr_pq: bool,
}

impl P010Frame {
    /// Convert this P010 frame (BT.2020 PQ or BT.709) into tightly-packed BGRA8 (tone-mapped to sRGB).
    pub fn to_bgra(&self) -> Result<BgraFrame> {
        p010_to_bgra(
            &self.y,
            self.y_stride,
            &self.uv,
            self.uv_stride,
            self.width,
            self.height,
            self.is_hdr_pq,
        )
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

/// Decoded 10-bit P010 frame resident directly on a Windows `ID3D11Texture2D`.
#[cfg(windows)]
#[derive(Clone)]
pub struct D3D11P010Frame {
    pub texture: ID3D11Texture2D,
    pub subresource_index: u32,
    pub width: u32,
    pub height: u32,
    pub is_hdr_pq: bool,
}

#[cfg(windows)]
unsafe impl Send for D3D11P010Frame {}

/// Decoded video frame yielded by [`VideoDecoder::decode_raw`].
#[derive(Clone)]
pub enum DecodedFrame {
    Bgra(BgraFrame),
    Nv12(Nv12Frame),
    P010(P010Frame),
    GpuNv12(GpuNv12Slot),
    #[cfg(windows)]
    D3D11Nv12(D3D11Nv12Frame),
    #[cfg(windows)]
    D3D11P010(D3D11P010Frame),
}

impl DecodedFrame {
    pub fn width(&self) -> u32 {
        match self {
            Self::Bgra(f) => f.width,
            Self::Nv12(f) => f.width,
            Self::P010(f) => f.width,
            Self::GpuNv12(s) => s.width,
            #[cfg(windows)]
            Self::D3D11Nv12(f) => f.width,
            #[cfg(windows)]
            Self::D3D11P010(f) => f.width,
        }
    }

    pub fn height(&self) -> u32 {
        match self {
            Self::Bgra(f) => f.height,
            Self::Nv12(f) => f.height,
            Self::P010(f) => f.height,
            Self::GpuNv12(s) => s.height,
            #[cfg(windows)]
            Self::D3D11Nv12(f) => f.height,
            #[cfg(windows)]
            Self::D3D11P010(f) => f.height,
        }
    }

    pub fn is_10bit(&self) -> bool {
        match self {
            Self::P010(_) => true,
            #[cfg(windows)]
            Self::D3D11P010(_) => true,
            _ => false,
        }
    }

    pub fn into_bgra(self) -> Result<BgraFrame> {
        match self {
            Self::Bgra(f) => Ok(f),
            Self::Nv12(f) => f.to_bgra(),
            Self::P010(f) => f.to_bgra(),
            Self::GpuNv12(_) => {
                anyhow::bail!("cannot convert GPU-resident GpuNv12 frame directly to CPU BgraFrame")
            }
            #[cfg(windows)]
            Self::D3D11Nv12(_) | Self::D3D11P010(_) => {
                anyhow::bail!("cannot convert GPU-resident D3D11 frame directly to CPU BgraFrame")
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

/// Create the best available Windows decoder sharing `d3d11_device` when supplied,
/// optionally requesting 10-bit P010 output for HDR10 streams.
#[cfg(windows)]
pub fn create_decoder_with_d3d11_hdr(
    codec: Codec,
    width: u32,
    height: u32,
    d3d11_device: Option<ID3D11Device>,
    hdr_p010: bool,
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
            match amf_dec::AmfDecoder::new_with_device_hdr(codec, width, height, dev, hdr_p010) {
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
        match amf_dec::AmfDecoder::new_with_device_hdr(codec, width, height, dev, hdr_p010) {
            Ok(dec) => return Ok(Box::new(dec)),
            Err(e) => tracing::debug!("AMF zero-copy unavailable for {codec:?}: {e:#}"),
        }
    } else {
        match amf_dec::AmfDecoder::new_hdr(codec, width, height, hdr_p010) {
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

/// Create the best available Windows decoder sharing `d3d11_device` when supplied.
#[cfg(windows)]
pub fn create_decoder_with_d3d11(
    codec: Codec,
    width: u32,
    height: u32,
    d3d11_device: Option<ID3D11Device>,
) -> Result<Box<dyn VideoDecoder>> {
    create_decoder_with_d3d11_hdr(codec, width, height, d3d11_device, false)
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

#[inline]
fn pq_eotf(e: f32) -> f32 {
    const M1: f32 = 2610.0 / 16384.0;
    const M2: f32 = 2523.0 / 4096.0 * 128.0;
    const C1: f32 = 3424.0 / 4096.0;
    const C2: f32 = 2413.0 / 4096.0 * 32.0;
    const C3: f32 = 2392.0 / 4096.0 * 32.0;
    let ep = e.clamp(0.0, 1.0).powf(1.0 / M2);
    let num = (ep - C1).max(0.0);
    let den = (C2 - C3 * ep).max(1e-5);
    (num / den).powf(1.0 / M1) * 10000.0
}

#[inline]
fn linear_to_srgb(x: f32) -> u8 {
    let v = x.clamp(0.0, 1.0);
    let s = if v <= 0.0031308 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    };
    (s.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

/// Convert a 10-bit P010 image (little-endian `u16` upper-10-bit samples, limited range)
/// into `BgraFrame`, applying BT.2020 ST.2084 PQ EOTF + BT.709 gamut/tone mapping when `is_hdr_pq`.
pub fn p010_to_bgra(
    y_plane: &[u8],
    y_stride: u32,
    uv_plane: &[u8],
    uv_stride: u32,
    width: u32,
    height: u32,
    is_hdr_pq: bool,
) -> Result<BgraFrame> {
    let w = width as usize;
    let h = height as usize;
    anyhow::ensure!(w > 0 && h > 0, "invalid P010 dimensions {width}x{height}");
    let ys = y_stride as usize;
    let uvs = uv_stride as usize;
    anyhow::ensure!(y_plane.len() >= ys * h, "P010 Y plane too small");
    anyhow::ensure!(uv_plane.len() >= uvs * (h / 2).max(1), "P010 UV plane too small");

    let bgra_stride = w * 4;
    let mut data = vec![0u8; bgra_stride * h];
    for row in 0..h {
        let y_row = &y_plane[row * ys..];
        let uv_row = &uv_plane[(row / 2) * uvs..];
        let dst = &mut data[row * bgra_stride..(row + 1) * bgra_stride];
        for col in 0..w {
            let yi = col * 2;
            let uvi = (col & !1) * 2;
            let y10 = (u16::from_le_bytes([y_row[yi], y_row[yi + 1]]) >> 6) as f32;
            let cb10 = (u16::from_le_bytes([uv_row[uvi], uv_row[uvi + 1]]) >> 6) as f32;
            let cr10 = (u16::from_le_bytes([uv_row[uvi + 2], uv_row[uvi + 3]]) >> 6) as f32;

            // Limited-range 10-bit: Y in [64..940], Cb/Cr centered at 512 in [64..960].
            let y_norm = ((y10 - 64.0) / 876.0).clamp(0.0, 1.0);
            let cb = (cb10 - 512.0) / 896.0;
            let cr = (cr10 - 512.0) / 896.0;

            let (r_out, g_out, b_out) = if is_hdr_pq {
                // BT.2020 YCbCr -> non-linear PQ R'G'B'
                let r_pq = (y_norm + 1.4746 * cr).clamp(0.0, 1.0);
                let g_pq = (y_norm - 0.16455 * cb - 0.57135 * cr).clamp(0.0, 1.0);
                let b_pq = (y_norm + 1.8814 * cb).clamp(0.0, 1.0);
                // PQ -> linear nits -> normalized to 200-nit SDR white + Reinhard tone-map
                let r_n = pq_eotf(r_pq) / 200.0;
                let g_n = pq_eotf(g_pq) / 200.0;
                let b_n = pq_eotf(b_pq) / 200.0;
                // Linear BT.2020 -> BT.709 matrix
                let r709 = (1.6605 * r_n - 0.5876 * g_n - 0.0728 * b_n).max(0.0);
                let g709 = (-0.1246 * r_n + 1.1329 * g_n - 0.0083 * b_n).max(0.0);
                let b709 = (-0.0182 * r_n - 0.1006 * g_n + 1.1187 * b_n).max(0.0);
                (
                    linear_to_srgb(r709 / (1.0 + r709)),
                    linear_to_srgb(g709 / (1.0 + g709)),
                    linear_to_srgb(b709 / (1.0 + b709)),
                )
            } else {
                // BT.709 10-bit SDR -> BGRA8
                let r = (y_norm + 1.5748 * cr).clamp(0.0, 1.0);
                let g = (y_norm - 0.1873 * cb - 0.4681 * cr).clamp(0.0, 1.0);
                let b = (y_norm + 1.8556 * cb).clamp(0.0, 1.0);
                ((r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8)
            };

            let o = col * 4;
            dst[o] = b_out;
            dst[o + 1] = g_out;
            dst[o + 2] = r_out;
            dst[o + 3] = 255;
        }
    }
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

    #[test]
    fn p010_bt2020_pq_tonemap_to_bgra_maps_black_mid_white() {
        let (w, h) = (8u32, 4u32);
        let fill_u16 = |val10: u16, count: usize| -> Vec<u8> {
            let shifted = val10 << 6;
            shifted
                .to_le_bytes()
                .into_iter()
                .cycle()
                .take(count * 2)
                .collect()
        };
        let black = DecodedFrame::P010(P010Frame {
            width: w,
            height: h,
            y_stride: w * 2,
            uv_stride: w * 2,
            y: fill_u16(64, (w * h) as usize),
            uv: fill_u16(512, (w * h / 2) as usize),
            is_hdr_pq: true,
        });
        assert!(black.is_10bit());
        let bgra_black = black.into_bgra().unwrap();
        assert_eq!(bgra_black.data[3], 255);
        assert!(bgra_black.data[0] <= 2 && bgra_black.data[1] <= 2 && bgra_black.data[2] <= 2);

        let peak = DecodedFrame::P010(P010Frame {
            width: w,
            height: h,
            y_stride: w * 2,
            uv_stride: w * 2,
            y: fill_u16(940, (w * h) as usize),
            uv: fill_u16(512, (w * h / 2) as usize),
            is_hdr_pq: true,
        });
        let bgra_peak = peak.into_bgra().unwrap();
        assert!(bgra_peak.data[2] >= 245 && bgra_peak.data[1] >= 245 && bgra_peak.data[0] >= 245);
    }
}
