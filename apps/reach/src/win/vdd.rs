use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use windows::core::{BOOL, Interface, PCWSTR};
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, LPARAM, RECT};
use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput6};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::state::MonitorEntry;

pub const PIPE: &str = r"\\.\pipe\ReachVDDPipe";
pub const ADAPTER_NAME: &str = "Reach Virtual Display";

#[derive(Debug, Clone)]
pub struct MonitorHandleInfo {
    pub entry: MonitorEntry,
    pub hmonitor: HMONITOR,
    pub rect: RECT,
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub fn from_wide(w: &[u16]) -> String {
    let end = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..end])
}

pub fn is_process_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elev = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elev as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elev.TokenIsElevated != 0
    }
}

pub fn pipe_command(cmd: &str) -> Result<String> {
    let mut pipe = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(PIPE)
        .with_context(|| format!("open {PIPE}"))?;
    let bytes: Vec<u8> = cmd.encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
    pipe.write_all(&bytes)?;
    let mut buf = vec![0u8; 4096];
    let n = pipe.read(&mut buf).unwrap_or(0);
    Ok(String::from_utf8_lossy(&buf[..n]).trim_matches(char::from(0)).trim().to_string())
}

pub fn current_mode(device: &str) -> Option<(u32, u32, u32, i32, i32)> {
    let name = wide(device);
    let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
    let ok = unsafe {
        EnumDisplaySettingsExW(
            PCWSTR(name.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut dm,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
    };
    if !ok.as_bool() {
        return None;
    }
    let pos = unsafe { dm.Anonymous1.Anonymous2.dmPosition };
    Some((dm.dmPelsWidth, dm.dmPelsHeight, dm.dmDisplayFrequency, pos.x, pos.y))
}

unsafe extern "system" fn enum_mon_cb(
    hmon: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let list = unsafe { &mut *(lparam.0 as *mut Vec<(HMONITOR, MONITORINFOEXW)>) };
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if unsafe { GetMonitorInfoW(hmon, (&mut info as *mut MONITORINFOEXW).cast()) }.as_bool() {
        list.push((hmon, info));
    }
    BOOL(1)
}

pub fn list_monitors() -> Vec<MonitorHandleInfo> {
    let mut hmons: Vec<(HMONITOR, MONITORINFOEXW)> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_mon_cb),
            LPARAM((&mut hmons as *mut Vec<(HMONITOR, MONITORINFOEXW)>) as isize),
        );
    }

    let mut adapters = Vec::new();
    for i in 0.. {
        let mut dd =
            DISPLAY_DEVICEW { cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
        if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), i, &mut dd, 0) }.as_bool() {
            break;
        }
        if dd.StateFlags.contains(DISPLAY_DEVICE_ACTIVE) {
            adapters.push((from_wide(&dd.DeviceName), from_wide(&dd.DeviceString)));
        }
    }

    let mut out = Vec::new();
    for (hmon, info) in hmons {
        let gdi_name = from_wide(&info.szDevice);
        let adapter = adapters
            .iter()
            .find(|(d, _)| d == &gdi_name)
            .map(|(_, a)| a.clone())
            .unwrap_or_default();
        let mode_opt = current_mode(&gdi_name);
        let rect = match mode_opt {
            Some((mw, mh, _, ml, mt)) if mw > 0 && mh > 0 => RECT {
                left: ml,
                top: mt,
                right: ml + mw as i32,
                bottom: mt + mh as i32,
            },
            _ => info.monitorInfo.rcMonitor,
        };
        let (w, h, hz, left, top) = mode_opt.unwrap_or((
            (rect.right - rect.left).max(0) as u32,
            (rect.bottom - rect.top).max(0) as u32,
            60,
            rect.left,
            rect.top,
        ));
        let is_virtual = adapter.contains(ADAPTER_NAME);
        out.push(MonitorHandleInfo {
            entry: MonitorEntry {
                device_name: gdi_name,
                adapter_name: adapter,
                width: w,
                height: h,
                refresh_hz: hz,
                left,
                top,
                is_virtual,
            },
            hmonitor: hmon,
            rect,
        });
    }
    out
}

pub fn find_virtual_display() -> Option<MonitorHandleInfo> {
    list_monitors().into_iter().find(|m| m.entry.is_virtual)
}

/// Ensure the installed Reach Virtual Display is attached/active in the Windows desktop topology.
/// If it is currently detached (e.g. "PC screen only"), switches topology to Extend.
pub fn ensure_virtual_display_active() -> Result<MonitorHandleInfo> {
    if let Some(m) = find_virtual_display() {
        return Ok(m);
    }
    if !is_vdd_device_present() {
        bail!("Reach Virtual Display driver is not installed. Run step 1 (Install / Update Driver) first.");
    }
    tracing::info!("Reach Virtual Display is installed but detached; extending Windows desktop...");
    let r = unsafe { SetDisplayConfig(None, None, SDC_APPLY | SDC_TOPOLOGY_EXTEND) };
    if r != 0 {
        bail!("SetDisplayConfig(SDC_TOPOLOGY_EXTEND) failed with Win32 error {r}");
    }
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(1500) {
        if let Some(m) = find_virtual_display() {
            tracing::info!(
                "Reach Virtual Display activated at {} ({}x{}@{}Hz)",
                m.entry.device_name,
                m.entry.width,
                m.entry.height,
                m.entry.refresh_hz
            );
            return Ok(m);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    bail!(
        "Reach Virtual Display did not become active after extending desktop. Open Windows Display Settings and set Multiple displays -> Extend."
    )
}

pub fn virtual_gdi_device_names() -> Vec<String> {
    let mut names = Vec::new();
    for i in 0.. {
        let mut dd =
            DISPLAY_DEVICEW { cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
        if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), i, &mut dd, 0) }.as_bool() {
            break;
        }
        if from_wide(&dd.DeviceString).contains(ADAPTER_NAME) {
            names.push(from_wide(&dd.DeviceName));
        }
    }
    names
}

pub fn is_device_virtual(device_name: &str) -> bool {
    virtual_gdi_device_names()
        .iter()
        .any(|n| n.eq_ignore_ascii_case(device_name))
}

pub fn is_vdd_device_present() -> bool {
    !virtual_gdi_device_names().is_empty()
}

/// Pure check for the legacy ReachVDD v1 driver marker (`SETMODE_ACCESS_DENIED`).
/// ReachVDD v2 removed the admin-only restriction on `SETMODE` so normal `Reach.exe`
/// sessions can live-resize the virtual display without elevation.
pub fn dll_bytes_have_legacy_setmode_guard(bytes: &[u8]) -> bool {
    const MARKER: &[u8] = b"SETMODE_ACCESS_DENIED";
    bytes.windows(MARKER.len()).any(|w| w == MARKER)
}

