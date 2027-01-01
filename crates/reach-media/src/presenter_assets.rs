//! Shared presenter assets: WGSL -> SPIR-V shader compilation (via `naga`) and
//! pure-Rust 8x8 bitmap stats overlay rasterization.
//!
//! Kept platform-independent inside `reach-media` so Windows builds and CI tests
//! compile and validate the exact Vulkan SPIR-V shaders and overlay rasterizer
//! used by the Linux Vulkan Wayland presenter.

use anyhow::{Context, Result};

/// WGSL shader rendering planar BT.709 NV12 (`y_tex` + `uv_tex`, `mode == 0`),
/// P010 10-bit (`mode == 3`), or `bgra_tex` (`mode == 1`) inside `video_rect`, plus optional
/// alpha-blended `overlay_tex` inside `overlay_rect`.
///
/// Authored directly in Vulkan clip coordinates (`y = -1` top, `y = +1` bottom)
/// so SPIR-V emission uses `WriterFlags::empty()` without Y-flipping.
pub const PRESENTER_WGSL: &str = r#"
struct PresenterParams {
    video_rect: vec4<f32>,
    overlay_rect: vec4<f32>,
    mode: u32,
    overlay_enabled: u32,
    color_space: u32,
    max_nits: f32,
    uv_scale: vec2<f32>,
    sharpness: f32,
    _pad: f32,
};

@group(0) @binding(0) var samp: sampler;
@group(0) @binding(1) var y_tex: texture_2d<f32>;
@group(0) @binding(2) var uv_tex: texture_2d<f32>;
@group(0) @binding(3) var bgra_tex: texture_2d<f32>;
@group(0) @binding(4) var overlay_tex: texture_2d<f32>;
@group(0) @binding(5) var<uniform> params: PresenterParams;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

fn pq_eotf(e: vec3<f32>) -> vec3<f32> {
    let m1 = 2610.0 / 16384.0;
    let m2 = 2523.0 / 4096.0 * 128.0;
    let c1 = 3424.0 / 4096.0;
    let c2 = 2413.0 / 4096.0 * 32.0;
    let c3 = 2392.0 / 4096.0 * 32.0;
    let ep = pow(clamp(e, vec3<f32>(0.0), vec3<f32>(1.0)), vec3<f32>(1.0 / m2));
    let num = max(ep - vec3<f32>(c1), vec3<f32>(0.0));
    let den = max(vec3<f32>(c2) - c3 * ep, vec3<f32>(1e-5));
    return pow(num / den, vec3<f32>(1.0 / m1)) * 10000.0;
}

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> VsOut {
    var out: VsOut;
    if (vid == 0u) {
        out.pos = vec4<f32>(-1.0, -1.0, 0.0, 1.0);
        out.uv = vec2<f32>(0.0, 0.0);
    } else if (vid == 1u) {
        out.pos = vec4<f32>(3.0, -1.0, 0.0, 1.0);
        out.uv = vec2<f32>(2.0, 0.0);
    } else {
        out.pos = vec4<f32>(-1.0, 3.0, 0.0, 1.0);
        out.uv = vec2<f32>(0.0, 2.0);
    }
    return out;
}

fn sample_video_rgb(s_uv: vec2<f32>) -> vec3<f32> {
    if (params.mode == 0u) {
        let y_raw = textureSampleLevel(y_tex, samp, s_uv, 0.0).r;
        let uv_raw = textureSampleLevel(uv_tex, samp, s_uv, 0.0).rg;
        let y_val = clamp((y_raw - (16.0 / 255.0)) * (255.0 / 219.0), 0.0, 1.0);
        let cb = uv_raw.x - (128.0 / 255.0);
        let cr = uv_raw.y - (128.0 / 255.0);
        let r = clamp(y_val + 1.792741 * cr, 0.0, 1.0);
        let g = clamp(y_val - 0.213249 * cb - 0.532909 * cr, 0.0, 1.0);
        let b = clamp(y_val + 2.112402 * cb, 0.0, 1.0);
        return vec3<f32>(r, g, b);
    } else if (params.mode == 3u) {
        let y_raw = textureSampleLevel(y_tex, samp, s_uv, 0.0).r;
        let uv_raw = textureSampleLevel(uv_tex, samp, s_uv, 0.0).rg;
        let y_val = clamp((y_raw - (64.0 / 1023.0)) * (1023.0 / 876.0), 0.0, 1.0);
        let cb = (uv_raw.x - (512.0 / 1023.0)) * (1023.0 / 896.0);
        let cr = (uv_raw.y - (512.0 / 1023.0)) * (1023.0 / 896.0);
        if (params.color_space == 0u) {
            let r = clamp(y_val + 1.5748 * cr, 0.0, 1.0);
            let g = clamp(y_val - 0.1873 * cb - 0.4681 * cr, 0.0, 1.0);
            let b = clamp(y_val + 1.8556 * cb, 0.0, 1.0);
            return vec3<f32>(r, g, b);
        } else {
            let r_pq = clamp(y_val + 1.4746 * cr, 0.0, 1.0);
            let g_pq = clamp(y_val - 0.16455 * cb - 0.57135 * cr, 0.0, 1.0);
            let b_pq = clamp(y_val + 1.8814 * cb, 0.0, 1.0);
            if (params.color_space == 2u) {
                return vec3<f32>(r_pq, g_pq, b_pq);
            } else {
                let lin2020 = pq_eotf(vec3<f32>(r_pq, g_pq, b_pq)) / max(params.max_nits, 200.0) * 1.4;
                let r709 = max(1.6605 * lin2020.r - 0.5876 * lin2020.g - 0.0728 * lin2020.b, 0.0);
                let g709 = max(-0.1246 * lin2020.r + 1.1329 * lin2020.g - 0.0083 * lin2020.b, 0.0);
                let b709 = max(-0.0182 * lin2020.r - 0.1006 * lin2020.g + 1.1187 * lin2020.b, 0.0);
                let mapped = vec3<f32>(r709, g709, b709) / (vec3<f32>(1.0) + vec3<f32>(r709, g709, b709));
                return pow(clamp(mapped, vec3<f32>(0.0), vec3<f32>(1.0)), vec3<f32>(1.0 / 2.2));
            }
        }
    } else {
        return textureSampleLevel(bgra_tex, samp, s_uv, 0.0).rgb;
    }
}

fn cas_sharpen_luma(center: vec3<f32>, s_uv: vec2<f32>, strength: f32) -> vec3<f32> {
    if (params.mode == 0u || params.mode == 3u) {
        let dims = vec2<f32>(textureDimensions(y_tex));
        let texel = 1.0 / max(dims, vec2<f32>(1.0, 1.0));
        let uv_max = max(params.uv_scale - texel * 0.5, vec2<f32>(0.0, 0.0));
        let n = textureSampleLevel(y_tex, samp, clamp(s_uv + vec2<f32>(0.0, -texel.y), vec2<f32>(0.0), uv_max), 0.0).r;
        let s = textureSampleLevel(y_tex, samp, clamp(s_uv + vec2<f32>(0.0,  texel.y), vec2<f32>(0.0), uv_max), 0.0).r;
        let w = textureSampleLevel(y_tex, samp, clamp(s_uv + vec2<f32>(-texel.x, 0.0), vec2<f32>(0.0), uv_max), 0.0).r;
        let e = textureSampleLevel(y_tex, samp, clamp(s_uv + vec2<f32>( texel.x, 0.0), vec2<f32>(0.0), uv_max), 0.0).r;
        let c = textureSampleLevel(y_tex, samp, clamp(s_uv, vec2<f32>(0.0), uv_max), 0.0).r;
        let mn = min(c, min(min(n, s), min(w, e)));
        let mx = max(c, max(max(n, s), max(w, e)));
        let amp = sqrt(clamp(min(mn, 1.0 - mx) / max(mx, 1e-4), 0.0, 1.0));
        let weight = amp * mix(-0.125, -0.2, clamp(strength, 0.0, 1.0));
        let sharpened = (c + weight * (n + s + w + e)) / (1.0 + 4.0 * weight);
        let delta = clamp(sharpened - c, -0.15, 0.15);
        return clamp(center + vec3<f32>(delta * strength * 2.0), vec3<f32>(0.0), vec3<f32>(1.0));
    } else {
        let dims = vec2<f32>(textureDimensions(bgra_tex));
        let texel = 1.0 / max(dims, vec2<f32>(1.0, 1.0));
        let uv_max = max(params.uv_scale - texel * 0.5, vec2<f32>(0.0, 0.0));
        let n = textureSampleLevel(bgra_tex, samp, clamp(s_uv + vec2<f32>(0.0, -texel.y), vec2<f32>(0.0), uv_max), 0.0).rgb;
        let s = textureSampleLevel(bgra_tex, samp, clamp(s_uv + vec2<f32>(0.0,  texel.y), vec2<f32>(0.0), uv_max), 0.0).rgb;
        let w = textureSampleLevel(bgra_tex, samp, clamp(s_uv + vec2<f32>(-texel.x, 0.0), vec2<f32>(0.0), uv_max), 0.0).rgb;
        let e = textureSampleLevel(bgra_tex, samp, clamp(s_uv + vec2<f32>( texel.x, 0.0), vec2<f32>(0.0), uv_max), 0.0).rgb;
        let mn = min(center, min(min(n, s), min(w, e)));
        let mx = max(center, max(max(n, s), max(w, e)));
        let amp = sqrt(clamp(min(mn, vec3<f32>(1.0) - mx) / max(mx, vec3<f32>(1e-4)), vec3<f32>(0.0), vec3<f32>(1.0)));
        let k = amp * mix(-0.125, -0.2, clamp(strength, 0.0, 1.0));
        let out_c = (center + k * (n + s + w + e)) / (vec3<f32>(1.0) + 4.0 * k);
        return clamp(mix(center, out_c, clamp(strength, 0.0, 1.0)), vec3<f32>(0.0), vec3<f32>(1.0));
    }
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let v_span = max(params.video_rect.zw - params.video_rect.xy, vec2<f32>(1e-5, 1e-5));
    let v_uv = (in.uv - params.video_rect.xy) / v_span;

    var color = vec3<f32>(0.04, 0.04, 0.05);
    if (params.mode != 2u && v_uv.x >= 0.0 && v_uv.x <= 1.0 && v_uv.y >= 0.0 && v_uv.y <= 1.0) {
        let s_uv = v_uv * params.uv_scale;
        color = sample_video_rgb(s_uv);
        if (params.sharpness > 0.001 && params.color_space != 2u) {
            color = cas_sharpen_luma(color, s_uv, params.sharpness);
        }
    }

    if ((params.overlay_enabled & 1u) != 0u) {
        let o_span = max(params.overlay_rect.zw - params.overlay_rect.xy, vec2<f32>(1e-5, 1e-5));
        let o_uv = (in.uv - params.overlay_rect.xy) / o_span;
        if (o_uv.x >= 0.0 && o_uv.x <= 1.0 && o_uv.y >= 0.0 && o_uv.y <= 1.0) {
            let ov = textureSampleLevel(overlay_tex, samp, o_uv, 0.0);
            color = mix(color, ov.rgb, ov.a);
        }
    }

    let drop_flags = params.overlay_enabled & 6u;
    if (drop_flags != 0u) {
        let edge_x = min(in.uv.x, 1.0 - in.uv.x);
        let edge_y = min(in.uv.y, 1.0 - in.uv.y);
        let edge = min(edge_x, edge_y);
        if (edge < 0.018) {
            let glow = pow(clamp(1.0 - edge / 0.018, 0.0, 1.0), 1.6);
            let tint = select(vec3<f32>(0.98, 0.72, 0.18), vec3<f32>(0.22, 0.88, 0.62), (drop_flags & 2u) != 0u);
            color = mix(color, tint, glow * 0.82);
        }
    }

    return vec4<f32>(color, 1.0);
}
"#;

/// Uniform buffer payload matching `PresenterParams` in [`PRESENTER_WGSL`].
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct PresenterParamsGpu {
    pub video_rect: [f32; 4],
    pub overlay_rect: [f32; 4],
    pub mode: u32,
    pub overlay_enabled: u32,
    pub color_space: u32,
    pub max_nits: f32,
    pub uv_scale: [f32; 2],
    pub sharpness: f32,
    pub _pad: f32,
}

impl PresenterParamsGpu {
    pub fn as_bytes(&self) -> &[u8] {
        unsafe {
            std::slice::from_raw_parts(
                (self as *const Self).cast::<u8>(),
                std::mem::size_of::<Self>(),
            )
        }
    }
}

