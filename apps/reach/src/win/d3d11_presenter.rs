//! Native Win32 D3D11 Flip-Model (`DXGI_SWAP_EFFECT_FLIP_DISCARD`) presenter.
//!
//! Renders GPU-resident `D3D11Nv12` frames, CPU-uploaded `Nv12Frame` (1.5 B/px), or
//! fallback `BgraFrame`s directly onto an HWND with BT.709 limited-range YUV->RGB conversion
//! and alpha-blended `OverlaySurface` HUD stats in a single fullscreen pass.
//! Supports waitable low-latency presentation (`SetMaximumFrameLatency(1)`) plus
//! `DXGI_PRESENT_ALLOW_TEARING` (`LowestLatency`) and VSync (`Smooth`).

#![allow(dead_code, unsafe_op_in_unsafe_fn)]

use std::ffi::c_void;
use std::time::Instant;

use anyhow::{bail, Context as _, Result};
use reach_media::mf_dec::{probe_d3d11va, D3D11VaProbe};
use reach_media::presenter_assets::{
    compute_aspect_fit_rect, compute_content_crop_and_dims, compute_overlay_rect_norm,
    OverlayPlacement, OverlaySurface, PresenterParamsGpu,
};
use reach_media::{D3D11Nv12Frame, D3D11P010Frame, DecodedFrame};
use reach_net::hosts::PresentationMode;
use reach_proto::control::HdrStaticMetadata;
use windows::core::{s, Interface, PCSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    ID3DBlob, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_1,
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_R10G10B10A2_UNORM,
    DXGI_FORMAT_R16G16_UNORM, DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::WaitForSingleObjectEx;

const PRESENTER_HLSL: &str = r#"
cbuffer PresenterParams : register(b0) {
    float4 video_rect;
    float4 overlay_rect;
    uint   mode;
    uint   overlay_enabled;
    uint   color_space;
    float  max_nits;
    float2 uv_scale;
    float  sharpness;
    float  _pad;
};

SamplerState samp : register(s0);
Texture2D<float>  y_tex       : register(t0);
Texture2D<float2> uv_tex      : register(t1);
Texture2D<float4> bgra_tex    : register(t2);
Texture2D<float4> overlay_tex : register(t3);

struct VsOut {
    float4 pos : SV_POSITION;
    float2 uv  : TEXCOORD0;
};

float3 pq_eotf(float3 e) {
    float m1 = 2610.0 / 16384.0;
    float m2 = 2523.0 / 4096.0 * 128.0;
    float c1 = 3424.0 / 4096.0;
    float c2 = 2413.0 / 4096.0 * 32.0;
    float c3 = 2392.0 / 4096.0 * 32.0;
    float3 ep = pow(saturate(e), 1.0 / m2);
    float3 num = max(ep - c1, 0.0);
    float3 den = max(c2 - c3 * ep, 1e-5);
    return pow(num / den, 1.0 / m1) * 10000.0;
}

VsOut vs_main(uint vid : SV_VertexID) {
    VsOut o;
    if (vid == 0u) {
        o.pos = float4(-1.0,  1.0, 0.0, 1.0);
        o.uv  = float2( 0.0,  0.0);
    } else if (vid == 1u) {
        o.pos = float4( 3.0,  1.0, 0.0, 1.0);
        o.uv  = float2( 2.0,  0.0);
    } else {
        o.pos = float4(-1.0, -3.0, 0.0, 1.0);
        o.uv  = float2( 0.0,  2.0);
    }
    return o;
}

float3 sample_video_rgb(float2 s_uv) {
    if (mode == 0u) {
        float  y_raw  = y_tex.SampleLevel(samp, s_uv, 0.0);
        float2 uv_raw = uv_tex.SampleLevel(samp, s_uv, 0.0);
        float y_val = saturate((y_raw - (16.0 / 255.0)) * (255.0 / 219.0));
        float cb = uv_raw.x - (128.0 / 255.0);
        float cr = uv_raw.y - (128.0 / 255.0);
        float r = saturate(y_val + 1.792741 * cr);
        float g = saturate(y_val - 0.213249 * cb - 0.532909 * cr);
        float b = saturate(y_val + 2.112402 * cb);
        return float3(r, g, b);
    } else if (mode == 3u) {
        float  y_raw  = y_tex.SampleLevel(samp, s_uv, 0.0);
        float2 uv_raw = uv_tex.SampleLevel(samp, s_uv, 0.0);
        float y_val = saturate((y_raw - (64.0 / 1023.0)) * (1023.0 / 876.0));
        float cb = (uv_raw.x - (512.0 / 1023.0)) * (1023.0 / 896.0);
        float cr = (uv_raw.y - (512.0 / 1023.0)) * (1023.0 / 896.0);
        if (color_space == 0u) {
            float r = saturate(y_val + 1.5748 * cr);
            float g = saturate(y_val - 0.1873 * cb - 0.4681 * cr);
            float b = saturate(y_val + 1.8556 * cb);
            return float3(r, g, b);
        } else {
            float r_pq = saturate(y_val + 1.4746 * cr);
            float g_pq = saturate(y_val - 0.16455 * cb - 0.57135 * cr);
            float b_pq = saturate(y_val + 1.8814 * cb);
            if (color_space == 2u) {
                return float3(r_pq, g_pq, b_pq);
            } else {
                float3 lin2020 = pq_eotf(float3(r_pq, g_pq, b_pq)) / max(max_nits, 200.0) * 1.4;
                float r709 = max(1.6605 * lin2020.r - 0.5876 * lin2020.g - 0.0728 * lin2020.b, 0.0);
                float g709 = max(-0.1246 * lin2020.r + 1.1329 * lin2020.g - 0.0083 * lin2020.b, 0.0);
                float b709 = max(-0.0182 * lin2020.r - 0.1006 * lin2020.g + 1.1187 * lin2020.b, 0.0);
                float3 mapped = float3(r709, g709, b709) / (1.0 + float3(r709, g709, b709));
                return pow(saturate(mapped), 1.0 / 2.2);
            }
        }
    } else {
        return bgra_tex.SampleLevel(samp, s_uv, 0.0).rgb;
    }
}

float3 cas_sharpen_luma(float3 center, float2 s_uv, float strength) {
    uint tw = 1u;
    uint th = 1u;
    if (mode == 0u || mode == 3u) {
        y_tex.GetDimensions(tw, th);
        float2 texel = 1.0 / max(float2(tw, th), float2(1.0, 1.0));
        float2 uv_max = max(uv_scale - texel * 0.5, float2(0.0, 0.0));
        float n = y_tex.SampleLevel(samp, clamp(s_uv + float2(0.0, -texel.y), 0.0, uv_max), 0.0);
        float s = y_tex.SampleLevel(samp, clamp(s_uv + float2(0.0,  texel.y), 0.0, uv_max), 0.0);
        float w = y_tex.SampleLevel(samp, clamp(s_uv + float2(-texel.x, 0.0), 0.0, uv_max), 0.0);
        float e = y_tex.SampleLevel(samp, clamp(s_uv + float2( texel.x, 0.0), 0.0, uv_max), 0.0);
        float c = y_tex.SampleLevel(samp, clamp(s_uv, 0.0, uv_max), 0.0);
        float mn = min(c, min(min(n, s), min(w, e)));
        float mx = max(c, max(max(n, s), max(w, e)));
        float amp = sqrt(saturate(min(mn, 1.0 - mx) / max(mx, 1e-4)));
        float weight = amp * lerp(-0.125, -0.2, saturate(strength));
        float sharpened = (c + weight * (n + s + w + e)) / (1.0 + 4.0 * weight);
        float delta = clamp(sharpened - c, -0.15, 0.15);
        return saturate(center + delta * strength * 2.0);
    } else {
        bgra_tex.GetDimensions(tw, th);
        float2 texel = 1.0 / max(float2(tw, th), float2(1.0, 1.0));
        float2 uv_max = max(uv_scale - texel * 0.5, float2(0.0, 0.0));
        float3 n = bgra_tex.SampleLevel(samp, clamp(s_uv + float2(0.0, -texel.y), 0.0, uv_max), 0.0).rgb;
        float3 s = bgra_tex.SampleLevel(samp, clamp(s_uv + float2(0.0,  texel.y), 0.0, uv_max), 0.0).rgb;
        float3 w = bgra_tex.SampleLevel(samp, clamp(s_uv + float2(-texel.x, 0.0), 0.0, uv_max), 0.0).rgb;
        float3 e = bgra_tex.SampleLevel(samp, clamp(s_uv + float2( texel.x, 0.0), 0.0, uv_max), 0.0).rgb;
        float3 mn = min(center, min(min(n, s), min(w, e)));
        float3 mx = max(center, max(max(n, s), max(w, e)));
        float3 amp = sqrt(saturate(min(mn, 1.0 - mx) / max(mx, 1e-4)));
        float3 k = amp * lerp(-0.125, -0.2, saturate(strength));
        float3 out_c = (center + k * (n + s + w + e)) / (1.0 + 4.0 * k);
        return saturate(lerp(center, out_c, saturate(strength)));
    }
}

float4 ps_main(VsOut inp) : SV_TARGET {
    float2 v_span = max(video_rect.zw - video_rect.xy, float2(1e-5, 1e-5));
    float2 v_uv = (inp.uv - video_rect.xy) / v_span;

    float3 color = float3(0.04, 0.04, 0.05);
    if (mode != 2u && v_uv.x >= 0.0 && v_uv.x <= 1.0 && v_uv.y >= 0.0 && v_uv.y <= 1.0) {
        float2 s_uv = v_uv * uv_scale;
        color = sample_video_rgb(s_uv);
        if (sharpness > 0.001 && color_space != 2u) {
            color = cas_sharpen_luma(color, s_uv, sharpness);
        }
    }

    if ((overlay_enabled & 1u) != 0u) {
        float2 o_span = max(overlay_rect.zw - overlay_rect.xy, float2(1e-5, 1e-5));
        float2 o_uv = (inp.uv - overlay_rect.xy) / o_span;
        if (o_uv.x >= 0.0 && o_uv.x <= 1.0 && o_uv.y >= 0.0 && o_uv.y <= 1.0) {
            float4 ov = overlay_tex.SampleLevel(samp, o_uv, 0.0);
            color = lerp(color, ov.rgb, ov.a);
        }
    }

    uint drop_flags = overlay_enabled & 6u;
    if (drop_flags != 0u) {
        float edge_x = min(inp.uv.x, 1.0 - inp.uv.x);
        float edge_y = min(inp.uv.y, 1.0 - inp.uv.y);
        float edge = min(edge_x, edge_y);
        if (edge < 0.018) {
            float glow = pow(saturate(1.0 - edge / 0.018), 1.6);
            float3 tint = ((drop_flags & 2u) != 0u) ? float3(0.22, 0.88, 0.62) : float3(0.98, 0.72, 0.18);
            color = lerp(color, tint, glow * 0.82);
        }
    }

    return float4(color, 1.0);
}
"#;

#[derive(Debug, Clone)]
pub struct D3D11PresenterProbe {
    pub adapter_name: String,
    pub vendor_id: u32,
    pub tearing_supported: bool,
    pub nv12_srv_supported: bool,
    pub p010_srv_supported: bool,
    pub hdr_display_active: bool,
    pub d3d11va: D3D11VaProbe,
    pub summary: String,
}

/// Probe primary DXGI adapter capabilities: Flip-Model tearing, NV12/P010 SRVs, HDR10 output, and D3D11VA profiles.
pub fn probe_d3d11_presenter() -> D3D11PresenterProbe {
    match probe_d3d11_inner() {
        Ok(p) => p,
        Err(e) => D3D11PresenterProbe {
            adapter_name: "unavailable".into(),
            vendor_id: 0,
            tearing_supported: false,
            nv12_srv_supported: false,
            p010_srv_supported: false,
            hdr_display_active: false,
            d3d11va: D3D11VaProbe::default(),
            summary: format!("D3D11 Flip-Model probe failed: {e:#}"),
        },
    }
}

fn check_format_srv(device: &ID3D11Device, fmt: DXGI_FORMAT) -> bool {
    unsafe {
        let mut sup = D3D11_FEATURE_DATA_FORMAT_SUPPORT {
            InFormat: fmt,
            OutFormatSupport: 0,
        };
        device
            .CheckFeatureSupport(
                D3D11_FEATURE_FORMAT_SUPPORT,
                (&mut sup as *mut D3D11_FEATURE_DATA_FORMAT_SUPPORT).cast(),
                std::mem::size_of::<D3D11_FEATURE_DATA_FORMAT_SUPPORT>() as u32,
            )
            .is_ok()
            && (sup.OutFormatSupport & (D3D11_FORMAT_SUPPORT_SHADER_SAMPLE.0 as u32)) != 0
    }
}

fn query_adapter_hdr_output(adapter: &IDXGIAdapter1) -> bool {
    unsafe {
        let mut oi = 0;
        while let Ok(out) = adapter.EnumOutputs(oi) {
            if let Ok(o6) = out.cast::<IDXGIOutput6>() {
                if let Ok(desc) = o6.GetDesc1() {
                    if desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
                        return true;
                    }
                }
            }
            oi += 1;
        }
    }
    false
}