/// Returns `true` when the currently installed `ReachVDD.dll` under System32 is the
/// legacy v1 build that rejects non-admin live-resize (`SETMODE_ACCESS_DENIED`).
pub fn is_installed_vdd_legacy_v1() -> bool {
    let sys_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let dll_path = sys_root
        .join("System32")
        .join("drivers")
        .join("UMDF")
        .join("ReachVDD.dll");
    let Ok(bytes) = std::fs::read(&dll_path) else {
        return false;
    };
    dll_bytes_have_legacy_setmode_guard(&bytes)
}

/// Shift positions so the leftmost/topmost monitor sits at `(0, 0)` if none already does.
fn normalize_origin(positions: &mut [(i32, i32)]) {
    if positions.is_empty() || positions.iter().any(|&(x, y)| x == 0 && y == 0) {
        return;
    }
    let &(dx, dy) = &positions[0];
    for pos in positions.iter_mut() {
        pos.0 -= dx;
        pos.1 -= dy;
    }
}

fn mode_listed(device: &str, w: u32, h: u32, hz: u32) -> (bool, bool) {
    let name = wide(device);
    let (mut normal, mut raw) = (false, false);
    for (flags, hit) in [(0u32, &mut normal), (EDS_RAWMODE.0, &mut raw)] {
        for i in 0.. {
            let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
            if !unsafe {
                EnumDisplaySettingsExW(
                    PCWSTR(name.as_ptr()),
                    ENUM_DISPLAY_SETTINGS_MODE(i),
                    &mut dm,
                    ENUM_DISPLAY_SETTINGS_FLAGS(flags),
                )
            }
            .as_bool()
            {
                break;
            }
            if dm.dmPelsWidth == w && dm.dmPelsHeight == h && dm.dmDisplayFrequency == hz {
                *hit = true;
                break;
            }
        }
    }
    (normal, raw)
}

/// Query whether a given display output is currently in HDR10 (BT.2020 ST.2084 PQ) mode
/// and its reported max luminance (nits).
pub fn query_monitor_hdr_info(device: &str) -> (bool, f32) {
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return (false, 400.0);
        };
        let mut ai = 0;
        while let Ok(adapter) = factory.EnumAdapters1(ai) {
            let mut oi = 0;
            while let Ok(output) = adapter.EnumOutputs(oi) {
                if let Ok(o6) = output.cast::<IDXGIOutput6>() {
                    if let Ok(desc) = o6.GetDesc1() {
                        if from_wide(&desc.DeviceName) == device {
                            let is_hdr = desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
                            return (is_hdr, desc.MaxLuminance.max(200.0));
                        }
                    }
                }
                oi += 1;
            }
            ai += 1;
        }
    }
    (false, 400.0)
}

