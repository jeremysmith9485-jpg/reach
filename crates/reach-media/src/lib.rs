//! Video decoders for Reach (hardware NVDEC via runtime `dlopen`, plus software OpenH264 fallback).

#[cfg(windows)]
pub mod amf_dec;
pub mod audio;
pub mod h264_sw;
pub mod nvdec;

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

pub trait VideoDecoder: Send {
    fn name(&self) -> &'static str;
    fn codec(&self) -> Codec;
    /// Feed one complete encoded frame (Annex B for H.264/HEVC, OBU for AV1).
    fn decode(&mut self, packet: &[u8], pts_us: u64) -> Result<Option<BgraFrame>>;
}

/// Create the best available decoder for `codec`, hinting stream dimensions for AMF.
pub fn create_decoder_with_size(
    codec: Codec,
    width: u32,
    height: u32,
) -> Result<Box<dyn VideoDecoder>> {
    match nvdec::NvdecDecoder::new(codec) {
        Ok(dec) => return Ok(Box::new(dec)),
        Err(e) => {
            tracing::debug!("NVDEC unavailable for {codec:?}: {e:#}");
        }
    }
    #[cfg(windows)]
    match amf_dec::AmfDecoder::new(codec, width, height) {
        Ok(dec) => return Ok(Box::new(dec)),
        Err(e) => {
            tracing::warn!("AMF decoder unavailable for {codec:?}: {e:#}");
        }
    }
    #[cfg(not(windows))]
    let _ = (width, height);

    if codec == Codec::H264 {
        let dec = h264_sw::OpenH264Decoder::new()?;
        tracing::info!("using software OpenH264 fallback decoder");
        return Ok(Box::new(dec));
    }
    anyhow::bail!(
        "no hardware or software decoder available for {codec:?} (fallback only supports H264)"
    )
}

/// Create the best available decoder for `codec` (NVDEC -> AMF -> OpenH264 fallback).
pub fn create_decoder(codec: Codec) -> Result<Box<dyn VideoDecoder>> {
    create_decoder_with_size(codec, 1920, 1080)
}

/// Probe locally decodable codecs in preference order `[Av1, Hevc, H264]`.
pub fn supported_client_codecs() -> Vec<Codec> {
    let nv = nvdec::probe();
    #[cfg(windows)]
    let amf = amf_dec::supported_codecs();
    #[cfg(not(windows))]
    let amf: Vec<Codec> = Vec::new();

    let mut codecs = Vec::new();
    for c in [Codec::Av1, Codec::Hevc, Codec::H264] {
        if nv.supports(c) || amf.contains(&c) || c == Codec::H264 {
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
}
