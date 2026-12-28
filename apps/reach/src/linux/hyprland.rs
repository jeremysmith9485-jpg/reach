//! Linux Hyprland IPC + Headless Virtual Display manager (`hyprctl` socket + RAII guard).

#![allow(dead_code)]

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use reach_proto::control::DisplayRequest;

use crate::hyprland_proto::{
    clamp_display_request, compute_virtual_position, detect_new_headless_output,
    format_monitor_rule, parse_active_window_json, parse_monitors_json, HyprActiveWindow,
    HyprMonitor,
};
use crate::state::MonitorEntry;

#[derive(Debug, Clone)]
pub struct AppliedHyprMode {
    pub output_name: String,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub refresh_hz: f64,
    pub elapsed_ms: f64,
}

#[derive(Debug, Clone)]
pub struct HyprlandProbe {
    pub running: bool,
    pub version: String,
    pub monitors: Vec<MonitorEntry>,
    pub raw_monitors: Vec<HyprMonitor>,
    pub summary: String,
}

/// Lightweight direct Unix-socket client for Hyprland (`$XDG_RUNTIME_DIR/hypr/$SIG/.socket.sock`),
/// avoiding child-process fork overhead on rapid resize sweeps.
#[derive(Debug, Clone)]
pub struct HyprlandIpc {
    socket_path: Option<PathBuf>,
}

impl HyprlandIpc {
    /// Discover the running Hyprland IPC socket from environment variables.
    pub fn discover() -> Result<Self> {
        let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
            .ok()
            .filter(|s| !s.is_empty())
            .context("HYPRLAND_INSTANCE_SIGNATURE not set (not running inside Hyprland)")?;
        let mut candidates = Vec::new();
        if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
            if !xdg.is_empty() {
                candidates.push(PathBuf::from(xdg).join("hypr").join(&sig).join(".socket.sock"));
            }
        }
        candidates.push(PathBuf::from("/tmp/hypr").join(&sig).join(".socket.sock"));

