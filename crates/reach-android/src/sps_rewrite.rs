//! Low-latency Annex-B SPS bitstream rewriter for H.264 and HEVC.
//!
//! Hardware decoders on Android (MediaCodec) often allocate 4-16 DPB frames and delay output
//! when `max_num_reorder_frames` / `max_dec_frame_buffering` are omitted or > 1 in the SPS.
//! This module strips emulation prevention bytes, patches the SPS to enforce 0 reorder frames
//! and DPB buffering = 1, re-inserts emulation prevention bytes, and passes all other NALs
//! (or unrecognized syntax) through unchanged.

use reach_proto::control::Codec;

/// Rewrite Annex-B bitstream in place / out vec to advertise zero reorder / DPB=1.
pub fn rewrite_annex_b_low_latency(codec: Codec, data: &[u8]) -> Vec<u8> {
    if codec == Codec::Av1 || data.is_empty() {
        return data.to_vec();
    }

    let nals = split_annex_b(data);
    if nals.is_empty() {
        return data.to_vec();
    }

    let mut out = Vec::with_capacity(data.len() + 32);
    for nal in nals {
        out.extend_from_slice(nal.start_code);
        let rewritten = match codec {
            Codec::H264 => {
                if !nal.body.is_empty() && (nal.body[0] & 0x1F) == 7 {
                    rewrite_h264_sps(nal.body)
                } else {
                    None
                }
            }
            Codec::Hevc => {
                if nal.body.len() >= 2 && ((nal.body[0] >> 1) & 0x3F) == 33 {
                    rewrite_hevc_sps(nal.body)
                } else {
                    None
                }
            }
            Codec::Av1 => None,
        };
        if let Some(patched) = rewritten {
            out.extend_from_slice(&patched);
        } else {
            out.extend_from_slice(nal.body);
        }
    }
    out
}

struct NalSlice<'a> {
    start_code: &'a [u8],
    body: &'a [u8],
}

fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                if i > from && data[i - 1] == 0 {
                    return Some((i - 1, 4));
                }
                return Some((i, 3));
            }
            if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                return Some((i, 4));
            }
        }
        i += 1;
    }
    None
}

fn split_annex_b(data: &[u8]) -> Vec<NalSlice<'_>> {
    let mut nals = Vec::new();
    let Some((first_pos, first_len)) = find_start_code(data, 0) else {
        return nals;
    };
    let mut sc_pos = first_pos;
    let mut sc_len = first_len;
    loop {
        let body_start = sc_pos + sc_len;
        if let Some((next_pos, next_len)) = find_start_code(data, body_start) {
            nals.push(NalSlice {
                start_code: &data[sc_pos..body_start],
                body: &data[body_start..next_pos],
            });
            sc_pos = next_pos;
            sc_len = next_len;
        } else {
            nals.push(NalSlice {
                start_code: &data[sc_pos..body_start],
                body: &data[body_start..],
            });
            break;
        }
    }
    nals
}

fn remove_epb(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len());
    let mut zeros = 0u32;
    for &b in src {
        if zeros == 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(b);
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    out
}

fn insert_epb(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len() + 8);
    let mut zeros = 0u32;
    for &b in src {
        if zeros == 2 && b <= 0x03 {
            out.push(0x03);
            zeros = 0;
        }
        out.push(b);
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn bit_pos(&self) -> usize {
        self.bit_pos
    }

    fn bits_left(&self) -> usize {
        (self.data.len() * 8).saturating_sub(self.bit_pos)
    }

    fn read_bit(&mut self) -> Option<u8> {
        if self.bit_pos >= self.data.len() * 8 {
            return None;
        }
        let byte = self.data[self.bit_pos / 8];
        let shift = 7 - (self.bit_pos % 8);
        self.bit_pos += 1;
        Some((byte >> shift) & 1)
    }

    fn read_bits(&mut self, n: usize) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | (self.read_bit()? as u32);
        }
        Some(v)
    }

    fn skip_bits(&mut self, n: usize) -> Option<()> {
        if self.bits_left() < n {
            return None;
        }
        self.bit_pos += n;
        Some(())
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut zeros = 0usize;
        while self.read_bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(zeros)?;
        Some(((1u32 << zeros) - 1).checked_add(suffix)?)
    }

    fn read_se(&mut self) -> Option<i32> {
        let code = self.read_ue()?;
        let val = ((code + 1) / 2) as i32;
        if code & 1 == 1 {
            Some(val)
        } else {
            Some(-val)
        }
    }

    fn rbsp_content_end(&self) -> usize {
        // Locate rbsp_trailing_bits (`1` followed by trailing `0`s in the final non-zero byte).
        let mut last_byte_idx = self.data.len();
        while last_byte_idx > 0 && self.data[last_byte_idx - 1] == 0 {
            last_byte_idx -= 1;
        }
        if last_byte_idx == 0 {
            return self.data.len() * 8;
        }
        let b = self.data[last_byte_idx - 1];
        let tz = b.trailing_zeros() as usize;
        (last_byte_idx - 1) * 8 + (7 - tz)
    }
}

