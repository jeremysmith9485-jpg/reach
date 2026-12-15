//! Linux host video encoders with runtime-loaded GPU probing (NVENC + VA-API) and
//! a guaranteed OpenH264 software fallback.
//!
//! All GPU libraries (`libcuda.so.1`, `libnvidia-encode.so.1`, `libva.so.2`, `libva-drm.so.2`)
//! are probed strictly at runtime via `libloading` so the `reach` binary carries zero build-time
//! linkage to proprietary or hardware-specific driver libraries (enforced by CI `ldd` checks).

#![allow(dead_code)]

use std::ffi::{c_char, c_int, c_void, CStr};
use std::fs::OpenOptions;
use std::io::{BufWriter, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use libloading::Library;
use reach_media::h264_enc::OpenH264Encoder;
use reach_proto::control::Codec;

/// A captured Linux desktop frame ready for encoding.
pub struct CapturedLinuxFrame {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub y_inverted: bool,
    /// CPU-accessible BGRA (or XRGB/BGRx) pixel buffer (`height * stride` bytes).
    pub bgra: Vec<u8>,
    /// Optional DMA-BUF file descriptor backing the frame when captured via
    /// `zwlr_screencopy_manager_v1` + `zwp_linux_dmabuf_v1` + GBM.
    pub dmabuf_fd: Option<OwnedFd>,
    pub drm_fourcc: u32,
    pub drm_modifier: u64,
    /// Diagnostic label (`"dmabuf-gbm"`, `"wl_shm"`, or `"synthetic"`).
    pub capture_path: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct LinuxEncoderConfig {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u64,
    pub hdr_p010: bool,
}

pub trait LinuxEncoder: Send {
    fn backend_name(&self) -> &'static str;
    fn codec(&self) -> Codec;
    fn is_hardware(&self) -> bool;
    fn set_bitrate(&mut self, bps: u64);
    /// Encode one frame into `out` (Annex-B for H.264/HEVC, OBU sequence for AV1).
    /// Returns `Ok(true)` if the encoded packet is a keyframe (IDR / key OBU).
    fn encode_frame(
        &mut self,
        frame: &CapturedLinuxFrame,
        force_keyframe: bool,
        out: &mut Vec<u8>,
    ) -> Result<bool>;
}

// ---------------------------------------------------------------------------
// Runtime GPU encoder probes (libloading only — zero link-time GPU deps)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct NvencProbe {
    pub cuda_driver_ok: bool,
    pub cuda_version: Option<(i32, i32)>,
    pub nvenc_lib_ok: bool,
    pub nvenc_api_version: Option<(u32, u32)>,
    pub ffmpeg_codecs: Vec<Codec>,
    pub detail: String,
}

#[derive(Debug, Clone, Default)]
pub struct VaapiProbe {
    pub libva_ok: bool,
    pub libva_drm_ok: bool,
    pub render_node: Option<String>,
    pub va_version: Option<(i32, i32)>,
    pub vendor: Option<String>,
    pub va_codecs: Vec<Codec>,
    pub ffmpeg_codecs: Vec<Codec>,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct LinuxEncoderProbeReport {
    pub nvenc: NvencProbe,
    pub vaapi: VaapiProbe,
    pub ffmpeg_available: bool,
    pub preferred_backend: &'static str,
    pub summary: String,
}

/// Probe NVIDIA CUDA + NVENC driver libraries dynamically without linking them.
pub fn probe_nvenc() -> NvencProbe {
    let mut out = NvencProbe::default();

    // 1) libcuda.so.1 -> cuDriverGetVersion
    unsafe {
        if let Ok(cuda) = Library::new("libcuda.so.1") {
            out.cuda_driver_ok = true;
            if let Ok(func) =
                cuda.get::<unsafe extern "C" fn(*mut c_int) -> c_int>(b"cuDriverGetVersion\0")
            {
                let mut ver: c_int = 0;
                if func(&mut ver) == 0 && ver > 0 {
                    out.cuda_version = Some((ver / 1000, (ver % 1000) / 10));
                }
            }
        }
    }

    // 2) libnvidia-encode.so.1 -> NvEncodeAPIGetMaxSupportedVersion
    unsafe {
        if let Ok(nvenc) = Library::new("libnvidia-encode.so.1") {
            out.nvenc_lib_ok = true;
            if let Ok(func) = nvenc
                .get::<unsafe extern "C" fn(*mut u32) -> u32>(b"NvEncodeAPIGetMaxSupportedVersion\0")
            {
                let mut max_ver: u32 = 0;
                if func(&mut max_ver) == 0 && max_ver > 0 {
                    out.nvenc_api_version = Some((max_ver >> 4, max_ver & 0x0f));
                }
            }
        }
    }

    let ff = query_ffmpeg_encoders();
    for (name, codec) in [
        ("av1_nvenc", Codec::Av1),
        ("hevc_nvenc", Codec::Hevc),
        ("h264_nvenc", Codec::H264),
    ] {
        if ff.iter().any(|e| e == name) {
            out.ffmpeg_codecs.push(codec);
        }
    }

    out.detail = if out.nvenc_lib_ok {
        let cuda_s = out
            .cuda_version
            .map(|(ma, mi)| format!("CUDA {ma}.{mi}"))
            .unwrap_or_else(|| {
                if out.cuda_driver_ok {
                    "CUDA present".into()
                } else {
                    "libcuda missing".into()
                }
            });
        let api_s = out
            .nvenc_api_version
            .map(|(ma, mi)| format!("NVENC API {ma}.{mi}"))
            .unwrap_or_else(|| "NVENC loaded".into());
        format!("{api_s}, {cuda_s}, ffmpeg={:?}", out.ffmpeg_codecs)
    } else {
        "libnvidia-encode.so.1 not found (no NVIDIA NVENC runtime)".into()
    };
    out
}

/// Probe VA-API (`libva.so.2` + `libva-drm.so.2`) on `/dev/dri/renderD*` without linking libva.
pub fn probe_vaapi() -> VaapiProbe {
    let mut out = VaapiProbe::default();

    let ff = query_ffmpeg_encoders();
    for (name, codec) in [
        ("av1_vaapi", Codec::Av1),
        ("hevc_vaapi", Codec::Hevc),
        ("h264_vaapi", Codec::H264),
    ] {
        if ff.iter().any(|e| e == name) {
            out.ffmpeg_codecs.push(codec);
        }
    }

    let libva = unsafe { Library::new("libva.so.2") };
    let libva_drm = unsafe { Library::new("libva-drm.so.2") };
    let (Ok(libva), Ok(libva_drm)) = (libva, libva_drm) else {
        out.detail = "libva.so.2 / libva-drm.so.2 not found".into();
        return out;
    };
    out.libva_ok = true;
    out.libva_drm_ok = true;

    let render_nodes: Vec<String> = (128..136)
        .map(|n| format!("/dev/dri/renderD{n}"))
        .filter(|p| Path::new(p).exists())
        .collect();
    if render_nodes.is_empty() {
        out.detail = "libva loaded, but no /dev/dri/renderD* DRM render node found".into();
        return out;
    }

    type VaDisplay = *mut c_void;
    type VaStatus = i32;
    type VaProfile = i32;
    type VaEntrypoint = i32;

    const VA_STATUS_SUCCESS: VaStatus = 0;
    const VA_PROFILE_H264_MAIN: VaProfile = 6;
    const VA_PROFILE_H264_HIGH: VaProfile = 7;
    const VA_PROFILE_H264_CONSTRAINED_BASELINE: VaProfile = 13;
    const VA_PROFILE_HEVC_MAIN: VaProfile = 17;
    const VA_PROFILE_AV1_PROFILE0: VaProfile = 32;
    const VA_ENTRYPOINT_ENC_SLICE: VaEntrypoint = 6;
    const VA_ENTRYPOINT_ENC_SLICE_LP: VaEntrypoint = 8;

    unsafe {
        let Ok(va_get_display_drm) =
            libva_drm.get::<unsafe extern "C" fn(c_int) -> VaDisplay>(b"vaGetDisplayDRM\0")
        else {
            out.detail = "libva-drm.so.2 missing vaGetDisplayDRM".into();
            return out;
        };
        let Ok(va_init) = libva
            .get::<unsafe extern "C" fn(VaDisplay, *mut c_int, *mut c_int) -> VaStatus>(
                b"vaInitialize\0",
            )
        else {
            out.detail = "libva.so.2 missing vaInitialize".into();
            return out;
        };
        let Ok(va_terminate) =
            libva.get::<unsafe extern "C" fn(VaDisplay) -> VaStatus>(b"vaTerminate\0")
        else {
            out.detail = "libva.so.2 missing vaTerminate".into();
            return out;
        };
        let va_vendor = libva
            .get::<unsafe extern "C" fn(VaDisplay) -> *const c_char>(b"vaQueryVendorString\0")
            .ok();
        let va_max_ep = libva
            .get::<unsafe extern "C" fn(VaDisplay) -> c_int>(b"vaMaxNumEntrypoints\0")
            .ok();
        let va_query_ep = libva
            .get::<unsafe extern "C" fn(VaDisplay, VaProfile, *mut VaEntrypoint, *mut c_int) -> VaStatus>(
                b"vaQueryConfigEntrypoints\0",
            )
            .ok();

        for node in &render_nodes {
            let Ok(file) = OpenOptions::new().read(true).write(true).open(node) else {
                continue;
            };
            let dpy = va_get_display_drm(file.as_raw_fd());
            if dpy.is_null() {
                continue;
            }
            let mut major: c_int = 0;
            let mut minor: c_int = 0;
            if va_init(dpy, &mut major, &mut minor) != VA_STATUS_SUCCESS {
                continue;
            }

            out.render_node = Some(node.clone());
            out.va_version = Some((major, minor));
            if let Some(ref f) = va_vendor {
                let ptr = f(dpy);
                if !ptr.is_null() {
                    if let Ok(s) = CStr::from_ptr(ptr).to_str() {
                        out.vendor = Some(s.to_string());
                    }
                }
            }

            if let (Some(ref max_f), Some(ref q_f)) = (&va_max_ep, &va_query_ep) {
                let max_n = max_f(dpy).clamp(1, 64) as usize;
                let mut eps = vec![0 as VaEntrypoint; max_n];

                let has_enc = |profiles: &[VaProfile], eps: &mut [VaEntrypoint]| -> bool {
                    for &prof in profiles {
                        let mut count: c_int = 0;
                        if q_f(dpy, prof, eps.as_mut_ptr(), &mut count) == VA_STATUS_SUCCESS {
                            let n = (count.max(0) as usize).min(eps.len());
                            if eps[..n].iter().any(|&e| {
                                e == VA_ENTRYPOINT_ENC_SLICE || e == VA_ENTRYPOINT_ENC_SLICE_LP
                            }) {
                                return true;
                            }
                        }
                    }
                    false
                };

                if has_enc(&[VA_PROFILE_AV1_PROFILE0], &mut eps) {
                    out.va_codecs.push(Codec::Av1);
                }
                if has_enc(&[VA_PROFILE_HEVC_MAIN], &mut eps) {
                    out.va_codecs.push(Codec::Hevc);
                }
                if has_enc(
                    &[
                        VA_PROFILE_H264_HIGH,
                        VA_PROFILE_H264_MAIN,
                        VA_PROFILE_H264_CONSTRAINED_BASELINE,
                    ],
                    &mut eps,
                ) {
                    out.va_codecs.push(Codec::H264);
                }
            }

            let _ = va_terminate(dpy);
            break;
        }
    }

    out.detail = if let Some(node) = &out.render_node {
        let ver = out
            .va_version
            .map(|(ma, mi)| format!("VA-API {ma}.{mi}"))
            .unwrap_or_else(|| "VA-API".into());
        let vend = out.vendor.as_deref().unwrap_or("unknown vendor");
        format!(
            "{ver} on {node} ({vend}), hw-enc={:?}, ffmpeg={:?}",
            out.va_codecs, out.ffmpeg_codecs
        )
    } else {
        format!(
            "libva loaded, render nodes={render_nodes:?}, but vaInitialize failed on all nodes"
        )
    };
    out
}

pub fn probe_linux_encoders() -> LinuxEncoderProbeReport {
    let nvenc = probe_nvenc();
    let vaapi = probe_vaapi();
    let ffmpeg_available = !query_ffmpeg_encoders().is_empty() || ffmpeg_binary_exists();

    let preferred_backend =
        if nvenc.nvenc_lib_ok && nvenc.cuda_driver_ok && !nvenc.ffmpeg_codecs.is_empty() {
            "NVENC (GPU hardware)"
        } else if vaapi.render_node.is_some()
            && !vaapi.va_codecs.is_empty()
            && !vaapi.ffmpeg_codecs.is_empty()
        {
            "VA-API (GPU hardware)"
        } else {
            "OpenH264 (CPU software fallback)"
        };

    let summary = format!(
        "Linux Host Encoder Probe:\n  preferred: {preferred_backend}\n  NVENC: {}\n  VA-API: {}\n  ffmpeg: {}\n  fallback: OpenH264 H.264 (always available)",
        nvenc.detail,
        vaapi.detail,
        if ffmpeg_available {
            "available on PATH"
        } else {
            "not installed (OpenH264 fallback active)"
        }
    );
    LinuxEncoderProbeReport {
        nvenc,
        vaapi,
        ffmpeg_available,
        preferred_backend,
        summary,
    }
}

/// Codecs that this Linux host can currently encode, ordered by preference (AV1 > HEVC > H.264).
pub fn supported_linux_host_codecs() -> Vec<Codec> {
    let rep = probe_linux_encoders();
    let mut out = Vec::new();
    let nv_ready = rep.nvenc.nvenc_lib_ok && rep.nvenc.cuda_driver_ok;
    let va_ready = rep.vaapi.render_node.is_some() && !rep.vaapi.va_codecs.is_empty();

    for c in [Codec::Av1, Codec::Hevc, Codec::H264] {
        let has_nv = nv_ready && rep.nvenc.ffmpeg_codecs.contains(&c);
        let has_va =
            va_ready && rep.vaapi.va_codecs.contains(&c) && rep.vaapi.ffmpeg_codecs.contains(&c);
        if has_nv || has_va || c == Codec::H264 {
            out.push(c);
        }
    }
    out
}

fn ffmpeg_binary_exists() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn query_ffmpeg_encoders() -> Vec<String> {
    let Ok(out) = Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut names = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.len() < 8 {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(flags) = parts.next() else { continue };
        let Some(name) = parts.next() else { continue };
        if flags.starts_with('V') && (name.ends_with("_nvenc") || name.ends_with("_vaapi")) {
            names.push(name.to_string());
        }
    }
    names
}

// ---------------------------------------------------------------------------
// Software OpenH264 fallback encoder (always available, zero external deps)
// ---------------------------------------------------------------------------

pub struct SwOpenH264LinuxEncoder {
    inner: OpenH264Encoder,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u64,
}

impl SwOpenH264LinuxEncoder {
    pub fn new(cfg: LinuxEncoderConfig) -> Result<Self> {
        let w = (cfg.width & !1).max(64);
        let h = (cfg.height & !1).max(64);
        let fps = cfg.fps.clamp(15, 120);
        let inner = OpenH264Encoder::new(w, h, fps, cfg.bitrate_bps)?;
        Ok(Self {
            inner,
            width: w,
            height: h,
            fps,
            bitrate_bps: cfg.bitrate_bps,
        })
    }
}

impl LinuxEncoder for SwOpenH264LinuxEncoder {
    fn backend_name(&self) -> &'static str {
        "OpenH264 (CPU)"
    }

    fn codec(&self) -> Codec {
        Codec::H264
    }

    fn is_hardware(&self) -> bool {
        false
    }

    fn set_bitrate(&mut self, bps: u64) {
        self.bitrate_bps = bps;
        self.inner.set_bitrate(bps);
    }

    fn encode_frame(
        &mut self,
        frame: &CapturedLinuxFrame,
        force_keyframe: bool,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        let fw = (frame.width & !1).max(64);
        let fh = (frame.height & !1).max(64);
        if fw != self.width || fh != self.height {
            self.inner = OpenH264Encoder::new(fw, fh, self.fps, self.bitrate_bps)?;
            self.width = fw;
            self.height = fh;
        }
        self.inner.encode_bgra(
            &frame.bgra,
            frame.stride,
            fw,
            fh,
            frame.y_inverted,
            force_keyframe,
            out,
        )
    }
}

// ---------------------------------------------------------------------------
// Persistent low-latency FFmpeg NVENC / VA-API hardware encoder
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HwKind {
    Nvenc,
    Vaapi,
}

struct FfmpegProc {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    rx: Receiver<Vec<u8>>,
    reader_thread: Option<JoinHandle<()>>,
}

pub struct FfmpegHwEncoder {
    kind: HwKind,
    codec: Codec,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u64,
    hdr_p010: bool,
    render_node: Option<String>,
    proc: Option<FfmpegProc>,
    scratch_row_buf: Vec<u8>,
}

impl FfmpegHwEncoder {
    fn spawn(kind: HwKind, cfg: LinuxEncoderConfig, render_node: Option<String>) -> Result<Self> {
        let w = (cfg.width & !1).max(64);
        let h = (cfg.height & !1).max(64);
        let fps = cfg.fps.clamp(30, 144);
        let proc = FfmpegProc::spawn(kind, cfg, render_node.as_deref())?;
        Ok(Self {
            kind,
            codec: cfg.codec,
            width: w,
            height: h,
            fps,
            bitrate_bps: cfg.bitrate_bps,
            hdr_p010: cfg.hdr_p010,
            render_node,
            proc: Some(proc),
            scratch_row_buf: Vec::with_capacity((w as usize) * (h as usize) * 4),
        })
    }

    fn restart(&mut self) -> Result<()> {
        self.shutdown_child();
        let proc = FfmpegProc::spawn(
            self.kind,
            LinuxEncoderConfig {
                codec: self.codec,
                width: self.width,
                height: self.height,
                fps: self.fps,
                bitrate_bps: self.bitrate_bps,
                hdr_p010: self.hdr_p010,
            },
            self.render_node.as_deref(),
        )?;
        self.proc = Some(proc);
        Ok(())
    }

    fn shutdown_child(&mut self) {
        if let Some(mut p) = self.proc.take() {
            let _ = p.child.kill();
            let _ = p.child.wait();
            if let Some(t) = p.reader_thread.take() {
                let _ = t.join();
            }
        }
    }
}

impl FfmpegProc {
    fn spawn(kind: HwKind, cfg: LinuxEncoderConfig, render_node: Option<&str>) -> Result<Self> {
        let w = (cfg.width & !1).max(64);
        let h = (cfg.height & !1).max(64);
        let fps = cfg.fps.clamp(30, 144);
        let kbps = (cfg.bitrate_bps / 1000).clamp(1_000, 120_000);
        let bufsize = (kbps / 2).max(1_000);

        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-fflags",
            "+nobuffer",
            "-flags",
            "+low_delay",
        ]);

        if kind == HwKind::Vaapi {
            let node = render_node.unwrap_or("/dev/dri/renderD128");
            cmd.args(["-vaapi_device", node]);
        }

        cmd.args([
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgr0",
            "-s:v",
            &format!("{w}x{h}"),
            "-r",
            &fps.to_string(),
            "-i",
            "pipe:0",
            "-an",
            "-sn",
            "-dn",
        ]);

        match (kind, cfg.codec) {
            (HwKind::Nvenc, Codec::H264) => {
                cmd.args([
                    "-c:v",
                    "h264_nvenc",
                    "-preset",
                    "p1",
                    "-tune",
                    "ull",
                    "-rc",
                    "cbr",
                    "-zerolatency",
                    "1",
                    "-bf",
                    "0",
                    "-g",
                    &fps.to_string(),
                    "-aud",
                    "1",
                    "-b:v",
                    &format!("{kbps}k"),
                    "-maxrate",
                    &format!("{kbps}k"),
                    "-bufsize",
                    &format!("{bufsize}k"),
                    "-flush_packets",
                    "1",
                    "-f",
                    "h264",
                    "pipe:1",
                ]);
            }
            (HwKind::Nvenc, Codec::Hevc) => {
                cmd.args([
                    "-c:v",
                    "hevc_nvenc",
                    "-preset",
                    "p1",
                    "-tune",
                    "ull",
                    "-rc",
                    "cbr",
                    "-zerolatency",
                    "1",
                    "-bf",
                    "0",
                    "-g",
                    &fps.to_string(),
                    "-aud",
                    "1",
                ]);
                if cfg.hdr_p010 {
                    cmd.args([
                        "-profile:v",
                        "main10",
                        "-pix_fmt",
                        "p010le",
                        "-color_primaries",
                        "bt2020",
                        "-color_trc",
                        "smpte2084",
                        "-colorspace",
                        "bt2020nc",
                    ]);
                }
                cmd.args([
                    "-b:v",
                    &format!("{kbps}k"),
                    "-maxrate",
                    &format!("{kbps}k"),
                    "-bufsize",
                    &format!("{bufsize}k"),
                    "-flush_packets",
                    "1",
                    "-f",
                    "hevc",
                    "pipe:1",
                ]);
            }
            (HwKind::Nvenc, Codec::Av1) => {
                cmd.args([
                    "-c:v",
                    "av1_nvenc",
                    "-preset",
                    "p1",
                    "-tune",
                    "ull",
                    "-rc",
                    "cbr",
                    "-bf",
                    "0",
                    "-g",
                    &fps.to_string(),
                ]);
                if cfg.hdr_p010 {
                    cmd.args([
                        "-pix_fmt",
                        "p010le",
                        "-color_primaries",
                        "bt2020",
                        "-color_trc",
                        "smpte2084",
                        "-colorspace",
                        "bt2020nc",
                    ]);
                }
                cmd.args([
                    "-b:v",
                    &format!("{kbps}k"),
                    "-maxrate",
                    &format!("{kbps}k"),
                    "-bufsize",
                    &format!("{bufsize}k"),
                    "-flush_packets",
                    "1",
                    "-f",
                    "ivf",
                    "pipe:1",
                ]);
            }
            (HwKind::Vaapi, Codec::H264) => {
                cmd.args([
                    "-vf",
                    "format=nv12,hwupload",
                    "-c:v",
                    "h264_vaapi",
                    "-rc_mode",
                    "CBR",
                    "-bf",
                    "0",
                    "-g",
                    &fps.to_string(),
                    "-aud",
                    "1",
                    "-b:v",
                    &format!("{kbps}k"),
                    "-maxrate",
                    &format!("{kbps}k"),
                    "-bufsize",
                    &format!("{bufsize}k"),
                    "-flush_packets",
                    "1",
                    "-f",
                    "h264",
                    "pipe:1",
                ]);
            }
            (HwKind::Vaapi, Codec::Hevc) => {
                let vf = if cfg.hdr_p010 {
                    "format=p010,hwupload"
                } else {
                    "format=nv12,hwupload"
                };
                cmd.args([
                    "-vf",
                    vf,
                    "-c:v",
                    "hevc_vaapi",
                    "-rc_mode",
                    "CBR",
                    "-bf",
                    "0",
                    "-g",
                    &fps.to_string(),
                    "-aud",
                    "1",
                ]);
                if cfg.hdr_p010 {
                    cmd.args([
                        "-profile:v",
                        "main10",
                        "-color_primaries",
                        "bt2020",
                        "-color_trc",
                        "smpte2084",
                        "-colorspace",
                        "bt2020nc",
                    ]);
                }
                cmd.args([
                    "-b:v",
                    &format!("{kbps}k"),
                    "-maxrate",
                    &format!("{kbps}k"),
                    "-bufsize",
                    &format!("{bufsize}k"),
                    "-flush_packets",
                    "1",
                    "-f",
                    "hevc",
                    "pipe:1",
                ]);
            }
            (HwKind::Vaapi, Codec::Av1) => {
                let vf = if cfg.hdr_p010 {
                    "format=p010,hwupload"
                } else {
                    "format=nv12,hwupload"
                };
                cmd.args([
                    "-vf",
                    vf,
                    "-c:v",
                    "av1_vaapi",
                    "-rc_mode",
                    "CBR",
                    "-bf",
                    "0",
                    "-g",
                    &fps.to_string(),
                ]);
                if cfg.hdr_p010 {
                    cmd.args([
                        "-color_primaries",
                        "bt2020",
                        "-color_trc",
                        "smpte2084",
                        "-colorspace",
                        "bt2020nc",
                    ]);
                }
                cmd.args([
                    "-b:v",
                    &format!("{kbps}k"),
                    "-maxrate",
                    &format!("{kbps}k"),
                    "-bufsize",
                    &format!("{bufsize}k"),
                    "-flush_packets",
                    "1",
                    "-f",
                    "ivf",
                    "pipe:1",
                ]);
            }
        }

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = cmd.spawn().context("spawn ffmpeg hardware encoder")?;
        let stdin = BufWriter::with_capacity(
            (w as usize) * (h as usize) * 4,
            child.stdin.take().context("ffmpeg stdin missing")?,
        );
        let stdout = child.stdout.take().context("ffmpeg stdout missing")?;
        let (tx, rx) = mpsc::channel();
        let codec = cfg.codec;

        let reader_thread = thread::Builder::new()
            .name("reach-ff-enc-read".into())
            .spawn(move || read_ffmpeg_stream(stdout, codec, tx))
            .context("spawn ffmpeg stdout reader")?;

        Ok(Self {
            child,
            stdin,
            rx,
            reader_thread: Some(reader_thread),
        })
    }
}