fn probe_d3d11_inner() -> Result<D3D11PresenterProbe> {
    let (factory, adapter, adapter_name, vendor_id) = pick_hardware_adapter()?;
    let tearing_supported = query_tearing_support(&factory);
    let hdr_display_active = query_adapter_hdr_output(&adapter);
    let (device, _ctx) = create_d3d11_device_on(&adapter)?;
    let nv12_srv_supported = check_format_srv(&device, DXGI_FORMAT_NV12);
    let p010_srv_supported = check_format_srv(&device, DXGI_FORMAT_P010);
    let d3d11va = probe_d3d11va(&device);
    let summary = format!(
        "Adapter: {adapter_name} (0x{vendor_id:04X}) | Flip-Discard Tearing={} | NV12 SRV={} | P010 SRV={} | HDR10 Display={} | {}",
        tearing_supported,
        nv12_srv_supported,
        p010_srv_supported,
        hdr_display_active,
        d3d11va.summary()
    );
    Ok(D3D11PresenterProbe {
        adapter_name,
        vendor_id,
        tearing_supported,
        nv12_srv_supported,
        p010_srv_supported,
        hdr_display_active,
        d3d11va,
        summary,
    })
}

fn pick_hardware_adapter() -> Result<(IDXGIFactory2, IDXGIAdapter1, String, u32)> {
    unsafe {
        let factory: IDXGIFactory2 = CreateDXGIFactory1().context("CreateDXGIFactory1")?;
        let mut best: Option<(IDXGIAdapter1, String, u32)> = None;
        let mut fallback: Option<(IDXGIAdapter1, String, u32)> = None;
        let mut idx = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(idx) {
            if let Ok(desc) = adapter.GetDesc1() {
                let end = desc
                    .Description
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(desc.Description.len());
                let name = String::from_utf16_lossy(&desc.Description[..end]);
                if (desc.Flags & 2) == 0 {
                    best = Some((adapter, name, desc.VendorId));
                    break;
                } else if fallback.is_none() {
                    fallback = Some((adapter, name, desc.VendorId));
                }
            }
            idx += 1;
        }
        let (adapter, name, vendor_id) = best.or(fallback).context("no DXGI adapter")?;
        Ok((factory, adapter, name, vendor_id))
    }
}

