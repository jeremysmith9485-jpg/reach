//! Platform-independent Hyprland IPC JSON parsing, dynamic monitor rules, and resize planning.
//!
//! Kept free of OS-specific sockets so all parsers, placement math, scale formatting,
//! and debounced fullscreen-aware resize logic run in unit tests on Windows as well as Linux.

#![allow(dead_code)]

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use reach_proto::control::DisplayRequest;

#[derive(Debug, Clone, PartialEq)]
pub struct HyprMonitor {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: f64,
    pub x: i32,
    pub y: i32,
    pub scale: f64,
    pub disabled: bool,
    pub active_workspace_id: i64,
}

impl HyprMonitor {
    pub fn is_headless(&self) -> bool {
        self.name.starts_with("HEADLESS-")
            || self.name.starts_with("Reach-")
            || self.description.to_ascii_lowercase().contains("headless")
    }

    pub fn logical_width(&self) -> i32 {
        (self.width as f64 / self.scale.max(0.25)).round() as i32
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HyprActiveWindow {
    pub monitor_id: i64,
    pub fullscreen_mode: i64,
    pub class: String,
    pub title: String,
}

impl HyprActiveWindow {
    pub fn is_fullscreen(&self) -> bool {
        self.fullscreen_mode > 0
    }
}

/// Parse Hyprland `j/monitors` or `j/monitors all` JSON output.
pub fn parse_monitors_json(raw: &str) -> Result<Vec<HyprMonitor>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let val: serde_json::Value =
        serde_json::from_str(trimmed).context("parse Hyprland monitors JSON")?;
    let arr = val
        .as_array()
        .context("Hyprland monitors JSON was not an array")?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let name = item
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            continue;
        }
        let id = item.get("id").and_then(|v| v.as_i64()).unwrap_or(-1);
        let description = item
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let width = item.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        let height = item.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        let refresh_hz = item
            .get("refreshRate")
            .and_then(|v| v.as_f64())
            .unwrap_or(60.0);
        let x = item.get("x").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
        let y = item.get("y").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
        let scale = item.get("scale").and_then(|v| v.as_f64()).unwrap_or(1.0);
        let disabled = item
            .get("disabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let active_workspace_id = item
            .get("activeWorkspace")
            .and_then(|w| w.get("id"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        out.push(HyprMonitor {
            id,
            name,
            description,
            width,
            height,
            refresh_hz,
            x,
            y,
            scale,
            disabled,
            active_workspace_id,
        });
    }
    Ok(out)
}

/// Parse Hyprland `j/activewindow` JSON output (`{}` when no window is focused).
pub fn parse_active_window_json(raw: &str) -> Result<Option<HyprActiveWindow>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "{}" || trimmed == "null" {
        return Ok(None);
    }
    let val: serde_json::Value =
        serde_json::from_str(trimmed).context("parse Hyprland activewindow JSON")?;
    let Some(obj) = val.as_object() else {
        return Ok(None);
    };
    if obj.is_empty() {
        return Ok(None);
    }
    let monitor_id = obj.get("monitor").and_then(|v| v.as_i64()).unwrap_or(-1);
    let fullscreen_mode = match obj.get("fullscreen") {
        Some(v) if v.is_boolean() => i64::from(v.as_bool().unwrap_or(false)),
        Some(v) => v.as_i64().unwrap_or(0),
        None => obj
            .get("fullscreenClient")
            .and_then(|v| v.as_i64())
            .unwrap_or(0),
    };
    let class = obj
        .get("class")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let title = obj
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Ok(Some(HyprActiveWindow {
        monitor_id,
        fullscreen_mode,
        class,
        title,
    }))
}

/// Clamp `DisplayRequest` into safe, even-dimension bounds for Wayland/video encoders.
pub fn clamp_display_request(req: DisplayRequest) -> DisplayRequest {
    DisplayRequest {
        width: (req.width & !1).clamp(640, 7680),
        height: (req.height & !1).clamp(480, 4320),
        scale_permille: req.scale_permille.clamp(500, 4000),
        refresh_mhz: req.refresh_mhz.clamp(30_000, 240_000),
    }
}

/// Format client scale permille (e.g. `1250` -> `"1.25"`, `1000` -> `"1"`).
pub fn format_scale(scale_permille: u16) -> String {
    let clamped = scale_permille.clamp(500, 4000);
    let s = format!("{:.3}", clamped as f64 / 1000.0);
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    trimmed.to_string()
}

/// Format refresh rate in millihertz (e.g. `60000` -> `"60"`, `59940` -> `"59.94"`).
pub fn format_refresh(refresh_mhz: u32) -> String {
    let clamped = refresh_mhz.clamp(30_000, 240_000);
    let s = format!("{:.3}", clamped as f64 / 1000.0);
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    trimmed.to_string()
}

/// Compute a non-overlapping position `<max_right>x0` to the right of all active physical monitors.
pub fn compute_virtual_position(existing: &[HyprMonitor], virtual_name: &str) -> String {
    let mut max_right = 0i32;
    let mut found = false;
    for m in existing {
        if m.disabled || m.name == virtual_name {
            continue;
        }
        let right = m.x.saturating_add(m.logical_width());
        if !found || right > max_right {
            max_right = right;
            found = true;
        }
    }
    if found {
        format!("{max_right}x0")
    } else {
        "auto".to_string()
    }
}

/// Build the `hyprctl` wire command for configuring a headless monitor's mode, placement & scale.
pub fn format_monitor_rule(output_name: &str, req: DisplayRequest, position: &str) -> String {
    let c = clamp_display_request(req);
    let hz = format_refresh(c.refresh_mhz);
    let sc = format_scale(c.scale_permille);
    format!("keyword monitor {output_name},{}x{}@{hz},{position},{sc}", c.width, c.height)
}

/// Find the newly created headless output name by diffing monitor lists before/after `create`.
pub fn detect_new_headless_output(
    before: &[HyprMonitor],
    after: &[HyprMonitor],
    preferred_name: &str,
) -> Option<String> {
    if let Some(m) = after.iter().find(|m| m.name == preferred_name) {
        return Some(m.name.clone());
    }
    after
        .iter()
        .find(|m| m.is_headless() && !before.iter().any(|b| b.name == m.name))
        .map(|m| m.name.clone())
}

/// Debounced live resize + fullscreen freeze planner shared by Hyprland virtual host mode.
pub struct HyprResizePlanner {
    pending: Option<DisplayRequest>,
    last_queued_at: Option<Instant>,
    applied: Option<DisplayRequest>,
    debounce: Duration,
}

impl HyprResizePlanner {
    pub fn new(debounce: Duration) -> Self {
        Self {
            pending: None,
            last_queued_at: None,
            applied: None,
            debounce,
        }
    }