/// Compute the visible (unpadded) content dimensions and UV crop scale `[u_max, v_max]`
/// when a hardware encoder pads coded frames to block alignment (e.g. RDNA 3 AV1 64×16 alignment
/// padding `1610x540` up to `1664x544`).
pub fn compute_content_crop_and_dims(
    frame_w: u32,
    frame_h: u32,
    stream_w: u32,
    stream_h: u32,
) -> ((u32, u32), [f32; 2]) {
    if stream_w >= 2
        && stream_h >= 2
        && frame_w >= stream_w
        && (frame_w - stream_w) < 128
        && frame_h >= stream_h
        && (frame_h - stream_h) < 128
    {
        (
            (stream_w, stream_h),
            [
                stream_w as f32 / frame_w.max(1) as f32,
                stream_h as f32 / frame_h.max(1) as f32,
            ],
        )
    } else {
        ((frame_w.max(2), frame_h.max(2)), [1.0, 1.0])
    }
}

/// Compute normalized `(min_x, min_y, max_x, max_y)` video destination rectangle inside the
/// swapchain. When `preserve_aspect` is true, fits the source frame with dark letterboxing.
pub fn compute_aspect_fit_rect(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    preserve_aspect: bool,
) -> [f32; 4] {
    if !preserve_aspect || src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return [0.0, 0.0, 1.0, 1.0];
    }
    let src_ar = src_w as f32 / src_h as f32;
    let dst_ar = dst_w as f32 / dst_h as f32;
    if (src_ar - dst_ar).abs() < 1e-3 {
        return [0.0, 0.0, 1.0, 1.0];
    }
    if src_ar > dst_ar {
        let h_frac = (dst_ar / src_ar).clamp(0.05, 1.0);
        let pad_y = (1.0 - h_frac) * 0.5;
        [0.0, pad_y, 1.0, 1.0 - pad_y]
    } else {
        let w_frac = (src_ar / dst_ar).clamp(0.05, 1.0);
        let pad_x = (1.0 - w_frac) * 0.5;
        [pad_x, 0.0, 1.0 - pad_x, 1.0]
    }
}

/// Map a window-space pointer coordinate `(x, y)` inside `(win_w, win_h)` into normalized
/// remote desktop coordinates `(0..=65535, 0..=65535)` respecting aspect-fit letterboxing.
pub fn map_window_point_to_video_norm(
    x: f64,
    y: f64,
    win_w: u32,
    win_h: u32,
    src_w: u32,
    src_h: u32,
    preserve_aspect: bool,
) -> (u16, u16) {
    let r = compute_aspect_fit_rect(src_w, src_h, win_w, win_h, preserve_aspect);
    let fw = win_w.max(1) as f64;
    let fh = win_h.max(1) as f64;
    let left = r[0] as f64 * fw;
    let top = r[1] as f64 * fh;
    let w = ((r[2] - r[0]) as f64 * fw).max(1.0);
    let h = ((r[3] - r[1]) as f64 * fh).max(1.0);
    let nx = ((x - left) / w).clamp(0.0, 1.0);
    let ny = ((y - top) / h).clamp(0.0, 1.0);
    ((nx * 65535.0) as u16, (ny * 65535.0) as u16)
}

/// Compile and validate [`PRESENTER_WGSL`] into Vulkan SPIR-V 1.3 words `(vertex_spv, fragment_spv)`.
pub fn compile_presenter_spirv() -> Result<(Vec<u32>, Vec<u32>)> {
    let module = naga::front::wgsl::parse_str(PRESENTER_WGSL)
        .map_err(|e| anyhow::anyhow!("WGSL parse error:\n{}", e.emit_to_string(PRESENTER_WGSL)))?;
    let info = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .map_err(|e| anyhow::anyhow!("WGSL validation error: {e:?}"))?;

    let opts = naga::back::spv::Options {
        lang_version: (1, 3),
        flags: naga::back::spv::WriterFlags::empty(),
        ..Default::default()
    };

    let vs_words = naga::back::spv::write_vec(
        &module,
        &info,
        &opts,
        Some(&naga::back::spv::PipelineOptions {
            shader_stage: naga::ShaderStage::Vertex,
            entry_point: "vs_main".to_string(),
        }),
    )
    .context("emit vertex SPIR-V")?;

    let fs_words = naga::back::spv::write_vec(
        &module,
        &info,
        &opts,
        Some(&naga::back::spv::PipelineOptions {
            shader_stage: naga::ShaderStage::Fragment,
            entry_point: "fs_main".to_string(),
        }),
    )
    .context("emit fragment SPIR-V")?;

    Ok((vs_words, fs_words))
}

#[derive(Debug, Clone)]
pub struct StatsOverlayData {
    pub path_label: String,
    pub is_direct: bool,
    pub presenter_label: String,
    pub present_mode_label: String,
    pub low_latency_mode: bool,
    pub color_path_label: String,
    pub decoder_name: String,
    pub codec_label: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub dec_p50_ms: f64,
    pub dec_p99_ms: f64,
    pub cap_ms: f64,
    pub enc_ms: f64,
    pub net_ms: f64,
    pub present_ms: f64,
    pub bitrate_mbps: f64,
    pub target_bitrate_mbps: f64,
    pub crisp_text: bool,
    pub rtt_ms: f64,
    pub fec_recovered: u64,
    pub fec_lost: u64,
    pub audio_label: String,
    pub mouse_mode_label: String,
    pub resize_frozen: bool,
}

impl Default for StatsOverlayData {
    fn default() -> Self {
        Self {
            path_label: "CONNECTING".into(),
            is_direct: false,
            presenter_label: "Vulkan".into(),
            present_mode_label: "IMMEDIATE".into(),
            low_latency_mode: true,
            color_path_label: "NV12 GPU".into(),
            decoder_name: "init".into(),
            codec_label: "--".into(),
            width: 0,
            height: 0,
            fps: 0,
            dec_p50_ms: 0.0,
            dec_p99_ms: 0.0,
            cap_ms: 0.0,
            enc_ms: 0.0,
            net_ms: 0.0,
            present_ms: 0.0,
            bitrate_mbps: 0.0,
            target_bitrate_mbps: 0.0,
            crisp_text: false,
            rtt_ms: 0.0,
            fec_recovered: 0,
            fec_lost: 0,
            audio_label: "Off".into(),
            mouse_mode_label: "Auto".into(),
            resize_frozen: false,
        }
    }
}