fn create_d3d11_device_on(adapter: &IDXGIAdapter1) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    unsafe {
        let mut dev = None;
        let mut ctx = None;
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1]),
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )
        .context("D3D11CreateDevice")?;
        let dev = dev.context("null ID3D11Device")?;
        let ctx = ctx.context("null ID3D11DeviceContext")?;
        if let Ok(mt) = dev.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        Ok((dev, ctx))
    }
}

fn query_tearing_support(factory: &IDXGIFactory2) -> bool {
    unsafe {
        let Ok(f5) = factory.cast::<IDXGIFactory5>() else {
            return false;
        };
        let mut allow: u32 = 0;
        f5.CheckFeatureSupport(
            DXGI_FEATURE_PRESENT_ALLOW_TEARING,
            (&mut allow as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && allow != 0
    }
}

fn compile_hlsl(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>> {
    unsafe {
        let mut blob: Option<ID3DBlob> = None;
        let mut err: Option<ID3DBlob> = None;
        let res = D3DCompile(
            PRESENTER_HLSL.as_ptr().cast(),
            PRESENTER_HLSL.len(),
            s!("reach_presenter.hlsl"),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut blob,
            Some(&mut err),
        );
        if let Err(e) = res {
            let msg = err
                .and_then(|b| {
                    let ptr = b.GetBufferPointer() as *const u8;
                    let len = b.GetBufferSize();
                    if ptr.is_null() || len == 0 {
                        None
                    } else {
                        Some(
                            String::from_utf8_lossy(std::slice::from_raw_parts(ptr, len))
                                .into_owned(),
                        )
                    }
                })
                .unwrap_or_else(|| format!("{e:?}"));
            bail!("D3DCompile failed: {msg}");
        }
        let blob = blob.context("D3DCompile returned empty blob")?;
        let ptr = blob.GetBufferPointer() as *const u8;
        let len = blob.GetBufferSize();
        Ok(std::slice::from_raw_parts(ptr, len).to_vec())
    }
}

fn make_2d_srv(
    device: &ID3D11Device,
    tex: &ID3D11Texture2D,
    format: DXGI_FORMAT,
) -> Result<ID3D11ShaderResourceView> {
    let mut desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
        ..Default::default()
    };
    desc.Anonymous.Texture2D = D3D11_TEX2D_SRV {
        MostDetailedMip: 0,
        MipLevels: 1,
    };
    let mut srv = None;
    unsafe {
        device
            .CreateShaderResourceView(tex, Some(&desc), Some(&mut srv))
            .with_context(|| format!("CreateShaderResourceView({format:?})"))?;
    }
    srv.context("null ID3D11ShaderResourceView")
}

fn create_dynamic_tex(
    device: &ID3D11Device,
    w: u32,
    h: u32,
    format: DXGI_FORMAT,
    init: Option<&[u8]>,
    init_pitch: u32,
) -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView)> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w.max(1),
        Height: h.max(1),
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
    };
    let sub = init.map(|bytes| D3D11_SUBRESOURCE_DATA {
        pSysMem: bytes.as_ptr().cast(),
        SysMemPitch: init_pitch,
        SysMemSlicePitch: 0,
    });
    let mut tex = None;
    unsafe {
        device
            .CreateTexture2D(&desc, sub.as_ref().map(|s| s as *const _), Some(&mut tex))
            .with_context(|| format!("CreateTexture2D({w}x{h} {format:?})"))?;
    }
    let tex = tex.context("null dynamic texture")?;
    let srv = make_2d_srv(device, &tex, format)?;
    Ok((tex, srv))
}

