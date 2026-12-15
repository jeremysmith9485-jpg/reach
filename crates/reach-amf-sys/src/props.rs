//! AMF component IDs and property names (wide-string macros in the C headers).
//!
//! Every constant is a NUL-terminated UTF-16 string suitable for `*const wchar_t`.

macro_rules! wide {
    ($($(#[$m:meta])* $name:ident = $s:literal;)*) => {$(
        $(#[$m])*
        pub const $name: &[u16] = &{
            const S: &str = concat!($s, "\0");
            let b = S.as_bytes();
            let mut out = [0u16; S.len()];
            let mut i = 0;
            while i < b.len() {
                out[i] = b[i] as u16;
                i += 1;
            }
            out
        };
    )*};
}

// Components
wide! {
    VIDEO_ENCODER_HEVC = "AMFVideoEncoderHW_HEVC";
    VIDEO_ENCODER_AV1 = "AMFVideoEncoderHW_AV1";
    VIDEO_ENCODER_AVC = "AMFVideoEncoderVCE_AVC";
    VIDEO_CONVERTER = "AMFVideoConverter";
}

// Video converter
wide! {
    CONVERTER_OUTPUT_FORMAT = "OutputFormat";
    CONVERTER_MEMORY_TYPE = "MemoryType";
    CONVERTER_OUTPUT_SIZE = "OutputSize";
    CONVERTER_COLOR_PROFILE = "ColorProfile";
    CONVERTER_OUTPUT_COLOR_RANGE = "OutputColorRange";
    CONVERTER_INPUT_COLOR_RANGE = "InputColorRange";
    CONVERTER_INPUT_TRANSFER_CHAR = "InputTransferChar";
    CONVERTER_INPUT_COLOR_PRIMARIES = "InputColorPrimaries";
    CONVERTER_OUTPUT_TRANSFER_CHAR = "OutputTransferChar";
    CONVERTER_OUTPUT_COLOR_PRIMARIES = "OutputColorPrimaries";
    CONVERTER_USE_DECODER_HDR_METADATA = "UseDecoderHDRMetadata";
}

// H.264 / AVC encoder
wide! {
    AVC_USAGE = "Usage";
    AVC_FRAMESIZE = "FrameSize";
    AVC_FRAMERATE = "FrameRate";
    AVC_QUALITY_PRESET = "QualityPreset";
    AVC_LOWLATENCY_MODE = "LowLatencyInternal";
    AVC_RATE_CONTROL_METHOD = "RateControlMethod";
    AVC_TARGET_BITRATE = "TargetBitrate";
    AVC_PEAK_BITRATE = "PeakBitrate";
    AVC_VBV_BUFFER_SIZE = "VBVBufferSize";
    AVC_ENFORCE_HRD = "EnforceHRD";
    AVC_FILLER_DATA_ENABLE = "FillerDataEnable";
    AVC_PREENCODE_ENABLE = "RateControlPreanalysisEnable";
    AVC_IDR_PERIOD = "IDRPeriod";
    AVC_HEADER_INSERTION_SPACING = "HeaderInsertionSpacing";
    AVC_B_PIC_PATTERN = "BPicturesPattern";
    AVC_MAX_NUM_REFRAMES = "MaxNumRefFrames";
    AVC_QUERY_TIMEOUT = "QueryTimeout";
    AVC_FORCE_PICTURE_TYPE = "ForcePictureType";
    AVC_INSERT_SPS = "InsertSPS";
    AVC_INSERT_PPS = "InsertPPS";
    AVC_OUTPUT_DATA_TYPE = "OutputDataType";
}

// HEVC encoder
wide! {
    HEVC_USAGE = "HevcUsage";
    HEVC_PROFILE = "HevcProfile";
    HEVC_FRAMESIZE = "HevcFrameSize";
    HEVC_FRAMERATE = "HevcFrameRate";
    HEVC_QUALITY_PRESET = "HevcQualityPreset";
    HEVC_LOWLATENCY_MODE = "LowLatencyInternal";
    HEVC_RATE_CONTROL_METHOD = "HevcRateControlMethod";
    HEVC_TARGET_BITRATE = "HevcTargetBitrate";
    HEVC_PEAK_BITRATE = "HevcPeakBitrate";
    HEVC_VBV_BUFFER_SIZE = "HevcVBVBufferSize";
    HEVC_INITIAL_VBV_BUFFER_FULLNESS = "HevcInitialVBVBufferFullness";
    HEVC_ENFORCE_HRD = "HevcEnforceHRD";
    HEVC_FILLER_DATA_ENABLE = "HevcFillerDataEnable";
    HEVC_PREENCODE_ENABLE = "HevcRateControlPreAnalysisEnable";
    HEVC_GOP_SIZE = "HevcGOPSize";
    HEVC_NUM_GOPS_PER_IDR = "HevcGOPSPerIDR";
    HEVC_HEADER_INSERTION_MODE = "HevcHeaderInsertionMode";
    HEVC_MAX_NUM_REFRAMES = "HevcMaxNumRefFrames";
    HEVC_INTRA_REFRESH_NUM_CTBS_PER_SLOT = "HevcIntraRefreshCTBsNumberPerSlot";
    HEVC_QUERY_TIMEOUT = "HevcQueryTimeout";
    HEVC_INPUT_QUEUE_SIZE = "HevcInputQueueSize";
    /// Per-surface: force IDR etc.
    HEVC_FORCE_PICTURE_TYPE = "HevcForcePictureType";
    /// Per-surface: emit VPS/SPS/PPS with this frame.
    HEVC_INSERT_HEADER = "HevcInsertHeader";
    /// Per-output-buffer: IDR / I / P.
    HEVC_OUTPUT_DATA_TYPE = "HevcOutputDataType";
    HEVC_COLOR_BIT_DEPTH = "HevcColorBitDepth";
    HEVC_IN_COLOR_PROFILE = "HevcInColorProfile";
    HEVC_IN_TRANSFER_CHAR = "HevcInColorTransferChar";
    HEVC_IN_COLOR_PRIMARIES = "HevcInColorPrimaries";
    HEVC_OUT_COLOR_PROFILE = "HevcOutColorProfile";
    HEVC_OUT_TRANSFER_CHAR = "HevcOutColorTransferChar";
    HEVC_OUT_COLOR_PRIMARIES = "HevcOutColorPrimaries";
    HEVC_IN_HDR_METADATA = "HevcInHDRMetadata";
}

// AV1 encoder
wide! {
    AV1_USAGE = "Av1Usage";
    AV1_FRAMESIZE = "Av1FrameSize";
    AV1_FRAMERATE = "Av1FrameRate";
    AV1_QUALITY_PRESET = "Av1QualityPreset";
    AV1_ENCODING_LATENCY_MODE = "Av1EncodingLatencyMode";
    AV1_RATE_CONTROL_METHOD = "Av1RateControlMethod";
    AV1_TARGET_BITRATE = "Av1TargetBitrate";
    AV1_PEAK_BITRATE = "Av1PeakBitrate";
    AV1_VBV_BUFFER_SIZE = "Av1VBVBufferSize";
    AV1_ENFORCE_HRD = "Av1EnforceHRD";
    AV1_FILLER_DATA = "Av1FillerData";
    AV1_GOP_SIZE = "Av1GOPSize";
    AV1_HEADER_INSERTION_MODE = "Av1HeaderInsertionMode";
    AV1_ALIGNMENT_MODE = "Av1AlignmentMode";
    AV1_MAX_NUM_REFRAMES = "Av1MaxNumRefFrames";
    AV1_INTRA_REFRESH_MODE = "Av1IntraRefreshMode";
    AV1_QUERY_TIMEOUT = "Av1QueryTimeout";
    AV1_INPUT_QUEUE_SIZE = "Av1InputQueueSize";
    /// Per-surface: force key frame.
    AV1_FORCE_FRAME_TYPE = "Av1ForceFrameType";
    AV1_FORCE_INSERT_SEQUENCE_HEADER = "Av1ForceInsertSequenceHeader";
    /// Per-output-buffer.
    AV1_OUTPUT_FRAME_TYPE = "Av1OutputFrameType";
    AV1_PROFILE = "Av1Profile";
    AV1_COLOR_BIT_DEPTH = "Av1ColorBitDepth";
    AV1_IN_COLOR_PROFILE = "Av1InputColorProfile";
    AV1_IN_TRANSFER_CHAR = "Av1InputColorTransferChar";
    AV1_IN_COLOR_PRIMARIES = "Av1InputColorPrimaries";
    AV1_OUT_COLOR_PROFILE = "Av1OutputColorProfile";
    AV1_OUT_TRANSFER_CHAR = "Av1OutputColorTransferChar";
    AV1_OUT_COLOR_PRIMARIES = "Av1OutputColorPrimaries";
    AV1_IN_HDR_METADATA = "Av1InHDRMetadata";
}

// Hardware video decoders (UVD / VCN)
wide! {
    VIDEO_DECODER_H264 = "AMFVideoDecoderUVD_H264_AVC";
    VIDEO_DECODER_HEVC = "AMFVideoDecoderHW_H265_HEVC";
    VIDEO_DECODER_AV1 = "AMFVideoDecoderHW_AV1";
    DECODER_REORDER_MODE = "ReorderMode";
    DECODER_LOW_LATENCY = "LowLatencyDecode";
    DECODER_SURFACE_COPY = "SurfaceCopy";
}

#[cfg(test)]
mod tests {
    #[test]
    fn wide_strings_are_nul_terminated_utf16() {
        let s = super::HEVC_USAGE;
        assert_eq!(*s.last().unwrap(), 0);
        assert_eq!(String::from_utf16(&s[..s.len() - 1]).unwrap(), "HevcUsage");
    }
}