impl Drop for FfmpegHwEncoder {
    fn drop(&mut self) {
        self.shutdown_child();
    }
}

impl LinuxEncoder for FfmpegHwEncoder {
    fn backend_name(&self) -> &'static str {
        match self.kind {
            HwKind::Nvenc => "NVENC (GPU)",
            HwKind::Vaapi => "VA-API (GPU)",
        }
    }

    fn codec(&self) -> Codec {
        self.codec
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn set_bitrate(&mut self, bps: u64) {
        // Restart cleanly only on substantial (>20%) bitrate steps to avoid disrupting IDR cadence.
        let prev = self.bitrate_bps.max(1);
        let diff_pct = ((bps as i128 - prev as i128).abs() * 100) / prev as i128;
        self.bitrate_bps = bps;
        if diff_pct >= 20 {
            let _ = self.restart();
        }
    }

    fn encode_frame(
        &mut self,
        frame: &CapturedLinuxFrame,
        force_keyframe: bool,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        let fw = (frame.width & !1).max(64);
        let fh = (frame.height & !1).max(64);
        if fw != self.width || fh != self.height || force_keyframe {
            self.width = fw;
            self.height = fh;
            // Restarting the lightweight low-delay pipe guarantees an immediate clean IDR + SPS/PPS.
            self.restart()?;
        }

        let row_bytes = (fw as usize) * 4;
        if frame.stride == row_bytes
            && !frame.y_inverted
            && frame.bgra.len() >= row_bytes * fh as usize
        {
            let proc = self.proc.as_mut().context("ffmpeg encoder process closed")?;
            proc.stdin
                .write_all(&frame.bgra[..row_bytes * fh as usize])
                .context("write frame to ffmpeg stdin")?;
        } else {
            self.scratch_row_buf.clear();
            self.scratch_row_buf.reserve(row_bytes * fh as usize);
            for y in 0..fh as usize {
                let src_y = if frame.y_inverted {
                    fh as usize - 1 - y
                } else {
                    y
                };
                let off = src_y * frame.stride;
                if off + row_bytes <= frame.bgra.len() {
                    self.scratch_row_buf
                        .extend_from_slice(&frame.bgra[off..off + row_bytes]);
                } else {
                    bail!(
                        "frame buffer too small ({} bytes for {}x{} stride {})",
                        frame.bgra.len(),
                        fw,
                        fh,
                        frame.stride
                    );
                }
            }
            let proc = self.proc.as_mut().context("ffmpeg encoder process closed")?;
            proc.stdin
                .write_all(&self.scratch_row_buf)
                .context("write tightly packed frame to ffmpeg stdin")?;
        }
        let proc = self.proc.as_mut().context("ffmpeg encoder process closed")?;
        proc.stdin.flush().context("flush ffmpeg stdin")?;

        let packet = proc
            .rx
            .recv_timeout(Duration::from_millis(250))
            .context("timed out waiting for encoded frame from ffmpeg hardware encoder")?;
        let is_kf = is_encoded_keyframe(&packet, self.codec);
        out.clear();
        out.extend_from_slice(&packet);
        Ok(is_kf)
    }
}