struct BitWriter {
    bytes: Vec<u8>,
    cur_byte: u8,
    bit_count: u8,
}

impl BitWriter {
    fn new() -> Self {
        Self { bytes: Vec::new(), cur_byte: 0, bit_count: 0 }
    }

    fn write_bit(&mut self, bit: u8) {
        self.cur_byte = (self.cur_byte << 1) | (bit & 1);
        self.bit_count += 1;
        if self.bit_count == 8 {
            self.bytes.push(self.cur_byte);
            self.cur_byte = 0;
            self.bit_count = 0;
        }
    }

    fn write_bits(&mut self, val: u32, n: usize) {
        for i in (0..n).rev() {
            self.write_bit(((val >> i) & 1) as u8);
        }
    }

    fn write_ue(&mut self, val: u32) {
        if val == 0 {
            self.write_bit(1);
            return;
        }
        let code = val + 1;
        let bits = 32 - code.leading_zeros() as usize;
        let zeros = bits - 1;
        for _ in 0..zeros {
            self.write_bit(0);
        }
        self.write_bits(code, bits);
    }

    fn copy_bits_from(&mut self, data: &[u8], start_bit: usize, end_bit: usize) {
        let mut r = BitReader { data, bit_pos: start_bit };
        for _ in start_bit..end_bit {
            if let Some(b) = r.read_bit() {
                self.write_bit(b);
            }
        }
    }

    fn write_rbsp_trailing_bits(mut self) -> Vec<u8> {
        self.write_bit(1);
        while self.bit_count != 0 {
            self.write_bit(0);
        }
        self.bytes
    }
}

fn skip_h264_scaling_list(r: &mut BitReader<'_>, size: usize) -> Option<()> {
    let mut last_scale = 8i32;
    let mut next_scale = 8i32;
    for _ in 0..size {
        if next_scale != 0 {
            let delta = r.read_se()?;
            next_scale = (last_scale + delta + 256) % 256;
        }
        last_scale = if next_scale == 0 { last_scale } else { next_scale };
    }
    Some(())
}

fn skip_h264_hrd_parameters(r: &mut BitReader<'_>) -> Option<()> {
    let cpb_cnt_minus1 = r.read_ue()? as usize;
    r.skip_bits(8)?; // bit_rate_scale (4) + cpb_size_scale (4)
    for _ in 0..=cpb_cnt_minus1 {
        let _ = r.read_ue()?; // bit_rate_value_minus1
        let _ = r.read_ue()?; // cpb_size_value_minus1
        let _ = r.read_bit()?; // cbr_flag
    }
    r.skip_bits(20)?; // initial_cpb_removal_delay_length_minus1 (5) + cpb_removal_delay_length_minus1 (5) + dpb_output_delay_length_minus1 (5) + time_offset_length (5)
    Some(())
}