pub fn set_mode(w: u32, h: u32, hz: u32) -> Result<Duration> {
    let w = (w.clamp(640, 7680)) & !1;
    let h = (h.clamp(480, 4320)) & !1;
    let hz = hz.clamp(24, 240);
    let vd = find_virtual_display().context("Reach Virtual Display is not active")?;
    if let Some((cw, ch, chz, _, _)) = current_mode(&vd.entry.device_name) {
        if cw == w
            && ch == h
            && (chz == hz || (hz <= 60 && chz == 60 && !mode_listed(&vd.entry.device_name, w, h, hz).1))
        {
            return Ok(Duration::ZERO);
        }
    }
    let was_solo = list_monitors().iter().all(|m| m.entry.is_virtual);
    let t0 = Instant::now();

    // Only notify the driver via SETMODE when the mode is not already registered in EDS_RAWMODE.
    // First try a fast preset-target CCD switch without calling IddCxMonitorUpdateModes2 so we
    // avoid resetting the indirect display swapchain and stalling WGC capture.
    if !mode_listed(&vd.entry.device_name, w, h, hz).1 {
        let setmode_hz = if hz < 60 { 60 } else { hz };
        if set_mode_via_ccd(&vd.entry.device_name, w, h, setmode_hz, was_solo, false).is_ok() {
            return Ok(t0.elapsed());
        }
        if !mode_listed(&vd.entry.device_name, w, h, setmode_hz).1 {
            let reply = pipe_command(&format!("SETMODE {w} {h} {setmode_hz}"))?;
            if !reply.starts_with("OK") {
                bail!("driver rejected SETMODE {w}x{h}@{setmode_hz}: {reply}");
            }
            let wait_start = Instant::now();
            while wait_start.elapsed() < Duration::from_millis(250) {
                if mode_listed(&vd.entry.device_name, w, h, setmode_hz).1 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        // Always apply via CCD SetDisplayConfig (never ChangeDisplaySettingsExW) so Windows
        // neither reloads the saved registry topology (which re-activates physical monitors
        // during solo streaming) nor rejects dynamic modes outside the initial EDID list.
        set_mode_via_ccd(&vd.entry.device_name, w, h, setmode_hz, was_solo, true)?;
        return Ok(t0.elapsed());
    }

    // Always apply via CCD SetDisplayConfig (never ChangeDisplaySettingsExW) so Windows
    // neither reloads the saved registry topology (which re-activates physical monitors
    // during solo streaming) nor rejects dynamic modes outside the initial EDID list.
    set_mode_via_ccd(&vd.entry.device_name, w, h, hz, was_solo, true)?;
    Ok(t0.elapsed())
}

/// Apply an arbitrary desktop resolution on an active virtual display via CCD `SetDisplayConfig`.
///
/// Windows `Dxgkrnl` keeps dynamic IddCx modes outside the EDID/initial descriptor list in
/// `EDS_RAWMODE` only (pruning them from `EnumDisplaySettingsExW(0)`), which causes
/// `ChangeDisplaySettingsExW` to fail with `DISP_CHANGE_BADMODE (-2)` for sizes such as
/// `2222x2104@60` or `3440x1440@60`.
///
/// When `keep_solo` is true, only the virtual display path is kept in `out_paths` so any
/// physical monitor momentarily woken by `IddCxMonitorUpdateModes2` is immediately detached.
fn set_mode_via_ccd(
    device: &str,
    w: u32,
    h: u32,
    hz: u32,
    keep_solo: bool,
    allow_source_only_fallback: bool,
) -> Result<()> {
    const PRESET_TARGETS: &[(u32, u32)] = &[
        (1920, 1080),
        (2560, 1440),
        (3840, 2160),
        (7680, 4320),
    ];

    let target = PRESET_TARGETS
        .iter()
        .copied()
        .find(|&(tw, th)| tw >= w && th >= h)
        .unwrap_or((7680, 4320));

    let apply_ccd_attempt = |explicit_target: Option<(u32, u32)>| -> Result<()> {
        let active = query_active_topology()?;
        let mut out_paths = Vec::with_capacity(active.paths.len());
        let mut out_modes = Vec::with_capacity(active.paths.len() * 2);
        let mut target_found = false;

        for orig in &active.paths {
            let is_target = source_gdi_name(orig).eq_ignore_ascii_case(device);
            if keep_solo && !is_target {
                continue;
            }
            let mut p = *orig;
            let src_idx = unsafe { orig.sourceInfo.Anonymous.modeInfoIdx } as usize;
            let tgt_idx = unsafe { orig.targetInfo.Anonymous.modeInfoIdx } as usize;
            let mut src_mode = *active
                .modes
                .get(src_idx)
                .context("CCD source mode index out of bounds")?;
            let mut tgt_mode = *active
                .modes
                .get(tgt_idx)
                .context("CCD target mode index out of bounds")?;

            // Clear DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE (0x8) so modeInfoIdx is a plain index.
            p.flags = 0x0000_0001;

            if is_target {
                target_found = true;
                src_mode.Anonymous.sourceMode.width = w;
                src_mode.Anonymous.sourceMode.height = h;
                if keep_solo {
                    src_mode.Anonymous.sourceMode.position.x = 0;
                    src_mode.Anonymous.sourceMode.position.y = 0;
                }
                let new_src_idx = out_modes.len();
                out_modes.push(src_mode);
                p.sourceInfo.Anonymous.modeInfoIdx = new_src_idx as u32;

                if let Some((tw, th)) = explicit_target {
                    // ReachVDD preset target descriptors in vdd_settings.xml are registered at 60 Hz;
                    // match the preset's listed refresh rate so 30 Hz / 120 Hz streams don't fail CCD.
                    let target_hz = if mode_listed(device, tw, th, hz).1 { hz } else { 60 };
                    unsafe {
                        let sig = &mut tgt_mode.Anonymous.targetMode.targetVideoSignalInfo;
                        sig.activeSize.cx = tw;
                        sig.activeSize.cy = th;
                        sig.totalSize.cx = tw;
                        sig.totalSize.cy = th;
                        sig.vSyncFreq.Numerator = target_hz;
                        sig.vSyncFreq.Denominator = 1;
                        sig.hSyncFreq.Numerator = target_hz * th;
                        sig.hSyncFreq.Denominator = 1;
                        sig.pixelRate = target_hz as u64 * tw as u64 * th as u64;
                        sig.Anonymous.AdditionalSignalInfo = DISPLAYCONFIG_VIDEO_SIGNAL_INFO_0_0 {
                            _bitfield: (1u32 << 16) | 255u32,
                        };
                        sig.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE;
                    }
                    let new_tgt_idx = out_modes.len();
                    out_modes.push(tgt_mode);
                    p.targetInfo.Anonymous.modeInfoIdx = new_tgt_idx as u32;
                    p.targetInfo.scaling = DISPLAYCONFIG_SCALING_IDENTITY;
                    p.targetInfo.rotation = DISPLAYCONFIG_ROTATION_IDENTITY;
                    p.targetInfo.refreshRate.Numerator = target_hz;
                    p.targetInfo.refreshRate.Denominator = 1;
                    p.targetInfo.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE;
                } else {
                    p.targetInfo.Anonymous.modeInfoIdx = 0xFFFF_FFFF;
                    p.targetInfo.scaling = DISPLAYCONFIG_SCALING_IDENTITY;
                    p.targetInfo.rotation = DISPLAYCONFIG_ROTATION_IDENTITY;
                    p.targetInfo.refreshRate.Numerator = hz;
                    p.targetInfo.refreshRate.Denominator = 1;
                    p.targetInfo.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE;
                }
            } else {
                let new_src_idx = out_modes.len();
                out_modes.push(src_mode);
                let new_tgt_idx = out_modes.len();
                out_modes.push(tgt_mode);
                p.sourceInfo.Anonymous.modeInfoIdx = new_src_idx as u32;
                p.targetInfo.Anonymous.modeInfoIdx = new_tgt_idx as u32;
            }
            out_paths.push(p);
        }

        if !target_found {
            bail!("virtual display path '{device}' not found in active CCD topology");
        }

        let r = unsafe {
            // Deliberately omit SDC_SAVE_TO_DATABASE so temporary stream resolutions are never persisted.
            SetDisplayConfig(
                Some(&out_paths),
                Some(&out_modes),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        if r != 0 {
            bail!("SetDisplayConfig({w}x{h}@{hz}, target={explicit_target:?}) failed with Win32 error {r}");
        }

        // Brief settle followed by fast polling so live Hyprland tile swaps complete immediately
        // while still catching async IddCx rejections.
        std::thread::sleep(Duration::from_millis(35));
        let poll_start = Instant::now();
        let mut last_seen = None;
        loop {
            if find_virtual_display().is_none() {
                bail!("Reach Virtual Display dropped offline after SetDisplayConfig({w}x{h}@{hz}, target={explicit_target:?})");
            }
            if let Some(m) = current_mode(device) {
                last_seen = Some(m);
                if m.0 == w && m.1 == h {
                    tracing::info!(
                        "VDD mode {w}x{h}@{hz} applied via CCD SetDisplayConfig (target={explicit_target:?}, active={}x{}@{})",
                        m.0,
                        m.1,
                        m.2
                    );
                    return Ok(());
                }
            }
            if poll_start.elapsed() >= Duration::from_millis(150) {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        match last_seen {
            Some((aw, ah, ahz, _, _)) => {
                bail!("CCD SetDisplayConfig({w}x{h}@{hz}, target={explicit_target:?}) applied {aw}x{ah}@{ahz} instead of {w}x{h}");
            }
            None => {
                bail!("CCD SetDisplayConfig({w}x{h}@{hz}, target={explicit_target:?}) left {device} with no current mode");
            }
        }
    };

    // Attempt 1: pair requested source mode with the smallest ReachVDD preset descriptor target >= (w, h).
    // Trying this first avoids the ~270ms wasted bounce when source-only mode snaps to a stale SETMODE size.
    let err1 = match apply_ccd_attempt(Some(target)) {
        Ok(()) => return Ok(()),
        Err(e) => {
            if allow_source_only_fallback {
                tracing::warn!("CCD preset target {target:?} switch failed ({e:#}); trying source-only mode");
            }
            e
        }
    };

    if !allow_source_only_fallback {
        return Err(err1);
    }

    // Attempt 2: source mode only, let Windows pick a valid descriptor target mode.
    apply_ccd_attempt(None)
        .with_context(|| format!("CCD source-only fallback failed after preset target error: {err1:#}"))
}

// ---------------------------------------------------------------------------------------------
// Solo virtual display topology + RAII RestoreGuard
// ---------------------------------------------------------------------------------------------

pub struct Topology {
    paths: Vec<DISPLAYCONFIG_PATH_INFO>,
    modes: Vec<DISPLAYCONFIG_MODE_INFO>,
}

fn query_active_topology() -> Result<Topology> {
    unsafe {
        let (mut np, mut nm) = (0u32, 0u32);
        let r = GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm);
        if r != ERROR_SUCCESS {
            bail!("GetDisplayConfigBufferSizes: {r:?}");
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        let r = QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut np,
            paths.as_mut_ptr(),
            &mut nm,
            modes.as_mut_ptr(),
            None,
        );
        if r != ERROR_SUCCESS {
            bail!("QueryDisplayConfig: {r:?}");
        }
        paths.truncate(np as usize);
        modes.truncate(nm as usize);
        Ok(Topology { paths, modes })
    }
}

fn query_all_paths() -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
    unsafe {
        let (mut np, mut nm) = (0u32, 0u32);
        let r = GetDisplayConfigBufferSizes(QDC_ALL_PATHS, &mut np, &mut nm);
        if r != ERROR_SUCCESS {
            bail!("GetDisplayConfigBufferSizes(QDC_ALL_PATHS): {r:?}");
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        let r = QueryDisplayConfig(
            QDC_ALL_PATHS,
            &mut np,
            paths.as_mut_ptr(),
            &mut nm,
            modes.as_mut_ptr(),
            None,
        );
        if r != ERROR_SUCCESS {
            bail!("QueryDisplayConfig(QDC_ALL_PATHS): {r:?}");
        }
        paths.truncate(np as usize);
        modes.truncate(nm as usize);
        Ok((paths, modes))
    }
}

fn apply_topology(t: &Topology) -> Result<()> {
    let r = unsafe {
        // Deliberately omit SDC_SAVE_TO_DATABASE so a crash/power loss never persists blanked screens.
        SetDisplayConfig(
            Some(&t.paths),
            Some(&t.modes),
            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
        )
    };
    if r != 0 {
        bail!("SetDisplayConfig failed: Win32 error {r}");
    }
    Ok(())
}

fn restore_topology_resilient(saved: &Topology) -> Result<()> {
    if let Err(err1) = apply_topology(saved) {
        tracing::warn!(
            "primary topology restore failed ({err1:#}); trying paths-only restore"
        );
        let clean_paths: Vec<DISPLAYCONFIG_PATH_INFO> = saved
            .paths
            .iter()
            .copied()
            .map(|mut p| {
                p.flags = 0x0000_0001; // DISPLAYCONFIG_PATH_ACTIVE
                p.sourceInfo.Anonymous.modeInfoIdx = 0xFFFF_FFFF;
                p.targetInfo.Anonymous.modeInfoIdx = 0xFFFF_FFFF;
                p
            })
            .collect();
        let r2 = unsafe {
            SetDisplayConfig(
                Some(&clean_paths),
                None,
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        if r2 != 0 {
            tracing::warn!(
                "paths-only topology restore failed (Win32 error {r2}); falling back to Extend"
            );
            let r3 = unsafe { SetDisplayConfig(None, None, SDC_APPLY | SDC_TOPOLOGY_EXTEND) };
            if r3 != 0 {
                bail!("all display restore attempts failed: {err1:#}; paths={r2}; extend={r3}");
            }
        }
    }
    Ok(())
}

fn build_sub_topology(paths: &[DISPLAYCONFIG_PATH_INFO], modes: &[DISPLAYCONFIG_MODE_INFO]) -> Option<Topology> {
    let mut out_paths = Vec::with_capacity(paths.len());
    let mut out_modes = Vec::new();
    let mut src_mode_indices = Vec::with_capacity(paths.len());

    for &orig in paths {
        let mut p = orig;
        let src_idx = unsafe { orig.sourceInfo.Anonymous.modeInfoIdx } as usize;
        let tgt_idx = unsafe { orig.targetInfo.Anonymous.modeInfoIdx } as usize;
        let src_mode = *modes.get(src_idx)?;
        let tgt_mode = *modes.get(tgt_idx)?;
        let new_src_idx = out_modes.len();
        out_modes.push(src_mode);
        let new_tgt_idx = out_modes.len();
        out_modes.push(tgt_mode);
        src_mode_indices.push(new_src_idx);

        // Clear DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE (0x8) so modeInfoIdx is parsed as plain index.
        p.flags = 0x0000_0001;
        p.sourceInfo.Anonymous.modeInfoIdx = new_src_idx as u32;
        p.targetInfo.Anonymous.modeInfoIdx = new_tgt_idx as u32;
        out_paths.push(p);
    }

    let mut positions: Vec<(i32, i32)> = src_mode_indices
        .iter()
        .map(|&idx| unsafe {
            let pos = out_modes[idx].Anonymous.sourceMode.position;
            (pos.x, pos.y)
        })
        .collect();
    normalize_origin(&mut positions);
    for (&idx, (x, y)) in src_mode_indices.iter().zip(positions) {
        out_modes[idx].Anonymous.sourceMode.position.x = x;
        out_modes[idx].Anonymous.sourceMode.position.y = y;
    }

    Some(Topology { paths: out_paths, modes: out_modes })
}

/// Disable (detach) the Reach Virtual Display while the host is idle waiting for a connection.
/// Never disables the virtual display if it is the only active monitor (headless safety guard).
pub fn disable_virtual_display() -> Result<bool> {
    if !is_vdd_device_present() {
        return Ok(false);
    }
    let active = query_active_topology()?;
    let virt_names = virtual_gdi_device_names();
    let is_virt = |p: &DISPLAYCONFIG_PATH_INFO| {
        let gdi = source_gdi_name(p);
        virt_names.iter().any(|n| n.eq_ignore_ascii_case(&gdi))
    };

    let (virt_paths, phys_paths): (Vec<_>, Vec<_>) =
        active.paths.iter().copied().partition(is_virt);
    if virt_paths.is_empty() {
        tracing::info!("Reach Virtual Display ready (already disabled while idle)");
        return Ok(false);
    }
    if phys_paths.is_empty() {
        tracing::info!(
            "Reach Virtual Display is the only active monitor (headless); keeping it active"
        );
        return Ok(false);
    }

    let applied = if let Some(phys_only) = build_sub_topology(&phys_paths, &active.modes) {
        apply_topology(&phys_only)
    } else {
        Err(anyhow::anyhow!("could not remap physical mode indices"))
    };
    if let Err(err1) = applied {
        tracing::warn!(
            "disable_virtual_display (supplied modes) failed ({err1:#}); trying paths-only"
        );
        let clean_paths: Vec<DISPLAYCONFIG_PATH_INFO> = phys_paths
            .iter()
            .copied()
            .map(|mut p| {
                p.flags = 0x0000_0001;
                p.sourceInfo.Anonymous.modeInfoIdx = 0xFFFF_FFFF;
                p.targetInfo.Anonymous.modeInfoIdx = 0xFFFF_FFFF;
                p
            })
            .collect();
        let r2 = unsafe {
            SetDisplayConfig(
                Some(&clean_paths),
                None,
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        if r2 != 0 {
            bail!("disable_virtual_display failed: {err1:#}; fallback returned Win32 error {r2}");
        }
    }

    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(1500) {
        if find_virtual_display().is_none() {
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    tracing::info!("disabled Reach Virtual Display while waiting for remote connection");
    Ok(true)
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

pub const WINDOWS_DPI_SCALES: [u32; 12] =
    [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];
const DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE: i32 = -3;
const DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE: i32 = -4;

#[repr(C)]
struct DisplayConfigSourceDpiScaleGet {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    min_scale_rel: i32,
    cur_scale_rel: i32,
    max_scale_rel: i32,
}

#[repr(C)]
struct DisplayConfigSourceDpiScaleSet {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    scale_rel: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayDpiInfo {
    pub min_scale_rel: i32,
    pub cur_scale_rel: i32,
    pub max_scale_rel: i32,
    pub recommended_pct: u32,
    pub current_pct: u32,
    pub max_pct: u32,
}

pub fn decode_dpi_info(min_scale_rel: i32, cur_scale_rel: i32, max_scale_rel: i32) -> DisplayDpiInfo {
    let last_idx = (WINDOWS_DPI_SCALES.len() - 1) as i32;
    let rec_idx = (-min_scale_rel).clamp(0, last_idx) as usize;
    let max_idx = (rec_idx as i32 + max_scale_rel).clamp(0, last_idx) as usize;
    let cur_idx = (rec_idx as i32 + cur_scale_rel).clamp(0, max_idx as i32) as usize;
    DisplayDpiInfo {
        min_scale_rel,
        cur_scale_rel,
        max_scale_rel,
        recommended_pct: WINDOWS_DPI_SCALES[rec_idx],
        current_pct: WINDOWS_DPI_SCALES[cur_idx],
        max_pct: WINDOWS_DPI_SCALES[max_idx],
    }
}

pub fn compute_target_scale_rel(info: DisplayDpiInfo, desired_scale_permille: u16) -> (i32, u32) {
    let desired_pct = ((desired_scale_permille as u32 + 5) / 10).clamp(100, 250) as i32;
    let last_idx = (WINDOWS_DPI_SCALES.len() - 1) as i32;
    let rec_idx = (-info.min_scale_rel).clamp(0, last_idx) as usize;
    let max_idx = (rec_idx as i32 + info.max_scale_rel).clamp(0, last_idx) as usize;

    let mut best_idx = 0usize;
    let mut best_diff = i32::MAX;
    for (i, &pct) in WINDOWS_DPI_SCALES.iter().enumerate().take(max_idx + 1) {
        let diff = (pct as i32 - desired_pct).abs();
        if diff < best_diff {
            best_diff = diff;
            best_idx = i;
        }
    }
    let rel = (best_idx as i32 - rec_idx as i32).clamp(info.min_scale_rel, info.max_scale_rel);
    (rel, WINDOWS_DPI_SCALES[best_idx])
}

fn find_active_source_for_device(
    device_name: &str,
) -> Result<(windows::Win32::Foundation::LUID, u32)> {
    let active = query_active_topology()?;
    let path = active
        .paths
        .iter()
        .find(|p| source_gdi_name(p).eq_ignore_ascii_case(device_name))
        .with_context(|| format!("active display path not found for {device_name}"))?;
    Ok((path.sourceInfo.adapterId, path.sourceInfo.id))
}

/// Read-only query of a monitor's current / recommended / max Windows DPI scale percentages.
pub fn query_display_dpi_scale(device_name: &str) -> Result<DisplayDpiInfo> {
    let (adapter_id, source_id) = find_active_source_for_device(device_name)?;
    let mut pkt = DisplayConfigSourceDpiScaleGet {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE),
            size: std::mem::size_of::<DisplayConfigSourceDpiScaleGet>() as u32,
            adapterId: adapter_id,
            id: source_id,
        },
        min_scale_rel: 0,
        cur_scale_rel: 0,
        max_scale_rel: 0,
    };
    let rc = unsafe { DisplayConfigGetDeviceInfo(&mut pkt.header) };
    if rc != 0 {
        bail!("DisplayConfigGetDeviceInfo(GET_DPI_SCALE) failed for {device_name}: error {rc}");
    }
    Ok(decode_dpi_info(
        pkt.min_scale_rel,
        pkt.cur_scale_rel,
        pkt.max_scale_rel,
    ))
}

fn set_display_dpi_scale_rel(device_name: &str, scale_rel: i32) -> Result<()> {
    let (adapter_id, source_id) = find_active_source_for_device(device_name)?;
    let pkt = DisplayConfigSourceDpiScaleSet {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE),
            size: std::mem::size_of::<DisplayConfigSourceDpiScaleSet>() as u32,
            adapterId: adapter_id,
            id: source_id,
        },
        scale_rel,
    };
    let rc = unsafe { DisplayConfigSetDeviceInfo(&pkt.header) };
    if rc != 0 {
        bail!("DisplayConfigSetDeviceInfo(SET_DPI_SCALE) failed for {device_name}: error {rc}");
    }
    Ok(())
}

/// Apply DPI scaling to the Reach Virtual Display only (never mutates physical monitors).
pub fn set_display_dpi_scale(device_name: &str, scale_permille: u16) -> Result<u32> {
    if !is_device_virtual(device_name) {
        bail!("refusing to change DPI scale on non-virtual monitor {device_name}");
    }
    let info = query_display_dpi_scale(device_name)?;
    let (target_rel, applied_pct) = compute_target_scale_rel(info, scale_permille);
    if target_rel != info.cur_scale_rel {
        set_display_dpi_scale_rel(device_name, target_rel)?;
        tracing::info!(
            "VDD DPI scale on {device_name} -> {applied_pct}% (rel {} -> {target_rel}, rec {}%)",
            info.cur_scale_rel,
            info.recommended_pct
        );
    }
    Ok(applied_pct)
}

/// RAII guard that applies client-matched DPI scaling on the Reach Virtual Display and restores
/// its original DPI scale step on session disconnect (while the virtual display is still active).
pub struct VirtualDisplayDpiGuard {
    device_name: String,
    original_scale_rel: Option<i32>,
    last_applied_pct: u32,
}

impl VirtualDisplayDpiGuard {
    pub fn enter(device_name: &str, desired_scale_permille: u16) -> Result<Self> {
        if !is_device_virtual(device_name) {
            bail!("refusing to guard DPI scale on non-virtual monitor {device_name}");
        }
        let info = query_display_dpi_scale(device_name)?;
        let (target_rel, applied_pct) = compute_target_scale_rel(info, desired_scale_permille);
        if target_rel != info.cur_scale_rel {
            set_display_dpi_scale_rel(device_name, target_rel)?;
            tracing::info!(
                "VDD DPI scale on {device_name} -> {applied_pct}% (rel {} -> {target_rel}, rec {}%)",
                info.cur_scale_rel,
                info.recommended_pct
            );
        } else {
            tracing::info!(
                "VDD DPI scale on {device_name} already at {applied_pct}% (rec {}%)",
                info.recommended_pct
            );
        }
        Ok(Self {
            device_name: device_name.to_string(),
            original_scale_rel: Some(info.cur_scale_rel),
            last_applied_pct: applied_pct,
        })
    }

    #[allow(dead_code)]
    pub fn apply(&mut self, desired_scale_permille: u16) -> Result<u32> {
        let pct = set_display_dpi_scale(&self.device_name, desired_scale_permille)?;
        self.last_applied_pct = pct;
        Ok(pct)
    }

    #[allow(dead_code)]
    pub fn last_applied_pct(&self) -> u32 {
        self.last_applied_pct
    }
}

impl Drop for VirtualDisplayDpiGuard {
    fn drop(&mut self) {
        if let Some(orig_rel) = self.original_scale_rel.take() {
            if let Ok(info) = query_display_dpi_scale(&self.device_name) {
                let clamped = orig_rel.clamp(info.min_scale_rel, info.max_scale_rel);
                if info.cur_scale_rel != clamped {
                    match set_display_dpi_scale_rel(&self.device_name, clamped) {
                        Ok(()) => tracing::info!(
                            "restored VDD DPI scale on {} to rel {clamped}",
                            self.device_name
                        ),
                        Err(e) => tracing::warn!(
                            "failed to restore VDD DPI scale on {}: {e:#}",
                            self.device_name
                        ),
                    }
                }
            }
        }
    }
}

pub struct SoloGuard {
    saved: Option<Topology>,
    restore_internal_on_drop: bool,
}

/// Pre-register cached virtual display tile dimensions (and the preferred initial size last so
/// it stays preferred) via `SETMODE` while physical displays are still attached, preventing
/// solo-mode `3440x1440` flashes on subsequent Hyprland tile swaps.
pub fn preseed_modes(cached: &[(u32, u32)], preferred: Option<(u32, u32)>, hz: u32) {
    let vdd_hz = hz.clamp(60, 240);
    let pref = preferred.map(|(w, h)| ((w & !1).clamp(640, 7680), (h & !1).clamp(480, 4320)));
    let active_dev = find_virtual_display().map(|vd| vd.entry.device_name);

    let mut seeded = 0u32;
    for &(w, h) in cached.iter().rev() {
        let ew = w & !1;
        let eh = h & !1;
        if !(640..=7680).contains(&ew) || !(480..=4320).contains(&eh) {
            continue;
        }
        if pref == Some((ew, eh)) {
            continue;
        }
        if active_dev
            .as_deref()
            .is_some_and(|dev| mode_listed(dev, ew, eh, vdd_hz).1)
        {
            continue;
        }
        if let Ok(reply) = pipe_command(&format!("SETMODE {ew} {eh} {vdd_hz}")) {
            if reply.starts_with("OK") {
                seeded += 1;
            }
        }
    }
    if let Some((pw, ph)) = pref {
        if let Ok(reply) = pipe_command(&format!("SETMODE {pw} {ph} {vdd_hz}")) {
            if reply.starts_with("OK") {
                seeded += 1;
            }
        }
    }
    if seeded > 0 {
        tracing::info!("pre-seeded {seeded} ReachVDD mode(s) @ {vdd_hz}Hz before entering solo mode");
    }
}

impl SoloGuard {
    pub fn enter_virtual_only() -> Result<Self> {
        Self::enter_virtual_only_with_modes(&[], None, 60)
    }

    pub fn enter_virtual_only_with_modes(
        cached_modes: &[(u32, u32)],
        preferred: Option<(u32, u32)>,
        hz: u32,
    ) -> Result<Self> {
        if !is_vdd_device_present() {
            bail!("Reach Virtual Display driver is not installed.");
        }
        let saved = query_active_topology()?;
        let virt_names = virtual_gdi_device_names();
        let is_virt = |p: &DISPLAYCONFIG_PATH_INFO| {
            let gdi = source_gdi_name(p);
            virt_names.iter().any(|n| n.eq_ignore_ascii_case(&gdi))
        };

        if !saved.paths.is_empty() && saved.paths.iter().all(is_virt) {
            let has_available_physical = query_all_paths()
                .map(|(all_paths, _)| {
                    all_paths
                        .iter()
                        .any(|p| !is_virt(p) && p.targetInfo.targetAvailable.as_bool())
                })
                .unwrap_or(false);
            if has_available_physical {
                tracing::info!(
                    "Reach Virtual Display is already sole active while a physical display is available; will restore internal display on disconnect"
                );
            } else {
                tracing::info!("Reach Virtual Display is already the sole active display");
            }
            return Ok(Self {
                saved: None,
                restore_internal_on_drop: has_available_physical,
            });
        }

        let switch_active_to_solo = |active: &Topology, virt_gdi: &str| -> Result<()> {
            let v_path = active
                .paths
                .iter()
                .find(|p| source_gdi_name(p).eq_ignore_ascii_case(virt_gdi))
                .copied()
                .context("virtual display path not found in active topology")?;

            let try_supplied = build_sub_topology(&[v_path], &active.modes)
                .ok_or_else(|| anyhow::anyhow!("virtual mode indices out of bounds"))
                .and_then(|solo| apply_topology(&solo));

            if let Err(err1) = try_supplied {
                tracing::warn!(
                    "solo SetDisplayConfig(supplied modes) failed ({err1:#}); trying paths-only"
                );
                let mut clean = v_path;
                clean.flags = 0x0000_0001;
                clean.sourceInfo.Anonymous.modeInfoIdx = 0xFFFF_FFFF;
                clean.targetInfo.Anonymous.modeInfoIdx = 0xFFFF_FFFF;
                let r2 = unsafe {
                    SetDisplayConfig(
                        Some(&[clean]),
                        None,
                        SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
                    )
                };
                if r2 != 0 {
                    tracing::warn!(
                        "solo paths-only failed (Win32 error {r2}); trying topology-supplied fallback"
                    );
                    let r3 = unsafe {
                        SetDisplayConfig(
                            Some(&[clean]),
                            None,
                            SDC_APPLY | SDC_TOPOLOGY_SUPPLIED | SDC_ALLOW_PATH_ORDER_CHANGES,
                        )
                    };
                    if r3 != 0 {
                        bail!("SetDisplayConfig solo failed: {err1:#}; paths={r2}; topo={r3}");
                    }
                }
            }
            Ok(())
        };

        if let Some(vd) = find_virtual_display() {
            if !cached_modes.is_empty() || preferred.is_some() {
                preseed_modes(cached_modes, preferred, hz);
            }
            switch_active_to_solo(&saved, &vd.entry.device_name)?;
        } else {
            // Always use the reliable 2-step Extend -> preseed -> settle -> Solo transition so
            // IddCx registers cached tile sizes while physical displays are still attached.
            let vd = match ensure_virtual_display_active() {
                Ok(m) => m,
                Err(e) => {
                    let _ = restore_topology_resilient(&saved);
                    return Err(e);
                }
            };
            if !cached_modes.is_empty() || preferred.is_some() {
                preseed_modes(cached_modes, preferred, hz);
            }
            std::thread::sleep(Duration::from_millis(80));
            let after_extend = match query_active_topology() {
                Ok(t) => t,
                Err(e) => {
                    let _ = restore_topology_resilient(&saved);
                    return Err(e);
                }
            };
            if let Err(e) = switch_active_to_solo(&after_extend, &vd.entry.device_name) {
                let _ = restore_topology_resilient(&saved);
                return Err(e);
            }
        }

        let start = Instant::now();
        let mut active_now = false;
        while start.elapsed() < Duration::from_millis(2000) {
            if find_virtual_display().is_some() {
                active_now = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        if !active_now {
            let _ = restore_topology_resilient(&saved);
            bail!("Reach Virtual Display did not become active after switching topology.");
        }

        tracing::info!("switched display topology to solo Reach Virtual Display");
        Ok(Self {
            saved: Some(saved),
            restore_internal_on_drop: false,
        })
    }

    #[allow(dead_code)]
    pub fn enter_virtual_extended() -> Result<Self> {
        Self::enter_virtual_extended_with_modes(&[], None, 60)
    }

    pub fn enter_virtual_extended_with_modes(
        cached_modes: &[(u32, u32)],
        preferred: Option<(u32, u32)>,
        hz: u32,
    ) -> Result<Self> {
        if find_virtual_display().is_some() {
            if !cached_modes.is_empty() || preferred.is_some() {
                preseed_modes(cached_modes, preferred, hz);
            }
            return Ok(Self {
                saved: None,
                restore_internal_on_drop: false,
            });
        }
        let saved = query_active_topology()?;
        ensure_virtual_display_active()?;
        if !cached_modes.is_empty() || preferred.is_some() {
            preseed_modes(cached_modes, preferred, hz);
        }
        Ok(Self {
            saved: Some(saved),
            restore_internal_on_drop: false,
        })
    }

    fn restore_internal_fallback() -> Result<()> {
        let r = unsafe { SetDisplayConfig(None, None, SDC_APPLY | SDC_TOPOLOGY_INTERNAL) };
        if r == 0 {
            return Ok(());
        }
        tracing::warn!(
            "SDC_TOPOLOGY_INTERNAL restore returned Win32 error {r}; falling back to Extend"
        );
        let r2 = unsafe { SetDisplayConfig(None, None, SDC_APPLY | SDC_TOPOLOGY_EXTEND) };
        if r2 != 0 {
            bail!("failed to restore physical display: internal={r}; extend={r2}");
        }
        Ok(())
    }

    pub fn restore(&mut self) -> Result<()> {
        if let Some(saved) = self.saved.take() {
            self.restore_internal_on_drop = false;
            restore_topology_resilient(&saved)?;
            tracing::info!("restored original display topology");
        } else if self.restore_internal_on_drop {
            self.restore_internal_on_drop = false;
            Self::restore_internal_fallback()?;
            tracing::info!("restored physical display via internal topology fallback");
        }
        Ok(())
    }
}

impl Drop for SoloGuard {
    fn drop(&mut self) {
        if let Some(saved) = self.saved.take() {
            self.restore_internal_on_drop = false;
            if let Err(e) = restore_topology_resilient(&saved) {
                tracing::error!("failed to restore display topology in Drop: {e:#}");
            } else {
                tracing::info!("restored original display topology (Drop)");
            }
        } else if self.restore_internal_on_drop {
            self.restore_internal_on_drop = false;
            if let Err(e) = Self::restore_internal_fallback() {
                tracing::error!("failed to restore physical display in Drop: {e:#}");
            } else {
                tracing::info!("restored physical display via internal topology fallback (Drop)");
            }
        }
    }
}

/// Pure helper checking whether the directory holding `install.ps1` (or its `out/` / `prebuilt/`
/// subdirectories) contains the signed ReachVDD driver payload (`ReachVDD.inf` + `ReachVDD.dll`).
pub fn script_has_driver_payload(script_path: &std::path::Path) -> bool {
    let Some(dir) = script_path.parent() else {
        return false;
    };
    [dir.to_path_buf(), dir.join("out"), dir.join("prebuilt")]
        .iter()
        .any(|d| d.join("ReachVDD.inf").is_file() && d.join("ReachVDD.dll").is_file())
}

/// Find `driver/install.ps1` (packaged dist/MSI layout) or `drivers/reach-vdd/install.ps1` (repo layout),
/// preferring the first script whose signed ReachVDD driver payload is present.
pub fn find_install_script() -> Option<PathBuf> {
    let mut fallback: Option<PathBuf> = None;
    let mut consider = |p: PathBuf| -> Option<PathBuf> {
        if !p.is_file() {
            return None;
        }
        if script_has_driver_payload(&p) {
            return Some(p);
        }
        if fallback.is_none() {
            fallback = Some(p);
        }
        None
    };

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if let Some(hit) = consider(dir.join("driver").join("install.ps1")) {
                return Some(hit);
            }
            for ancestor in dir.ancestors().take(5) {
                if let Some(hit) = consider(ancestor.join("drivers").join("reach-vdd").join("install.ps1")) {
                    return Some(hit);
                }
            }
        }
    }
    if let Some(hit) = consider(PathBuf::from(r"drivers\reach-vdd\install.ps1")) {
        return Some(hit);
    }
    fallback
}

/// Launch the driver installer in an elevated PowerShell window (triggers Windows UAC prompt).
pub fn launch_driver_install_uac() -> Result<PathBuf> {
    let script = find_install_script().context(
        "could not find driver\\install.ps1 next to Reach.exe or in drivers\\reach-vdd\\install.ps1",
    )?;
    let verb = wide("runas");
    let file = wide("powershell.exe");
    let params = wide(&format!(
        "-ExecutionPolicy Bypass -NoExit -File \"{}\"",
        script.display()
    ));
    let dir = script.parent().map(|p| wide(&p.display().to_string()));
    let dir_ptr = dir.as_ref().map(|v| PCWSTR(v.as_ptr())).unwrap_or(PCWSTR::null());

    let res = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR(params.as_ptr()),
            dir_ptr,
            SW_SHOWNORMAL,
        )
    };
    if (res.0 as usize) <= 32 {
        bail!("ShellExecuteW(runas) failed with code {}", res.0 as isize);
    }
    tracing::info!("launched elevated driver installer: {}", script.display());
    Ok(script)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_origin_preserves_existing_zero_and_shifts_detached_layout() {
        let mut empty: Vec<(i32, i32)> = Vec::new();
        normalize_origin(&mut empty);
        assert!(empty.is_empty());

        let mut already = vec![(-1920, 0), (0, 0), (3440, 0)];
        normalize_origin(&mut already);
        assert_eq!(already, vec![(-1920, 0), (0, 0), (3440, 0)]);

        let mut shifted = vec![(3440, 0), (5360, 120)];
        normalize_origin(&mut shifted);
        assert_eq!(shifted, vec![(0, 0), (1920, 120)]);
    }

    #[test]
    fn dpi_scale_decoding_and_relative_target_math() {
        // Recommended = 100% (min=0, cur=0, max=4 -> max=200%)
        let rec100 = decode_dpi_info(0, 0, 4);
        assert_eq!((rec100.recommended_pct, rec100.current_pct, rec100.max_pct), (100, 100, 200));
        assert_eq!(compute_target_scale_rel(rec100, 1000), (0, 100));
        assert_eq!(compute_target_scale_rel(rec100, 1250), (1, 125));
        assert_eq!(compute_target_scale_rel(rec100, 1500), (2, 150));
        assert_eq!(compute_target_scale_rel(rec100, 2000), (4, 200));
        // Clamp above max supported (200%)
        assert_eq!(compute_target_scale_rel(rec100, 2500), (4, 200));
        assert_eq!(compute_target_scale_rel(rec100, 3000), (4, 200));

        // Recommended = 150% (min=-2, cur=0, max=3 -> max=225%)
        let rec150 = decode_dpi_info(-2, 0, 3);
        assert_eq!((rec150.recommended_pct, rec150.current_pct, rec150.max_pct), (150, 150, 225));
        assert_eq!(compute_target_scale_rel(rec150, 1000), (-2, 100));
        assert_eq!(compute_target_scale_rel(rec150, 1250), (-1, 125));
        assert_eq!(compute_target_scale_rel(rec150, 1500), (0, 150));
        assert_eq!(compute_target_scale_rel(rec150, 1750), (1, 175));
        assert_eq!(compute_target_scale_rel(rec150, 2000), (2, 200));
        assert_eq!(compute_target_scale_rel(rec150, 2500), (3, 225));

        // Recommended = 175% (min=-3, cur=-1 -> 150%, max=3 -> max=250% clamped by target)
        let rec175 = decode_dpi_info(-3, -1, 3);
        assert_eq!((rec175.recommended_pct, rec175.current_pct, rec175.max_pct), (175, 150, 250));
        assert_eq!(compute_target_scale_rel(rec175, 1000), (-3, 100));
        assert_eq!(compute_target_scale_rel(rec175, 2500), (3, 250));
    }

    #[test]
    fn detects_legacy_vdd_setmode_guard_marker() {
        assert!(dll_bytes_have_legacy_setmode_guard(
            b"prefix\0ERROR SETMODE_ACCESS_DENIED\0suffix"
        ));
        assert!(!dll_bytes_have_legacy_setmode_guard(
            b"prefix\0ERROR SETMODE_INVALID\0OK SETMODE\0suffix"
        ));
        assert!(!dll_bytes_have_legacy_setmode_guard(b""));
    }

    #[test]
    fn find_driver_payload_checks_flat_out_and_prebuilt_dirs() {
        let root = std::env::temp_dir().join(format!("reach-vdd-payload-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let script = root.join("install.ps1");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&script, "# test").unwrap();
        assert!(!script_has_driver_payload(&script));

        // prebuilt/ layout
        std::fs::create_dir_all(root.join("prebuilt")).unwrap();
        std::fs::write(root.join("prebuilt").join("ReachVDD.inf"), "inf").unwrap();
        assert!(!script_has_driver_payload(&script));
        std::fs::write(root.join("prebuilt").join("ReachVDD.dll"), "dll").unwrap();
        assert!(script_has_driver_payload(&script));

        // out/ layout
        let _ = std::fs::remove_dir_all(root.join("prebuilt"));
        std::fs::create_dir_all(root.join("out")).unwrap();
        std::fs::write(root.join("out").join("ReachVDD.inf"), "inf").unwrap();
        std::fs::write(root.join("out").join("ReachVDD.dll"), "dll").unwrap();
        assert!(script_has_driver_payload(&script));

        // flat layout (MSI / dist zip)
        let _ = std::fs::remove_dir_all(root.join("out"));
        std::fs::write(root.join("ReachVDD.inf"), "inf").unwrap();
        std::fs::write(root.join("ReachVDD.dll"), "dll").unwrap();
        assert!(script_has_driver_payload(&script));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[ignore = "mutates live Windows display topology via ReachVDD"]
    fn live_set_mode_switches_pruned_and_normal_resolutions() {
        let saved = query_active_topology().expect("query active topology");
        struct Restore(Topology);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = restore_topology_resilient(&self.0);
            }
        }
        let _restore = Restore(saved);

        let vd = ensure_virtual_display_active().expect("activate Reach Virtual Display");
        for &(w, h, hz) in &[
            (2222, 2104, 60),
            (3440, 1440, 60),
            (1588, 696, 60),
            (1920, 1080, 60),
        ] {
            let dt = set_mode(w, h, hz).unwrap_or_else(|e| panic!("set_mode({w}x{h}@{hz}): {e:#}"));
            let actual = current_mode(&vd.entry.device_name).expect("current mode after set_mode");
            assert_eq!(
                (actual.0, actual.1, actual.2),
                (w, h, hz),
                "unexpected active mode after set_mode({w}x{h}@{hz})"
            );
            println!("OK {w}x{h}@{hz} in {:.0}ms -> active={}x{}@{}", dt.as_secs_f64() * 1e3, actual.0, actual.1, actual.2);
        }
    }
}
