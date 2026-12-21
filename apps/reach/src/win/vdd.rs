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
        let rect = info.monitorInfo.rcMonitor;
        let (w, h, hz, left, top) = current_mode(&gdi_name).unwrap_or((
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
    let t0 = Instant::now();
    let reply = pipe_command(&format!("SETMODE {w} {h} {hz}"))?;
    if !reply.starts_with("OK") {
        bail!("driver rejected SETMODE {w}x{h}@{hz}: {reply}");
    }
    let wait_start = Instant::now();
    let mut listed = (false, false);
    while wait_start.elapsed() < Duration::from_millis(1200) {
        listed = mode_listed(&vd.entry.device_name, w, h, hz);
        if listed.0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    tracing::info!(
        "VDD mode {w}x{h}@{hz} visibility after {:.0}ms: normal={}, raw={}",
        wait_start.elapsed().as_secs_f64() * 1e3,
        listed.0,
        listed.1
    );
    let name = wide(&vd.entry.device_name);
    let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
    dm.dmPelsWidth = w;
    dm.dmPelsHeight = h;
    dm.dmDisplayFrequency = hz;
    dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
    let r = unsafe { ChangeDisplaySettingsExW(PCWSTR(name.as_ptr()), Some(&dm), None, CDS_UPDATEREGISTRY, None) };
    if r.0 != 0 {
        bail!("ChangeDisplaySettingsEx({w}x{h}@{hz}) returned {}", r.0);
    }
    Ok(t0.elapsed())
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

pub struct SoloGuard {
    saved: Option<Topology>,
}

impl SoloGuard {
    pub fn enter_virtual_only() -> Result<Self> {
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
            tracing::info!("Reach Virtual Display is already the sole active display");
            return Ok(Self { saved: None });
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
            switch_active_to_solo(&saved, &vd.entry.device_name)?;
        } else {
            // Primary path: virtual display starts disabled while idle -> try direct 1-step switch.
            let mut switched_direct = false;
            if let Ok((all_paths, _all_modes)) = query_all_paths() {
                let candidate = all_paths
                    .iter()
                    .filter(|p| is_virt(p))
                    .max_by_key(|p| p.targetInfo.targetAvailable.as_bool() as u8)
                    .copied();
                if let Some(mut v_path) = candidate {
                    v_path.flags = 0x0000_0001;
                    v_path.sourceInfo.Anonymous.modeInfoIdx = 0xFFFF_FFFF;
                    v_path.targetInfo.Anonymous.modeInfoIdx = 0xFFFF_FFFF;
                    let r = unsafe {
                        SetDisplayConfig(
                            Some(&[v_path]),
                            None,
                            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
                        )
                    };
                    if r == 0 {
                        switched_direct = true;
                    } else {
                        tracing::warn!(
                            "direct 1-step switch to virtual display failed (Win32 error {r}); trying Extend -> Solo"
                        );
                    }
                }
            }

            if !switched_direct {
                let vd = match ensure_virtual_display_active() {
                    Ok(m) => m,
                    Err(e) => {
                        let _ = restore_topology_resilient(&saved);
                        return Err(e);
                    }
                };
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
        Ok(Self { saved: Some(saved) })
    }

    pub fn enter_virtual_extended() -> Result<Self> {
        if find_virtual_display().is_some() {
            return Ok(Self { saved: None });
        }
        let saved = query_active_topology()?;
        ensure_virtual_display_active()?;
        Ok(Self { saved: Some(saved) })
    }

    pub fn restore(&mut self) -> Result<()> {
        if let Some(saved) = self.saved.take() {
            restore_topology_resilient(&saved)?;
            tracing::info!("restored original display topology");
        }
        Ok(())
    }
}

impl Drop for SoloGuard {
    fn drop(&mut self) {
        if let Some(saved) = self.saved.take() {
            if let Err(e) = restore_topology_resilient(&saved) {
                tracing::error!("failed to restore display topology in Drop: {e:#}");
            } else {
                tracing::info!("restored original display topology (Drop)");
            }
        }
    }
}

/// Find `driver/install.ps1` (packaged dist layout) or `drivers/reach-vdd/install.ps1` (repo layout).
pub fn find_install_script() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let packaged = dir.join("driver").join("install.ps1");
            if packaged.is_file() {
                return Some(packaged);
            }
            for ancestor in dir.ancestors().take(5) {
                let dev = ancestor.join("drivers").join("reach-vdd").join("install.ps1");
                if dev.is_file() {
                    return Some(dev);
                }
            }
        }
    }
    let cwd = PathBuf::from(r"drivers\reach-vdd\install.ps1");
    cwd.is_file().then_some(cwd)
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
}
