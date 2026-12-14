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
    compute_aspect_fit_rect, OverlaySurface, PresenterParamsGpu,
};
use reach_media::{D3D11Nv12Frame, DecodedFrame};
use reach_net::hosts::PresentationMode;
use windows::core::{s, Interface, PCSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    ID3DBlob, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_1,
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM,
    DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::WaitForSingleObjectEx;

const PRESENTER_HLSL: &str = r#"
cbuffer PresenterParams : register(b0) {
    float4 video_rect;
    float4 overlay_rect;
    uint   mode;
    uint   overlay_enabled;
    uint   _pad0;
    uint   _pad1;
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

float4 ps_main(VsOut inp) : SV_TARGET {
    float2 v_span = max(video_rect.zw - video_rect.xy, float2(1e-5, 1e-5));
    float2 v_uv = (inp.uv - video_rect.xy) / v_span;

    float3 color = float3(0.04, 0.04, 0.05);
    if (mode != 2u && v_uv.x >= 0.0 && v_uv.x <= 1.0 && v_uv.y >= 0.0 && v_uv.y <= 1.0) {
        if (mode == 0u) {
            float  y_raw  = y_tex.SampleLevel(samp, v_uv, 0.0);
            float2 uv_raw = uv_tex.SampleLevel(samp, v_uv, 0.0);
            float y_val = saturate((y_raw - (16.0 / 255.0)) * (255.0 / 219.0));
            float cb = uv_raw.x - (128.0 / 255.0);
            float cr = uv_raw.y - (128.0 / 255.0);
            float r = saturate(y_val + 1.792741 * cr);
            float g = saturate(y_val - 0.213249 * cb - 0.532909 * cr);
            float b = saturate(y_val + 2.112402 * cb);
            color = float3(r, g, b);
        } else {
            color = bgra_tex.SampleLevel(samp, v_uv, 0.0).rgb;
        }
    }

    if (overlay_enabled != 0u) {
        float2 o_span = max(overlay_rect.zw - overlay_rect.xy, float2(1e-5, 1e-5));
        float2 o_uv = (inp.uv - overlay_rect.xy) / o_span;
        if (o_uv.x >= 0.0 && o_uv.x <= 1.0 && o_uv.y >= 0.0 && o_uv.y <= 1.0) {
            float4 ov = overlay_tex.SampleLevel(samp, o_uv, 0.0);
            color = lerp(color, ov.rgb, ov.a);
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
    pub d3d11va: D3D11VaProbe,
    pub summary: String,
}

/// Probe primary DXGI adapter capabilities: Flip-Model tearing, NV12 SRVs, and D3D11VA profiles.
pub fn probe_d3d11_presenter() -> D3D11PresenterProbe {
    match probe_d3d11_inner() {
        Ok(p) => p,
        Err(e) => D3D11PresenterProbe {
            adapter_name: "unavailable".into(),
            vendor_id: 0,
            tearing_supported: false,
            nv12_srv_supported: false,
            d3d11va: D3D11VaProbe::default(),
            summary: format!("D3D11 Flip-Model probe failed: {e:#}"),
        },
    }
}

fn probe_d3d11_inner() -> Result<D3D11PresenterProbe> {
    let (factory, adapter, adapter_name, vendor_id) = pick_hardware_adapter()?;
    let tearing_supported = query_tearing_support(&factory);
    let (device, _ctx) = create_d3d11_device_on(&adapter)?;
    let nv12_srv_supported = unsafe {
        let mut sup = D3D11_FEATURE_DATA_FORMAT_SUPPORT {
            InFormat: DXGI_FORMAT_NV12,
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
    };
    let d3d11va = probe_d3d11va(&device);
    let summary = format!(
        "Adapter: {adapter_name} (0x{vendor_id:04X}) | Flip-Discard Tearing={} | NV12 SRV={} | {}",
        tearing_supported,
        nv12_srv_supported,
        d3d11va.summary()
    );
    Ok(D3D11PresenterProbe {
        adapter_name,
        vendor_id,
        tearing_supported,
        nv12_srv_supported,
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

    // Dynamic BGRA texture (CPU BgraFrame fallback)
    dyn_bgra_tex: Option<(u32, u32, ID3D11Texture2D, ID3D11ShaderResourceView)>,

    // Stats overlay RGBA8 texture
    overlay_tex: Option<(u32, u32, ID3D11Texture2D, ID3D11ShaderResourceView)>,
    overlay_size: (u32, u32),

    active_source: ActiveSource,
    src_using_gpu_nv12: bool,
    video_size: (u32, u32),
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
            dyn_bgra_tex: None,
            overlay_tex: None,
            overlay_size: (0, 0),
            active_source: ActiveSource::None,
            src_using_gpu_nv12: false,
            video_size: (0, 0),
            color_path_label: "Init",
        };
        p.create_backbuffer_rtv()?;
        Ok(p)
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

    pub fn upload_frame(&mut self, frame: &DecodedFrame) -> Result<()> {
        match frame {
            DecodedFrame::D3D11Nv12(f) => self.upload_d3d11_nv12(f),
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

        let vid_rect = compute_aspect_fit_rect(
            self.video_size.0,
            self.video_size.1,
            self.width,
            self.height,
            preserve_aspect,
        );
        let has_ov = show_overlay && self.overlay_tex.is_some() && self.overlay_size.0 > 0;
        let ov_rect = if has_ov {
            let dw = self.width.max(1) as f32;
            let dh = self.height.max(1) as f32;
            let ox0 = 12.0 / dw;
            let oy0 = 12.0 / dh;
            let ox1 = ((12 + self.overlay_size.0) as f32 / dw).min(0.98);
            let oy1 = ((12 + self.overlay_size.1) as f32 / dh).min(0.98);
            [ox0, oy0, ox1, oy1]
        } else {
            [0.0; 4]
        };
        let mode_id = match self.active_source {
            ActiveSource::Nv12 => 0,
            ActiveSource::Bgra => 1,
            ActiveSource::None => 2,
        };
        let params = PresenterParamsGpu {
            video_rect: vid_rect,
            overlay_rect: ov_rect,
            mode: mode_id,
            overlay_enabled: u32::from(has_ov),
            _pad: [0, 0],
        };

        let (y_srv, uv_srv) = if self.src_using_gpu_nv12 {
            self.gpu_nv12_tex
                .as_ref()
                .map(|(_, _, _, y, uv)| (y.clone(), uv.clone()))
                .unwrap_or_else(|| (self.dummy_r8_srv.clone(), self.dummy_rg8_srv.clone()))
        } else {
            self.dyn_nv12_tex
                .as_ref()
                .map(|(_, _, _, y, _, uv)| (y.clone(), uv.clone()))
                .unwrap_or_else(|| (self.dummy_r8_srv.clone(), self.dummy_rg8_srv.clone()))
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