/// Create the best available Linux host encoder for `cfg` (NVENC -> VA-API -> OpenH264 CPU).
pub fn create_linux_encoder(cfg: LinuxEncoderConfig) -> Result<Box<dyn LinuxEncoder>> {
    let probe = probe_linux_encoders();

    if probe.nvenc.nvenc_lib_ok
        && probe.nvenc.cuda_driver_ok
        && probe.nvenc.ffmpeg_codecs.contains(&cfg.codec)
    {
        match FfmpegHwEncoder::spawn(HwKind::Nvenc, cfg, None) {
            Ok(enc) => {
                tracing::info!(
                    "Linux host encoder: NVENC ({:?} {}x{} @{}fps)",
                    cfg.codec,
                    cfg.width,
                    cfg.height,
                    cfg.fps
                );
                return Ok(Box::new(enc));
            }
            Err(e) => {
                tracing::warn!("NVENC init failed, falling back: {e:#}");
            }
        }
    }

    if let Some(node) = &probe.vaapi.render_node {
        if probe.vaapi.va_codecs.contains(&cfg.codec)
            && probe.vaapi.ffmpeg_codecs.contains(&cfg.codec)
        {
            match FfmpegHwEncoder::spawn(HwKind::Vaapi, cfg, Some(node.clone())) {
                Ok(enc) => {
                    tracing::info!(
                        "Linux host encoder: VA-API on {node} ({:?} {}x{} @{}fps)",
                        cfg.codec,
                        cfg.width,
                        cfg.height,
                        cfg.fps
                    );
                    return Ok(Box::new(enc));
                }
                Err(e) => {
                    tracing::warn!("VA-API init failed, falling back: {e:#}");
                }
            }
        }
    }

    // Always-available OpenH264 CPU fallback (H.264).
    let sw = SwOpenH264LinuxEncoder::new(LinuxEncoderConfig {
        codec: Codec::H264,
        ..cfg
    })?;
    tracing::info!(
        "Linux host encoder: OpenH264 CPU fallback (H.264 {}x{} @{}fps)",
        cfg.width,
        cfg.height,
        cfg.fps
    );
    Ok(Box::new(sw))
}

