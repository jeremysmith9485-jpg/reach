//! Software H.264 encoder via OpenH264 (used on Linux hosts when hardware NVENC/VA-API is unavailable).

use anyhow::{Context, Result};
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, FrameType, RateControlMode, UsageType};
use openh264::formats::YUVSlices;
use openh264::OpenH264API;
use yuv::{
    bgra_to_yuv420, BufferStoreMut, YuvConversionMode, YuvPlanarImageMut, YuvRange,
    YuvStandardMatrix,
};

pub struct OpenH264Encoder {
    encoder: Encoder,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u64,
    first_frame: bool,
    y_buf: Vec<u8>,
    u_buf: Vec<u8>,
    v_buf: Vec<u8>,
    flip_buf: Vec<u8>,
}

impl OpenH264Encoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_bps: u64) -> Result<Self> {
        let w = (width & !1).max(64);
        let h = (height & !1).max(64);
        let fps = fps.clamp(15, 240);
        let bps = bitrate_bps.clamp(500_000, 120_000_000);
        let encoder = build_encoder(fps, bps)?;
        let y_len = (w as usize) * (h as usize);
        let uv_len = ((w as usize) / 2) * ((h as usize) / 2);
        Ok(Self {
            encoder,
            width: w,
            height: h,
            fps,
            bitrate_bps: bps,
            first_frame: true,
            y_buf: vec![0u8; y_len],
            u_buf: vec![0u8; uv_len],
            v_buf: vec![0u8; uv_len],
            flip_buf: Vec::new(),
        })
    }

    pub fn set_bitrate(&mut self, bps: u64) {
        let clamped = bps.clamp(500_000, 120_000_000);
        let diff = self.bitrate_bps.abs_diff(clamped);
        if diff * 100 >= self.bitrate_bps.max(1) * 15 {
            if let Ok(enc) = build_encoder(self.fps, clamped) {
                self.encoder = enc;
                self.bitrate_bps = clamped;
                self.first_frame = true;
            }
        }
    }

    pub fn encode_bgra(
        &mut self,
        bgra: &[u8],
        stride: usize,
        width: u32,
        height: u32,
        y_inverted: bool,
        force_keyframe: bool,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        let w = (width & !1).max(64);
        let h = (height & !1).max(64);
        if w != self.width || h != self.height {
            self.width = w;
            self.height = h;
            let y_len = (w as usize) * (h as usize);
            let uv_len = ((w as usize) / 2) * ((h as usize) / 2);
            self.y_buf.resize(y_len, 0);
            self.u_buf.resize(uv_len, 0);
            self.v_buf.resize(uv_len, 0);
            self.encoder = build_encoder(self.fps, self.bitrate_bps)?;
            self.first_frame = true;
        }

        let row_bytes = (w as usize) * 4;
        anyhow::ensure!(stride >= row_bytes, "BGRA stride {stride} < row_bytes {row_bytes}");
        anyhow::ensure!(bgra.len() >= stride * (h as usize), "BGRA buffer truncated");

        let (src_slice, src_stride) = if y_inverted {
            self.flip_buf.resize(row_bytes * (h as usize), 0);
            for y in 0..(h as usize) {
                let src_y = (h as usize) - 1 - y;
                let src_row = &bgra[src_y * stride..src_y * stride + row_bytes];
                let dst_row = &mut self.flip_buf[y * row_bytes..(y + 1) * row_bytes];
                dst_row.copy_from_slice(src_row);
            }
            (self.flip_buf.as_slice(), row_bytes as u32)
        } else {
            (bgra, stride as u32)
        };

        let mut planar = YuvPlanarImageMut {
            y_plane: BufferStoreMut::Borrowed(&mut self.y_buf),
            y_stride: w,
            u_plane: BufferStoreMut::Borrowed(&mut self.u_buf),
            u_stride: w / 2,
            v_plane: BufferStoreMut::Borrowed(&mut self.v_buf),
            v_stride: w / 2,
            width: w,
            height: h,
        };
        bgra_to_yuv420(
            &mut planar,
            src_slice,
            src_stride,
            YuvRange::Limited,
            YuvStandardMatrix::Bt709,
            YuvConversionMode::Balanced,
        )
        .map_err(|e| anyhow::anyhow!("bgra_to_yuv420 failed: {e:?}"))?;

        if force_keyframe || self.first_frame {
            self.encoder.force_intra_frame();
            self.first_frame = false;
        }

        let yuv_slices = YUVSlices::new(
            (&self.y_buf, &self.u_buf, &self.v_buf),
            (w as usize, h as usize),
            (w as usize, (w / 2) as usize, (w / 2) as usize),
        );
        let bs = self
            .encoder
            .encode(&yuv_slices)
            .context("OpenH264 encode")?;
        let is_key = matches!(bs.frame_type(), FrameType::IDR | FrameType::I);
        out.clear();
        bs.write_vec(out);
        Ok(is_key)
    }
}

fn build_encoder(fps: u32, bps: u64) -> Result<Encoder> {
    let cfg = EncoderConfig::new()
        .bitrate(BitRate::from_bps(bps.min(u32::MAX as u64) as u32))
        .max_frame_rate(FrameRate::from_hz(fps as f32))
        .usage_type(UsageType::ScreenContentRealTime)
        .rate_control_mode(RateControlMode::Bitrate)
        .skip_frames(false);
    Encoder::with_api_config(OpenH264API::from_source(), cfg).context("init OpenH264 encoder")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h264_sw::OpenH264Decoder;
    use crate::VideoDecoder;

    #[test]
    fn openh264_encode_decode_roundtrip() {
        let (w, h) = (320u32, 180u32);
        let mut enc = OpenH264Encoder::new(w, h, 60, 4_000_000).unwrap();
        let mut dec = OpenH264Decoder::new().unwrap();
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        let mut bitstream = Vec::new();
        let mut decoded = 0u32;

        for f in 0..5u32 {
            for y in 0..h {
                for x in 0..w {
                    let i = ((y * w + x) * 4) as usize;
                    bgra[i] = ((x + f * 25) % 255) as u8;
                    bgra[i + 1] = ((y * 2) % 255) as u8;
                    bgra[i + 2] = 180;
                    bgra[i + 3] = 255;
                }
            }
            let key = enc
                .encode_bgra(&bgra, (w * 4) as usize, w, h, f == 2, f == 0, &mut bitstream)
                .unwrap();
            if f == 0 {
                assert!(key, "first frame must be keyframe");
            }
            assert!(!bitstream.is_empty());
            if let Some(frame) = dec.decode(&bitstream, (f as u64) * 16_667).unwrap() {
                assert_eq!((frame.width, frame.height), (w, h));
                decoded += 1;
            }
        }
        assert!(decoded >= 4, "expected >=4 decoded frames, got {decoded}");
    }
}