unsafe fn upload_dynamic_rows(
    ctx: &ID3D11DeviceContext,
    tex: &ID3D11Texture2D,
    rows: u32,
    row_bytes: usize,
    src_stride: usize,
    src: &[u8],
) -> Result<()> {
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    ctx.Map(tex, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
        .context("D3D11 Map(WRITE_DISCARD)")?;
    let dst_base = mapped.pData as *mut u8;
    let dst_pitch = mapped.RowPitch as usize;
    for r in 0..(rows as usize) {
        let src_off = r * src_stride;
        if src_off + row_bytes > src.len() {
            break;
        }
        let dst_off = r * dst_pitch;
        std::ptr::copy_nonoverlapping(src.as_ptr().add(src_off), dst_base.add(dst_off), row_bytes);
    }
    ctx.Unmap(tex, 0);
    Ok(())
}

/// Active frame texture binding for `D3D11Presenter`.
enum ActiveSource {
    None,
    Nv12,
    P010Gpu,
    P010Dyn,
    Bgra,
}

pub struct D3D11Presenter {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    swapchain: IDXGISwapChain1,
    swapchain_flags: u32,
    waitable: HANDLE,
    rtv: Option<ID3D11RenderTargetView>,
    width: u32,
    height: u32,
    adapter_name: String,
    tearing_supported: bool,
    mode: PresentationMode,

    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    rasterizer: ID3D11RasterizerState,
    params_cb: ID3D11Buffer,

    // Placeholder / current textures bound at t0..t3
    dummy_r8_srv: ID3D11ShaderResourceView,
    dummy_rg8_srv: ID3D11ShaderResourceView,
    dummy_bgra_srv: ID3D11ShaderResourceView,
    dummy_ov_srv: ID3D11ShaderResourceView,

    // GPU zero-copy NV12 target (D3D11_USAGE_DEFAULT + DXGI_FORMAT_NV12)
    gpu_nv12_tex: Option<(u32, u32, ID3D11Texture2D, ID3D11ShaderResourceView, ID3D11ShaderResourceView)>,

    // Dynamic staging NV12 textures (CPU Nv12Frame -> GPU shader)
    dyn_nv12_tex: Option<(u32, u32, ID3D11Texture2D, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11ShaderResourceView)>,

    // GPU zero-copy P010 target (D3D11_USAGE_DEFAULT + DXGI_FORMAT_P010)
    gpu_p010_tex: Option<(u32, u32, ID3D11Texture2D, ID3D11ShaderResourceView, ID3D11ShaderResourceView)>,

    // Dynamic staging P010 textures (CPU P010Frame -> GPU shader)
    dyn_p010_tex: Option<(u32, u32, ID3D11Texture2D, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11ShaderResourceView)>,

    // Dynamic BGRA texture (CPU BgraFrame fallback)
    dyn_bgra_tex: Option<(u32, u32, ID3D11Texture2D, ID3D11ShaderResourceView)>,

    // Stats overlay RGBA8 texture
    overlay_tex: Option<(u32, u32, ID3D11Texture2D, ID3D11ShaderResourceView)>,
    overlay_size: (u32, u32),
    overlay_placement: OverlayPlacement,

    active_source: ActiveSource,
    src_using_gpu_nv12: bool,
    stream_is_hdr_pq: bool,
    swapchain_hdr_passthrough: bool,
    hdr_max_nits: f32,
    sharpness: f32,
    drop_zone_flags: u32,
    video_size: (u32, u32),
    content_size: (u32, u32),
    color_path_label: &'static str,
}

unsafe impl Send for D3D11Presenter {}

impl Drop for D3D11Presenter {
    fn drop(&mut self) {
        unsafe {
            self.rtv = None;
            if !self.waitable.is_invalid() {
                let _ = CloseHandle(self.waitable);
            }
        }
    }
}

impl D3D11Presenter {
    pub fn new(hwnd: HWND, width: u32, height: u32, mode: PresentationMode) -> Result<Self> {
        let w = width.max(64);
        let h = height.max(64);
        let (factory, adapter, adapter_name, _vendor) = pick_hardware_adapter()?;
        let tearing_supported = query_tearing_support(&factory);
        let (device, ctx) = create_d3d11_device_on(&adapter)?;

        let mut flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32;
        if tearing_supported {
            flags |= DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32;
        }
        let sc_desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w,
            Height: h,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: flags,
        };
        let swapchain = unsafe {
            factory
                .CreateSwapChainForHwnd(&device, hwnd, &sc_desc, None, None)
                .context("CreateSwapChainForHwnd(FLIP_DISCARD)")?
        };
        unsafe {
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
        }
        let waitable = unsafe {
            let sc2: IDXGISwapChain2 = swapchain.cast().context("QI IDXGISwapChain2")?;
            sc2.SetMaximumFrameLatency(1)
                .context("SetMaximumFrameLatency(1)")?;
            sc2.GetFrameLatencyWaitableObject()
        };

        let vs_bytes = compile_hlsl(s!("vs_main"), s!("vs_5_0"))?;
        let ps_bytes = compile_hlsl(s!("ps_main"), s!("ps_5_0"))?;
        let mut vs = None;
        let mut ps = None;
        unsafe {
            device
                .CreateVertexShader(&vs_bytes, None, Some(&mut vs))
                .context("CreateVertexShader")?;
            device
                .CreatePixelShader(&ps_bytes, None, Some(&mut ps))
                .context("CreatePixelShader")?;
        }
        let vs = vs.context("null VertexShader")?;
        let ps = ps.context("null PixelShader")?;

        let samp_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let mut sampler = None;
        unsafe {
            device
                .CreateSamplerState(&samp_desc, Some(&mut sampler))
                .context("CreateSamplerState")?;
        }
        let sampler = sampler.context("null SamplerState")?;

        let rast_desc = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            DepthClipEnable: false.into(),
            ..Default::default()
        };
        let mut rasterizer = None;
        unsafe {
            device
                .CreateRasterizerState(&rast_desc, Some(&mut rasterizer))
                .context("CreateRasterizerState")?;
        }
        let rasterizer = rasterizer.context("null RasterizerState")?;

        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: ((std::mem::size_of::<PresenterParamsGpu>() + 15) & !15) as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..Default::default()
        };
        let mut params_cb = None;
        unsafe {
            device
                .CreateBuffer(&cb_desc, None, Some(&mut params_cb))
                .context("CreateBuffer constant")?;
        }
        let params_cb = params_cb.context("null constant buffer")?;

        let (_dt0, dummy_r8_srv) = create_dynamic_tex(&device, 2, 2, DXGI_FORMAT_R8_UNORM, Some(&[16u8; 4]), 2)?;
        let (_dt1, dummy_rg8_srv) = create_dynamic_tex(&device, 1, 1, DXGI_FORMAT_R8G8_UNORM, Some(&[128u8, 128u8]), 2)?;
        let (_dt2, dummy_bgra_srv) = create_dynamic_tex(&device, 1, 1, DXGI_FORMAT_B8G8R8A8_UNORM, Some(&[0u8, 0u8, 0u8, 255u8]), 4)?;
        let (_dt3, dummy_ov_srv) = create_dynamic_tex(&device, 1, 1, DXGI_FORMAT_R8G8B8A8_UNORM, Some(&[0u8; 4]), 4)?;

        let mut p = Self {
            device,
            ctx,
            swapchain,
            swapchain_flags: flags,
            waitable,
            rtv: None,
            width: w,
            height: h,
            adapter_name,
            tearing_supported,
            mode,
            vs,
            ps,
            sampler,
            rasterizer,
            params_cb,
            dummy_r8_srv,
            dummy_rg8_srv,
            dummy_bgra_srv,
            dummy_ov_srv,
            gpu_nv12_tex: None,
            dyn_nv12_tex: None,
            gpu_p010_tex: None,
            dyn_p010_tex: None,
            dyn_bgra_tex: None,
            overlay_tex: None,
            overlay_size: (0, 0),
            overlay_placement: OverlayPlacement::TopLeft,
            active_source: ActiveSource::None,
            src_using_gpu_nv12: false,
            stream_is_hdr_pq: false,
            swapchain_hdr_passthrough: false,
            hdr_max_nits: 1000.0,
            sharpness: 0.35,
            drop_zone_flags: 0,
            video_size: (0, 0),
            content_size: (0, 0),
            color_path_label: "Init",
        };
        p.create_backbuffer_rtv()?;
        Ok(p)
    }

    pub fn set_crisp_text(&mut self, enabled: bool) {
        self.sharpness = if enabled { 0.35 } else { 0.0 };
    }

    pub fn crisp_text(&self) -> bool {
        self.sharpness > 0.001
    }

    pub fn set_drop_zone_highlight(&mut self, state: Option<bool>) {
        self.drop_zone_flags = match state {
            Some(true) => 2,
            Some(false) => 4,
            None => 0,
        };
    }

    pub fn device(&self) -> ID3D11Device {
        self.device.clone()
    }

    pub fn adapter_name(&self) -> &str {
        &self.adapter_name
    }

    pub fn tearing_supported(&self) -> bool {
        self.tearing_supported
    }

    pub fn presentation_mode(&self) -> PresentationMode {
        self.mode
    }

    pub fn set_presentation_mode(&mut self, mode: PresentationMode) {
        self.mode = mode;
    }

    pub fn present_mode_label(&self) -> &'static str {
        match self.mode {
            PresentationMode::LowestLatency if self.tearing_supported => "FLIP+TEARING",
            PresentationMode::LowestLatency => "FLIP+IMMEDIATE",
            PresentationMode::Smooth => "FLIP+VSYNC",
        }
    }

    pub fn color_path_label(&self) -> &'static str {
        self.color_path_label
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn set_content_size(&mut self, w: u32, h: u32) {
        self.content_size = (w, h);
    }

    fn create_backbuffer_rtv(&mut self) -> Result<()> {
        unsafe {
            let bb: ID3D11Texture2D = self
                .swapchain
                .GetBuffer(0)
                .context("IDXGISwapChain::GetBuffer(0)")?;
            let mut rtv = None;
            self.device
                .CreateRenderTargetView(&bb, None, Some(&mut rtv))
                .context("CreateRenderTargetView(backbuffer)")?;
            self.rtv = rtv;
            Ok(())
        }
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        let w = width.max(64);
        let h = height.max(64);
        if (w, h) == (self.width, self.height) && self.rtv.is_some() {
            return Ok(());
        }
        unsafe {
            self.ctx.OMSetRenderTargets(None, None);
            self.rtv = None;
            self.swapchain
                .ResizeBuffers(0, w, h, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(self.swapchain_flags as i32))
                .with_context(|| format!("ResizeBuffers({w}x{h})"))?;
        }
        self.width = w;
        self.height = h;
        self.create_backbuffer_rtv()
    }

    pub fn set_stream_color(&mut self, is_hdr: bool, metadata: Option<HdrStaticMetadata>) {
        self.stream_is_hdr_pq = is_hdr;
        self.hdr_max_nits = metadata
            .map(|m| m.max_luminance_nits.max(200) as f32)
            .unwrap_or(1000.0);

        let monitor_hdr = unsafe {
            self.swapchain
                .GetContainingOutput()
                .ok()
                .and_then(|o| o.cast::<IDXGIOutput6>().ok())
                .and_then(|o6| o6.GetDesc1().ok())
                .map(|d| d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020)
                .unwrap_or(false)
        };

        let want_passthrough = is_hdr && monitor_hdr;
        if want_passthrough != self.swapchain_hdr_passthrough {
            let new_fmt = if want_passthrough {
                DXGI_FORMAT_R10G10B10A2_UNORM
            } else {
                DXGI_FORMAT_B8G8R8A8_UNORM
            };
            unsafe {
                self.ctx.OMSetRenderTargets(None, None);
                self.rtv = None;
                let res = self.swapchain.ResizeBuffers(
                    0,
                    self.width,
                    self.height,
                    new_fmt,
                    DXGI_SWAP_CHAIN_FLAG(self.swapchain_flags as i32),
                );
                if res.is_ok() {
                    if let Ok(sc3) = self.swapchain.cast::<IDXGISwapChain3>() {
                        let cs = if want_passthrough {
                            DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
                        } else {
                            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
                        };
                        let _ = sc3.SetColorSpace1(cs);
                    }
                    self.swapchain_hdr_passthrough = want_passthrough;
                    let _ = self.create_backbuffer_rtv();
                } else {
                    self.swapchain_hdr_passthrough = false;
                    let _ = self.create_backbuffer_rtv();
                }
            }
        }

        if self.swapchain_hdr_passthrough {
            if let Some(m) = metadata {
                if let Ok(sc4) = self.swapchain.cast::<IDXGISwapChain4>() {
                    let meta = DXGI_HDR_METADATA_HDR10 {
                        RedPrimary: [m.rx, m.ry],
                        GreenPrimary: [m.gx, m.gy],
                        BluePrimary: [m.bx, m.by],
                        WhitePoint: [m.wx, m.wy],
                        MaxMasteringLuminance: m.max_luminance_nits,
                        MinMasteringLuminance: m.min_luminance_10000,
                        MaxContentLightLevel: m.max_cll_nits,
                        MaxFrameAverageLightLevel: m.max_fall_nits,
                    };
                    unsafe {
                        let slice = std::slice::from_raw_parts(
                            (&meta as *const DXGI_HDR_METADATA_HDR10).cast::<u8>(),
                            std::mem::size_of::<DXGI_HDR_METADATA_HDR10>(),
                        );
                        let _ = sc4.SetHDRMetaData(DXGI_HDR_METADATA_TYPE_HDR10, Some(slice));
                    }
                }
            }
        }
    }

    pub fn upload_frame(&mut self, frame: &DecodedFrame) -> Result<()> {
        match frame {
            DecodedFrame::D3D11Nv12(f) => self.upload_d3d11_nv12(f),
            DecodedFrame::D3D11P010(f) => self.upload_d3d11_p010(f),
            DecodedFrame::P010(p) => {
                let w = (p.width & !1).max(2);
                let h = (p.height & !1).max(2);
                let recreate = self
                    .dyn_p010_tex
                    .as_ref()
                    .map(|(tw, th, ..)| *tw != w || *th != h)
                    .unwrap_or(true);
                if recreate {
                    let (y_t, y_s) =
                        create_dynamic_tex(&self.device, w, h, DXGI_FORMAT_R16_UNORM, None, 0)?;
                    let (uv_t, uv_s) = create_dynamic_tex(
                        &self.device,
                        w / 2,
                        h / 2,
                        DXGI_FORMAT_R16G16_UNORM,
                        None,
                        0,
                    )?;
                    self.dyn_p010_tex = Some((w, h, y_t, y_s, uv_t, uv_s));
                }
                let (_, _, y_t, _, uv_t, _) = self.dyn_p010_tex.as_ref().unwrap();
                unsafe {
                    upload_dynamic_rows(
                        &self.ctx,
                        y_t,
                        h,
                        (w as usize) * 2,
                        p.y_stride as usize,
                        &p.y,
                    )?;
                    upload_dynamic_rows(
                        &self.ctx,
                        uv_t,
                        h / 2,
                        (w as usize) * 2,
                        p.uv_stride as usize,
                        &p.uv,
                    )?;
                }
                self.stream_is_hdr_pq = self.stream_is_hdr_pq || p.is_hdr_pq;
                self.active_source = ActiveSource::P010Dyn;
                self.src_using_gpu_nv12 = false;
                self.video_size = (w, h);
                self.color_path_label = if self.swapchain_hdr_passthrough {
                    "P010 HDR10 Native"
                } else {
                    "P010 HDR->SDR ToneMap"
                };
                Ok(())
            }
            DecodedFrame::Nv12(nv) => {
                let w = nv.width.max(2);
                let h = nv.height.max(2);
                let recreate = self
                    .dyn_nv12_tex
                    .as_ref()
                    .map(|(tw, th, ..)| *tw != w || *th != h)
                    .unwrap_or(true);
                if recreate {
                    let (y_t, y_s) =
                        create_dynamic_tex(&self.device, w, h, DXGI_FORMAT_R8_UNORM, None, 0)?;
                    let (uv_t, uv_s) = create_dynamic_tex(
                        &self.device,
                        w / 2,
                        h / 2,
                        DXGI_FORMAT_R8G8_UNORM,
                        None,
                        0,
                    )?;
                    self.dyn_nv12_tex = Some((w, h, y_t, y_s, uv_t, uv_s));
                }
                let (_, _, y_t, _, uv_t, _) = self.dyn_nv12_tex.as_ref().unwrap();
                unsafe {
                    upload_dynamic_rows(
                        &self.ctx,
                        y_t,
                        h,
                        w as usize,
                        nv.y_stride as usize,
                        &nv.y,
                    )?;
                    upload_dynamic_rows(
                        &self.ctx,
                        uv_t,
                        h / 2,
                        w as usize,
                        nv.uv_stride as usize,
                        &nv.uv,
                    )?;
                }
                self.active_source = ActiveSource::Nv12;
                self.src_using_gpu_nv12 = false;
                self.video_size = (w, h);
                self.color_path_label = "NV12 GPU";
                Ok(())
            }
            DecodedFrame::Bgra(b) => {
                let w = b.width.max(1);
                let h = b.height.max(1);
                let recreate = self
                    .dyn_bgra_tex
                    .as_ref()
                    .map(|(tw, th, ..)| *tw != w || *th != h)
                    .unwrap_or(true);
                if recreate {
                    let (t, s) =
                        create_dynamic_tex(&self.device, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, None, 0)?;
                    self.dyn_bgra_tex = Some((w, h, t, s));
                }
                let (_, _, tex, _) = self.dyn_bgra_tex.as_ref().unwrap();
                unsafe {
                    upload_dynamic_rows(
                        &self.ctx,
                        tex,
                        h,
                        (w as usize) * 4,
                        b.stride,
                        &b.data,
                    )?;
                }
                self.active_source = ActiveSource::Bgra;
                self.src_using_gpu_nv12 = false;
                self.video_size = (w, h);
                self.color_path_label = "BGRA GPU";
                Ok(())
            }
            DecodedFrame::GpuNv12(_) => {
                bail!("unexpected Linux GpuNv12 frame in Windows D3D11Presenter")
            }
        }
    }

    fn upload_d3d11_nv12(&mut self, f: &D3D11Nv12Frame) -> Result<()> {
        let w = (f.width & !1).max(2);
        let h = (f.height & !1).max(2);
        let recreate = self
            .gpu_nv12_tex
            .as_ref()
            .map(|(tw, th, ..)| *tw != w || *th != h)
            .unwrap_or(true);
        if recreate {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            unsafe {
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut tex))
                    .context("CreateTexture2D presenter NV12")?;
            }
            let tex = tex.context("null presenter NV12 texture")?;
            let y_srv = make_2d_srv(&self.device, &tex, DXGI_FORMAT_R8_UNORM)?;
            let uv_srv = make_2d_srv(&self.device, &tex, DXGI_FORMAT_R8G8_UNORM)?;
            self.gpu_nv12_tex = Some((w, h, tex, y_srv, uv_srv));
        }
        let (_, _, dst_tex, _, _) = self.gpu_nv12_tex.as_ref().unwrap();
        let src_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: w,
            bottom: h,
            back: 1,
        };
        unsafe {
            self.ctx.CopySubresourceRegion(
                dst_tex,
                0,
                0,
                0,
                0,
                &f.texture,
                f.subresource_index,
                Some(&src_box),
            );
        }
        self.active_source = ActiveSource::Nv12;
        self.src_using_gpu_nv12 = true;
        self.video_size = (w, h);
        self.color_path_label = "NV12 D3D11 Zero-Copy";
        Ok(())
    }

    fn upload_d3d11_p010(&mut self, f: &D3D11P010Frame) -> Result<()> {
        let w = (f.width & !1).max(2);
        let h = (f.height & !1).max(2);
        let recreate = self
            .gpu_p010_tex
            .as_ref()
            .map(|(tw, th, ..)| *tw != w || *th != h)
            .unwrap_or(true);
        if recreate {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_P010,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            unsafe {
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut tex))
                    .context("CreateTexture2D presenter P010")?;
            }
            let tex = tex.context("null presenter P010 texture")?;
            let y_srv = make_2d_srv(&self.device, &tex, DXGI_FORMAT_R16_UNORM)?;
            let uv_srv = make_2d_srv(&self.device, &tex, DXGI_FORMAT_R16G16_UNORM)?;
            self.gpu_p010_tex = Some((w, h, tex, y_srv, uv_srv));
        }
        let (_, _, dst_tex, _, _) = self.gpu_p010_tex.as_ref().unwrap();
        let src_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: w,
            bottom: h,
            back: 1,
        };
        unsafe {
            self.ctx.CopySubresourceRegion(
                dst_tex,
                0,
                0,
                0,
                0,
                &f.texture,
                f.subresource_index,
                Some(&src_box),
            );
        }
        self.stream_is_hdr_pq = self.stream_is_hdr_pq || f.is_hdr_pq;
        self.active_source = ActiveSource::P010Gpu;
        self.src_using_gpu_nv12 = false;
        self.video_size = (w, h);
        self.color_path_label = if self.swapchain_hdr_passthrough {
            "P010 D3D11 HDR10 Zero-Copy"
        } else {
            "P010 D3D11 ToneMap"
        };
        Ok(())
    }

    pub fn update_overlay(&mut self, surf: &OverlaySurface) -> Result<()> {
        let w = surf.width.max(1);
        let h = surf.height.max(1);
        let recreate = self
            .overlay_tex
            .as_ref()
            .map(|(tw, th, ..)| *tw != w || *th != h)
            .unwrap_or(true);
        if recreate {
            let (t, s) =
                create_dynamic_tex(&self.device, w, h, DXGI_FORMAT_R8G8B8A8_UNORM, None, 0)?;
            self.overlay_tex = Some((w, h, t, s));
        }
        let (_, _, tex, _) = self.overlay_tex.as_ref().unwrap();
        unsafe {
            upload_dynamic_rows(&self.ctx, tex, h, (w as usize) * 4, (w as usize) * 4, &surf.rgba)?;
        }
        self.overlay_size = (w, h);
        self.overlay_placement = surf.placement;
        Ok(())
    }

    /// Render the current video frame (+ optional HUD overlay) and flip-present.
    ///
    /// Returns present latency in milliseconds.
    pub fn present(&mut self, preserve_aspect: bool, show_overlay: bool) -> Result<f64> {
        if !self.waitable.is_invalid() {
            unsafe {
                let _ = WaitForSingleObjectEx(self.waitable, 16, false);
            }
        }
        let t0 = Instant::now();
        let Some(rtv) = self.rtv.clone() else {
            bail!("D3D11 backbuffer RTV missing");
        };

        let ((vis_w, vis_h), uv_scale) = compute_content_crop_and_dims(
            self.video_size.0,
            self.video_size.1,
            self.content_size.0,
            self.content_size.1,
        );
        let vid_rect = compute_aspect_fit_rect(
            vis_w,
            vis_h,
            self.width,
            self.height,
            preserve_aspect,
        );
        let has_ov = show_overlay && self.overlay_tex.is_some() && self.overlay_size.0 > 0;
        let ov_rect = if has_ov {
            compute_overlay_rect_norm(
                self.overlay_size.0,
                self.overlay_size.1,
                self.width,
                self.height,
                self.overlay_placement,
            )
        } else {
            [0.0; 4]
        };
        let (mode_id, color_space_id) = match self.active_source {
            ActiveSource::Nv12 => (0u32, 0u32),
            ActiveSource::P010Gpu | ActiveSource::P010Dyn => {
                let cs = if !self.stream_is_hdr_pq {
                    0u32
                } else if self.swapchain_hdr_passthrough {
                    2u32
                } else {
                    1u32
                };
                (3u32, cs)
            }
            ActiveSource::Bgra => (1u32, 0u32),
            ActiveSource::None => (2u32, 0u32),
        };
        let params = PresenterParamsGpu {
            video_rect: vid_rect,
            overlay_rect: ov_rect,
            mode: mode_id,
            overlay_enabled: u32::from(has_ov) | self.drop_zone_flags,
            color_space: color_space_id,
            max_nits: self.hdr_max_nits,
            uv_scale,
            sharpness: self.sharpness,
            _pad: 0.0,
        };

        let (y_srv, uv_srv) = match self.active_source {
            ActiveSource::P010Gpu => self
                .gpu_p010_tex
                .as_ref()
                .map(|(_, _, _, y, uv)| (y.clone(), uv.clone()))
                .unwrap_or_else(|| (self.dummy_r8_srv.clone(), self.dummy_rg8_srv.clone())),
            ActiveSource::P010Dyn => self
                .dyn_p010_tex
                .as_ref()
                .map(|(_, _, _, y, _, uv)| (y.clone(), uv.clone()))
                .unwrap_or_else(|| (self.dummy_r8_srv.clone(), self.dummy_rg8_srv.clone())),
            _ if self.src_using_gpu_nv12 => self
                .gpu_nv12_tex
                .as_ref()
                .map(|(_, _, _, y, uv)| (y.clone(), uv.clone()))
                .unwrap_or_else(|| (self.dummy_r8_srv.clone(), self.dummy_rg8_srv.clone())),
            _ => self
                .dyn_nv12_tex
                .as_ref()
                .map(|(_, _, _, y, _, uv)| (y.clone(), uv.clone()))
                .unwrap_or_else(|| (self.dummy_r8_srv.clone(), self.dummy_rg8_srv.clone())),
        };
        let bgra_srv = self
            .dyn_bgra_tex
            .as_ref()
            .map(|(_, _, _, s)| s.clone())
            .unwrap_or_else(|| self.dummy_bgra_srv.clone());
        let ov_srv = self
            .overlay_tex
            .as_ref()
            .map(|(_, _, _, s)| s.clone())
            .unwrap_or_else(|| self.dummy_ov_srv.clone());

        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx
                .Map(&self.params_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                .context("Map PresenterParams cb")?;
            let bytes = params.as_bytes();
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapped.pData as *mut u8, bytes.len());
            self.ctx.Unmap(&self.params_cb, 0);

            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: self.width as f32,
                Height: self.height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            self.ctx.RSSetViewports(Some(&[vp]));
            self.ctx.RSSetState(&self.rasterizer);
            let rtvs = [Some(rtv.clone())];
            self.ctx.OMSetRenderTargets(Some(&rtvs), None);
            self.ctx.ClearRenderTargetView(&rtv, &[0.04, 0.04, 0.05, 1.0]);

            self.ctx
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.ctx.IASetInputLayout(None);
            self.ctx.VSSetShader(&self.vs, None);
            self.ctx.PSSetShader(&self.ps, None);
            let cbs = [Some(self.params_cb.clone())];
            self.ctx.PSSetConstantBuffers(0, Some(&cbs));
            let samps = [Some(self.sampler.clone())];
            self.ctx.PSSetSamplers(0, Some(&samps));
            let srvs = [
                Some(y_srv),
                Some(uv_srv),
                Some(bgra_srv),
                Some(ov_srv),
            ];
            self.ctx.PSSetShaderResources(0, Some(&srvs));

            self.ctx.Draw(3, 0);

            // Unbind SRVs before next GPU copy / decoder write.
            let null_srvs = [None, None, None, None];
            self.ctx.PSSetShaderResources(0, Some(&null_srvs));

            let (sync_interval, present_flags) = match self.mode {
                PresentationMode::LowestLatency if self.tearing_supported => {
                    (0u32, DXGI_PRESENT_ALLOW_TEARING)
                }
                PresentationMode::LowestLatency => (0u32, DXGI_PRESENT(0)),
                PresentationMode::Smooth => (1u32, DXGI_PRESENT(0)),
            };
            let hr = self.swapchain.Present(sync_interval, present_flags);
            if hr.is_err() {
                bail!("IDXGISwapChain::Present failed: 0x{:08X}", hr.0 as u32);
            }
        }
        Ok(t0.elapsed().as_secs_f64() * 1000.0)
    }

    pub fn raw_window_handle_unused(_p: *mut c_void) {}
}