// ---------------------------------------------------------------------------
// Stream splitters (Annex-B AUD + IVF) and keyframe detectors
// ---------------------------------------------------------------------------

fn read_ffmpeg_stream(
    mut stdout: std::process::ChildStdout,
    codec: Codec,
    tx: mpsc::Sender<Vec<u8>>,
) {
    let fd = stdout.as_raw_fd();
    let mut chunk = [0u8; 65536];
    if codec == Codec::Av1 {
        let mut ivf = IvfFrameSplitter::new();
        loop {
            match stdout.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    ivf.push(&chunk[..n]);
                    while let Some(frame) = ivf.next_frame() {
                        if tx.send(frame).is_err() {
                            return;
                        }
                    }
                }
            }
        }
        return;
    }

    let mut splitter = AnnexBAuSplitter::new(codec);
    loop {
        // When we already buffered a VCL slice, poll briefly (2ms) so a single flushed frame
        // emits immediately without waiting for the next frame's AUD.
        if splitter.has_pending_vcl() {
            let ready = poll_fd_readable(fd, 2);
            if !ready {
                if let Some(au) = splitter.flush_pending() {
                    if tx.send(au).is_err() {
                        return;
                    }
                }
                continue;
            }
        }

        match stdout.read(&mut chunk) {
            Ok(0) | Err(_) => {
                if let Some(au) = splitter.flush_pending() {
                    let _ = tx.send(au);
                }
                break;
            }
            Ok(n) => {
                splitter.push(&chunk[..n]);
                while let Some(au) = splitter.next_complete_au() {
                    if tx.send(au).is_err() {
                        return;
                    }
                }
            }
        }
    }
}