fn rewrite_h264_sps(nal_body: &[u8]) -> Option<Vec<u8>> {
    if nal_body.len() < 4 {
        return None;
    }
    let nal_header = nal_body[0];
    let rbsp = remove_epb(&nal_body[1..]);
    let mut r = BitReader::new(&rbsp);

    let profile_idc = r.read_bits(8)?;
    let _constraint_flags = r.read_bits(8)?;
    let _level_idc = r.read_bits(8)?;
    let _sps_id = r.read_ue()?;

    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma_format_idc = r.read_ue()?;
        if chroma_format_idc == 3 {
            let _separate_colour_plane_flag = r.read_bit()?;
        }
        let _bit_depth_luma_minus8 = r.read_ue()?;
        let _bit_depth_chroma_minus8 = r.read_ue()?;
        let _qpprime_y_zero_transform_bypass_flag = r.read_bit()?;
        if r.read_bit()? == 1 {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                if r.read_bit()? == 1 {
                    skip_h264_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }

    let _log2_max_frame_num_minus4 = r.read_ue()?;
    let pic_order_cnt_type = r.read_ue()?;
    if pic_order_cnt_type == 0 {
        let _log2_max_pic_order_cnt_lsb_minus4 = r.read_ue()?;
    } else if pic_order_cnt_type == 1 {
        let _delta_pic_order_always_zero_flag = r.read_bit()?;
        let _offset_for_non_ref_pic = r.read_se()?;
        let _offset_for_top_to_bottom_field = r.read_se()?;
        let cycle = r.read_ue()? as usize;
        for _ in 0..cycle {
            let _offset = r.read_se()?;
        }
    }

    let _max_num_ref_frames = r.read_ue()?;
    let _gaps_in_frame_num_value_allowed_flag = r.read_bit()?;
    let _pic_width_in_mbs_minus1 = r.read_ue()?;
    let _pic_height_in_map_units_minus1 = r.read_ue()?;
    let frame_mbs_only_flag = r.read_bit()?;
    if frame_mbs_only_flag == 0 {
        let _mb_adaptive_frame_field_flag = r.read_bit()?;
    }
    let _direct_8x8_inference_flag = r.read_bit()?;
    if r.read_bit()? == 1 {
        for _ in 0..4 {
            let _crop = r.read_ue()?;
        }
    }

    let vui_flag_pos = r.bit_pos();
    let vui_present = r.read_bit()?;

    let mut w = BitWriter::new();
    w.copy_bits_from(&rbsp, 0, vui_flag_pos);
    w.write_bit(1); // vui_parameters_present_flag = 1

    if vui_present == 0 {
        // Write 8 zero flags for optional VUI sections, then bitstream_restriction_flag = 1.
        w.write_bits(0, 8);
        w.write_bit(1); // bitstream_restriction_flag = 1
        w.write_bit(1); // motion_vectors_over_pic_boundaries_flag
        w.write_ue(0); // max_bytes_per_pic_denom
        w.write_ue(0); // max_bits_per_mb_denom
        w.write_ue(10); // log2_max_mv_length_horizontal
        w.write_ue(10); // log2_max_mv_length_vertical
        w.write_ue(0); // max_num_reorder_frames
        w.write_ue(1); // max_dec_frame_buffering
    } else {
        let vui_body_start = r.bit_pos();
        if r.read_bit()? == 1 {
            let aspect_ratio_idc = r.read_bits(8)?;
            if aspect_ratio_idc == 255 {
                r.skip_bits(32)?; // sar_width (16) + sar_height (16)
            }
        }
        if r.read_bit()? == 1 {
            r.skip_bits(1)?; // overscan_appropriate_flag
        }
        if r.read_bit()? == 1 {
            r.skip_bits(4)?; // video_format (3) + video_full_range_flag (1)
            if r.read_bit()? == 1 {
                r.skip_bits(24)?; // colour_primaries (8) + transfer_characteristics (8) + matrix_coefficients (8)
            }
        }
        if r.read_bit()? == 1 {
            let _ = r.read_ue()?;
            let _ = r.read_ue()?;
        }
        if r.read_bit()? == 1 {
            r.skip_bits(65)?; // num_units_in_tick (32) + time_scale (32) + fixed_frame_rate_flag (1)
        }
        let nal_hrd = r.read_bit()?;
        if nal_hrd == 1 {
            skip_h264_hrd_parameters(&mut r)?;
        }
        let vcl_hrd = r.read_bit()?;
        if vcl_hrd == 1 {
            skip_h264_hrd_parameters(&mut r)?;
        }
        if nal_hrd == 1 || vcl_hrd == 1 {
            r.skip_bits(1)?; // low_delay_hrd_flag
        }
        let _pic_struct_present_flag = r.read_bit()?;
        let vui_pre_restriction_end = r.bit_pos();
        w.copy_bits_from(&rbsp, vui_body_start, vui_pre_restriction_end);

        let bitstream_restriction_flag = r.read_bit()?;
        w.write_bit(1); // bitstream_restriction_flag = 1
        if bitstream_restriction_flag == 1 {
            let mv_over = r.read_bit()?;
            let max_bytes = r.read_ue()?;
            let max_bits = r.read_ue()?;
            let log2_mv_h = r.read_ue()?;
            let log2_mv_v = r.read_ue()?;
            let _orig_reorder = r.read_ue()?;
            let _orig_dpb = r.read_ue()?;

            w.write_bit(mv_over);
            w.write_ue(max_bytes);
            w.write_ue(max_bits);
            w.write_ue(log2_mv_h);
            w.write_ue(log2_mv_v);
            w.write_ue(0); // max_num_reorder_frames
            w.write_ue(1); // max_dec_frame_buffering
        } else {
            w.write_bit(1); // motion_vectors_over_pic_boundaries_flag
            w.write_ue(0);
            w.write_ue(0);
            w.write_ue(10);
            w.write_ue(10);
            w.write_ue(0); // max_num_reorder_frames
            w.write_ue(1); // max_dec_frame_buffering
        }
    }

    let new_rbsp = w.write_rbsp_trailing_bits();
    let escaped = insert_epb(&new_rbsp);
    let mut nal_out = Vec::with_capacity(1 + escaped.len());
    nal_out.push(nal_header);
    nal_out.extend_from_slice(&escaped);
    Some(nal_out)
}

fn skip_hevc_profile_tier_level(r: &mut BitReader<'_>, max_sub_layers_minus1: usize) -> Option<()> {
    // general_profile_space (2) + general_tier_flag (1) + general_profile_idc (5)
    // + general_profile_compatibility_flag[32] + general_progressive_source_flag..reserved (48)
    // + general_level_idc (8) = 96 bits total.
    r.skip_bits(96)?;
    let mut sub_profile = [0u8; 8];
    let mut sub_level = [0u8; 8];
    if max_sub_layers_minus1 > 8 {
        return None;
    }
    for i in 0..max_sub_layers_minus1 {
        sub_profile[i] = r.read_bit()?;
        sub_level[i] = r.read_bit()?;
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            r.skip_bits(2)?;
        }
    }
    for i in 0..max_sub_layers_minus1 {
        if sub_profile[i] == 1 {
            r.skip_bits(88)?;
        }
        if sub_level[i] == 1 {
            r.skip_bits(8)?;
        }
    }
    Some(())
}

