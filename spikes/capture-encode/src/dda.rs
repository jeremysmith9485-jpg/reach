//! DXGI Desktop Duplication capture into a GPU texture pool (no CPU copies).

use anyhow::{bail, Context, Result};
use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

pub struct Captured {
    /// Index into the duplicator's texture pool holding this frame (BGRA8).
    pub slot: usize,
    /// QPC timestamp of the desktop update that produced this frame (0 = cursor-only update).
    pub last_present_qpc: i64,
    pub accumulated_frames: u32,
    pub pointer_visible: bool,
}

pub struct Duplicator {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    output: Option<IDXGIOutput>,
    dup: Option<IDXGIOutputDuplication>,
    pub width: u32,
    pub height: u32,
    pub adapter_name: String,
    pool: Vec<ID3D11Texture2D>,
    next_slot: usize,
    holding: bool,
    pointer_visible: bool,
}

impl Duplicator {
    /// Duplicate output `output_index` of the first adapter that has it. With `capture = false`
    /// only the device and texture pool are created (for synthetic sources).
    pub fn new(output_index: u32, pool_size: usize, capture: bool) -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().context("CreateDXGIFactory1")?;
            let mut found = None;
            let mut ai = 0;
            while let Ok(adapter) = factory.EnumAdapters1(ai) {
                if let Ok(output) = adapter.EnumOutputs(output_index) {
                    found = Some((adapter, output));
                    break;
                }
                ai += 1;
            }
            let Some((adapter, output)) = found else { bail!("no output #{output_index}") };
            let adesc = adapter.GetDesc1()?;
            let adapter_name = String::from_utf16_lossy(&adesc.Description)
                .trim_end_matches('\0')
                .to_string();

            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("D3D11CreateDevice")?;
            let device = device.unwrap();
            let context = context.unwrap();

            // Multithread protection: AMF uses the device from its own threads.
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }

            let output1: IDXGIOutput1 = output.cast()?;
            // Physical pixels everywhere; DuplicateOutput1 also requires per-monitor-v2 awareness.
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let (dup, width, height) = if capture {
                let dup = match output
                    .cast::<IDXGIOutput5>()
                    .and_then(|o5| o5.DuplicateOutput1(&device, 0, &[DXGI_FORMAT_B8G8R8A8_UNORM]))
                {
                    Ok(d) => d,
                    Err(e) => {
                        eprintln!("DuplicateOutput1 unavailable ({e}); falling back to DuplicateOutput");
                        output1.DuplicateOutput(&device).context("DuplicateOutput")?
                    }
                };
                let desc = dup.GetDesc();
                (Some(dup), desc.ModeDesc.Width, desc.ModeDesc.Height)
            } else {
                let r = output.GetDesc()?.DesktopCoordinates;
                (None, (r.right - r.left) as u32, (r.bottom - r.top) as u32)
            };

            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut pool = Vec::with_capacity(pool_size);
            for _ in 0..pool_size {
                let mut t = None;
                device.CreateTexture2D(&tex_desc, None, Some(&mut t))?;
                pool.push(t.unwrap());
            }

            Ok(Self {
                device,
                context,
                output: Some(output),
                dup,
                width,
                height,
                adapter_name,
                pool,
                next_slot: 0,
                holding: false,
                pointer_visible: true,
            })
        }
    }

    pub fn texture(&self, slot: usize) -> &ID3D11Texture2D {
        &self.pool[slot]
    }

    /// Re-create the duplication after `DXGI_ERROR_ACCESS_LOST` (mode change, fullscreen
    /// transition, secure desktop). Keeps the device, so encoder state stays valid.
    pub fn recreate(&mut self) -> Result<()> {
        let output = self.output.clone().context("no output")?;
        self.dup = None;
        self.holding = false;
        let mut last_err = None;
        for _ in 0..50 {
            let r = unsafe {
                output
                    .cast::<IDXGIOutput5>()
                    .and_then(|o5| o5.DuplicateOutput1(&self.device, 0, &[DXGI_FORMAT_B8G8R8A8_UNORM]))
            };
            match r {
                Ok(d) => {
                    let desc = unsafe { d.GetDesc() };
                    if (desc.ModeDesc.Width, desc.ModeDesc.Height) != (self.width, self.height) {
                        eprintln!(
                            "output size changed to {}x{} (encoder would need re-init)",
                            desc.ModeDesc.Width, desc.ModeDesc.Height
                        );
                    }
                    self.dup = Some(d);
                    return Ok(());
                }
                Err(e) => {
                    last_err = Some(e);
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
        }
        Err(last_err.unwrap()).context("re-create duplication")
    }

    /// Re-create the texture pool at a different size (synthetic mode only).
    pub fn resize_pool(&mut self, width: u32, height: u32) -> Result<()> {
        anyhow::ensure!(self.dup.is_none(), "cannot resize a capturing duplicator");
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            self.pool[0].GetDesc(&mut desc);
            desc.Width = width;
            desc.Height = height;
            for t in self.pool.iter_mut() {
                let mut n = None;
                self.device.CreateTexture2D(&desc, None, Some(&mut n))?;
                *t = n.unwrap();
            }
        }
        self.width = width;
        self.height = height;
        Ok(())
    }

    /// Wait up to `timeout_ms` for a new desktop frame and copy it into the next pool slot.
    /// Returns `None` on timeout or for cursor-only updates.
    pub fn acquire(&mut self, timeout_ms: u32) -> Result<Option<Captured>> {
        let Some(dup) = self.dup.clone() else { anyhow::bail!("capture disabled") };
        unsafe {
            if self.holding {
                let _ = dup.ReleaseFrame();
                self.holding = false;
            }
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            match dup.AcquireNextFrame(timeout_ms, &mut info, &mut resource) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    eprintln!("[dda] access lost ({e}) - recreating duplication");
                    self.recreate()?;
                    return Ok(None);
                }
                Err(e) => return Err(e).context("AcquireNextFrame (access lost? re-create duplicator)"),
            }
            self.holding = true;
            if info.LastMouseUpdateTime != 0 {
                self.pointer_visible = info.PointerPosition.Visible.as_bool();
            }
            if info.LastPresentTime == 0 {
                return Ok(None); // pointer-only update
            }
            let tex: ID3D11Texture2D = resource.context("no resource")?.cast()?;
            let slot = self.next_slot;
            self.next_slot = (self.next_slot + 1) % self.pool.len();
            self.context.CopyResource(&self.pool[slot], &tex);
            // Release immediately so DWM can keep composing; the copy is queued on the GPU.
            let _ = dup.ReleaseFrame();
            self.holding = false;
            Ok(Some(Captured {
                slot,
                last_present_qpc: info.LastPresentTime,
                accumulated_frames: info.AccumulatedFrames,
                pointer_visible: self.pointer_visible,
            }))
        }
    }
}