fn poll_fd_readable(fd: c_int, timeout_ms: c_int) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let r = unsafe { libc::poll(&mut pfd as *mut libc::pollfd, 1, timeout_ms) };
    r > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0
}

/// Splits an IVF byte stream (32-byte header + `[u32 size][u64 pts][payload]` records)
/// into individual AV1 OBU frame packets.
pub struct IvfFrameSplitter {
    buf: Vec<u8>,
    header_consumed: bool,
}

impl IvfFrameSplitter {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(128 * 1024),
            header_consumed: false,
        }
    }

    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    pub fn next_frame(&mut self) -> Option<Vec<u8>> {
        if !self.header_consumed {
            if self.buf.len() < 32 {
                return None;
            }
            self.buf.drain(..32);
            self.header_consumed = true;
        }
        if self.buf.len() < 12 {
            return None;
        }
        let sz = u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
        if self.buf.len() < 12 + sz {
            return None;
        }
        let frame = self.buf[12..12 + sz].to_vec();
        self.buf.drain(..12 + sz);
        Some(frame)
    }
}

/// Splits an Annex-B H.264 / HEVC byte stream (emitted with `-aud 1`) into access units.
pub struct AnnexBAuSplitter {
    codec: Codec,
    buf: Vec<u8>,
}

impl AnnexBAuSplitter {
    pub fn new(codec: Codec) -> Self {
        Self {
            codec,
            buf: Vec::with_capacity(256 * 1024),
        }
    }

    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    pub fn next_complete_au(&mut self) -> Option<Vec<u8>> {
        let mut aud_positions = Vec::new();
        for (start, nal_off) in iter_annexb_nals(&self.buf) {
            if is_aud_nal(self.codec, &self.buf[nal_off..]) {
                aud_positions.push(start);
            }
        }
        if aud_positions.len() >= 2 {
            let end = aud_positions[1];
            let au = self.buf[..end].to_vec();
            self.buf.drain(..end);
            return Some(au);
        }
        None
    }