    pub fn queue(&mut self, req: DisplayRequest, now: Instant) {
        let clamped = clamp_display_request(req);
        if self.applied == Some(clamped) && self.pending.is_none() {
            return;
        }
        self.pending = Some(clamped);
        self.last_queued_at = Some(now);
    }

    pub fn poll_ready(&mut self, now: Instant, fullscreen_frozen: bool) -> Option<DisplayRequest> {
        if fullscreen_frozen {
            return None;
        }
        let at = self.last_queued_at?;
        if now.duration_since(at) < self.debounce {
            return None;
        }
        let req = self.pending.take()?;
        self.last_queued_at = None;
        if self.applied == Some(req) {
            return None;
        }
        self.applied = Some(req);
        Some(req)
    }

    pub fn force_now(&mut self) -> Option<DisplayRequest> {
        let req = self.pending.take().or(self.applied)?;
        self.last_queued_at = None;
        self.applied = Some(req);
        Some(req)
    }
}

/// Minimum logical-pixel distance from `(x, y)` to any border of a `w x h` window.
pub fn min_window_edge_distance(x: f64, y: f64, w: f64, h: f64) -> f64 {
    x.min(y).min((w - x).max(0.0)).min((h - y).max(0.0)).max(0.0)
}

/// Decide whether the Linux viewer should proactively probe the host OLE drag-out catcher.
/// Sends once after 20px of drag motion, and optionally retries once near a window edge.
pub fn should_send_drag_out_probe(
    drag_dist: f64,
    edge_dist: f64,
    probed_once: bool,
    has_staged_offer: bool,
    ms_since_last_probe: u128,
) -> bool {
    if has_staged_offer {
        return false;
    }
    if !probed_once {
        return drag_dist >= 20.0;
    }
    drag_dist >= 20.0 && edge_dist <= 56.0 && ms_since_last_probe >= 160
}

/// Decide whether a staged drag-out offer should hand off to `wl_data_device.start_drag`
/// while the pointer is still inside the window (required by Hyprland/wlroots).
#[allow(clippy::too_many_arguments)]
pub fn should_begin_drag_out_at_edge(
    x: f64,
    y: f64,
    prev_x: f64,
    prev_y: f64,
    press_x: f64,
    press_y: f64,
    w: f64,
    h: f64,
    drag_dist: f64,
) -> bool {
    if drag_dist < 20.0 || w <= 32.0 || h <= 32.0 {
        return false;
    }
    let vx = x - prev_x;
    let vy = y - prev_y;
    let near_left = (x <= 16.0 && vx < -0.5) || (x <= 5.0 && x < press_x - 8.0);
    let near_right = (w - x <= 16.0 && vx > 0.5) || (w - x <= 5.0 && x > press_x + 8.0);
    let near_top = (y <= 16.0 && vy < -0.5) || (y <= 5.0 && y < press_y - 8.0);
    let near_bottom = (h - y <= 16.0 && vy > 0.5) || (h - y <= 5.0 && y > press_y + 8.0);
    near_left || near_right || near_top || near_bottom
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_monitors_and_handles_both_fullscreen_json_encodings() {
        let monitors_raw = r#"[
            {"id":0,"name":"DP-1","description":"LG Ultrawide","width":3440,"height":1440,"refreshRate":144.0,"x":0,"y":0,"scale":1.0,"disabled":false,"activeWorkspace":{"id":1}},
            {"id":2,"name":"HEADLESS-2","description":"Headless output","width":1920,"height":1080,"refreshRate":60.0,"x":3440,"y":0,"scale":1.25,"disabled":false,"activeWorkspace":{"id":9}}
        ]"#;
        let mons = parse_monitors_json(monitors_raw).unwrap();
        assert_eq!(mons.len(), 2);
        assert!(!mons[0].is_headless());
        assert!(mons[1].is_headless());
        assert_eq!(mons[0].logical_width(), 3440);
        assert_eq!(compute_virtual_position(&mons, "HEADLESS-2"), "3440x0");

        let aw_int = parse_active_window_json(r#"{"monitor":2,"fullscreen":2,"class":"steam_app","title":"Game"}"#)
            .unwrap()
            .unwrap();
        assert_eq!(aw_int.monitor_id, 2);
        assert!(aw_int.is_fullscreen());

        let aw_bool = parse_active_window_json(r#"{"monitor":2,"fullscreen":false,"class":"foot","title":"sh"}"#)
            .unwrap()
            .unwrap();
        assert!(!aw_bool.is_fullscreen());
        assert_eq!(parse_active_window_json("{}").unwrap(), None);
    }

    #[test]
    fn formats_monitor_rules_scales_and_clamps_odd_dimensions() {
        let req = DisplayRequest {
            width: 1719,
            height: 1399,
            scale_permille: 1250,
            refresh_mhz: 60_000,
        };
        assert_eq!(
            format_monitor_rule("Reach-1", req, "3440x0"),
            "keyword monitor Reach-1,1718x1398@60,3440x0,1.25"
        );
        assert_eq!(format_scale(1000), "1");
        assert_eq!(format_scale(1500), "1.5");
        assert_eq!(format_refresh(143_980), "143.98");
    }

    #[test]
    fn detects_newly_created_headless_output() {
        let before = parse_monitors_json(r#"[{"id":0,"name":"DP-1","width":1920,"height":1080}]"#).unwrap();
        let after_named = parse_monitors_json(
            r#"[{"id":0,"name":"DP-1","width":1920,"height":1080},{"id":1,"name":"Reach-1","width":1920,"height":1080}]"#,
        )
        .unwrap();
        assert_eq!(
            detect_new_headless_output(&before, &after_named, "Reach-1").as_deref(),
            Some("Reach-1")
        );

        let after_auto = parse_monitors_json(
            r#"[{"id":0,"name":"DP-1","width":1920,"height":1080},{"id":2,"name":"HEADLESS-3","description":"Headless output","width":1920,"height":1080}]"#,
        )
        .unwrap();
        assert_eq!(
            detect_new_headless_output(&before, &after_auto, "Reach-1").as_deref(),
            Some("HEADLESS-3")
        );
    }

    #[test]
    fn resize_planner_debounces_and_freezes_during_fullscreen() {
        let mut p = HyprResizePlanner::new(Duration::from_millis(250));
        let t0 = Instant::now();
        let r1 = DisplayRequest {
            width: 1280,
            height: 720,
            scale_permille: 1000,
            refresh_mhz: 60_000,
        };
        p.queue(r1, t0);
        assert_eq!(p.poll_ready(t0 + Duration::from_millis(100), false), None);
        // Frozen while fullscreen game runs -> holds pending resize until unfocused or forced
        assert_eq!(p.poll_ready(t0 + Duration::from_millis(300), true), None);
        assert_eq!(p.poll_ready(t0 + Duration::from_millis(300), false), Some(r1));
        assert_eq!(p.poll_ready(t0 + Duration::from_millis(400), false), None);

        let r2 = DisplayRequest {
            width: 1718,
            height: 1398,
            scale_permille: 1500,
            refresh_mhz: 60_000,
        };
        p.queue(r2, t0 + Duration::from_millis(500));
        assert_eq!(p.force_now(), Some(r2));
    }

    #[test]
    fn drag_out_probe_and_edge_handoff_geometry() {
        assert_eq!(min_window_edge_distance(10.0, 50.0, 1280.0, 720.0), 10.0);
        assert_eq!(min_window_edge_distance(1274.0, 300.0, 1280.0, 720.0), 6.0);
        assert_eq!(min_window_edge_distance(500.0, 710.0, 1280.0, 720.0), 10.0);
        assert_eq!(min_window_edge_distance(-5.0, 100.0, 1280.0, 720.0), 0.0);

        // Probe triggers once at 20px, suppresses mid-window spam, retries near edge after 160ms.
        assert!(!should_send_drag_out_probe(10.0, 200.0, false, false, 999));
        assert!(should_send_drag_out_probe(20.0, 200.0, false, false, 0));
        assert!(!should_send_drag_out_probe(80.0, 200.0, true, false, 500));
        assert!(!should_send_drag_out_probe(80.0, 40.0, true, false, 100));
        assert!(should_send_drag_out_probe(80.0, 40.0, true, false, 160));
        assert!(!should_send_drag_out_probe(80.0, 10.0, true, true, 500));

        // Center of window never triggers edge hand-off.
        assert!(!should_begin_drag_out_at_edge(
            640.0, 360.0, 630.0, 360.0, 400.0, 360.0, 1280.0, 720.0, 240.0
        ));
        // Dragging inward from an icon near the left border does NOT trigger hand-off.
        assert!(!should_begin_drag_out_at_edge(
            12.0, 300.0, 9.0, 300.0, 8.0, 300.0, 1280.0, 720.0, 25.0
        ));
        // Dragging outward to right/left/top/bottom border triggers hand-off cleanly.
        assert!(should_begin_drag_out_at_edge(
            1270.0, 300.0, 1265.0, 300.0, 600.0, 300.0, 1280.0, 720.0, 670.0
        ));
        assert!(should_begin_drag_out_at_edge(
            10.0, 300.0, 14.0, 300.0, 400.0, 300.0, 1280.0, 720.0, 390.0
        ));
        assert!(should_begin_drag_out_at_edge(
            400.0, 8.0, 400.0, 12.0, 400.0, 300.0, 1280.0, 720.0, 292.0
        ));
        assert!(should_begin_drag_out_at_edge(
            400.0, 715.0, 400.0, 712.0, 400.0, 300.0, 1280.0, 720.0, 415.0
        ));
    }
}
