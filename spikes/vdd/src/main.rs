//! Phase 0 spike: can the ReachVDD virtual display switch to an *arbitrary* resolution at runtime,
//! and how long does it take?
//!
//! Run from an **elevated** terminal (the driver only accepts SETMODE from administrators):
//!
//! ```text
//! spike-vdd list                         # displays, current modes, which one is ReachVDD
//! spike-vdd setmode 1718 1398            # odd tile size (not in the driver's static list)
//! spike-vdd sweep                        # resize through several sizes, timing each
//! spike-vdd solo --seconds 15            # make the virtual display the ONLY display, then restore
//! ```

#[cfg(not(windows))]
fn main() {
    eprintln!("spike-vdd only runs on Windows");
}

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    win::main()
}

#[cfg(windows)]
mod win {
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};

    use anyhow::{bail, Context, Result};
    use clap::{Parser, Subcommand};
    use windows::core::PCWSTR;
    use windows::Win32::Devices::Display::*;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };

    const PIPE: &str = r"\\.\pipe\ReachVDDPipe";
    const ADAPTER_NAME: &str = "Reach Virtual Display";

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        cmd: Cmd,
    }

    #[derive(Subcommand)]
    enum Cmd {
        /// List displays and their current modes.
        List,
        /// Ask the driver for WxH@Hz and apply it to the virtual display.
        Setmode {
            width: u32,
            height: u32,
            #[arg(default_value_t = 60)]
            hz: u32,
        },
        /// Resize through a series of tile-like sizes and time each switch.
        Sweep,
        /// Make the virtual display the only active display for N seconds, then restore.
        Solo {
            #[arg(long, default_value_t = 15)]
            seconds: u64,
        },
        /// Send a raw command to the driver pipe (e.g. PING, GETIDDCXFEATURES).
        Raw { command: String },
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn from_wide(w: &[u16]) -> String {
        let end = w.iter().position(|&c| c == 0).unwrap_or(w.len());
        String::from_utf16_lossy(&w[..end])
    }

    /// Send a command to the driver and return its reply (driver replies in UTF-8/ASCII).
    fn pipe_command(cmd: &str) -> Result<String> {
        let mut pipe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(PIPE)
            .with_context(|| format!("open {PIPE} (is ReachVDD installed and running?)"))?;
        let bytes: Vec<u8> = cmd.encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
        pipe.write_all(&bytes)?;
        let mut buf = vec![0u8; 4096];
        let n = pipe.read(&mut buf).unwrap_or(0);
        Ok(String::from_utf8_lossy(&buf[..n]).trim_matches(char::from(0)).trim().to_string())
    }

    struct Display {
        device: String,
        adapter: String,
        active: bool,
        mode: Option<(u32, u32, u32, i32, i32)>,
    }

    fn displays() -> Vec<Display> {
        let mut out = Vec::new();
        for i in 0.. {
            let mut dd = DISPLAY_DEVICEW { cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
            if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), i, &mut dd, 0) }.as_bool() {
                break;
            }
            let device = from_wide(&dd.DeviceName);
            let active = dd.StateFlags.contains(DISPLAY_DEVICE_ACTIVE);
            out.push(Display {
                mode: current_mode(&device),
                device,
                adapter: from_wide(&dd.DeviceString),
                active,
            });
        }
        out
    }

    fn current_mode(device: &str) -> Option<(u32, u32, u32, i32, i32)> {
        let name = wide(device);
        let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
        let ok = unsafe { EnumDisplaySettingsExW(PCWSTR(name.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm, ENUM_DISPLAY_SETTINGS_FLAGS(0)) };
        if !ok.as_bool() {
            return None;
        }
        let pos = unsafe { dm.Anonymous1.Anonymous2.dmPosition };
        Some((dm.dmPelsWidth, dm.dmPelsHeight, dm.dmDisplayFrequency, pos.x, pos.y))
    }

    fn mode_listed(device: &str, w: u32, h: u32) -> (bool, bool) {
        let name = wide(device);
        let (mut normal, mut raw) = (false, false);
        for (flags, hit) in [(0u32, &mut normal), (EDS_RAWMODE.0, &mut raw)] {
            for i in 0.. {
                let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
                if !unsafe { EnumDisplaySettingsExW(PCWSTR(name.as_ptr()), ENUM_DISPLAY_SETTINGS_MODE(i), &mut dm, ENUM_DISPLAY_SETTINGS_FLAGS(flags)) }.as_bool() {
                    break;
                }
                if dm.dmPelsWidth == w && dm.dmPelsHeight == h {
                    *hit = true;
                    break;
                }
            }
        }
        (normal, raw)
    }

    fn virtual_display() -> Result<Display> {
        displays()
            .into_iter()
            .find(|d| d.adapter.contains(ADAPTER_NAME))
            .context("ReachVDD display not found – is the driver installed and the display active?")
    }

    fn apply_mode(device: &str, w: u32, h: u32, hz: u32) -> Result<i32> {
        let name = wide(device);
        let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
        dm.dmPelsWidth = w;
        dm.dmPelsHeight = h;
        dm.dmDisplayFrequency = hz;
        dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
        let r = unsafe {
            ChangeDisplaySettingsExW(PCWSTR(name.as_ptr()), Some(&dm), None, CDS_UPDATEREGISTRY, None)
        };
        Ok(r.0)
    }

    fn setmode(w: u32, h: u32, hz: u32) -> Result<Duration> {
        let vd = virtual_display()?;
        let t0 = Instant::now();
        let reply = pipe_command(&format!("SETMODE {w} {h} {hz}"))?;
        let t_pipe = t0.elapsed();
        println!("  driver: {reply:?} ({:.1} ms)", t_pipe.as_secs_f64() * 1e3);
        if !reply.starts_with("OK") {
            bail!("driver rejected SETMODE");
        }
        // Windows re-queries target modes asynchronously after IddCxMonitorUpdateModes.
        let mut listed = (false, false);
        let t_list = Instant::now();
        while t_list.elapsed() < Duration::from_secs(3) {
            listed = mode_listed(&vd.device, w, h);
            if listed.0 || listed.1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        println!(
            "  mode visible after {:.0} ms: in normal list={} raw list={}",
            t_list.elapsed().as_secs_f64() * 1e3,
            listed.0,
            listed.1
        );
        let t1 = Instant::now();
        let r = apply_mode(&vd.device, w, h, hz)?;
        let t_apply = t1.elapsed();
        let now = current_mode(&vd.device);
        let total = t0.elapsed();
        let rname = match r {
            0 => "DISP_CHANGE_SUCCESSFUL",
            1 => "DISP_CHANGE_RESTART",
            -1 => "DISP_CHANGE_FAILED",
            -2 => "DISP_CHANGE_BADMODE",
            -3 => "DISP_CHANGE_NOTUPDATED",
            -5 => "DISP_CHANGE_BADPARAM",
            _ => "other",
        };
        println!(
            "  ChangeDisplaySettingsEx -> {r} {rname} in {:.0} ms; now {:?}; total {:.0} ms",
            t_apply.as_secs_f64() * 1e3,
            now,
            total.as_secs_f64() * 1e3
        );
        if now.map(|m| (m.0, m.1)) != Some((w, h)) {
            bail!("mode not applied");
        }
        Ok(total)
    }

    // ---- topology: make the virtual display the only one, then restore ------------------------

    struct Topology {
        paths: Vec<DISPLAYCONFIG_PATH_INFO>,
        modes: Vec<DISPLAYCONFIG_MODE_INFO>,
    }

    fn query(flags: QUERY_DISPLAY_CONFIG_FLAGS) -> Result<Topology> {
        unsafe {
            let (mut np, mut nm) = (0u32, 0u32);
            let r = GetDisplayConfigBufferSizes(flags, &mut np, &mut nm);
            if r != ERROR_SUCCESS {
                bail!("GetDisplayConfigBufferSizes: {r:?}");
            }
            let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
            let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
            let r = QueryDisplayConfig(flags, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None);
            if r != ERROR_SUCCESS {
                bail!("QueryDisplayConfig: {r:?}");
            }
            paths.truncate(np as usize);
            modes.truncate(nm as usize);
            Ok(Topology { paths, modes })
        }
    }

    fn apply(t: &Topology) -> Result<()> {
        let r = unsafe {
            SetDisplayConfig(
                Some(&t.paths),
                Some(&t.modes),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES | SDC_SAVE_TO_DATABASE,
            )
        };
        if r != 0 {
            bail!("SetDisplayConfig failed: {r}");
        }
        Ok(())
    }

    fn source_gdi_name(p: &DISPLAYCONFIG_PATH_INFO) -> String {
        let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        name.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
        name.header.adapterId = p.sourceInfo.adapterId;
        name.header.id = p.sourceInfo.id;
        unsafe { DisplayConfigGetDeviceInfo(&mut name.header) };
        from_wide(&name.viewGdiDeviceName)
    }

    fn solo(seconds: u64) -> Result<()> {
        let vd = virtual_display()?;
        let saved = query(QDC_ONLY_ACTIVE_PATHS)?;
        println!("saved topology: {} active path(s)", saved.paths.len());
        let mut solo = Topology { paths: Vec::new(), modes: saved.modes.clone() };
        for p in &saved.paths {
            let name = source_gdi_name(p);
            let keep = name == vd.device;
            println!("  path {name}: {}", if keep { "KEEP (virtual)" } else { "deactivate" });
            if keep {
                solo.paths.push(*p);
            }
        }
        if solo.paths.is_empty() {
            bail!("virtual display path is not active; enable it (extend) first");
        }
        // Virtual display becomes primary at the origin.
        let t0 = Instant::now();
        apply(&solo)?;
        println!(
            "virtual display is now the ONLY display ({:.0} ms). Restoring in {seconds}s… (emergency: Win+P → PC screen only)",
            t0.elapsed().as_secs_f64() * 1e3
        );
        std::thread::sleep(Duration::from_secs(seconds));
        let t1 = Instant::now();
        apply(&saved)?;
        println!("restored original topology ({:.0} ms)", t1.elapsed().as_secs_f64() * 1e3);
        Ok(())
    }

    pub fn main() -> Result<()> {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        match Cli::parse().cmd {
            Cmd::List => {
                for d in displays() {
                    println!(
                        "{:<14} active={:<5} {:?}  {}{}",
                        d.device,
                        d.active,
                        d.mode,
                        d.adapter,
                        if d.adapter.contains(ADAPTER_NAME) { "   <== ReachVDD" } else { "" }
                    );
                }
                match pipe_command("PING") {
                    Ok(r) => println!("driver pipe: {r:?}"),
                    Err(e) => println!("driver pipe: {e:#}"),
                }
            }
            Cmd::Setmode { width, height, hz } => {
                setmode(width, height, hz)?;
            }
            Cmd::Sweep => {
                let sizes = [
                    (1920, 1080),
                    (1718, 1398),
                    (1280, 1398),
                    (2560, 1440),
                    (1144, 700),
                    (3440, 1440),
                    (1920, 1080),
                ];
                let mut times = Vec::new();
                for (w, h) in sizes {
                    println!("-> {w}x{h}");
                    match setmode(w, h, 60) {
                        Ok(t) => times.push(t),
                        Err(e) => println!("  FAILED: {e:#}"),
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
                if !times.is_empty() {
                    let avg = times.iter().map(|t| t.as_secs_f64()).sum::<f64>() / times.len() as f64;
                    println!("{} of {} switches succeeded, avg {:.0} ms", times.len(), sizes.len(), avg * 1e3);
                }
            }
            Cmd::Solo { seconds } => solo(seconds)?,
            Cmd::Raw { command } => println!("{:?}", pipe_command(&command)?),
        }
        Ok(())
    }
}