fn rewrite_hevc_sps(nal_body: &[u8]) -> Option<Vec<u8>> {
    if nal_body.len() < 4 {
        return None;
    }
    let nal_hdr0 = nal_body[0];
    let nal_hdr1 = nal_body[1];
    let rbsp = remove_epb(&nal_body[2..]);
    let rbsp_end = BitReader::new(&rbsp).rbsp_content_end();
    let mut r = BitReader::new(&rbsp);

    let _sps_video_parameter_set_id = r.read_bits(4)?;
    let sps_max_sub_layers_minus1 = r.read_bits(3)? as usize;
    if sps_max_sub_layers_minus1 > 6 {
        return None;
    }
    let _sps_temporal_id_nesting_flag = r.read_bit()?;
    skip_hevc_profile_tier_level(&mut r, sps_max_sub_layers_minus1)?;

    let _sps_seq_parameter_set_id = r.read_ue()?;
    let chroma_format_idc = r.read_ue()?;
    if chroma_format_idc == 3 {
        let _separate_colour_plane_flag = r.read_bit()?;
    }
    let _pic_width_in_luma_samples = r.read_ue()?;
    let _pic_height_in_luma_samples = r.read_ue()?;
    if r.read_bit()? == 1 {
        // conformance_window_flag
        for _ in 0..4 {
            let _ = r.read_ue()?;
        }
    }
    let _bit_depth_luma_minus8 = r.read_ue()?;
    let _bit_depth_chroma_minus8 = r.read_ue()?;
    let _log2_max_pic_order_cnt_lsb_minus4 = r.read_ue()?;
    let sub_layer_ordering_present = r.read_bit()?;
    let ordering_start_bit = r.bit_pos();

    let start_idx = if sub_layer_ordering_present == 1 {
        0
    } else {
        sps_max_sub_layers_minus1
    };
    let mut orig_dpbs = Vec::with_capacity(sps_max_sub_layers_minus1 + 1);
    for _ in start_idx..=sps_max_sub_layers_minus1 {
        let dpb = r.read_ue()?;
        let _reorder = r.read_ue()?;
        let _latency = r.read_ue()?;
        orig_dpbs.push(dpb);
    }
    let tail_start_bit = r.bit_pos();
    if tail_start_bit > rbsp_end {
        return None;
    }

    let mut w = BitWriter::new();
    w.copy_bits_from(&rbsp, 0, ordering_start_bit);
    for dpb in orig_dpbs {
        w.write_ue(dpb.min(1)); // sps_max_dec_pic_buffering_minus1 (1 -> DPB 2 refs, safe 1-ref DPB floor; preserves 0 if 0)
        w.write_ue(0); // sps_max_num_reorder_pics = 0
        w.write_ue(0); // sps_max_latency_increase_plus1 = 0
    }
    w.copy_bits_from(&rbsp, tail_start_bit, rbsp_end);

    let new_rbsp = w.write_rbsp_trailing_bits();
    let escaped = insert_epb(&new_rbsp);
    let mut nal_out = Vec::with_capacity(2 + escaped.len());
    nal_out.push(nal_hdr0);
    nal_out.push(nal_hdr1);
    nal_out.extend_from_slice(&escaped);
    Some(nal_out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_h264_sps_nal(with_vui: bool, orig_reorder: u32, orig_dpb: u32) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.write_bits(100, 8); // High profile
        w.write_bits(0x00, 8);
        w.write_bits(40, 8); // Level 4.0
        w.write_ue(0); // sps_id
        w.write_ue(1); // chroma_format_idc = 4:2:0
        w.write_ue(0); // bit_depth_luma_minus8
        w.write_ue(0); // bit_depth_chroma_minus8
        w.write_bit(0); // qpprime_y_zero_transform_bypass_flag
        w.write_bit(0); // seq_scaling_matrix_present_flag
        w.write_ue(0); // log2_max_frame_num_minus4
        w.write_ue(0); // pic_order_cnt_type
        w.write_ue(2); // log2_max_pic_order_cnt_lsb_minus4
        w.write_ue(1); // max_num_ref_frames
        w.write_bit(0); // gaps_in_frame_num_value_allowed_flag
        w.write_ue(119); // 1920px width
        w.write_ue(67); // 1088px height
        w.write_bit(1); // frame_mbs_only_flag
        w.write_bit(1); // direct_8x8_inference_flag
        w.write_bit(0); // frame_cropping_flag
        if with_vui {
            w.write_bit(1); // vui_parameters_present_flag
            w.write_bits(0, 8); // 8 optional flags = 0
            w.write_bit(1); // bitstream_restriction_flag
            w.write_bit(1); // mv_over_pic_boundaries
            w.write_ue(0);
            w.write_ue(0);
            w.write_ue(12);
            w.write_ue(12);
            w.write_ue(orig_reorder);
            w.write_ue(orig_dpb);
        } else {
            w.write_bit(0); // vui_parameters_present_flag
        }
        let rbsp = w.write_rbsp_trailing_bits();
        let escaped = insert_epb(&rbsp);
        let mut nal = vec![0x67];
        nal.extend_from_slice(&escaped);
        nal
    }

    fn read_h264_vui_restriction(sps_nal: &[u8]) -> (u32, u32) {
        let rbsp = remove_epb(&sps_nal[1..]);
        let mut r = BitReader::new(&rbsp);
        let profile = r.read_bits(8).unwrap();
        r.skip_bits(16).unwrap();
        r.read_ue().unwrap();
        if profile == 100 {
            r.read_ue().unwrap();
            r.read_ue().unwrap();
            r.read_ue().unwrap();
            r.read_bit().unwrap();
            assert_eq!(r.read_bit().unwrap(), 0);
        }
        r.read_ue().unwrap();
        assert_eq!(r.read_ue().unwrap(), 0);
        r.read_ue().unwrap();
        r.read_ue().unwrap();
        r.read_bit().unwrap();
        r.read_ue().unwrap();
        r.read_ue().unwrap();
        assert_eq!(r.read_bit().unwrap(), 1);
        r.read_bit().unwrap();
        assert_eq!(r.read_bit().unwrap(), 0);
        assert_eq!(r.read_bit().unwrap(), 1); // vui_present
        assert_eq!(r.read_bits(8).unwrap(), 0);
        assert_eq!(r.read_bit().unwrap(), 1); // bitstream_restriction_flag
        r.read_bit().unwrap();
        r.read_ue().unwrap();
        r.read_ue().unwrap();
        r.read_ue().unwrap();
        r.read_ue().unwrap();
        let reorder = r.read_ue().unwrap();
        let dpb = r.read_ue().unwrap();
        (reorder, dpb)
    }

    #[test]
    fn h264_sps_without_vui_injects_low_latency_vui() {
        let sps = build_h264_sps_nal(false, 0, 0);
        let mut frame = vec![0, 0, 0, 1];
        frame.extend_from_slice(&sps);
        frame.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]);

        let out = rewrite_annex_b_low_latency(Codec::H264, &frame);
        let nals = split_annex_b(&out);
        assert_eq!(nals.len(), 2);
        assert_eq!(nals[1].body, &[0x65, 0x88, 0x84, 0x21]);
        assert_eq!(read_h264_vui_restriction(nals[0].body), (0, 1));
    }

    #[test]
    fn h264_sps_with_existing_vui_clamps_reorder_and_buffering() {
        let sps = build_h264_sps_nal(true, 4, 8);
        let mut frame = vec![0, 0, 1];
        frame.extend_from_slice(&sps);

        let out = rewrite_annex_b_low_latency(Codec::H264, &frame);
        let nals = split_annex_b(&out);
        assert_eq!(nals.len(), 1);
        assert_eq!(nals[0].start_code, &[0, 0, 1]);
        assert_eq!(read_h264_vui_restriction(nals[0].body), (0, 1));
    }

    #[test]
    fn hevc_sps_clamps_reorder_and_dpb() {
        let mut w = BitWriter::new();
        w.write_bits(0, 4); // vps_id
        w.write_bits(0, 3); // max_sub_layers_minus1 = 0
        w.write_bit(1); // temporal_id_nesting_flag
        w.write_bits(0, 32); // ptl first 96 bits (split into 3 writes)
        w.write_bits(0, 32);
        w.write_bits(120, 32); // level_idc = 120
        w.write_ue(0); // sps_id
        w.write_ue(1); // chroma_format_idc = 4:2:0
        w.write_ue(1920);
        w.write_ue(1080);
        w.write_bit(0); // conformance_window_flag
        w.write_ue(0); // bit_depth_luma_minus8
        w.write_ue(0); // bit_depth_chroma_minus8
        w.write_ue(4); // log2_max_pic_order_cnt_lsb_minus4
        w.write_bit(1); // sps_sub_layer_ordering_info_present_flag
        w.write_ue(5); // sps_max_dec_pic_buffering_minus1 (was 5)
        w.write_ue(3); // sps_max_num_reorder_pics (was 3)
        w.write_ue(2); // sps_max_latency_increase_plus1 (was 2)
        w.write_bits(0b1010_1100, 8); // tail bits marker
        let rbsp = w.write_rbsp_trailing_bits();
        let escaped = insert_epb(&rbsp);
        let mut frame = vec![0, 0, 0, 1, 0x42, 0x01]; // HEVC NAL type 33
        frame.extend_from_slice(&escaped);

        let out = rewrite_annex_b_low_latency(Codec::Hevc, &frame);
        let nals = split_annex_b(&out);
        assert_eq!(nals.len(), 1);
        let patched_rbsp = remove_epb(&nals[0].body[2..]);
        let end = BitReader::new(&patched_rbsp).rbsp_content_end();
        let mut r = BitReader::new(&patched_rbsp);
        r.skip_bits(4 + 3 + 1 + 96).unwrap();
        r.read_ue().unwrap();
        r.read_ue().unwrap();
        r.read_ue().unwrap();
        r.read_ue().unwrap();
        assert_eq!(r.read_bit().unwrap(), 0);
        r.read_ue().unwrap();
        r.read_ue().unwrap();
        r.read_ue().unwrap();
        assert_eq!(r.read_bit().unwrap(), 1);
        assert_eq!(r.read_ue().unwrap(), 1); // clamped dpb_minus1
        assert_eq!(r.read_ue().unwrap(), 0); // reorder = 0
        assert_eq!(r.read_ue().unwrap(), 0); // latency = 0
        assert_eq!(r.read_bits(8).unwrap(), 0b1010_1100);
        assert_eq!(r.bit_pos(), end);
    }

    #[test]
    fn non_sps_nals_and_av1_pass_through_unchanged() {
        let av1 = vec![0x12, 0x00, 0x0A, 0x0A, 0x00, 0x00, 0x00];
        assert_eq!(rewrite_annex_b_low_latency(Codec::Av1, &av1), av1);

        let idr_only = vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xFF];
        assert_eq!(rewrite_annex_b_low_latency(Codec::H264, &idr_only), idr_only);
    }
}