    pub fn has_pending_vcl(&self) -> bool {
        iter_annexb_nals(&self.buf)
            .into_iter()
            .any(|(_, nal_off)| is_vcl_nal(self.codec, &self.buf[nal_off..]))
    }

    pub fn flush_pending(&mut self) -> Option<Vec<u8>> {
        if self.buf.is_empty() {
            return None;
        }
        Some(std::mem::take(&mut self.buf))
    }
}

/// Returns `(start_code_offset, nal_header_offset)` for every Annex-B NAL unit in `data`.
fn iter_annexb_nals(data: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 && i + 3 < data.len() {
                out.push((i, i + 3));
                i += 3;
                continue;
            } else if i + 4 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                out.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn is_aud_nal(codec: Codec, nal: &[u8]) -> bool {
    let Some(&b0) = nal.first() else { return false };
    match codec {
        Codec::H264 => (b0 & 0x1f) == 9,
        Codec::Hevc => ((b0 >> 1) & 0x3f) == 35,
        Codec::Av1 => false,
    }
}

fn is_vcl_nal(codec: Codec, nal: &[u8]) -> bool {
    let Some(&b0) = nal.first() else { return false };
    match codec {
        Codec::H264 => matches!(b0 & 0x1f, 1..=5),
        Codec::Hevc => ((b0 >> 1) & 0x3f) <= 31,
        Codec::Av1 => true,
    }
}

pub fn is_encoded_keyframe(data: &[u8], codec: Codec) -> bool {
    match codec {
        Codec::H264 => iter_annexb_nals(data).into_iter().any(|(_, off)| {
            data.get(off)
                .map(|b| (b & 0x1f) == 5 || (b & 0x1f) == 7)
                .unwrap_or(false)
        }),
        Codec::Hevc => iter_annexb_nals(data).into_iter().any(|(_, off)| {
            data.get(off)
                .map(|b| {
                    let ty = (b >> 1) & 0x3f;
                    matches!(ty, 16..=21 | 32 | 33)
                })
                .unwrap_or(false)
        }),
        Codec::Av1 => {
            if let Some(&b0) = data.first() {
                let obu_type = (b0 >> 3) & 0x0f;
                obu_type == 1 || obu_type == 2
            } else {
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annexb_aud_splitter_separates_access_units_and_detects_idr() {
        let mut s = AnnexBAuSplitter::new(Codec::H264);
        // Frame 1: AUD(9) + SPS(7) + IDR(5)
        let f1 = [
            0, 0, 0, 1, 0x09, 0x10, 0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x65, 0x88, 0x99,
        ];
        // Frame 2: AUD(9) + non-IDR(1)
        let f2 = [0, 0, 0, 1, 0x09, 0x30, 0, 0, 0, 1, 0x41, 0xaa, 0xbb];

        s.push(&f1);
        assert!(s.next_complete_au().is_none());
        assert!(s.has_pending_vcl());

        s.push(&f2);
        let au1 = s
            .next_complete_au()
            .expect("AU 1 emitted when AU 2 AUD arrives");
        assert_eq!(au1, f1);
        assert!(is_encoded_keyframe(&au1, Codec::H264));

        let au2 = s.flush_pending().expect("AU 2 flushed");
        assert_eq!(au2, f2);
        assert!(!is_encoded_keyframe(&au2, Codec::H264));
    }

    #[test]
    fn ivf_splitter_parses_header_and_frames() {
        let mut s = IvfFrameSplitter::new();
        let mut stream = vec![0u8; 32];
        stream[..4].copy_from_slice(b"DKIF");
        // Frame 1 (5 bytes)
        stream.extend_from_slice(&5u32.to_le_bytes());
        stream.extend_from_slice(&0u64.to_le_bytes());
        stream.extend_from_slice(&[0x0a, 1, 2, 3, 4]); // OBU_SEQUENCE_HEADER
        // Frame 2 (3 bytes)
        stream.extend_from_slice(&3u32.to_le_bytes());
        stream.extend_from_slice(&1u64.to_le_bytes());
        stream.extend_from_slice(&[0x32, 9, 8]); // OBU_FRAME

        s.push(&stream);
        let f1 = s.next_frame().expect("frame 1");
        assert_eq!(f1, vec![0x0a, 1, 2, 3, 4]);
        assert!(is_encoded_keyframe(&f1, Codec::Av1));

        let f2 = s.next_frame().expect("frame 2");
        assert_eq!(f2, vec![0x32, 9, 8]);
        assert!(!is_encoded_keyframe(&f2, Codec::Av1));
        assert!(s.next_frame().is_none());
    }

    #[test]
    fn sw_openh264_linux_encoder_encodes_synthetic_frame() {
        let mut enc = SwOpenH264LinuxEncoder::new(LinuxEncoderConfig {
            codec: Codec::H264,
            width: 320,
            height: 240,
            fps: 60,
            bitrate_bps: 4_000_000,
            hdr_p010: false,
        })
        .expect("SwOpenH264LinuxEncoder::new");

        let mut bgra = vec![0u8; 320 * 240 * 4];
        for (i, px) in bgra.chunks_exact_mut(4).enumerate() {
            px[0] = (i % 251) as u8;
            px[1] = ((i / 3) % 251) as u8;
            px[2] = ((i / 7) % 251) as u8;
            px[3] = 255;
        }
        let frame = CapturedLinuxFrame {
            width: 320,
            height: 240,
            stride: 320 * 4,
            y_inverted: false,
            bgra,
            dmabuf_fd: None,
            drm_fourcc: 0x34325241,
            drm_modifier: 0,
            capture_path: "synthetic",
        };
        let mut bits = Vec::new();
        let kf = enc.encode_frame(&frame, true, &mut bits).expect("encode");
        assert!(kf, "first frame must be keyframe");
        assert!(!bits.is_empty());
        assert!(is_encoded_keyframe(&bits, Codec::H264));
    }
}
