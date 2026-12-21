//! Unified Windows hardware video encoder abstraction.
//!
//! Routing policy by primary DXGI adapter vendor:
//! - **AMD (`0x1002` / `0x1022`)**: AMD AMF (`amfrt64.dll`) is primary (BGRA-direct,
//!   10-bit P010 HDR10, ultra-low-latency); Hardware Media Foundation (`MFT`) is fallback.
//! - **NVIDIA (`0x10DE`)**: Zero-copy D3D11 Hardware Media Foundation (`NVENC` MFT) is primary.
//! - **Intel (`0x8086`)**: Zero-copy D3D11 Hardware Media Foundation (`QuickSync` MFT) is primary.
//! - **Other hardware GPUs**: Hardware Media Foundation (`MFT`) first, AMF if present.

#![allow(dead_code)]

use anyhow::{bail, Result};
use reach_proto::control::Codec;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;

use crate::win::amf::{self, AmfEncoder, EncoderConfig};
use crate::win::capture::{create_primary_d3d11_device, query_adapter_info};
use crate::win::mf_enc::{
    self, MfHardwareEncoder, VENDOR_AMD, VENDOR_AMD_ALT, VENDOR_INTEL, VENDOR_NVIDIA,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuVendor {
    Amd,
    Nvidia,
    Intel,
    Other(u32),
}

impl GpuVendor {
    pub fn from_pci_id(vendor_id: u32) -> Self {
        match vendor_id {
            VENDOR_AMD | VENDOR_AMD_ALT => Self::Amd,
            VENDOR_NVIDIA => Self::Nvidia,
            VENDOR_INTEL => Self::Intel,
            other => Self::Other(other),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Amd => "AMD",
            Self::Nvidia => "NVIDIA",
            Self::Intel => "Intel",
            Self::Other(_) => "Other",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderBackendKind {
    AmdAmf,
    MediaFoundationHw,
}

/// Preferred hardware encoder backend ordering for a given GPU vendor.
pub fn backend_preference_order(vendor: GpuVendor) -> &'static [EncoderBackendKind] {
    match vendor {
        GpuVendor::Amd => &[
            EncoderBackendKind::AmdAmf,
            EncoderBackendKind::MediaFoundationHw,
        ],
        GpuVendor::Nvidia | GpuVendor::Intel | GpuVendor::Other(_) => &[
            EncoderBackendKind::MediaFoundationHw,
            EncoderBackendKind::AmdAmf,
        ],
    }
}

/// Per-capture-thread cached runtime handle so `amfrt64.dll` is not reloaded on resize
/// and NVIDIA/Intel hosts never fail when `amfrt64.dll` is absent.
pub struct WinEncoderRuntime {
    pub amf: Option<amf::Runtime>,
}

impl WinEncoderRuntime {
    pub fn new() -> Self {
        Self {
            amf: amf::Runtime::load().ok(),
        }
    }

    pub fn has_amf(&self) -> bool {
        self.amf.is_some()
    }
}

impl Default for WinEncoderRuntime {
    fn default() -> Self {
        Self::new()
    }
}

pub enum WinVideoEncoder {
    Amf(AmfEncoder),
    Mf(MfHardwareEncoder),
}

impl WinVideoEncoder {
    pub fn open(
        rt: &WinEncoderRuntime,
        device: &ID3D11Device,
        cfg: &EncoderConfig,
        prefer_bgra_direct: bool,
        capture_format: DXGI_FORMAT,
    ) -> Result<Self> {
        let vendor = query_adapter_info(device)
            .map(|a| GpuVendor::from_pci_id(a.vendor_id))
            .unwrap_or(GpuVendor::Other(0));
        let order = backend_preference_order(vendor);

        let mut errs = Vec::new();
        for &backend in order {
            match backend {
                EncoderBackendKind::AmdAmf => {
                    let Some(amf_rt) = rt.amf.as_ref() else {
                        errs.push("AMF runtime (amfrt64.dll) not loaded".to_string());
                        continue;
                    };
                    match AmfEncoder::new_with_input_format(
                        amf_rt,
                        device,
                        cfg,
                        prefer_bgra_direct,
                        capture_format,
                    ) {
                        Ok(enc) => return Ok(Self::Amf(enc)),
                        Err(e) => {
                            tracing::warn!(
                                "AMF encoder init failed for {:?} {}x{}: {e:#}",
                                cfg.codec,
                                cfg.width,
                                cfg.height
                            );
                            errs.push(format!("AMF: {e:#}"));
                        }
                    }
                }
                EncoderBackendKind::MediaFoundationHw => {
                    match MfHardwareEncoder::open(device, cfg, capture_format) {
                        Ok(enc) => return Ok(Self::Mf(enc)),
                        Err(e) => {
                            tracing::warn!(
                                "MF hardware encoder init failed for {:?} {}x{}: {e:#}",
                                cfg.codec,
                                cfg.width,
                                cfg.height
                            );
                            errs.push(format!("MF-HW: {e:#}"));
                        }
                    }
                }
            }
        }
        bail!(
            "no Windows hardware video encoder available for {:?} ({} GPU): {}",
            cfg.codec,
            vendor.label(),
            errs.join(" | ")
        )
    }

    pub fn encode_texture(
        &mut self,
        tex: &ID3D11Texture2D,
        force_keyframe: bool,
        out_bits: &mut Vec<u8>,
    ) -> Result<bool> {
        match self {
            Self::Amf(e) => e.encode_texture(tex, force_keyframe, out_bits),
            Self::Mf(e) => e.encode_texture(tex, force_keyframe, out_bits),
        }
    }

    pub fn set_bitrate(&mut self, bitrate: u64) {
        match self {
            Self::Amf(e) => e.set_bitrate(bitrate),
            Self::Mf(e) => e.set_bitrate(bitrate),
        }
    }

    pub fn is_10bit(&self) -> bool {
        match self {
            Self::Amf(e) => e.is_10bit,
            Self::Mf(e) => e.is_10bit,
        }
    }

    pub fn bgra_direct(&self) -> bool {
        match self {
            Self::Amf(e) => e.bgra_direct,
            Self::Mf(_) => false,
        }
    }

    pub fn capture_format(&self) -> DXGI_FORMAT {
        match self {
            Self::Amf(e) => e.capture_format,
            Self::Mf(e) => e.capture_format,
        }
    }

    pub fn backend_short_label(&self) -> &'static str {
        match self {
            Self::Amf(_) => "AMF",
            Self::Mf(e) => e.short_label,
        }
    }

    pub fn format_tag(&self) -> &'static str {
        if self.is_10bit() {
            "P010-HDR"
        } else if self.bgra_direct() {
            "BGRA"
        } else {
            "NV12"
        }
    }
}

#[derive(Debug, Clone)]
pub struct WinEncoderProbeReport {
    pub summary_line: String,
    pub full_report: String,
    pub amf_ok: bool,
}

pub fn probe_windows_encoders(run_init_check: bool) -> WinEncoderProbeReport {
    let rt = WinEncoderRuntime::new();
    let amf_ok = rt.has_amf();

    let Ok((dev, _ctx, adapter_name)) = create_primary_d3d11_device() else {
        let summary_line = format!(
            "No hardware D3D11 GPU detected | AMF Runtime: {}",
            if amf_ok { "present" } else { "absent" }
        );
        return WinEncoderProbeReport {
            full_report: summary_line.clone(),
            summary_line,
            amf_ok,
        };
    };

    let info = query_adapter_info(&dev).ok();
    let vendor = info
        .as_ref()
        .map(|i| GpuVendor::from_pci_id(i.vendor_id))
        .unwrap_or(GpuVendor::Other(0));
    let vendor_id = info.as_ref().map(|i| i.vendor_id).unwrap_or(0);
    let order = backend_preference_order(vendor);
    let primary_label = match order[0] {
        EncoderBackendKind::AmdAmf if amf_ok => "AMD AMF (primary)",
        EncoderBackendKind::AmdAmf => "MF Hardware MFT (AMF absent)",
        EncoderBackendKind::MediaFoundationHw => match vendor {
            GpuVendor::Nvidia => "NVIDIA NVENC MF (D3D11 zero-copy)",
            GpuVendor::Intel => "Intel QuickSync MF (D3D11 zero-copy)",
            _ => "Windows MF Hardware (D3D11 zero-copy)",
        },
    };

    let mut lines = vec![
        format!("D3D11 Primary Adapter: {adapter_name} (vendor=0x{vendor_id:04X}, {})", vendor.label()),
        format!("Preferred Backend: {primary_label}"),
        format!("AMD AMF Runtime (amfrt64.dll): {}", if amf_ok { "OK" } else { "not installed" }),
    ];

    if run_init_check {
        if let Some(amf_rt) = rt.amf.as_ref() {
            for codec in [Codec::Av1, Codec::Hevc, Codec::H264] {
                let ok = AmfEncoder::new(
                    amf_rt,
                    &dev,
                    &EncoderConfig {
                        codec,
                        width: 1920,
                        height: 1080,
                        fps: 60,
                        bitrate: 20_000_000,
                        hdr_p010: false,
                    },
                    true,
                )
                .is_ok();
                lines.push(format!(
                    "AMF {codec:?} 1080p60: {}",
                    if ok { "OK" } else { "unavailable" }
                ));
            }
            let (hevc_10, av1_10) = amf::probe_10bit_p010(amf_rt, &dev);
            lines.push(format!("AMF P010 10-bit: HEVC={hevc_10} AV1={av1_10}"));
        }
    }

    let mf = mf_enc::probe_mf_hardware_encoders(&dev, run_init_check);
    lines.extend(mf.lines.iter().cloned());

    let mf_codecs = format!(
        "AV1={} HEVC={} H264={}",
        if mf.av1_ok { "OK" } else { "-" },
        if mf.hevc_ok { "OK" } else { "-" },
        if mf.h264_ok { "OK" } else { "-" },
    );
    let summary_line = format!(
        "{adapter_name} ({}) | Primary: {primary_label} | AMF={} | MF HW: {mf_codecs}",
        vendor.label(),
        if amf_ok { "OK" } else { "-" },
    );

    WinEncoderProbeReport {
        summary_line,
        full_report: lines.join("\n"),
        amf_ok,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

    #[test]
    fn vendor_routing_prefers_amf_on_amd_and_mf_on_nvidia_intel() {
        assert_eq!(GpuVendor::from_pci_id(0x1002), GpuVendor::Amd);
        assert_eq!(GpuVendor::from_pci_id(0x1022), GpuVendor::Amd);
        assert_eq!(GpuVendor::from_pci_id(0x10DE), GpuVendor::Nvidia);
        assert_eq!(GpuVendor::from_pci_id(0x8086), GpuVendor::Intel);

        assert_eq!(
            backend_preference_order(GpuVendor::Amd),
            &[
                EncoderBackendKind::AmdAmf,
                EncoderBackendKind::MediaFoundationHw
            ]
        );
        assert_eq!(
            backend_preference_order(GpuVendor::Nvidia),
            &[
                EncoderBackendKind::MediaFoundationHw,
                EncoderBackendKind::AmdAmf
            ]
        );
        assert_eq!(
            backend_preference_order(GpuVendor::Intel),
            &[
                EncoderBackendKind::MediaFoundationHw,
                EncoderBackendKind::AmdAmf
            ]
        );
    }

    #[test]
    fn win_video_encoder_selects_amf_primary_on_amd_gpu() {
        let Ok((dev, _ctx, _name)) = create_primary_d3d11_device() else {
            return;
        };
        let Ok(info) = query_adapter_info(&dev) else {
            return;
        };
        let rt = WinEncoderRuntime::new();
        if GpuVendor::from_pci_id(info.vendor_id) != GpuVendor::Amd || !rt.has_amf() {
            return;
        }
        let enc = WinVideoEncoder::open(
            &rt,
            &dev,
            &EncoderConfig {
                codec: Codec::H264,
                width: 640,
                height: 360,
                fps: 60,
                bitrate: 8_000_000,
                hdr_p010: false,
            },
            true,
            DXGI_FORMAT_B8G8R8A8_UNORM,
        )
        .expect("AMD AMF primary encoder should open on AMD GPU");
        assert_eq!(enc.backend_short_label(), "AMF");
    }
}
