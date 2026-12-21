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

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let v_span = max(params.video_rect.zw - params.video_rect.xy, vec2<f32>(1e-5, 1e-5));
    let v_uv = (in.uv - params.video_rect.xy) / v_span;

    var color = vec3<f32>(0.04, 0.04, 0.05);
    if (v_uv.x >= 0.0 && v_uv.x <= 1.0 && v_uv.y >= 0.0 && v_uv.y <= 1.0) {
        if (params.mode == 0u) {
            let y_raw = textureSampleLevel(y_tex, samp, v_uv, 0.0).r;
            let uv_raw = textureSampleLevel(uv_tex, samp, v_uv, 0.0).rg;
            let y_val = clamp((y_raw - (16.0 / 255.0)) * (255.0 / 219.0), 0.0, 1.0);
            let cb = uv_raw.x - (128.0 / 255.0);
            let cr = uv_raw.y - (128.0 / 255.0);
            let r = clamp(y_val + 1.792741 * cr, 0.0, 1.0);
            let g = clamp(y_val - 0.213249 * cb - 0.532909 * cr, 0.0, 1.0);
            let b = clamp(y_val + 2.112402 * cb, 0.0, 1.0);
            color = vec3<f32>(r, g, b);
        } else if (params.mode == 3u) {
            let y_raw = textureSampleLevel(y_tex, samp, v_uv, 0.0).r;
            let uv_raw = textureSampleLevel(uv_tex, samp, v_uv, 0.0).rg;
            let y_val = clamp((y_raw - (64.0 / 1023.0)) * (1023.0 / 876.0), 0.0, 1.0);
            let cb = (uv_raw.x - (512.0 / 1023.0)) * (1023.0 / 896.0);
            let cr = (uv_raw.y - (512.0 / 1023.0)) * (1023.0 / 896.0);
            if (params.color_space == 0u) {
                let r = clamp(y_val + 1.5748 * cr, 0.0, 1.0);
                let g = clamp(y_val - 0.1873 * cb - 0.4681 * cr, 0.0, 1.0);
                let b = clamp(y_val + 1.8556 * cb, 0.0, 1.0);
                color = vec3<f32>(r, g, b);
            } else {
                let r_pq = clamp(y_val + 1.4746 * cr, 0.0, 1.0);
                let g_pq = clamp(y_val - 0.16455 * cb - 0.57135 * cr, 0.0, 1.0);
                let b_pq = clamp(y_val + 1.8814 * cb, 0.0, 1.0);
                if (params.color_space == 2u) {
                    color = vec3<f32>(r_pq, g_pq, b_pq);
                } else {
                    let lin2020 = pq_eotf(vec3<f32>(r_pq, g_pq, b_pq)) / max(params.max_nits, 200.0) * 1.4;
                    let r709 = max(1.6605 * lin2020.r - 0.5876 * lin2020.g - 0.0728 * lin2020.b, 0.0);
                    let g709 = max(-0.1246 * lin2020.r + 1.1329 * lin2020.g - 0.0083 * lin2020.b, 0.0);
                    let b709 = max(-0.0182 * lin2020.r - 0.1006 * lin2020.g + 1.1187 * lin2020.b, 0.0);
                    let mapped = vec3<f32>(r709, g709, b709) / (vec3<f32>(1.0) + vec3<f32>(r709, g709, b709));
                    color = pow(clamp(mapped, vec3<f32>(0.0), vec3<f32>(1.0)), vec3<f32>(1.0 / 2.2));
                }
            }
        } else {
            color = textureSampleLevel(bgra_tex, samp, v_uv, 0.0).rgb;
        }
    }

    if (params.overlay_enabled != 0u) {
        let o_span = max(params.overlay_rect.zw - params.overlay_rect.xy, vec2<f32>(1e-5, 1e-5));
        let o_uv = (in.uv - params.overlay_rect.xy) / o_span;
        if (o_uv.x >= 0.0 && o_uv.x <= 1.0 && o_uv.y >= 0.0 && o_uv.y <= 1.0) {
            let ov = textureSampleLevel(overlay_tex, samp, o_uv, 0.0);
            color = mix(color, ov.rgb, ov.a);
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
            rtt_ms: 0.0,
            fec_recovered: 0,
            fec_lost: 0,
            audio_label: "Off".into(),
            mouse_mode_label: "Auto".into(),
            resize_frozen: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct QuickMenuOverlayData {
    pub host_name: String,
    pub path_label: String,
    pub is_direct: bool,
    pub audio_muted: bool,
    pub mic_enabled: bool,
    pub low_latency_mode: bool,
    pub target_fps_label: String,
    pub mouse_mode_label: String,
    pub stats_enabled: bool,
    pub active_monitor_label: String,
    pub inbox_label: String,
    pub active_transfers: usize,
}

#[derive(Debug, Clone)]
pub struct OverlaySurface {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

fn render_card_lines(
    lines: &[(&str, [u8; 4])],
    accent: [u8; 4],
    min_cols: usize,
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
    for y in 0..height {
        for x in 0..width {
            let idx = ((y * width + x) * 4) as usize;
            let px = if x < 4 {
                accent
            } else if x == 0 || y == 0 || x + 1 == width || y + 1 == height {
                [76, 94, 122, 238]
            } else {
                [12, 16, 24, 224]
            };
            rgba[idx..idx + 4].copy_from_slice(&px);
        }
    }

    for (row_idx, (text, color)) in lines.iter().enumerate() {
        let base_y = pad_y + (row_idx as u32) * line_h + 4;
        draw_text(&mut rgba, width, height, pad_x, base_y, text, *color);
    }

    OverlaySurface { width, height, rgba }
}

/// Rasterize a sleek translucent quick-menu / shortcut overlay (`RGBA8`) triggered by `Ctrl+Alt+H`.
pub fn render_quick_menu_overlay(d: &QuickMenuOverlayData) -> OverlaySurface {
    let hdr = format!(
        "REACH QUICK MENU  |  {} [{}]",
        if d.host_name.is_empty() { "Remote" } else { &d.host_name },
        d.path_label
    );
    let target_line = format!(
        "Display: {}   |   Mode: {}",
        if d.active_monitor_label.is_empty() {
            "Primary / Virtual"
        } else {
            &d.active_monitor_label
        },
        if d.low_latency_mode { "Low-Latency" } else { "Smooth VSync" }
    );
    let inbox_line = if d.active_transfers > 0 {
        format!("Inbox: {} ({} active)", d.inbox_label, d.active_transfers)
    } else {
        format!("Inbox: {} (drag files onto window or press F)", d.inbox_label)
    };
    let act_f = "[F] Send File...          [S] Stats HUD: ".to_string()
        + if d.stats_enabled { "ON" } else { "OFF" };
    let act_a = format!(
        "[A] Audio: {:<14} [V] Mic: {}",
        if d.audio_muted { "MUTED" } else { "ON" },
        if d.mic_enabled { "ON" } else { "OFF" }
    );
    let act_m = format!(
        "[M] Mouse: {:<14} [Z] Unlock Mouse & Input",
        d.mouse_mode_label
    );
    let act_p = format!(
        "[P] Mode: {:<15} [T] FPS: {}",
        if d.low_latency_mode { "Low-Latency" } else { "Smooth VSync" },
        if d.target_fps_label.is_empty() { "Auto" } else { &d.target_fps_label }
    );
    let act_d = "[N] Next Monitor          [R] Force Resize Sync";
    let footer = "[Ctrl+Alt+H / Esc] Close   |   Copy/Paste files: Ctrl+C / Ctrl+V";

    let accent = if d.is_direct {
        [52u8, 211, 153, 248]
    } else if d.path_label == "RELAY" {
        [251u8, 191, 36, 248]
    } else {
        [96u8, 165, 250, 248]
    };

    let lines = [
        (hdr.as_str(), [125u8, 211, 252, 255]),
        (target_line.as_str(), [226u8, 232, 240, 255]),
        (inbox_line.as_str(), [167u8, 243, 208, 255]),
        (act_f.as_str(), [248u8, 250, 252, 255]),
        (act_a.as_str(), [248u8, 250, 252, 255]),
        (act_m.as_str(), [248u8, 250, 252, 255]),
        (act_p.as_str(), [248u8, 250, 252, 255]),
        (act_d, [248u8, 250, 252, 255]),
        (footer, [168u8, 183, 203, 245]),
    ];
    render_card_lines(&lines, accent, 64)
}

/// Rasterize a crisp translucent reconnecting banner (`RGBA8`) shown over the last video frame.
pub fn render_reconnecting_overlay(
    host_name: &str,
    attempt: u32,
    remaining_secs: u64,
    detail: &str,
) -> OverlaySurface {
    let accent = [235u8, 175, 55, 255];
    let title = format!("CONNECTION LOST  ·  RECONNECTING TO {}", host_name.to_uppercase());
    let status = format!("Attempt #{attempt}  ·  {remaining_secs}s left  ·  Press Esc or close to cancel");
    let trimmed = detail.trim();
    if trimmed.is_empty() {
        let lines = [
            (title.as_str(), [248u8, 250, 252, 255]),
            (status.as_str(), [245u8, 200, 96, 255]),
        ];
        render_card_lines(&lines, accent, 58)
    } else {
        let short_detail: String = trimmed.chars().take(72).collect();
        let lines = [
            (title.as_str(), [248u8, 250, 252, 255]),
            (status.as_str(), [245u8, 200, 96, 255]),
            (short_detail.as_str(), [186u8, 204, 226, 255]),
        ];
        render_card_lines(&lines, accent, 62)
    }
}

/// Rasterize a compact transient corner toast (`RGBA8`) for file arrivals & mode toggles.
pub fn render_toast_overlay(title: &str, detail: &str, accent: [u8; 4]) -> OverlaySurface {
    let header = format!("REACH  ·  {title}");
    if detail.trim().is_empty() {
        let lines = [(header.as_str(), [248u8, 250, 252, 255])];
        render_card_lines(&lines, accent, 38)
    } else {
        let lines = [
            (header.as_str(), [248u8, 250, 252, 255]),
            (detail, [186u8, 204, 226, 255]),
        ];
        render_card_lines(&lines, accent, 42)
    }
}

/// Rasterize a crisp translucent HUD overlay image (`RGBA8`) for the active stream.
pub fn render_stats_overlay(d: &StatsOverlayData) -> OverlaySurface {
    let latency_tag = if d.low_latency_mode { "Low-Lat" } else { "Smooth" };
    let line1 = format!(
        "REACH | {} | {} {} [{}] | {}",
        d.path_label, d.presenter_label, latency_tag, d.present_mode_label, d.color_path_label
    );
    let line2 = format!(
        "{} {} {}x{} | {} fps | dec {:.2}/{:.2}ms",
        d.decoder_name, d.codec_label, d.width, d.height, d.fps, d.dec_p50_ms, d.dec_p99_ms
    );
    let frozen_tag = if d.resize_frozen { " [ASPECT-HOLD]" } else { "" };
    let line3 = format!(
        "RTT {:.1}ms | FEC rec {} lost {} | Mouse: {}{}",
        d.rtt_ms, d.fec_recovered, d.fec_lost, d.mouse_mode_label, frozen_tag
    );
    let line4 = format!("Audio: {}", d.audio_label);
    let line5 = "Ctrl+Alt+H quick menu | S=stats  F=send file  P=smooth  A=mute  Z=unlock".to_string();

    let lines = [
        (line1.as_str(), [145u8, 240, 175, 255]),
        (line2.as_str(), [242u8, 246, 252, 255]),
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
    render_card_lines(&lines, accent, 48)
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
        assert_eq!(std::mem::size_of::<PresenterParamsGpu>(), 48);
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
            audio_muted: false,
            mic_enabled: true,
            low_latency_mode: true,
            target_fps_label: "30 (Stability)".into(),
            mouse_mode_label: "Auto".into(),
            stats_enabled: false,
            active_monitor_label: "Virtual 1718x1398".into(),
            inbox_label: "Downloads/Reach Inbox".into(),
            active_transfers: 1,
        });
        assert!(qm.width >= 500 && qm.height >= 120);
        assert_eq!(qm.rgba.len(), (qm.width * qm.height * 4) as usize);

        let toast = render_toast_overlay(
            "File Received: notes.txt",
            "Saved to Reach Inbox",
            [52, 211, 153, 245],
        );
        assert!(toast.width >= 300 && toast.height >= 36);
        assert_eq!(toast.rgba.len(), (toast.width * toast.height * 4) as usize);

        let reconn = render_reconnecting_overlay("RYZEN-PC", 2, 27, "connection lost");
        assert!(reconn.width >= 350 && reconn.height >= 48);
        assert_eq!(reconn.rgba.len(), (reconn.width * reconn.height * 4) as usize);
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
}
