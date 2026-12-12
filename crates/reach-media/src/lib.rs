//! Video decoders for Reach (hardware NVDEC via runtime `dlopen`, plus software OpenH264 fallback).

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

pub trait VideoDecoder: Send {
    fn name(&self) -> &'static str;
    fn codec(&self) -> Codec;
    /// Feed one complete encoded frame (Annex B for H.264/HEVC, OBU for AV1).
    fn decode(&mut self, packet: &[u8], pts_us: u64) -> Result<Option<BgraFrame>>;
}

/// Create the best available decoder for `codec` (NVDEC hardware first, OpenH264 fallback for H.264).
pub fn create_decoder(codec: Codec) -> Result<Box<dyn VideoDecoder>> {
    match nvdec::NvdecDecoder::new(codec) {
        Ok(dec) => return Ok(Box::new(dec)),
        Err(e) => {
            tracing::warn!("NVDEC unavailable for {codec:?}: {e:#}");
        }
    }
    if codec == Codec::H264 {
        let dec = h264_sw::OpenH264Decoder::new()?;
        tracing::info!("using software OpenH264 fallback decoder");
        return Ok(Box::new(dec));
    }
    anyhow::bail!("no decoder available for {codec:?} (NVDEC failed and software fallback only supports H264)")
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