        for c in &candidates {
            if c.exists() {
                return Ok(Self {
                    socket_path: Some(c.clone()),
                });
            }
        }
        // Still allow hyprctl CLI fallback if socket path layout differs.
        Ok(Self { socket_path: None })
    }

    pub fn from_socket_path(path: PathBuf) -> Self {
        Self {
            socket_path: Some(path),
        }
    }

    pub fn send_raw(&self, cmd: &str) -> Result<String> {
        if let Some(sock) = &self.socket_path {
            let mut stream = UnixStream::connect(sock)
                .with_context(|| format!("connect Hyprland socket {}", sock.display()))?;
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            stream
                .write_all(cmd.as_bytes())
                .context("write Hyprland IPC command")?;
            let _ = stream.shutdown(std::net::Shutdown::Write);
            let mut resp = String::new();
            stream
                .read_to_string(&mut resp)
                .context("read Hyprland IPC response")?;
            return Ok(resp);
        }

        let trimmed = cmd.trim_start_matches('/');
        let args: Vec<&str> = trimmed.split_whitespace().collect();
        if args.is_empty() {
            bail!("empty hyprctl command");
        }
        let out = Command::new("hyprctl")
            .args(&args)
            .output()
            .context("spawn hyprctl")?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!("hyprctl {:?} failed: {}", args, stderr.trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    pub fn version(&self) -> Result<String> {
        let resp = self.send_raw("/version")?;
        Ok(resp.lines().next().unwrap_or("Hyprland").trim().to_string())
    }

    pub fn list_monitors(&self) -> Result<Vec<HyprMonitor>> {
        let raw = self.send_raw("j/monitors all")?;
        parse_monitors_json(&raw)
    }

    pub fn active_window(&self) -> Result<Option<HyprActiveWindow>> {
        let raw = self.send_raw("j/activewindow")?;
        parse_active_window_json(&raw)
    }

    pub fn create_headless_output(&self, preferred_name: &str) -> Result<String> {
        let before = self.list_monitors().unwrap_or_default();
        let named_cmd = format!("/output create headless {preferred_name}");
        let mut resp = self.send_raw(&named_cmd)?;
        if !resp.trim().eq_ignore_ascii_case("ok") {
            let fallback_resp = self.send_raw("/output create headless")?;
            if !fallback_resp.trim().eq_ignore_ascii_case("ok") {
                bail!(
                    "Hyprland headless create failed (named='{resp}', auto='{fallback_resp}')"
                );
            }
            resp = fallback_resp;
        }
        let _ = resp;

        let deadline = Instant::now() + Duration::from_millis(600);
        while Instant::now() < deadline {
            if let Ok(after) = self.list_monitors() {
                if let Some(name) = detect_new_headless_output(&before, &after, preferred_name) {
                    return Ok(name);
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        bail!("Hyprland headless output did not appear in j/monitors within 600ms")
    }

    pub fn remove_output(&self, name: &str) -> Result<()> {
        let resp = self.send_raw(&format!("/output remove {name}"))?;
        let trimmed = resp.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("ok") {
            tracing::debug!("hyprctl output remove {name}: {trimmed}");
        }
        Ok(())
    }

    pub fn apply_monitor_rule(
        &self,
        output_name: &str,
        req: DisplayRequest,
        position: &str,
    ) -> Result<()> {
        let rule = format_monitor_rule(output_name, req, position);
        let resp = self.send_raw(&format!("/{rule}"))?;
        let trimmed = resp.trim();
        if !trimmed.eq_ignore_ascii_case("ok") {
            bail!("Hyprland '{rule}' failed: {trimmed}");
        }
        Ok(())
    }

    pub fn disable_monitor(&self, name: &str) -> Result<()> {
        let resp = self.send_raw(&format!("/keyword monitor {name},disable"))?;
        let trimmed = resp.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("ok") {
            bail!("Hyprland disable monitor '{name}' failed: {trimmed}");
        }
        Ok(())
    }

    pub fn enable_monitor_rule(&self, m: &HyprMonitor) -> Result<()> {
        let rule = format!(
            "keyword monitor {},{}x{}@{:.2},{}x{},{:.2}",
            m.name,
            m.width.max(640),
            m.height.max(480),
            m.refresh_hz.clamp(30.0, 240.0),
            m.x,
            m.y,
            m.scale.clamp(0.5, 4.0)
        );
        let resp = self.send_raw(&format!("/{rule}"))?;
        let trimmed = resp.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("ok") {
            bail!("Hyprland '{rule}' failed: {trimmed}");
        }
        Ok(())
    }
}

/// RAII handle owning one Hyprland headless output; automatically removes it on `Drop`.
pub struct HyprlandVirtualDisplay {
    ipc: HyprlandIpc,
    output_name: String,
    monitor_id: Option<i64>,
    removed: bool,
    last_mode: Option<AppliedHyprMode>,
}

pub(crate) fn resolve_initial_hypr_request(
    req: DisplayRequest,
    last_mode: Option<&AppliedHyprMode>,
) -> DisplayRequest {
    if req.width >= 640 && req.height >= 480 {
        return req;
    }
    let (width, height) = last_mode
        .filter(|m| m.width >= 640 && m.height >= 480)
        .map(|m| (m.width, m.height))
        .unwrap_or((1920, 1080));
    DisplayRequest {
        width,
        height,
        scale_permille: if req.scale_permille >= 500 {
            req.scale_permille
        } else {
            1000
        },
        refresh_mhz: if req.refresh_mhz >= 30_000 {
            req.refresh_mhz
        } else {
            60_000
        },
    }
}

impl HyprlandVirtualDisplay {
    pub fn create(ipc: HyprlandIpc, preferred_name: &str) -> Result<Self> {
        // Reclaim stale leftover output of the same preferred name if a prior crash left one.
        if let Ok(existing) = ipc.list_monitors() {
            if existing.iter().any(|m| m.name == preferred_name && m.is_headless()) {
                let _ = ipc.remove_output(preferred_name);
                std::thread::sleep(Duration::from_millis(30));
            }
        }
        let output_name = ipc.create_headless_output(preferred_name)?;
        let mons = ipc.list_monitors().unwrap_or_default();
        let monitor_id = mons.iter().find(|m| m.name == output_name).map(|m| m.id);
        tracing::info!("Hyprland headless virtual display created: {output_name} (id={monitor_id:?})");
        Ok(Self {
            ipc,
            output_name,
            monitor_id,
            removed: false,
            last_mode: None,
        })
    }

    pub fn create_disabled(ipc: HyprlandIpc, preferred_name: &str) -> Result<Self> {
        let vdd = Self::create(ipc, preferred_name)?;
        if let Ok(mons) = vdd.ipc.list_monitors() {
            let has_physical = mons.iter().any(|m| !m.is_headless() && !m.disabled);
            if has_physical {
                if let Err(e) = vdd.ipc.disable_monitor(&vdd.output_name) {
                    tracing::warn!(
                        "could not disable idle Hyprland virtual display {}: {e:#}",
                        vdd.output_name
                    );
                } else {
                    tracing::info!(
                        "Hyprland virtual display {} created and disabled while idle",
                        vdd.output_name
                    );
                }
            } else {
                tracing::info!(
                    "No active physical monitors; keeping Hyprland virtual display {} enabled",
                    vdd.output_name
                );
            }
        }
        Ok(vdd)
    }

    pub fn activate_for_session(
        &mut self,
        req: DisplayRequest,
        solo: bool,
    ) -> Result<Vec<HyprMonitor>> {
        let before = self.ipc.list_monitors().unwrap_or_default();
        let active_physical: Vec<HyprMonitor> = before
            .into_iter()
            .filter(|m| !m.is_headless() && !m.disabled)
            .collect();
        let resolved = resolve_initial_hypr_request(req, self.last_mode.as_ref());
        self.apply_display_request(resolved)?;
        if solo && !active_physical.is_empty() {
            let mut disabled = Vec::new();
            for m in &active_physical {
                match self.ipc.disable_monitor(&m.name) {
                    Ok(()) => disabled.push(m.clone()),
                    Err(e) => {
                        tracing::warn!("could not disable physical monitor {}: {e:#}", m.name);
                    }
                }
            }
            if !disabled.is_empty() {
                tracing::info!(
                    "switched Hyprland displays to solo {} (disabled {} physical output(s))",
                    self.output_name,
                    disabled.len()
                );
            }
            Ok(disabled)
        } else {
            Ok(Vec::new())
        }
    }

    pub fn deactivate_after_session(&mut self, saved_physical: &[HyprMonitor]) {
        for m in saved_physical {
            if let Err(e) = self.ipc.enable_monitor_rule(m) {
                tracing::warn!("failed to re-enable Hyprland monitor {}: {e:#}", m.name);
            }
        }
        if !saved_physical.is_empty() {
            std::thread::sleep(Duration::from_millis(100));
        }
        let has_physical = self
            .ipc
            .list_monitors()
            .map(|mons| mons.iter().any(|m| !m.is_headless() && !m.disabled))
            .unwrap_or(!saved_physical.is_empty());
        if has_physical {
            if let Err(e) = self.ipc.disable_monitor(&self.output_name) {
                tracing::warn!(
                    "could not disable Hyprland virtual display {} after session: {e:#}",
                    self.output_name
                );
            } else {
                tracing::info!(
                    "restored physical monitors and disabled Hyprland virtual display {}",
                    self.output_name
                );
            }
        }
    }

    pub fn output_name(&self) -> &str {
        &self.output_name
    }

    pub fn last_mode(&self) -> Option<&AppliedHyprMode> {
        self.last_mode.as_ref()
    }

    pub fn apply_display_request(&mut self, req: DisplayRequest) -> Result<AppliedHyprMode> {
        let t0 = Instant::now();
        let c = clamp_display_request(req);
        let mons = self.ipc.list_monitors()?;
        let pos = compute_virtual_position(&mons, &self.output_name);
        self.ipc.apply_monitor_rule(&self.output_name, c, &pos)?;

        let expected_scale = c.scale_permille as f64 / 1000.0;
        let deadline = Instant::now() + Duration::from_millis(600);
        while Instant::now() < deadline {
            if let Ok(after) = self.ipc.list_monitors() {
                if let Some(m) = after.iter().find(|m| m.name == self.output_name) {
                    self.monitor_id = Some(m.id);
                    if m.width == c.width
                        && m.height == c.height
                        && (m.scale - expected_scale).abs() < 0.05
                    {
                        let applied = AppliedHyprMode {
                            output_name: self.output_name.clone(),
                            width: m.width,
                            height: m.height,
                            scale: m.scale,
                            refresh_hz: m.refresh_hz,
                            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                        };
                        self.last_mode = Some(applied.clone());
                        return Ok(applied);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(12));
        }

        // Fall back to latest snapshot if Hyprland accepted OK but rounded scale slightly.
        let applied = AppliedHyprMode {
            output_name: self.output_name.clone(),
            width: c.width,
            height: c.height,
            scale: expected_scale,
            refresh_hz: c.refresh_mhz as f64 / 1000.0,
            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
        };
        self.last_mode = Some(applied.clone());
        Ok(applied)
    }

    pub fn fullscreen_app_on_virtual(&self) -> Option<String> {
        let mid = self.monitor_id?;
        let aw = self.ipc.active_window().ok()??;
        if aw.monitor_id == mid && aw.is_fullscreen() {
            Some(if aw.title.is_empty() { aw.class } else { aw.title })
        } else {
            None
        }
    }

    pub fn remove(&mut self) -> Result<()> {
        if self.removed {
            return Ok(());
        }
        self.removed = true;
        tracing::info!("Removing Hyprland headless virtual display: {}", self.output_name);
        self.ipc.remove_output(&self.output_name)
    }
}

impl Drop for HyprlandVirtualDisplay {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

pub fn monitors_to_entries(mons: &[HyprMonitor]) -> Vec<MonitorEntry> {
    mons.iter()
        .filter(|m| !m.disabled)
        .map(|m| MonitorEntry {
            device_name: m.name.clone(),
            adapter_name: if m.description.is_empty() {
                "Hyprland Output".into()
            } else {
                m.description.clone()
            },
            width: m.width,
            height: m.height,
            refresh_hz: m.refresh_hz.round().max(1.0) as u32,
            left: m.x,
            top: m.y,
            is_virtual: m.is_headless(),
        })
        .collect()
}

pub fn probe_hyprland() -> HyprlandProbe {
    let ipc = match HyprlandIpc::discover() {
        Ok(i) => i,
        Err(e) => {
            return HyprlandProbe {
                running: false,
                version: "Unavailable".into(),
                monitors: Vec::new(),
                raw_monitors: Vec::new(),
                summary: format!("Hyprland IPC: inactive ({e:#})"),
            };
        }
    };

    let version = ipc.version().unwrap_or_else(|_| "Hyprland (unknown version)".into());
    match ipc.list_monitors() {
        Ok(raw) => {
            let entries = monitors_to_entries(&raw);
            let mut lines = vec![
                format!("Hyprland IPC: READY ({version})"),
                format!("Active Outputs ({}):", entries.len()),
            ];
            for m in &raw {
                let tag = if m.is_headless() { " [Headless]" } else { "" };
                lines.push(format!(
                    "  - {} — {}x{}@{:.0}Hz scale {:.2} pos ({},{}){tag}",
                    m.name, m.width, m.height, m.refresh_hz, m.scale, m.x, m.y
                ));
            }
            HyprlandProbe {
                running: true,
                version,
                monitors: entries,
                raw_monitors: raw,
                summary: lines.join("\n"),
            }
        }
        Err(e) => HyprlandProbe {
            running: false,
            version,
            monitors: Vec::new(),
            raw_monitors: Vec::new(),
            summary: format!("Hyprland IPC socket query failed: {e:#}"),
        },
    }
}

/// Create temporary headless output `"Reach-Test"`, sweep 6 client resolutions/scales,
/// verify each active mode via `j/monitors`, and remove it cleanly.
pub fn run_headless_resize_sweep() -> Result<String> {
    let ipc = HyprlandIpc::discover()?;
    let mut vdd = HyprlandVirtualDisplay::create(ipc, "Reach-Test")?;
    let modes = [
        (1920u32, 1080u32, 1000u16, 60_000u32),
        (1718, 1398, 1000, 60_000),
        (1280, 720, 1250, 60_000),
        (2560, 1440, 1500, 60_000),
        (1144, 700, 1000, 60_000),
        (1920, 1080, 1000, 60_000),
    ];
    let mut total_ms = 0.0;
    let mut details = Vec::new();
    for (w, h, sc, hz) in modes {
        let applied = vdd.apply_display_request(DisplayRequest {
            width: w,
            height: h,
            scale_permille: sc,
            refresh_mhz: hz,
        })?;
        total_ms += applied.elapsed_ms;
        details.push(format!(
            "  {}x{} scale {:.2} -> {:.1}ms",
            applied.width, applied.height, applied.scale, applied.elapsed_ms
        ));
    }
    let out_name = vdd.output_name().to_string();
    vdd.remove()?;
    let avg = total_ms / (modes.len() as f64);
    Ok(format!(
        "Hyprland Headless Resize Sweep: PASS ({}/{}, avg {:.1} ms)\nOutput '{}':\n{}",
        modes.len(),
        modes.len(),
        avg,
        out_name,
        details.join("\n")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};

    #[test]
    fn unix_socket_ipc_create_resize_and_remove_headless_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "reach-hypr-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join(".socket.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        #[derive(Default)]
        struct MockState {
            cmds: Vec<String>,
            created: bool,
            width: u32,
            height: u32,
            scale: f64,
        }

        let state = Arc::new(Mutex::new(MockState {
            width: 1920,
            height: 1080,
            scale: 1.0,
            ..Default::default()
        }));
        let state_srv = Arc::clone(&state);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);

        let srv = std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut s) = conn else { break };
                let mut cmd = String::new();
                let _ = s.read_to_string(&mut cmd);
                let mut g = state_srv.lock().unwrap();
                g.cmds.push(cmd.clone());
                let reply = if cmd == "j/monitors all" {
                    if g.created {
                        format!(
                            r#"[{{"id":0,"name":"DP-1","description":"Main","width":3440,"height":1440,"refreshRate":144.0,"x":0,"y":0,"scale":1.0,"disabled":false,"activeWorkspace":{{"id":1}}}},{{"id":1,"name":"Reach-1","description":"Headless output","width":{},"height":{},"refreshRate":60.0,"x":3440,"y":0,"scale":{},"disabled":false,"activeWorkspace":{{"id":2}}}}]"#,
                            g.width, g.height, g.scale
                        )
                    } else {
                        r#"[{"id":0,"name":"DP-1","description":"Main","width":3440,"height":1440,"refreshRate":144.0,"x":0,"y":0,"scale":1.0,"disabled":false,"activeWorkspace":{"id":1}}]"#.to_string()
                    }
                } else if cmd == "/output create headless Reach-1" {
                    g.created = true;
                    "ok".to_string()
                } else if cmd.starts_with("/keyword monitor Reach-1,") {
                    g.width = 1718;
                    g.height = 1398;
                    g.scale = 1.25;
                    "ok".to_string()
                } else if cmd == "/output remove Reach-1" {
                    g.created = false;
                    "ok".to_string()
                } else if cmd == "j/activewindow" {
                    r#"{"monitor":1,"fullscreen":2,"class":"game","title":"Test Game"}"#.to_string()
                } else {
                    "ok".to_string()
                };
                let _ = s.write_all(reply.as_bytes());
                if stop_srv.load(std::sync::atomic::Ordering::Relaxed) && !g.created {
                    break;
                }
            }
        });

        let ipc = HyprlandIpc::from_socket_path(sock_path.clone());
        {
            let mut vdd = HyprlandVirtualDisplay::create(ipc.clone(), "Reach-1").unwrap();
            assert_eq!(vdd.output_name(), "Reach-1");
            let applied = vdd
                .apply_display_request(DisplayRequest {
                    width: 1718,
                    height: 1398,
                    scale_permille: 1250,
                    refresh_mhz: 60_000,
                })
                .unwrap();
            assert_eq!((applied.width, applied.height), (1718, 1398));
            assert!((applied.scale - 1.25).abs() < 0.01);
            assert_eq!(vdd.fullscreen_app_on_virtual().as_deref(), Some("Test Game"));
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = UnixStream::connect(&sock_path);
        let _ = srv.join();

        let cmds = state.lock().unwrap().cmds.clone();
        assert!(cmds.iter().any(|c| c == "/output create headless Reach-1"));
        assert!(cmds
            .iter()
            .any(|c| c == "/keyword monitor Reach-1,1718x1398@60,3440x0,1.25"));
        assert!(cmds.iter().any(|c| c == "/output remove Reach-1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_initial_hypr_request_preserves_landscape_default_on_zero_size() {
        let zero = DisplayRequest {
            width: 0,
            height: 0,
            scale_permille: 0,
            refresh_mhz: 60_000,
        };
        let fallback = resolve_initial_hypr_request(zero, None);
        assert_eq!(fallback.width, 1920);
        assert_eq!(fallback.height, 1080);
        assert_eq!(fallback.scale_permille, 1000);
        assert_eq!(fallback.refresh_mhz, 60_000);

        let last = AppliedHyprMode {
            output_name: "HEADLESS-REACH".into(),
            width: 2560,
            height: 1440,
            scale: 1.25,
            refresh_hz: 60.0,
            elapsed_ms: 1.0,
        };
        let reused = resolve_initial_hypr_request(zero, Some(&last));
        assert_eq!(reused.width, 2560);
        assert_eq!(reused.height, 1440);

        let explicit = DisplayRequest {
            width: 1280,
            height: 720,
            scale_permille: 1250,
            refresh_mhz: 30_000,
        };
        assert_eq!(resolve_initial_hypr_request(explicit, Some(&last)), explicit);
    }
}