pub const CORNER_PILL_WIDTH: u32 = 88;
pub const CORNER_PILL_HEIGHT: u32 = 28;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OverlayPlacement {
    #[default]
    TopLeft,
    TopRight,
    BottomRight,
    Center,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastAction {
    Primary,
    Secondary,
    Dismiss,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionToastHitBox {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub action: ToastAction,
}

#[derive(Debug, Clone, Default)]
pub struct ActionToastLayout {
    pub width: u32,
    pub height: u32,
    pub placement: OverlayPlacement,
    pub buttons: Vec<ActionToastHitBox>,
}

impl ActionToastLayout {
    pub fn hit_test(&self, ox: u32, oy: u32) -> Option<ToastAction> {
        self.buttons.iter().find_map(|b| {
            if ox >= b.x && ox < b.x + b.w && oy >= b.y && oy < b.y + b.h {
                Some(b.action)
            } else {
                None
            }
        })
    }
}

#[derive(Debug, Clone)]
pub struct TransferProgressOverlayData {
    pub direction_receiving: bool,
    pub file_name: String,
    pub transferred_bytes: u64,
    pub total_bytes: u64,
    pub speed_bps: u64,
    pub active_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickMenuAction {
    Close,
    SetTargetFps(u32),   // 0 = Auto, 15, 30, 60, 120
    SetVideoCodec(u8),   // 0 = Auto, 1 = AV1, 2 = HEVC, 3 = H.264
    SetLowLatency(bool), // true = Low-Latency, false = Smooth VSync
    ToggleCrispText,
    ToggleAudio,
    ToggleMic,
    ToggleMicMode,
    CyclePttKey,
    ToggleHud,
    ToggleForwardKeys,
    SetMousePolicy(u8), // 0 = Auto, 1 = ForceAbsolute, 2 = ForceRelative
    UnlockMouse,
    ToggleLiveResize,
    ForceResize,
    RefreshSources,
    SelectMonitor(usize),
    SelectWindow(usize),
    SendFile,
    OpenInbox,
    OpenCopiedUrl,
    RequestRestartHost,
    Disconnect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuickMenuHitBox {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub action: QuickMenuAction,
}

#[derive(Debug, Clone, Default)]
pub struct QuickMenuLayout {
    pub width: u32,
    pub height: u32,
    pub buttons: Vec<QuickMenuHitBox>,
}

impl QuickMenuLayout {
    pub fn hit_test(&self, ox: u32, oy: u32) -> Option<QuickMenuAction> {
        self.buttons.iter().find_map(|b| {
            if ox >= b.x && ox < b.x + b.w && oy >= b.y && oy < b.y + b.h {
                Some(b.action)
            } else {
                None
            }
        })
    }
}

#[derive(Debug, Clone)]
pub struct QuickMenuOverlayData {
    pub host_name: String,
    pub path_label: String,
    pub is_direct: bool,
    pub rtt_ms: f64,
    pub target_fps: u32,
    pub stream_fps: u32,
    pub low_latency_mode: bool,
    pub crisp_text: bool,
    pub codec_pref: u8,             // 0 = Auto, 1 = AV1, 2 = HEVC, 3 = H.264
    pub codec_supported: [bool; 3], // [AV1, HEVC, H.264]
    pub live_resize: bool,
    pub audio_muted: bool,
    pub mic_supported: bool,
    pub mic_enabled: bool,
    pub mic_ptt_mode: bool,
    pub ptt_key_label: String,
    pub mic_transmitting: bool,
    pub mic_level: f32,
    pub stats_enabled: bool,
    pub forward_keys: bool,
    pub mouse_policy: u8,
    pub mouse_locked: bool,
    pub monitors: Vec<String>,
    pub active_monitor_idx: Option<usize>,
    pub windows: Vec<String>,
    pub active_window_idx: Option<usize>,
    pub active_target_label: String,
    pub inbox_label: String,
    pub active_transfers: usize,
    pub has_copied_url: bool,
    pub restart_confirm_armed: bool,
    pub is_local_loopback: bool,
    pub view_only: bool,
    pub hovered: Option<QuickMenuAction>,
}

#[derive(Debug, Clone)]
pub struct OverlaySurface {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub placement: OverlayPlacement,
}

/// Compute overlay destination rectangle `[x0, y0, x1, y1]` in swapchain/window physical pixels.
pub fn compute_overlay_rect_px(
    ov_w: u32,
    ov_h: u32,
    dst_w: u32,
    dst_h: u32,
    placement: OverlayPlacement,
) -> [f32; 4] {
    let dw = dst_w.max(1) as f32;
    let dh = dst_h.max(1) as f32;
    let ow = ov_w.max(1) as f32;
    let oh = ov_h.max(1) as f32;
    let pad = 14.0f32.min(dw * 0.04).min(dh * 0.04);
    let max_w = (dw - pad * 2.0).max(32.0);
    let max_h = (dh - pad * 2.0).max(24.0);
    let scale = (max_w / ow).min(max_h / oh).min(1.0);
    let draw_w = ow * scale;
    let draw_h = oh * scale;
    let (x0, y0) = match placement {
        OverlayPlacement::TopLeft => (pad, pad),
        OverlayPlacement::TopRight => ((dw - pad - draw_w).max(pad), pad),
        OverlayPlacement::BottomRight => ((dw - pad - draw_w).max(pad), (dh - pad - draw_h).max(pad)),
        OverlayPlacement::Center => (((dw - draw_w) * 0.5).max(pad), ((dh - draw_h) * 0.5).max(pad)),
    };
    [x0, y0, x0 + draw_w, y0 + draw_h]
}

/// Compute normalized `[x0, y0, x1, y1]` overlay rectangle for GPU shaders.
pub fn compute_overlay_rect_norm(
    ov_w: u32,
    ov_h: u32,
    dst_w: u32,
    dst_h: u32,
    placement: OverlayPlacement,
) -> [f32; 4] {
    let r = compute_overlay_rect_px(ov_w, ov_h, dst_w, dst_h, placement);
    let dw = dst_w.max(1) as f32;
    let dh = dst_h.max(1) as f32;
    [r[0] / dw, r[1] / dh, r[2] / dw, r[3] / dh]
}

/// Map a window/surface physical pixel coordinate `(win_x, win_y)` into overlay texture pixels.
pub fn map_window_point_to_overlay(
    win_x: f32,
    win_y: f32,
    win_w: u32,
    win_h: u32,
    ov_w: u32,
    ov_h: u32,
    placement: OverlayPlacement,
) -> Option<(u32, u32)> {
    if ov_w == 0 || ov_h == 0 {
        return None;
    }
    let r = compute_overlay_rect_px(ov_w, ov_h, win_w, win_h, placement);
    if win_x < r[0] || win_x >= r[2] || win_y < r[1] || win_y >= r[3] {
        return None;
    }
    let span_x = (r[2] - r[0]).max(1e-3);
    let span_y = (r[3] - r[1]).max(1e-3);
    let ox = (((win_x - r[0]) / span_x) * ov_w as f32).floor() as i64;
    let oy = (((win_y - r[1]) / span_y) * ov_h as f32).floor() as i64;
    if ox >= 0 && ox < ov_w as i64 && oy >= 0 && oy < ov_h as i64 {
        Some((ox as u32, oy as u32))
    } else {
        None
    }
}

/// Alpha-blend an RGBA8 overlay surface onto a `BGRA8`/`XRGB8888` software framebuffer (`wl_shm`).
pub fn blend_overlay_into_bgra(
    dst_bgra: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    ov: &OverlaySurface,
) {
    if ov.width == 0 || ov.height == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }
    let r = compute_overlay_rect_px(ov.width, ov.height, dst_w, dst_h, ov.placement);
    let x0 = (r[0].floor().max(0.0) as u32).min(dst_w);
    let y0 = (r[1].floor().max(0.0) as u32).min(dst_h);
    let x1 = (r[2].ceil().max(0.0) as u32).min(dst_w);
    let y1 = (r[3].ceil().max(0.0) as u32).min(dst_h);
    let span_x = (r[2] - r[0]).max(1e-3);
    let span_y = (r[3] - r[1]).max(1e-3);
    let max_bytes = (dst_w as usize) * (dst_h as usize) * 4;
    if dst_bgra.len() < max_bytes {
        return;
    }
    for dy in y0..y1 {
        let sy = ((((dy as f32 - r[1]) / span_y) * ov.height as f32) as u32).min(ov.height - 1);
        for dx in x0..x1 {
            let sx = ((((dx as f32 - r[0]) / span_x) * ov.width as f32) as u32).min(ov.width - 1);
            let s_idx = ((sy * ov.width + sx) * 4) as usize;
            let sa = ov.rgba[s_idx + 3] as u32;
            if sa == 0 {
                continue;
            }
            let d_idx = ((dy * dst_w + dx) * 4) as usize;
            let inv_a = 255 - sa;
            let sr = ov.rgba[s_idx] as u32;
            let sg = ov.rgba[s_idx + 1] as u32;
            let sb = ov.rgba[s_idx + 2] as u32;
            let db = dst_bgra[d_idx] as u32;
            let dg = dst_bgra[d_idx + 1] as u32;
            let dr = dst_bgra[d_idx + 2] as u32;
            dst_bgra[d_idx] = ((sb * sa + db * inv_a) / 255) as u8;
            dst_bgra[d_idx + 1] = ((sg * sa + dg * inv_a) / 255) as u8;
            dst_bgra[d_idx + 2] = ((sr * sa + dr * inv_a) / 255) as u8;
            dst_bgra[d_idx + 3] = 255;
        }
    }
}

fn fill_rounded_rect(
    rgba: &mut [u8],
    surf_w: u32,
    surf_h: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    radius: u32,
    fill: [u8; 4],
    border: Option<[u8; 4]>,
) {
    if w == 0 || h == 0 {
        return;
    }
    let rad = radius.min(w / 2).min(h / 2) as f32;
    let x_end = (x + w).min(surf_w);
    let y_end = (y + h).min(surf_h);
    let fx0 = x as f32;
    let fy0 = y as f32;
    let fx1 = (x + w) as f32;
    let fy1 = (y + h) as f32;

    for py in y..y_end {
        let cy = py as f32 + 0.5;
        for px in x..x_end {
            let cx = px as f32 + 0.5;
            let corner_dx = if cx < fx0 + rad {
                (fx0 + rad) - cx
            } else if cx > fx1 - rad {
                cx - (fx1 - rad)
            } else {
                0.0
            };
            let corner_dy = if cy < fy0 + rad {
                (fy0 + rad) - cy
            } else if cy > fy1 - rad {
                cy - (fy1 - rad)
            } else {
                0.0
            };
            let dist = (corner_dx * corner_dx + corner_dy * corner_dy).sqrt();
            if rad > 0.0 && dist > rad + 0.15 {
                continue;
            }
            let is_border = if let Some(_bc) = border {
                if rad > 0.0 && (corner_dx > 0.0 || corner_dy > 0.0) {
                    dist >= rad - 1.05
                } else {
                    px == x || py == y || px + 1 == x + w || py + 1 == y + h
                }
            } else {
                false
            };
            let color = if is_border { border.unwrap() } else { fill };
            let idx = ((py * surf_w + px) * 4) as usize;
            if color[3] == 255 || rgba[idx + 3] == 0 {
                rgba[idx..idx + 4].copy_from_slice(&color);
            } else {
                let sa = color[3] as u32;
                let da = rgba[idx + 3] as u32;
                let out_a = sa + da * (255 - sa) / 255;
                if out_a > 0 {
                    for c in 0..3 {
                        let sc = color[c] as u32;
                        let dc = rgba[idx + c] as u32;
                        rgba[idx + c] =
                            ((sc * sa + dc * da * (255 - sa) / 255) / out_a).min(255) as u8;
                    }
                    rgba[idx + 3] = out_a.min(255) as u8;
                }
            }
        }
    }
}

fn draw_dot(
    rgba: &mut [u8],
    surf_w: u32,
    surf_h: u32,
    cx: f32,
    cy: f32,
    radius: f32,
    color: [u8; 4],
) {
    let x0 = (cx - radius).floor().max(0.0) as u32;
    let y0 = (cy - radius).floor().max(0.0) as u32;
    let x1 = ((cx + radius).ceil().max(0.0) as u32).min(surf_w);
    let y1 = ((cy + radius).ceil().max(0.0) as u32).min(surf_h);
    let r2 = radius * radius;
    for py in y0..y1 {
        let dy = py as f32 + 0.5 - cy;
        for px in x0..x1 {
            let dx = px as f32 + 0.5 - cx;
            if dx * dx + dy * dy <= r2 {
                let idx = ((py * surf_w + px) * 4) as usize;
                rgba[idx..idx + 4].copy_from_slice(&color);
            }
        }
    }
}

fn draw_hline(
    rgba: &mut [u8],
    surf_w: u32,
    surf_h: u32,
    x: u32,
    y: u32,
    w: u32,
    color: [u8; 4],
) {
    if y >= surf_h {
        return;
    }
    let x_end = (x + w).min(surf_w);
    for px in x..x_end {
        let idx = ((y * surf_w + px) * 4) as usize;
        rgba[idx..idx + 4].copy_from_slice(&color);
    }
}

fn truncate_ascii(s: &str, max_chars: usize) -> String {
    let clean: String = s
        .chars()
        .map(|c| {
            let code = c as u32;
            if (0x20..=0x7E).contains(&code) {
                c
            } else {
                '?'
            }
        })
        .collect();
    if clean.chars().count() <= max_chars {
        clean
    } else if max_chars <= 3 {
        clean.chars().take(max_chars).collect()
    } else {
        let mut out: String = clean.chars().take(max_chars - 2).collect();
        out.push_str("..");
        out
    }
}

fn draw_text_centered(
    rgba: &mut [u8],
    surf_w: u32,
    surf_h: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    text: &str,
    color: [u8; 4],
) {
    let max_chars = (w.saturating_sub(8) / 8) as usize;
    let label = truncate_ascii(text, max_chars.max(1));
    let tw = label.chars().count() as u32 * 8;
    let tx = x + w.saturating_sub(tw) / 2;
    let ty = y + h.saturating_sub(8) / 2;
    draw_text(rgba, surf_w, surf_h, tx, ty, &label, color);
}

fn draw_button(
    rgba: &mut [u8],
    surf_w: u32,
    surf_h: u32,
    buttons: &mut Vec<QuickMenuHitBox>,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    label: &str,
    active: bool,
    disabled: bool,
    danger: bool,
    hovered: Option<QuickMenuAction>,
    action: QuickMenuAction,
) {
    let is_hover = !disabled && hovered == Some(action);
    let (fill, border, fg) = if disabled {
        ([20, 26, 38, 190], [42, 52, 70, 200], [108, 122, 144, 220])
    } else if danger {
        if is_hover {
            ([215, 58, 73, 255], [248, 113, 113, 255], [255, 255, 255, 255])
        } else {
            ([122, 34, 44, 240], [220, 82, 92, 235], [254, 226, 226, 255])
        }
    } else if active {
        if is_hover {
            ([62, 134, 226, 255], [147, 197, 253, 255], [255, 255, 255, 255])
        } else {
            ([37, 99, 185, 245], [96, 165, 250, 255], [241, 245, 249, 255])
        }
    } else if is_hover {
        ([44, 58, 82, 248], [116, 146, 190, 255], [255, 255, 255, 255])
    } else {
        ([24, 33, 49, 235], [56, 72, 98, 230], [218, 228, 242, 255])
    };
    fill_rounded_rect(rgba, surf_w, surf_h, x, y, w, h, 6, fill, Some(border));
    draw_text_centered(rgba, surf_w, surf_h, x, y, w, h, label, fg);
    if !disabled {
        buttons.push(QuickMenuHitBox { x, y, w, h, action });
    }
}

fn render_card_lines(
    lines: &[(&str, [u8; 4])],
    accent: [u8; 4],
    min_cols: usize,
    placement: OverlayPlacement,
) -> OverlaySurface {
    let max_chars = lines
        .iter()
        .map(|(s, _)| s.chars().count())
        .max()
        .unwrap_or(min_cols)
        .max(min_cols);
    let pad_x = 14u32;
    let pad_y = 10u32;
    let line_h = 16u32;
    let width = (pad_x + max_chars as u32 * 8 + 14).clamp(300, 880);
    let height = pad_y * 2 + (lines.len() as u32) * line_h;

    let mut rgba = vec![0u8; (width * height * 4) as usize];
    fill_rounded_rect(
        &mut rgba,
        width,
        height,
        0,
        0,
        width,
        height,
        8,
        [12, 16, 24, 228],
        Some([76, 94, 122, 238]),
    );
    fill_rounded_rect(&mut rgba, width, height, 0, 0, 4, height, 2, accent, None);

    for (row_idx, (text, color)) in lines.iter().enumerate() {
        let base_y = pad_y + (row_idx as u32) * line_h + 4;
        let clean = truncate_ascii(text, max_chars + 4);
        draw_text(&mut rgba, width, height, pad_x, base_y, &clean, *color);
    }

    OverlaySurface { width, height, rgba, placement }
}

/// Draw a glowing drag-and-drop border directly into a software `BGRA8`/`XRGB8888` framebuffer (`wl_shm`).
pub fn draw_drop_zone_border_bgra(dst_bgra: &mut [u8], dst_w: u32, dst_h: u32, accepted: bool) {
    if dst_w == 0 || dst_h == 0 || dst_bgra.len() < (dst_w as usize) * (dst_h as usize) * 4 {
        return;
    }
    let thickness = 10u32.min(dst_w / 6).min(dst_h / 6).max(2);
    let (tr, tg, tb) = if accepted {
        (56u32, 224, 158)
    } else {
        (250u32, 184, 46)
    };
    for y in 0..dst_h {
        let dy = y.min(dst_h - 1 - y);
        for x in 0..dst_w {
            let dx = x.min(dst_w - 1 - x);
            let d = dx.min(dy);
            if d < thickness {
                let a = ((thickness - d) as f32 / thickness as f32).powf(1.4) * 0.85;
                let sa = (a * 255.0) as u32;
                let inv = 255 - sa;
                let idx = ((y * dst_w + x) * 4) as usize;
                dst_bgra[idx] = ((tb * sa + dst_bgra[idx] as u32 * inv) / 255) as u8;
                dst_bgra[idx + 1] = ((tg * sa + dst_bgra[idx + 1] as u32 * inv) / 255) as u8;
                dst_bgra[idx + 2] = ((tr * sa + dst_bgra[idx + 2] as u32 * inv) / 255) as u8;
                dst_bgra[idx + 3] = 255;
            }
        }
    }
}

/// Rasterize the centered drag-and-drop prompt card shown while files hover over the stream window.
pub fn render_drop_zone_overlay(host_name: &str, file_count: usize, accepted: bool) -> OverlaySurface {
    if !accepted {
        let lines = [
            ("FILE TRANSFERS DISABLED BY HOST", [254u8, 243, 199, 255]),
            ("Enable file sharing on the host to drop files here", [251u8, 191, 36, 255]),
        ];
        return render_card_lines(&lines, [251, 191, 36, 255], 50, OverlayPlacement::Center);
    }
    let target = if host_name.trim().is_empty() {
        "HOST".to_string()
    } else {
        host_name.to_uppercase()
    };
    let count_lbl = if file_count <= 1 {
        "Drop to send 1 file directly to host".to_string()
    } else {
        format!("Drop to send {file_count} files directly to host")
    };
    let title = format!("DROP TO SEND TO {target}");
    let lines = [
        (title.as_str(), [236u8, 253, 245, 255]),
        (count_lbl.as_str(), [110u8, 231, 183, 255]),
    ];
    render_card_lines(&lines, [52, 211, 153, 255], 48, OverlayPlacement::Center)
}

fn fmt_overlay_speed(bps: u64) -> String {
    if bps >= 1_000_000 {
        format!("{:.1} MB/s", bps as f64 / 1_000_000.0)
    } else if bps >= 1_000 {
        format!("{:.0} KB/s", bps as f64 / 1_000.0)
    } else {
        format!("{bps} B/s")
    }
}

/// Rasterize a compact floating bottom-right transfer progress/speed pill during active file sync.
pub fn render_transfer_progress_overlay(d: &TransferProgressOverlayData) -> OverlaySurface {
    let width = 368u32;
    let height = 56u32;
    let mut rgba = vec![0u8; (width * height * 4) as usize];
    let accent = if d.direction_receiving {
        [52u8, 211, 153, 255]
    } else {
        [96u8, 165, 250, 255]
    };
    fill_rounded_rect(
        &mut rgba,
        width,
        height,
        0,
        0,
        width,
        height,
        10,
        [11, 16, 26, 236],
        Some([64, 86, 118, 244]),
    );
    fill_rounded_rect(&mut rgba, width, height, 0, 0, 4, height, 2, accent, None);

    let verb = if d.direction_receiving { "Receiving" } else { "Sending" };
    let extra = if d.active_count > 1 {
        format!(" (+{})", d.active_count - 1)
    } else {
        String::new()
    };
    let name = truncate_ascii(&d.file_name, 24);
    let title = format!("{verb} {name}{extra}");
    draw_text(&mut rgba, width, height, 14, 10, &title, [241, 245, 249, 255]);

    let frac = if d.total_bytes > 0 {
        (d.transferred_bytes as f32 / d.total_bytes as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let pct = (frac * 100.0).round() as u32;
    let meta = format!("{pct}%  |  {}", fmt_overlay_speed(d.speed_bps));
    draw_text(&mut rgba, width, height, 14, 26, &meta, accent);

    let bar_x = 14u32;
    let bar_y = 41u32;
    let bar_w = width - 28;
    let bar_h = 6u32;
    fill_rounded_rect(
        &mut rgba,
        width,
        height,
        bar_x,
        bar_y,
        bar_w,
        bar_h,
        3,
        [30, 41, 59, 255],
        None,
    );
    let fill_w = ((bar_w as f32 * frac).round() as u32).max(if frac > 0.0 { 4 } else { 0 });
    if fill_w > 0 {
        fill_rounded_rect(&mut rgba, width, height, bar_x, bar_y, fill_w, bar_h, 3, accent, None);
    }

    OverlaySurface {
        width,
        height,
        rgba,
        placement: OverlayPlacement::BottomRight,
    }
}

/// Rasterize a clickable bottom-right completion/action toast (e.g. Open File / Show in Folder / Open in Browser).
pub fn render_action_toast_overlay(
    title: &str,
    detail: &str,
    accent: [u8; 4],
    primary_label: Option<&str>,
    secondary_label: Option<&str>,
    hovered: Option<ToastAction>,
) -> (OverlaySurface, ActionToastLayout) {
    let width = 430u32;
    let height = 84u32;
    let mut rgba = vec![0u8; (width * height * 4) as usize];
    let mut buttons = Vec::with_capacity(3);

    fill_rounded_rect(
        &mut rgba,
        width,
        height,
        0,
        0,
        width,
        height,
        10,
        [11, 16, 26, 242],
        Some([72, 94, 126, 248]),
    );
    fill_rounded_rect(&mut rgba, width, height, 0, 0, 4, height, 2, accent, None);

    let t_clean = truncate_ascii(title, 48);
    let d_clean = truncate_ascii(detail, 49);
    draw_text(&mut rgba, width, height, 14, 12, &t_clean, [248, 250, 252, 255]);
    draw_text(&mut rgba, width, height, 14, 28, &d_clean, [186, 204, 226, 255]);

    let by = 48u32;
    let bh = 26u32;
    let mut bx = 14u32;
    let mut add_btn = |x: u32, w: u32, lbl: &str, active: bool, act: ToastAction| {
        let is_hover = hovered == Some(act);
        let (fill, border, fg) = if active {
            if is_hover {
                ([62, 134, 226, 255], [147, 197, 253, 255], [255, 255, 255, 255])
            } else {
                ([37, 99, 185, 245], [96, 165, 250, 255], [241, 245, 249, 255])
            }
        } else if is_hover {
            ([44, 58, 82, 248], [116, 146, 190, 255], [255, 255, 255, 255])
        } else {
            ([24, 33, 49, 235], [56, 72, 98, 230], [218, 228, 242, 255])
        };
        fill_rounded_rect(&mut rgba, width, height, x, by, w, bh, 6, fill, Some(border));
        draw_text_centered(&mut rgba, width, height, x, by, w, bh, lbl, fg);
        buttons.push(ActionToastHitBox { x, y: by, w, h: bh, action: act });
    };

    if let Some(p_lbl) = primary_label {
        let pw = 148u32;
        add_btn(bx, pw, p_lbl, true, ToastAction::Primary);
        bx += pw + 8;
    }
    if let Some(s_lbl) = secondary_label {
        let sw = 148u32;
        add_btn(bx, sw, s_lbl, false, ToastAction::Secondary);
    }
    add_btn(width - 14 - 72, 72, "Close", false, ToastAction::Dismiss);

    (
        OverlaySurface {
            width,
            height,
            rgba,
            placement: OverlayPlacement::BottomRight,
        },
        ActionToastLayout {
            width,
            height,
            placement: OverlayPlacement::BottomRight,
            buttons,
        },
    )
}

/// Rasterize the subtle corner menu pill (`88x28`, top-right) when enabled in Settings (OFF by default).
pub fn render_corner_pill_overlay(hovered: bool) -> OverlaySurface {
    let width = CORNER_PILL_WIDTH;
    let height = CORNER_PILL_HEIGHT;
    let mut rgba = vec![0u8; (width * height * 4) as usize];
    let (fill, border, fg) = if hovered {
        ([28, 39, 58, 238], [96, 165, 250, 248], [248, 250, 252, 255])
    } else {
        ([12, 17, 27, 190], [64, 82, 110, 200], [203, 213, 225, 235])
    };
    fill_rounded_rect(
        &mut rgba,
        width,
        height,
        0,
        0,
        width,
        height,
        height / 2,
        fill,
        Some(border),
    );
    draw_dot(&mut rgba, width, height, 15.0, height as f32 * 0.5, 4.0, [52, 211, 153, 245]);
    draw_text(&mut rgba, width, height, 26, (height - 8) / 2, "MENU", fg);
    OverlaySurface {
        width,
        height,
        rgba,
        placement: OverlayPlacement::TopRight,
    }
}

/// Rasterize a compact amber `VIEW-ONLY` badge (`106x28`, top-left) when host input is disabled.
pub fn render_view_only_badge_overlay() -> OverlaySurface {
    let width = 106u32;
    let height = 28u32;
    let mut rgba = vec![0u8; (width * height * 4) as usize];
    let amber = [251u8, 191, 36, 255];
    fill_rounded_rect(
        &mut rgba,
        width,
        height,
        0,
        0,
        width,
        height,
        height / 2,
        [46, 30, 10, 224],
        Some(amber),
    );
    draw_dot(&mut rgba, width, height, 14.0, height as f32 * 0.5, 4.0, amber);
    draw_text(&mut rgba, width, height, 25, (height - 8) / 2, "VIEW-ONLY", [254, 243, 199, 255]);
    OverlaySurface {
        width,
        height,
        rgba,
        placement: OverlayPlacement::TopLeft,
    }
}

/// Rasterize the sleek, centered clickable in-session overlay (`Ctrl+Alt+H`) and its button hit-boxes.
pub fn render_clickable_quick_menu(d: &QuickMenuOverlayData) -> (OverlaySurface, QuickMenuLayout) {
    let width = 600u32;
    let pad = 18u32;
    let label_x = pad;
    let ctrl_x = 126u32;
    let ctrl_w = width - pad - ctrl_x; // 456
    let gap = 8u32;
    let inner_w = width - pad * 2; // 564
    let has_windows = !d.windows.is_empty();

    let win_extra = if has_windows { 34u32 } else { 0u32 };
    let mon_div_y = 364u32 + win_extra;
    let bar_y = mon_div_y + 12;
    let footer_y = bar_y + 44;
    let height = footer_y + 22;

    let mut rgba = vec![0u8; (width * height * 4) as usize];
    let mut buttons = Vec::with_capacity(24);

    let accent = if d.is_direct {
        [52u8, 211, 153, 255]
    } else if d.path_label == "RELAY" {
        [251u8, 191, 36, 255]
    } else {
        [96u8, 165, 250, 255]
    };

    fill_rounded_rect(
        &mut rgba,
        width,
        height,
        0,
        0,
        width,
        height,
        12,
        [11, 15, 24, 242],
        Some([58, 76, 106, 248]),
    );
    // Subtle top accent bar inside the rounded frame.
    fill_rounded_rect(&mut rgba, width, height, 12, 1, width - 24, 3, 1, accent, None);

    // Header
    draw_dot(&mut rgba, width, height, (pad + 6) as f32, 29.0, 5.0, accent);
    let host_short = truncate_ascii(
        if d.host_name.is_empty() { "Remote PC" } else { &d.host_name },
        if d.view_only { 14 } else { 20 },
    );
    let path_tag = if d.rtt_ms > 0.05 {
        format!("{} {:.1}ms", d.path_label, d.rtt_ms)
    } else {
        d.path_label.clone()
    };
    let hdr_title = format!("REACH  {host_short}");
    draw_text(&mut rgba, width, height, pad + 18, 25, &hdr_title, [241, 245, 249, 255]);
    let badge_x = pad + 18 + hdr_title.chars().count() as u32 * 8 + 12;
    let badge_max_x = if d.view_only { 374u32 } else { 466u32 };
    let badge_w = ((path_tag.chars().count() as u32) * 8 + 14).min(badge_max_x.saturating_sub(badge_x));
    if badge_w >= 40 {
        let badge_bg = if d.is_direct {
            [16, 52, 40, 235]
        } else {
            [56, 42, 18, 235]
        };
        fill_rounded_rect(&mut rgba, width, height, badge_x, 19, badge_w, 20, 6, badge_bg, Some(accent));
        draw_text_centered(&mut rgba, width, height, badge_x, 19, badge_w, 20, &path_tag, accent);
    }
    if d.view_only {
        let vo_w = 86u32;
        let vo_x = width - pad - 106 - 8 - vo_w;
        let amber = [251u8, 191, 36, 255];
        fill_rounded_rect(&mut rgba, width, height, vo_x, 19, vo_w, 20, 6, [58, 38, 12, 240], Some(amber));
        draw_text_centered(&mut rgba, width, height, vo_x, 19, vo_w, 20, "VIEW-ONLY", [254, 243, 199, 255]);
    }
    draw_button(
        &mut rgba,
        width,
        height,
        &mut buttons,
        width - pad - 106,
        16,
        106,
        26,
        "Close (Esc)",
        false,
        false,
        false,
        d.hovered,
        QuickMenuAction::Close,
    );

    draw_hline(&mut rgba, width, height, pad, 50, inner_w, [44, 58, 82, 220]);

    let label_fg = [148u8, 163, 184, 255];
    let w4 = (ctrl_w - gap * 3) / 4; // 104
    let w3 = (ctrl_w - gap * 2) / 3; // 142

    // Row 1: Frame Rate
    let r1 = 60u32;
    draw_text(&mut rgba, width, height, label_x, r1 + 11, "FRAME RATE", label_fg);
    let w5 = (ctrl_w - gap * 4) / 5;
    let fps_items = [(0u32, "Auto"), (15, "15 fps"), (30, "30 fps"), (60, "60 fps"), (120, "120 fps")];
    for (i, (fps, lbl)) in fps_items.iter().enumerate() {
        let bx = ctrl_x + i as u32 * (w5 + gap);
        let bw = if i == 4 { width - pad - bx } else { w5 };
        draw_button(
            &mut rgba,
            width,
            height,
            &mut buttons,
            bx,
            r1,
            bw,
            30,
            lbl,
            d.target_fps == *fps,
            d.is_local_loopback,
            false,
            d.hovered,
            QuickMenuAction::SetTargetFps(*fps),
        );
    }

    // Row 2: Video Codec (Live Switch)
    let r2 = 98u32;
    draw_text(&mut rgba, width, height, label_x, r2 + 11, "CODEC", label_fg);
    let codec_items = [
        (0u8, "Auto", false),
        (1u8, "AV1", !d.codec_supported[0]),
        (2u8, "HEVC", !d.codec_supported[1]),
        (3u8, "H.264", !d.codec_supported[2]),
    ];
    for (i, (code, lbl, unsupported)) in codec_items.iter().enumerate() {
        let bx = ctrl_x + i as u32 * (w4 + gap);
        let bw = if i == 3 { width - pad - bx } else { w4 };
        draw_button(
            &mut rgba,
            width,
            height,
            &mut buttons,
            bx,
            r2,
            bw,
            30,
            lbl,
            d.codec_pref == *code,
            d.is_local_loopback || *unsupported,
            false,
            d.hovered,
            QuickMenuAction::SetVideoCodec(*code),
        );
    }

    // Row 3: Stream & Display (5 buttons)
    let r3 = 136u32;
    draw_text(&mut rgba, width, height, label_x, r3 + 11, "STREAM", label_fg);
    let gap5 = 6u32;
    let w5 = (ctrl_w - gap5 * 4) / 5;
    let crisp_lbl = if d.crisp_text { "Crisp: ON" } else { "Crisp:OFF" };
    let hud_lbl = if d.stats_enabled { "HUD: ON" } else { "HUD:OFF" };
    let fit_lbl = if d.live_resize { "Fit: ON" } else { "Fit:OFF" };
    let r3_items = [
        ("Low-Lat", d.low_latency_mode, QuickMenuAction::SetLowLatency(true)),
        ("Smooth", !d.low_latency_mode, QuickMenuAction::SetLowLatency(false)),
        (crisp_lbl, d.crisp_text, QuickMenuAction::ToggleCrispText),
        (hud_lbl, d.stats_enabled, QuickMenuAction::ToggleHud),
        (fit_lbl, d.live_resize, QuickMenuAction::ToggleLiveResize),
    ];
    for (i, (lbl, act, action)) in r3_items.iter().enumerate() {
        let bx = ctrl_x + i as u32 * (w5 + gap5);
        let bw = if i == 4 { width - pad - bx } else { w5 };
        draw_button(
            &mut rgba,
            width,
            height,
            &mut buttons,
            bx,
            r3,
            bw,
            30,
            lbl,
            *act,
            false,
            false,
            d.hovered,
            *action,
        );
    }

    // Row 4: Audio & Keys
    let r4 = 174u32;
    draw_text(&mut rgba, width, height, label_x, r4 + 11, "AUDIO/KEYS", label_fg);
    let aud_lbl = if d.audio_muted { "Audio: MUTE" } else { "Audio: ON" };
    let mic_lbl = if !d.mic_supported {
        "Mic: N/A"
    } else if d.mic_ptt_mode && d.mic_enabled && d.mic_transmitting {
        "Mic: TALK"
    } else if d.mic_ptt_mode && d.mic_enabled {
        "Mic: PTT"
    } else if d.mic_enabled {
        "Mic: ON"
    } else {
        "Mic: OFF"
    };
    let key_lbl = if d.forward_keys { "Super: Host" } else { "Super: Local" };
    let r4_items = [
        (aud_lbl, !d.audio_muted, false, QuickMenuAction::ToggleAudio),
        (mic_lbl, d.mic_enabled && d.mic_supported, !d.mic_supported, QuickMenuAction::ToggleMic),
        (key_lbl, d.forward_keys, d.is_local_loopback || d.view_only, QuickMenuAction::ToggleForwardKeys),
    ];
    for (i, (lbl, act, dis, action)) in r4_items.iter().enumerate() {
        let bx = ctrl_x + i as u32 * (w3 + gap);
        let bw = if i == 2 { width - pad - bx } else { w3 };
        draw_button(
            &mut rgba,
            width,
            height,
            &mut buttons,
            bx,
            r4,
            bw,
            30,
            lbl,
            *act,
            *dis,
            false,
            d.hovered,
            *action,
        );
    }

    // Row 5: Voice Mode & Live Mic Input Level Meter
    let r_voice = 212u32;
    draw_text(&mut rgba, width, height, label_x, r_voice + 11, "VOICE/MIC", label_fg);
    let voice_mode_lbl = if d.mic_ptt_mode { "Mode: PTT" } else { "Mode: Toggle" };
    let key_short = if d.ptt_key_label.is_empty() { "RAlt" } else { d.ptt_key_label.as_str() };
    let ptt_lbl = format!("Key: {key_short}");
    let bw_mode = 114u32;
    let bw_key = 98u32;
    draw_button(
        &mut rgba,
        width,
        height,
        &mut buttons,
        ctrl_x,
        r_voice,
        bw_mode,
        30,
        voice_mode_lbl,
        d.mic_ptt_mode && d.mic_supported,
        !d.mic_supported,
        false,
        d.hovered,
        QuickMenuAction::ToggleMicMode,
    );
    draw_button(
        &mut rgba,
        width,
        height,
        &mut buttons,
        ctrl_x + bw_mode + gap,
        r_voice,
        bw_key,
        30,
        &ptt_lbl,
        d.mic_ptt_mode && d.mic_transmitting && d.mic_supported,
        !d.mic_supported,
        false,
        d.hovered,
        QuickMenuAction::CyclePttKey,
    );
    // Live Mic Input Level Meter pill
    let mx = ctrl_x + bw_mode + bw_key + gap * 2;
    let mw = width - pad - mx;
    let mh = 30u32;
    let meter_border = if d.mic_transmitting && d.mic_supported {
        [52u8, 211, 153, 240]
    } else {
        [56, 72, 98, 220]
    };
    fill_rounded_rect(
        &mut rgba,
        width,
        height,
        mx,
        r_voice,
        mw,
        mh,
        7,
        [18, 26, 40, 235],
        Some(meter_border),
    );
    let tx_dot_col = if !d.mic_supported || !d.mic_enabled {
        [100u8, 116, 139, 180]
    } else if d.mic_transmitting {
        [52, 211, 153, 255]
    } else {
        [251, 191, 36, 235]
    };
    draw_dot(&mut rgba, width, height, (mx + 12) as f32, (r_voice + mh / 2) as f32, 3.8, tx_dot_col);
    draw_text(&mut rgba, width, height, mx + 22, r_voice + 11, "LVL", label_fg);
    let bar_x = mx + 52;
    let bar_w = mw.saturating_sub(62);
    let bar_y_m = r_voice + 10;
    let bar_h_m = 10u32;
    fill_rounded_rect(
        &mut rgba,
        width,
        height,
        bar_x,
        bar_y_m,
        bar_w,
        bar_h_m,
        4,
        [30, 41, 59, 240],
        None,
    );
    let level = if d.mic_supported && d.mic_enabled {
        d.mic_level.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let fill_w = ((bar_w as f32) * level).round() as u32;
    if fill_w >= 2 {
        let bar_color = if level >= 0.85 {
            [248u8, 113, 113, 255]
        } else if level >= 0.62 {
            [251, 191, 36, 255]
        } else {
            [52, 211, 153, 255]
        };
        fill_rounded_rect(
            &mut rgba,
            width,
            height,
            bar_x,
            bar_y_m,
            fill_w.min(bar_w),
            bar_h_m,
            4,
            bar_color,
            None,
        );
    }

    // Row 6: Mouse Mode
    let r5 = 250u32;
    draw_text(&mut rgba, width, height, label_x, r5 + 11, "MOUSE MODE", label_fg);
    let r5_items = [
        ("Auto", d.mouse_policy == 0, d.is_local_loopback || d.view_only, QuickMenuAction::SetMousePolicy(0)),
        ("Absolute", d.mouse_policy == 1, d.is_local_loopback || d.view_only, QuickMenuAction::SetMousePolicy(1)),
        ("Relative", d.mouse_policy == 2, d.is_local_loopback || d.view_only, QuickMenuAction::SetMousePolicy(2)),
        ("Unlock", d.mouse_locked, d.view_only, QuickMenuAction::UnlockMouse),
    ];
    for (i, (lbl, act, dis, action)) in r5_items.iter().enumerate() {
        let bx = ctrl_x + i as u32 * (w4 + gap);
        let bw = if i == 3 { width - pad - bx } else { w4 };
        draw_button(
            &mut rgba,
            width,
            height,
            &mut buttons,
            bx,
            r5,
            bw,
            30,
            lbl,
            *act,
            *dis,
            false,
            d.hovered,
            *action,
        );
    }

    draw_hline(&mut rgba, width, height, pad, 290, inner_w, [44, 58, 82, 220]);

    // Row 7: Monitors & Windows
    draw_text(&mut rgba, width, height, label_x, 304, "MONITORS & WINDOWS", label_fg);
    draw_button(
        &mut rgba,
        width,
        height,
        &mut buttons,
        width - pad - 82,
        296,
        82,
        24,
        "Refresh",
        false,
        d.is_local_loopback,
        false,
        d.hovered,
        QuickMenuAction::RefreshSources,
    );

    if d.monitors.is_empty() {
        let fallback = if d.active_target_label.is_empty() {
            "Active display (click Refresh to list host monitors)"
        } else {
            &d.active_target_label
        };
        let text = truncate_ascii(fallback, 66);
        draw_text(&mut rgba, width, height, label_x, 334, &text, [175, 190, 210, 255]);
    } else {
        let shown = d.monitors.len().min(4);
        let cw = (inner_w - gap * (shown.saturating_sub(1) as u32)) / shown as u32;
        for (i, name) in d.monitors.iter().take(4).enumerate() {
            let bx = pad + i as u32 * (cw + gap);
            let bw = if i + 1 == shown { width - pad - bx } else { cw };
            draw_button(
                &mut rgba,
                width,
                height,
                &mut buttons,
                bx,
                326,
                bw,
                28,
                name,
                d.active_monitor_idx == Some(i),
                d.is_local_loopback,
                false,
                d.hovered,
                QuickMenuAction::SelectMonitor(i),
            );
        }
    }

    if has_windows {
        let shown = d.windows.len().min(4);
        let cw = (inner_w - gap * (shown.saturating_sub(1) as u32)) / shown as u32;
        for (i, name) in d.windows.iter().take(4).enumerate() {
            let bx = pad + i as u32 * (cw + gap);
            let bw = if i + 1 == shown { width - pad - bx } else { cw };
            draw_button(
                &mut rgba,
                width,
                height,
                &mut buttons,
                bx,
                360,
                bw,
                28,
                name,
                d.active_window_idx == Some(i),
                d.is_local_loopback,
                false,
                d.hovered,
                QuickMenuAction::SelectWindow(i),
            );
        }
    }

    draw_hline(&mut rgba, width, height, pad, mon_div_y, inner_w, [44, 58, 82, 220]);

    // Row 8: Bottom Actions
    let send_lbl = if d.active_transfers > 0 {
        format!("Send ({})", d.active_transfers)
    } else {
        "Send File".to_string()
    };
    let restart_lbl = if d.restart_confirm_armed { "Confirm?" } else { "Restart PC" };
    let restart_dis = d.is_local_loopback || d.view_only;
    if d.has_copied_url {
        draw_button(
            &mut rgba,
            width,
            height,
            &mut buttons,
            pad,
            bar_y,
            106,
            34,
            &send_lbl,
            false,
            d.is_local_loopback,
            false,
            d.hovered,
            QuickMenuAction::SendFile,
        );
        draw_button(
            &mut rgba,
            width,
            height,
            &mut buttons,
            pad + 114,
            bar_y,
            104,
            34,
            "Open Inbox",
            false,
            false,
            false,
            d.hovered,
            QuickMenuAction::OpenInbox,
        );
        draw_button(
            &mut rgba,
            width,
            height,
            &mut buttons,
            pad + 226,
            bar_y,
            96,
            34,
            "Open Link",
            true,
            false,
            false,
            d.hovered,
            QuickMenuAction::OpenCopiedUrl,
        );
        draw_button(
            &mut rgba,
            width,
            height,
            &mut buttons,
            pad + 330,
            bar_y,
            108,
            34,
            restart_lbl,
            d.restart_confirm_armed,
            restart_dis,
            d.restart_confirm_armed,
            d.hovered,
            QuickMenuAction::RequestRestartHost,
        );
    } else {
        draw_button(
            &mut rgba,
            width,
            height,
            &mut buttons,
            pad,
            bar_y,
            142,
            34,
            &send_lbl,
            false,
            d.is_local_loopback,
            false,
            d.hovered,
            QuickMenuAction::SendFile,
        );
        draw_button(
            &mut rgba,
            width,
            height,
            &mut buttons,
            pad + 150,
            bar_y,
            128,
            34,
            "Open Inbox",
            false,
            false,
            false,
            d.hovered,
            QuickMenuAction::OpenInbox,
        );
        draw_button(
            &mut rgba,
            width,
            height,
            &mut buttons,
            pad + 286,
            bar_y,
            148,
            34,
            restart_lbl,
            d.restart_confirm_armed,
            restart_dis,
            d.restart_confirm_armed,
            d.hovered,
            QuickMenuAction::RequestRestartHost,
        );
    }
    draw_button(
        &mut rgba,
        width,
        height,
        &mut buttons,
        width - pad - 118,
        bar_y,
        118,
        34,
        "Disconnect",
        false,
        false,
        true,
        d.hovered,
        QuickMenuAction::Disconnect,
    );

    let footer = format!(
        "Click outside or press Esc/Ctrl+Alt+H to close | Inbox: {}",
        truncate_ascii(&d.inbox_label, 14)
    );
    draw_text_centered(
        &mut rgba,
        width,
        height,
        pad,
        footer_y,
        inner_w,
        12,
        &footer,
        [148, 163, 184, 225],
    );

    (
        OverlaySurface {
            width,
            height,
            rgba,
            placement: OverlayPlacement::Center,
        },
        QuickMenuLayout {
            width,
            height,
            buttons,
        },
    )
}

/// Rasterize the clickable quick-menu overlay (`RGBA8`) triggered by `Ctrl+Alt+H`.
pub fn render_quick_menu_overlay(d: &QuickMenuOverlayData) -> OverlaySurface {
    render_clickable_quick_menu(d).0
}

/// Rasterize a clean centered connecting banner (`RGBA8`) shown immediately while the stream opens.
pub fn render_connecting_overlay(host_name: &str, detail: &str) -> OverlaySurface {
    let accent = [56u8, 152, 236, 255];
    let target = if host_name.trim().is_empty() {
        "HOST".to_string()
    } else {
        host_name.to_uppercase()
    };
    let title = format!("CONNECTING TO {target}");
    let subtitle = "Establishing secure low-latency stream  |  Press Esc to cancel";
    let trimmed = detail.trim();
    if trimmed.is_empty() {
        let lines = [
            (title.as_str(), [248u8, 250, 252, 255]),
            (subtitle, [147u8, 197, 253, 255]),
        ];
        render_card_lines(&lines, accent, 58, OverlayPlacement::Center)
    } else {
        let short_detail: String = trimmed.chars().take(72).collect();
        let lines = [
            (title.as_str(), [248u8, 250, 252, 255]),
            (subtitle, [147u8, 197, 253, 255]),
            (short_detail.as_str(), [186u8, 204, 226, 255]),
        ];
        render_card_lines(&lines, accent, 62, OverlayPlacement::Center)
    }
}

/// Rasterize a crisp translucent reconnecting banner (`RGBA8`) shown over the last video frame.
pub fn render_reconnecting_overlay(
    host_name: &str,
    attempt: u32,
    remaining_secs: u64,
    detail: &str,
) -> OverlaySurface {
    let accent = [235u8, 175, 55, 255];
    let title = format!("CONNECTION LOST  |  RECONNECTING TO {}", host_name.to_uppercase());
    let status = format!("Attempt #{attempt}  |  {remaining_secs}s left  |  Press Esc or close to cancel");
    let trimmed = detail.trim();
    if trimmed.is_empty() {
        let lines = [
            (title.as_str(), [248u8, 250, 252, 255]),
            (status.as_str(), [245u8, 200, 96, 255]),
        ];
        render_card_lines(&lines, accent, 58, OverlayPlacement::Center)
    } else {
        let short_detail: String = trimmed.chars().take(72).collect();
        let lines = [
            (title.as_str(), [248u8, 250, 252, 255]),
            (status.as_str(), [245u8, 200, 96, 255]),
            (short_detail.as_str(), [186u8, 204, 226, 255]),
        ];
        render_card_lines(&lines, accent, 62, OverlayPlacement::Center)
    }
}

/// Rasterize a compact transient corner toast (`RGBA8`) for file arrivals & mode toggles.
pub fn render_toast_overlay(title: &str, detail: &str, accent: [u8; 4]) -> OverlaySurface {
    let header = format!("REACH  |  {title}");
    if detail.trim().is_empty() {
        let lines = [(header.as_str(), [248u8, 250, 252, 255])];
        render_card_lines(&lines, accent, 38, OverlayPlacement::TopLeft)
    } else {
        let lines = [
            (header.as_str(), [248u8, 250, 252, 255]),
            (detail, [186u8, 204, 226, 255]),
        ];
        render_card_lines(&lines, accent, 42, OverlayPlacement::TopLeft)
    }
}

/// Rasterize a crisp translucent HUD overlay image (`RGBA8`) for the active stream.
pub fn render_stats_overlay(d: &StatsOverlayData) -> OverlaySurface {
    let latency_tag = if d.low_latency_mode { "Low-Lat" } else { "Smooth" };
    let cas_tag = if d.crisp_text { " [CAS]" } else { "" };
    let line1 = format!(
        "REACH | {} | {} {} [{}] | {}{}",
        d.path_label, d.presenter_label, latency_tag, d.present_mode_label, d.color_path_label, cas_tag
    );
    let br_part = if d.bitrate_mbps > 0.01 || d.target_bitrate_mbps > 0.01 {
        format!(" | {:.1}/{:.0} Mbps", d.bitrate_mbps, d.target_bitrate_mbps)
    } else {
        String::new()
    };
    let line2 = format!(
        "{} {} {}x{} | {} fps{br_part} | dec {:.2}/{:.2}ms",
        d.decoder_name, d.codec_label, d.width, d.height, d.fps, d.dec_p50_ms, d.dec_p99_ms
    );
    let total_ms = d.cap_ms + d.enc_ms + d.net_ms + d.dec_p50_ms + d.present_ms;
    let line_pipe = format!(
        "Pipeline: cap {:.1} -> enc {:.1} -> net {:.1} -> dec {:.1} -> prs {:.1}ms (tot {:.1}ms)",
        d.cap_ms, d.enc_ms, d.net_ms, d.dec_p50_ms, d.present_ms, total_ms
    );
    let frozen_tag = if d.resize_frozen { " [ASPECT-HOLD]" } else { "" };
    let line3 = format!(
        "RTT {:.1}ms | FEC rec {} lost {} | Mouse: {}{}",
        d.rtt_ms, d.fec_recovered, d.fec_lost, d.mouse_mode_label, frozen_tag
    );
    let line4 = format!("Audio: {}", d.audio_label);
    let line5 = "Ctrl+Alt+H menu | S=stats  F=send file  P=smooth  A=mute  Z=unlock".to_string();

    let lines = [
        (line1.as_str(), [145u8, 240, 175, 255]),
        (line2.as_str(), [242u8, 246, 252, 255]),
        (line_pipe.as_str(), [196u8, 181, 253, 255]),
        (line3.as_str(), [150u8, 215, 255, 255]),
        (line4.as_str(), [215u8, 232, 180, 255]),
        (line5.as_str(), [175u8, 185, 200, 235]),
    ];

    let accent = if d.is_direct {
        [64u8, 214, 114, 245]
    } else if d.path_label == "RELAY" {
        [242u8, 178, 56, 245]
    } else {
        [100u8, 165, 245, 245]
    };
    render_card_lines(&lines, accent, 54, OverlayPlacement::TopLeft)
}

fn draw_text(
    rgba: &mut [u8],
    surf_w: u32,
    surf_h: u32,
    start_x: u32,
    start_y: u32,
    text: &str,
    color: [u8; 4],
) {
    let mut cx = start_x;
    for ch in text.chars() {
        if cx + 8 >= surf_w {
            break;
        }
        let glyph = glyph_8x8(ch);
        for (gy, bits) in glyph.iter().enumerate() {
            let py = start_y + gy as u32;
            if py >= surf_h {
                break;
            }
            for gx in 0..8u32 {
                if (bits & (0x80 >> gx)) != 0 {
                    let px = cx + gx;
                    if px < surf_w {
                        let idx = ((py * surf_w + px) * 4) as usize;
                        rgba[idx..idx + 4].copy_from_slice(&color);
                    }
                }
            }
        }
        cx += 8;
    }
}

/// Compact 8x8 bitmap font (MSB on left, top row first) for printable ASCII `0x20..=0x7E`.
fn glyph_8x8(ch: char) -> [u8; 8] {
    let code = ch as u32;
    if !(0x20..=0x7E).contains(&code) {
        return FONT_8X8[('?' as usize) - 0x20];
    }
    FONT_8X8[(code as usize) - 0x20]
}

#[rustfmt::skip]
const FONT_8X8: [[u8; 8]; 95] = [
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // ' ' 0x20
    [0x18, 0x3C, 0x3C, 0x18, 0x18, 0x00, 0x18, 0x00], // '!' 0x21
    [0x6C, 0x6C, 0x24, 0x00, 0x00, 0x00, 0x00, 0x00], // '"' 0x22
    [0x6C, 0x6C, 0xFE, 0x6C, 0xFE, 0x6C, 0x6C, 0x00], // '#' 0x23
    [0x18, 0x7E, 0xC0, 0x7C, 0x06, 0xFC, 0x18, 0x00], // '$' 0x24
    [0x00, 0xC6, 0xCC, 0x18, 0x30, 0x66, 0xC6, 0x00], // '%' 0x25
    [0x38, 0x6C, 0x38, 0x76, 0xDC, 0xCC, 0x76, 0x00], // '&' 0x26
    [0x18, 0x18, 0x30, 0x00, 0x00, 0x00, 0x00, 0x00], // '\'' 0x27
    [0x0C, 0x18, 0x30, 0x30, 0x30, 0x18, 0x0C, 0x00], // '(' 0x28
    [0x30, 0x18, 0x0C, 0x0C, 0x0C, 0x18, 0x30, 0x00], // ')' 0x29
    [0x00, 0x66, 0x3C, 0xFF, 0x3C, 0x66, 0x00, 0x00], // '*' 0x2A
    [0x00, 0x18, 0x18, 0x7E, 0x18, 0x18, 0x00, 0x00], // '+' 0x2B
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x30], // ',' 0x2C
    [0x00, 0x00, 0x00, 0x7E, 0x00, 0x00, 0x00, 0x00], // '-' 0x2D
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x00], // '.' 0x2E
    [0x06, 0x0C, 0x18, 0x30, 0x60, 0xC0, 0x80, 0x00], // '/' 0x2F
    [0x7C, 0xC6, 0xCE, 0xDE, 0xF6, 0xE6, 0x7C, 0x00], // '0' 0x30
    [0x18, 0x38, 0x18, 0x18, 0x18, 0x18, 0x7E, 0x00], // '1' 0x31
    [0x7C, 0xC6, 0x06, 0x1C, 0x30, 0x60, 0xFE, 0x00], // '2' 0x32
    [0x7C, 0xC6, 0x06, 0x3C, 0x06, 0xC6, 0x7C, 0x00], // '3' 0x33
    [0x1C, 0x3C, 0x6C, 0xCC, 0xFE, 0x0C, 0x0C, 0x00], // '4' 0x34
    [0xFE, 0xC0, 0xFC, 0x06, 0x06, 0xC6, 0x7C, 0x00], // '5' 0x35
    [0x3C, 0x60, 0xC0, 0xFC, 0xC6, 0xC6, 0x7C, 0x00], // '6' 0x36
    [0xFE, 0xC6, 0x0C, 0x18, 0x30, 0x30, 0x30, 0x00], // '7' 0x37
    [0x7C, 0xC6, 0xC6, 0x7C, 0xC6, 0xC6, 0x7C, 0x00], // '8' 0x38
    [0x7C, 0xC6, 0xC6, 0x7E, 0x06, 0x0C, 0x78, 0x00], // '9' 0x39
    [0x00, 0x18, 0x18, 0x00, 0x18, 0x18, 0x00, 0x00], // ':' 0x3A
    [0x00, 0x18, 0x18, 0x00, 0x18, 0x18, 0x30, 0x00], // ';' 0x3B
    [0x0C, 0x18, 0x30, 0x60, 0x30, 0x18, 0x0C, 0x00], // '<' 0x3C
    [0x00, 0x00, 0x7E, 0x00, 0x7E, 0x00, 0x00, 0x00], // '=' 0x3D
    [0x60, 0x30, 0x18, 0x0C, 0x18, 0x30, 0x60, 0x00], // '>' 0x3E
    [0x7C, 0xC6, 0x0C, 0x18, 0x18, 0x00, 0x18, 0x00], // '?' 0x3F
    [0x7C, 0xC6, 0xDE, 0xDE, 0xDC, 0xC0, 0x7C, 0x00], // '@' 0x40
    [0x38, 0x6C, 0xC6, 0xC6, 0xFE, 0xC6, 0xC6, 0x00], // 'A' 0x41
    [0xFC, 0x66, 0x66, 0x7C, 0x66, 0x66, 0xFC, 0x00], // 'B' 0x42
    [0x3C, 0x66, 0xC0, 0xC0, 0xC0, 0x66, 0x3C, 0x00], // 'C' 0x43
    [0xF8, 0x6C, 0x66, 0x66, 0x66, 0x6C, 0xF8, 0x00], // 'D' 0x44
    [0xFE, 0x62, 0x68, 0x78, 0x68, 0x62, 0xFE, 0x00], // 'E' 0x45
    [0xFE, 0x62, 0x68, 0x78, 0x68, 0x60, 0xF0, 0x00], // 'F' 0x46
    [0x3C, 0x66, 0xC0, 0xC0, 0xCE, 0x66, 0x3E, 0x00], // 'G' 0x47
    [0xC6, 0xC6, 0xC6, 0xFE, 0xC6, 0xC6, 0xC6, 0x00], // 'H' 0x48
    [0x3C, 0x18, 0x18, 0x18, 0x18, 0x18, 0x3C, 0x00], // 'I' 0x49
    [0x1E, 0x0C, 0x0C, 0x0C, 0xCC, 0xCC, 0x78, 0x00], // 'J' 0x4A
    [0xE6, 0x66, 0x6C, 0x78, 0x6C, 0x66, 0xE6, 0x00], // 'K' 0x4B
    [0xF0, 0x60, 0x60, 0x60, 0x62, 0x66, 0xFE, 0x00], // 'L' 0x4C
    [0xC6, 0xEE, 0xFE, 0xD6, 0xC6, 0xC6, 0xC6, 0x00], // 'M' 0x4D
    [0xC6, 0xE6, 0xF6, 0xDE, 0xCE, 0xC6, 0xC6, 0x00], // 'N' 0x4E
    [0x7C, 0xC6, 0xC6, 0xC6, 0xC6, 0xC6, 0x7C, 0x00], // 'O' 0x4F
    [0xFC, 0x66, 0x66, 0x7C, 0x60, 0x60, 0xF0, 0x00], // 'P' 0x50
    [0x7C, 0xC6, 0xC6, 0xC6, 0xD6, 0x7C, 0x0E, 0x00], // 'Q' 0x51
    [0xFC, 0x66, 0x66, 0x7C, 0x6C, 0x66, 0xE6, 0x00], // 'R' 0x52
    [0x7C, 0xC6, 0x60, 0x38, 0x0C, 0xC6, 0x7C, 0x00], // 'S' 0x53
    [0x7E, 0x5A, 0x18, 0x18, 0x18, 0x18, 0x3C, 0x00], // 'T' 0x54
    [0xC6, 0xC6, 0xC6, 0xC6, 0xC6, 0xC6, 0x7C, 0x00], // 'U' 0x55
    [0xC6, 0xC6, 0xC6, 0xC6, 0x6C, 0x38, 0x10, 0x00], // 'V' 0x56
    [0xC6, 0xC6, 0xC6, 0xD6, 0xFE, 0xEE, 0xC6, 0x00], // 'W' 0x57
    [0xC6, 0x6C, 0x38, 0x38, 0x6C, 0xC6, 0xC6, 0x00], // 'X' 0x58
    [0x66, 0x66, 0x66, 0x3C, 0x18, 0x18, 0x3C, 0x00], // 'Y' 0x59
    [0xFE, 0xC6, 0x8C, 0x18, 0x32, 0x66, 0xFE, 0x00], // 'Z' 0x5A
    [0x3C, 0x30, 0x30, 0x30, 0x30, 0x30, 0x3C, 0x00], // '[' 0x5B
    [0xC0, 0x60, 0x30, 0x18, 0x0C, 0x06, 0x02, 0x00], // '\\' 0x5C
    [0x3C, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x3C, 0x00], // ']' 0x5D
    [0x10, 0x38, 0x6C, 0xC6, 0x00, 0x00, 0x00, 0x00], // '^' 0x5E
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF], // '_' 0x5F
    [0x30, 0x18, 0x0C, 0x00, 0x00, 0x00, 0x00, 0x00], // '`' 0x60
    [0x00, 0x00, 0x78, 0x0C, 0x7C, 0xCC, 0x76, 0x00], // 'a' 0x61
    [0xE0, 0x60, 0x7C, 0x66, 0x66, 0x66, 0xDC, 0x00], // 'b' 0x62
    [0x00, 0x00, 0x7C, 0xC6, 0xC0, 0xC6, 0x7C, 0x00], // 'c' 0x63
    [0x1C, 0x0C, 0x7C, 0xCC, 0xCC, 0xCC, 0x76, 0x00], // 'd' 0x64
    [0x00, 0x00, 0x7C, 0xC6, 0xFE, 0xC0, 0x7C, 0x00], // 'e' 0x65
    [0x38, 0x6C, 0x60, 0xF0, 0x60, 0x60, 0xF0, 0x00], // 'f' 0x66
    [0x00, 0x00, 0x76, 0xCC, 0xCC, 0x7C, 0x0C, 0x78], // 'g' 0x67
    [0xE0, 0x60, 0x6C, 0x76, 0x66, 0x66, 0xE6, 0x00], // 'h' 0x68
    [0x18, 0x00, 0x38, 0x18, 0x18, 0x18, 0x3C, 0x00], // 'i' 0x69
    [0x0C, 0x00, 0x1C, 0x0C, 0x0C, 0xCC, 0xCC, 0x78], // 'j' 0x6A
    [0xE0, 0x60, 0x66, 0x6C, 0x78, 0x6C, 0xE6, 0x00], // 'k' 0x6B
    [0x38, 0x18, 0x18, 0x18, 0x18, 0x18, 0x3C, 0x00], // 'l' 0x6C
    [0x00, 0x00, 0xEC, 0xFE, 0xD6, 0xC6, 0xC6, 0x00], // 'm' 0x6D
    [0x00, 0x00, 0xDC, 0x66, 0x66, 0x66, 0x66, 0x00], // 'n' 0x6E
    [0x00, 0x00, 0x7C, 0xC6, 0xC6, 0xC6, 0x7C, 0x00], // 'o' 0x6F
    [0x00, 0x00, 0xDC, 0x66, 0x66, 0x7C, 0x60, 0xF0], // 'p' 0x70
    [0x00, 0x00, 0x76, 0xCC, 0xCC, 0x7C, 0x0C, 0x1E], // 'q' 0x71
    [0x00, 0x00, 0xDC, 0x76, 0x60, 0x60, 0xF0, 0x00], // 'r' 0x72
    [0x00, 0x00, 0x7C, 0xC0, 0x7C, 0x06, 0xFC, 0x00], // 's' 0x73
    [0x30, 0x30, 0xFC, 0x30, 0x30, 0x36, 0x1C, 0x00], // 't' 0x74
    [0x00, 0x00, 0xCC, 0xCC, 0xCC, 0xCC, 0x76, 0x00], // 'u' 0x75
    [0x00, 0x00, 0xC6, 0xC6, 0xC6, 0x6C, 0x38, 0x00], // 'v' 0x76
    [0x00, 0x00, 0xC6, 0xD6, 0xD6, 0xFE, 0x6C, 0x00], // 'w' 0x77
    [0x00, 0x00, 0xC6, 0x6C, 0x38, 0x6C, 0xC6, 0x00], // 'x' 0x78
    [0x00, 0x00, 0xC6, 0xC6, 0xC6, 0x7E, 0x06, 0x7C], // 'y' 0x79
    [0x00, 0x00, 0xFE, 0x8C, 0x18, 0x32, 0xFE, 0x00], // 'z' 0x7A
    [0x0E, 0x18, 0x18, 0x70, 0x18, 0x18, 0x0E, 0x00], // '{' 0x7B
    [0x18, 0x18, 0x18, 0x00, 0x18, 0x18, 0x18, 0x00], // '|' 0x7C
    [0x70, 0x18, 0x18, 0x0E, 0x18, 0x18, 0x70, 0x00], // '}' 0x7D
    [0x76, 0xDC, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // '~' 0x7E
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presenter_wgsl_compiles_to_valid_spirv() {
        let (vs, fs) = compile_presenter_spirv().expect("compile presenter WGSL -> SPIR-V");
        assert!(vs.len() > 32, "vertex SPIR-V too short: {}", vs.len());
        assert!(fs.len() > 32, "fragment SPIR-V too short: {}", fs.len());
        assert_eq!(vs[0], 0x0723_0203, "invalid vertex SPIR-V magic");
        assert_eq!(fs[0], 0x0723_0203, "invalid fragment SPIR-V magic");
        assert_eq!(std::mem::size_of::<PresenterParamsGpu>(), 64);
    }

    #[test]
    fn stats_overlay_renders_valid_rgba() {
        let data = StatsOverlayData {
            path_label: "DIRECT".into(),
            is_direct: true,
            presenter_label: "Vulkan".into(),
            present_mode_label: "IMMEDIATE".into(),
            low_latency_mode: true,
            color_path_label: "NV12 Zero-Copy".into(),
            decoder_name: "NVDEC (GPU)".into(),
            codec_label: "HEVC".into(),
            width: 2560,
            height: 1440,
            fps: 60,
            dec_p50_ms: 0.42,
            dec_p99_ms: 0.91,
            cap_ms: 1.2,
            enc_ms: 2.4,
            net_ms: 0.7,
            present_ms: 0.5,
            bitrate_mbps: 24.5,
            target_bitrate_mbps: 30.0,
            crisp_text: true,
            rtt_ms: 1.4,
            fec_recovered: 3,
            fec_lost: 0,
            audio_label: "PipeWire 48kHz buf=10.0ms (tgt 10ms) xrun=0".into(),
            mouse_mode_label: "Relative (LOCKED)".into(),
            resize_frozen: false,
        };
        let surf = render_stats_overlay(&data);
        assert!(surf.width >= 440 && surf.height >= 80);
        assert_eq!(surf.rgba.len(), (surf.width * surf.height * 4) as usize);
        let has_bright_glyph_px = surf.rgba.chunks_exact(4).any(|px| px[1] >= 200 && px[3] == 255);
        assert!(has_bright_glyph_px, "overlay should contain rendered glyph pixels");
    }

    #[test]
    fn quick_menu_and_toast_overlays_render_valid_rgba() {
        let qm = render_quick_menu_overlay(&QuickMenuOverlayData {
            host_name: "DESKTOP-PC".into(),
            path_label: "DIRECT".into(),
            is_direct: true,
            rtt_ms: 1.8,
            target_fps: 30,
            stream_fps: 30,
            low_latency_mode: true,
            crisp_text: true,
            codec_pref: 0,
            codec_supported: [true, true, true],
            live_resize: true,
            audio_muted: false,
            mic_supported: true,
            mic_enabled: true,
            mic_ptt_mode: false,
            ptt_key_label: "RAlt".into(),
            mic_transmitting: true,
            mic_level: 0.45,
            stats_enabled: false,
            forward_keys: false,
            mouse_policy: 0,
            mouse_locked: false,
            monitors: vec!["Virtual 1718x1398".into(), "Primary 1920x1080".into()],
            active_monitor_idx: Some(0),
            windows: vec!["Steam".into()],
            active_window_idx: None,
            active_target_label: "Virtual 1718x1398".into(),
            inbox_label: "Reach Inbox".into(),
            active_transfers: 1,
            has_copied_url: false,
            restart_confirm_armed: false,
            is_local_loopback: false,
            view_only: false,
            hovered: Some(QuickMenuAction::Disconnect),
        });
        assert_eq!(qm.placement, OverlayPlacement::Center);
        assert!(qm.width == 600 && qm.height >= 350);
        assert_eq!(qm.rgba.len(), (qm.width * qm.height * 4) as usize);

        let toast = render_toast_overlay(
            "File Received: notes.txt",
            "Saved to Reach Inbox",
            [52, 211, 153, 245],
        );
        assert_eq!(toast.placement, OverlayPlacement::TopLeft);
        assert!(toast.width >= 300 && toast.height >= 36);
        assert_eq!(toast.rgba.len(), (toast.width * toast.height * 4) as usize);

        let reconn = render_reconnecting_overlay("RYZEN-PC", 2, 27, "connection lost");
        assert_eq!(reconn.placement, OverlayPlacement::Center);
        assert!(reconn.width >= 350 && reconn.height >= 48);
        assert_eq!(reconn.rgba.len(), (reconn.width * reconn.height * 4) as usize);

        let conn = render_connecting_overlay("RYZEN-PC", "Negotiating direct LAN path");
        assert_eq!(conn.placement, OverlayPlacement::Center);
        assert!(conn.width >= 350 && conn.height >= 48);
        assert_eq!(conn.rgba.len(), (conn.width * conn.height * 4) as usize);
    }

    #[test]
    fn overlay_placement_and_point_mapping_accurate_across_resolutions() {
        // 1920x1080 centered 600x360 overlay sits at (660, 360) -> (1260, 720).
        let c = compute_overlay_rect_px(600, 360, 1920, 1080, OverlayPlacement::Center);
        assert_eq!(c, [660.0, 360.0, 1260.0, 720.0]);
        assert_eq!(
            map_window_point_to_overlay(660.0, 360.0, 1920, 1080, 600, 360, OverlayPlacement::Center),
            Some((0, 0))
        );
        assert_eq!(
            map_window_point_to_overlay(960.0, 540.0, 1920, 1080, 600, 360, OverlayPlacement::Center),
            Some((300, 180))
        );
        assert_eq!(
            map_window_point_to_overlay(100.0, 100.0, 1920, 1080, 600, 360, OverlayPlacement::Center),
            None
        );

        // Top-right corner pill 88x28 inside 1280x720 sits at (1178, 14) -> (1266, 42).
        let pr = compute_overlay_rect_px(
            CORNER_PILL_WIDTH,
            CORNER_PILL_HEIGHT,
            1280,
            720,
            OverlayPlacement::TopRight,
        );
        assert_eq!(pr, [1178.0, 14.0, 1266.0, 42.0]);
        assert_eq!(
            map_window_point_to_overlay(
                1200.0,
                25.0,
                1280,
                720,
                CORNER_PILL_WIDTH,
                CORNER_PILL_HEIGHT,
                OverlayPlacement::TopRight,
            ),
            Some((22, 11))
        );

        // Small window downscales cleanly while keeping exact coordinate mapping.
        let sr = compute_overlay_rect_px(600, 400, 320, 240, OverlayPlacement::Center);
        assert!(sr[2] - sr[0] < 320.0 && sr[3] - sr[1] < 240.0);
        let mid = map_window_point_to_overlay(160.0, 120.0, 320, 240, 600, 400, OverlayPlacement::Center).unwrap();
        assert!((mid.0 as i32 - 300).abs() <= 2);
        assert!((mid.1 as i32 - 200).abs() <= 2);
    }

    #[test]
    fn clickable_quick_menu_layout_has_non_overlapping_buttons_and_hit_tests() {
        let (surf, layout) = render_clickable_quick_menu(&QuickMenuOverlayData {
            host_name: "GAMING-RIG".into(),
            path_label: "DIRECT".into(),
            is_direct: true,
            rtt_ms: 2.3,
            target_fps: 60,
            stream_fps: 60,
            low_latency_mode: true,
            crisp_text: true,
            codec_pref: 2,
            codec_supported: [true, true, true],
            live_resize: true,
            audio_muted: false,
            mic_supported: true,
            mic_enabled: true,
            mic_ptt_mode: true,
            ptt_key_label: "RAlt".into(),
            mic_transmitting: true,
            mic_level: 0.72,
            stats_enabled: true,
            forward_keys: true,
            mouse_policy: 2,
            mouse_locked: true,
            monitors: vec!["Virtual".into(), "Primary".into(), "Side".into()],
            active_monitor_idx: Some(1),
            windows: vec!["Steam".into(), "Discord".into()],
            active_window_idx: Some(0),
            active_target_label: "Primary".into(),
            inbox_label: "Reach Inbox".into(),
            active_transfers: 0,
            has_copied_url: true,
            restart_confirm_armed: true,
            is_local_loopback: false,
            view_only: false,
            hovered: None,
        });
        assert_eq!(layout.width, surf.width);
        assert_eq!(layout.height, surf.height);
        assert!(layout.buttons.len() >= 25);
        assert!(
            layout.buttons.iter().any(|b| b.action == QuickMenuAction::ToggleCrispText),
            "quick menu should expose Crisp Text toggle"
        );
        assert!(
            layout.buttons.iter().any(|b| b.action == QuickMenuAction::SetVideoCodec(1)),
            "quick menu should expose live codec buttons"
        );
        assert!(
            layout.buttons.iter().any(|b| b.action == QuickMenuAction::OpenCopiedUrl),
            "quick menu should expose Open Link button when URL is available"
        );
        assert!(
            layout.buttons.iter().any(|b| b.action == QuickMenuAction::ToggleMicMode),
            "quick menu should expose Voice/Mic PTT toggle"
        );
        assert!(
            layout.buttons.iter().any(|b| b.action == QuickMenuAction::CyclePttKey),
            "quick menu should expose PTT hotkey cycler"
        );
        assert!(
            layout.buttons.iter().any(|b| b.action == QuickMenuAction::RequestRestartHost),
            "quick menu should expose Restart PC button"
        );

        for (i, a) in layout.buttons.iter().enumerate() {
            assert!(a.x + a.w <= layout.width);
            assert!(a.y + a.h <= layout.height);
            assert_eq!(layout.hit_test(a.x + a.w / 2, a.y + a.h / 2), Some(a.action));
            for b in &layout.buttons[i + 1..] {
                let overlap_x = a.x < b.x + b.w && a.x + a.w > b.x;
                let overlap_y = a.y < b.y + b.h && a.y + a.h > b.y;
                assert!(!(overlap_x && overlap_y), "overlapping buttons: {a:?} vs {b:?}");
            }
        }
        assert_eq!(layout.hit_test(0, 0), None);
    }

    #[test]
    fn corner_pill_overlay_renders_compact_top_right_surface() {
        let idle = render_corner_pill_overlay(false);
        let hover = render_corner_pill_overlay(true);
        assert_eq!(idle.width, CORNER_PILL_WIDTH);
        assert_eq!(idle.height, CORNER_PILL_HEIGHT);
        assert_eq!(idle.placement, OverlayPlacement::TopRight);
        assert_eq!(hover.placement, OverlayPlacement::TopRight);
        assert_ne!(idle.rgba, hover.rgba);
    }

    #[test]
    fn view_only_badge_overlay_renders_top_left_amber_pill() {
        let badge = render_view_only_badge_overlay();
        assert_eq!(badge.width, 106);
        assert_eq!(badge.height, 28);
        assert_eq!(badge.placement, OverlayPlacement::TopLeft);
        assert_eq!(badge.rgba.len(), (badge.width * badge.height * 4) as usize);
        let has_amber = badge
            .rgba
            .chunks_exact(4)
            .any(|px| px[0] >= 240 && px[1] >= 180 && px[2] <= 60 && px[3] == 255);
        assert!(has_amber, "view-only badge should render amber accent pixels");
    }

    #[test]
    fn blend_overlay_into_bgra_composites_cleanly_within_bounds() {
        let mut bgra = vec![0u8; 320 * 200 * 4];
        let pill = render_corner_pill_overlay(true);
        blend_overlay_into_bgra(&mut bgra, 320, 200, &pill);
        let r = compute_overlay_rect_px(pill.width, pill.height, 320, 200, pill.placement);
        let cx = ((r[0] + r[2]) * 0.5) as usize;
        let cy = ((r[1] + r[3]) * 0.5) as usize;
        let idx = (cy * 320 + cx) * 4;
        assert_eq!(bgra[idx + 3], 255);
        assert!(bgra[idx] > 0 || bgra[idx + 1] > 0 || bgra[idx + 2] > 0);
        // Top-left corner stays untouched.
        assert_eq!(&bgra[0..4], &[0, 0, 0, 0]);
    }

    #[test]
    fn aspect_fit_rect_preserves_aspect_ratio() {
        assert_eq!(compute_aspect_fit_rect(1920, 1080, 1920, 1080, true), [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(compute_aspect_fit_rect(3440, 1440, 1920, 1080, false), [0.0, 0.0, 1.0, 1.0]);

        let letterbox = compute_aspect_fit_rect(3440, 1440, 1920, 1080, true);
        assert_eq!(letterbox[0], 0.0);
        assert_eq!(letterbox[2], 1.0);
        assert!(letterbox[1] > 0.1 && letterbox[3] < 0.9);

        let pillarbox = compute_aspect_fit_rect(1024, 768, 1920, 1080, true);
        assert_eq!(pillarbox[1], 0.0);
        assert_eq!(pillarbox[3], 1.0);
        assert!(pillarbox[0] > 0.1 && pillarbox[2] < 0.9);
    }

    #[test]
    fn video_norm_mapping_accounts_for_letterbox_and_pillarbox() {
        // Exact aspect match -> center maps to midpoint, corners to 0 / 65535.
        assert_eq!(map_window_point_to_video_norm(0.0, 0.0, 1920, 1080, 1920, 1080, true), (0, 0));
        assert_eq!(
            map_window_point_to_video_norm(1920.0, 1080.0, 1920, 1080, 1920, 1080, true),
            (65535, 65535)
        );

        // 16:9 (1920x1080) inside tall 16:18 (1920x2160) -> top bar 540px, video 540..1620, bottom bar 540px.
        assert_eq!(map_window_point_to_video_norm(960.0, 200.0, 1920, 2160, 1920, 1080, true), (32767, 0));
        assert_eq!(map_window_point_to_video_norm(960.0, 540.0, 1920, 2160, 1920, 1080, true), (32767, 0));
        assert_eq!(map_window_point_to_video_norm(960.0, 1080.0, 1920, 2160, 1920, 1080, true), (32767, 32767));
        assert_eq!(map_window_point_to_video_norm(960.0, 1620.0, 1920, 2160, 1920, 1080, true), (32767, 65535));
        assert_eq!(map_window_point_to_video_norm(960.0, 2000.0, 1920, 2160, 1920, 1080, true), (32767, 65535));
    }

    #[test]
    fn content_crop_handles_av1_block_padding_and_transitional_frames() {
        // RDNA 3 AV1 64x16 padding: 1610x540 -> 1664x544.
        let (dims, uv) = compute_content_crop_and_dims(1664, 544, 1610, 540);
        assert_eq!(dims, (1610, 540));
        assert!((uv[0] - 1610.0 / 1664.0).abs() < 1e-6);
        assert!((uv[1] - 540.0 / 544.0).abs() < 1e-6);

        // RDNA 3 AV1 64x16 padding: 2222x2104 -> 2240x2112.
        let (dims2, uv2) = compute_content_crop_and_dims(2240, 2112, 2222, 2104);
        assert_eq!(dims2, (2222, 2104));
        assert!((uv2[0] - 2222.0 / 2240.0).abs() < 1e-6);
        assert!((uv2[1] - 2104.0 / 2112.0).abs() < 1e-6);

        // Exact match -> no crop.
        assert_eq!(compute_content_crop_and_dims(1920, 1080, 1920, 1080), ((1920, 1080), [1.0, 1.0]));

        // Transitional frame (old 1664x544 frame while StreamStart already declared 2222x2104).
        assert_eq!(compute_content_crop_and_dims(1664, 544, 2222, 2104), ((1664, 544), [1.0, 1.0]));

        // Large mismatch (>= 128px difference) -> do not crop.
        assert_eq!(compute_content_crop_and_dims(2560, 1440, 1920, 1080), ((2560, 1440), [1.0, 1.0]));
    }

    #[test]
    fn drop_zone_progress_pill_and_action_toast_render_cleanly() {
        let dz_ok = render_drop_zone_overlay("GAMING-PC", 2, true);
        assert_eq!(dz_ok.placement, OverlayPlacement::Center);
        assert_eq!(dz_ok.rgba.len(), (dz_ok.width * dz_ok.height * 4) as usize);

        let dz_no = render_drop_zone_overlay("GAMING-PC", 1, false);
        assert_eq!(dz_no.placement, OverlayPlacement::Center);

        let prog = render_transfer_progress_overlay(&TransferProgressOverlayData {
            direction_receiving: true,
            file_name: "very-long-report-final-v2.pdf".into(),
            transferred_bytes: 64 * 1024 * 1024,
            total_bytes: 100 * 1024 * 1024,
            speed_bps: 48_200_000,
            active_count: 2,
        });
        assert_eq!(prog.placement, OverlayPlacement::BottomRight);
        assert_eq!(prog.rgba.len(), (prog.width * prog.height * 4) as usize);

        let (toast_s, layout) = render_action_toast_overlay(
            "File Received",
            "report.pdf -> Reach Inbox",
            [52, 211, 153, 255],
            Some("Open File"),
            Some("Show in Folder"),
            Some(ToastAction::Primary),
        );
        assert_eq!(toast_s.placement, OverlayPlacement::BottomRight);
        assert_eq!(layout.placement, OverlayPlacement::BottomRight);
        assert_eq!(layout.buttons.len(), 3);
        for (i, a) in layout.buttons.iter().enumerate() {
            assert!(a.x + a.w <= layout.width && a.y + a.h <= layout.height);
            assert_eq!(layout.hit_test(a.x + a.w / 2, a.y + a.h / 2), Some(a.action));
            for b in &layout.buttons[i + 1..] {
                let ox = a.x < b.x + b.w && a.x + a.w > b.x;
                let oy = a.y < b.y + b.h && a.y + a.h > b.y;
                assert!(!(ox && oy), "overlapping toast buttons: {a:?} vs {b:?}");
            }
        }
        let br = compute_overlay_rect_px(toast_s.width, toast_s.height, 1920, 1080, OverlayPlacement::BottomRight);
        assert!(br[2] <= 1920.0 && br[3] <= 1080.0 && br[0] > 1000.0 && br[1] > 800.0);

        let mut bgra = vec![0u8; 200 * 120 * 4];
        draw_drop_zone_border_bgra(&mut bgra, 200, 120, true);
        assert!(bgra[1] > 100 && bgra[3] == 255);
        let center_idx = (60 * 200 + 100) * 4;
        assert_eq!(bgra[center_idx + 3], 0);
    }
}
