//! Pure-Rust software H.264 decoder via OpenH264 (used automatically when hardware decode is unavailable).

use anyhow::{Context, Result};
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use reach_proto::control::Codec;

use crate::{BgraFrame, VideoDecoder};

pub struct OpenH264Decoder {
    inner: Decoder,
}

impl OpenH264Decoder {
    pub fn new() -> Result<Self> {
        let inner = Decoder::new().context("initialize OpenH264 decoder")?;
        Ok(Self { inner })
    }
}

impl VideoDecoder for OpenH264Decoder {
    fn name(&self) -> &'static str {
        "OpenH264 (CPU)"
    }

    fn codec(&self) -> Codec {
        Codec::H264
    }

    fn decode(&mut self, packet: &[u8], _pts_us: u64) -> Result<Option<BgraFrame>> {
        let Some(yuv_img) = self.inner.decode(packet).context("OpenH264 decode")? else {
            return Ok(None);
        };
        let (w, h) = yuv_img.dimensions();
        let (ys, us, vs) = yuv_img.strides();
        let planar = yuv::YuvPlanarImage {
            y_plane: yuv_img.y(),
            y_stride: ys as u32,
            u_plane: yuv_img.u(),
            u_stride: us as u32,
            v_plane: yuv_img.v(),
            v_stride: vs as u32,
            width: w as u32,
            height: h as u32,
        };
        let stride = w * 4;
        let mut data = vec![0u8; stride * h];
        yuv::yuv420_to_bgra(
            &planar,
            &mut data,
            stride as u32,
            yuv::YuvRange::Limited,
            yuv::YuvStandardMatrix::Bt709,
        )
        .map_err(|e| anyhow::anyhow!("yuv420_to_bgra failed: {e:?}"))?;
        Ok(Some(BgraFrame {
            width: w as u32,
            height: h as u32,
            stride,
            data,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openh264_initializes_cleanly() {
        let mut dec = OpenH264Decoder::new().expect("OpenH264 init");
        assert_eq!(dec.codec(), Codec::H264);
        // Empty / invalid SPS shouldn't panic; returns None or Err gracefully.
        let _ = dec.decode(&[0, 0, 0, 1, 0x09, 0x10], 0);
    }
}
