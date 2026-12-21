//! Linux host cursor state/shape forwarding, mouse mode tracking, and optional
//! GNOME/KDE `org.freedesktop.portal.Desktop` ScreenCast/RemoteDesktop readiness probe.

#![allow(dead_code)]

use std::process::Command;

use reach_proto::control::{HostMsg, MouseMode, MouseModePolicy};

/// Tracks forwarded pointer shape + mouse mode (`Absolute` vs `Relative`) on the Linux host.
pub struct LinuxCursorTracker {
    cursor_id: u64,
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    rgba: Vec<u8>,
    sent_shape: bool,
    last_visible: Option<bool>,
    last_mode: Option<MouseMode>,
}

impl Default for LinuxCursorTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxCursorTracker {
    pub fn new() -> Self {
        let (width, height, hotspot_x, hotspot_y, rgba) = build_default_arrow_cursor();
        let cursor_id = fnv1a_64(&rgba);
        Self {
            cursor_id,
            width,
            height,
            hotspot_x,
            hotspot_y,
            rgba,
            sent_shape: false,
            last_visible: None,
            last_mode: None,
        }
    }

    pub fn reset_shape_cache(&mut self) {
        self.sent_shape = false;
        self.last_visible = None;
    }

    /// Evaluate cursor shape & effective `MouseMode`, pushing any `HostMsg` updates into `out`.
    pub fn poll(
        &mut self,
        policy: MouseModePolicy,
        _fullscreen_active: bool,
        out: &mut Vec<HostMsg>,
    ) {
        if !self.sent_shape {
            out.push(HostMsg::CursorShape {
                id: self.cursor_id,
                width: self.width,
                height: self.height,
                hotspot_x: self.hotspot_x,
                hotspot_y: self.hotspot_y,
                rgba: self.rgba.clone(),
            });
            self.sent_shape = true;
        }

        let desired_mode = match policy {
            MouseModePolicy::ForceRelative => MouseMode::Relative,
            MouseModePolicy::ForceAbsolute | MouseModePolicy::Auto => MouseMode::Absolute,
        };
        if self.last_mode != Some(desired_mode) {
            out.push(HostMsg::MouseMode(desired_mode));
            self.last_mode = Some(desired_mode);
        }

        let want_visible = desired_mode == MouseMode::Absolute;
        if self.last_visible != Some(want_visible) {
            out.push(HostMsg::CursorSet {
                id: if want_visible {
                    Some(self.cursor_id)
                } else {
                    None
                },
            });
            self.last_visible = Some(want_visible);
        }
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Generate a crisp 24x24 white arrow cursor with a 1px black outline, premultiplied/straight RGBA.
fn build_default_arrow_cursor() -> (u16, u16, u16, u16, Vec<u8>) {
    const W: usize = 24;
    const H: usize = 24;
    const ROWS: [&str; 20] = [
        "B...............",
        "BB..............",
        "BWB.............",
        "BWWB............",
        "BWWWB...........",
        "BWWWWB..........",
        "BWWWWWB.........",
        "BWWWWWWB........",
        "BWWWWWWWB.......",
        "BWWWWWWWWB......",
        "BWWWWWWWWWB.....",
        "BWWWWWWWWWWB....",
        "BWWWWWWBBBBBB...",
        "BWWWBWWB........",
        "BWWB.BWWB.......",
        "BWB..BWWB.......",
        "BB....BWWB......",
        "B.....BWWB......",
        ".......BB.......",
        "................",
    ];
    let mut rgba = vec![0u8; W * H * 4];
    for (y, row) in ROWS.iter().enumerate() {
        for (x, ch) in row.chars().enumerate() {
            if x >= W || y >= H {
                continue;
            }
            let off = (y * W + x) * 4;
            match ch {
                'B' => rgba[off..off + 4].copy_from_slice(&[0, 0, 0, 255]),
                'W' => rgba[off..off + 4].copy_from_slice(&[255, 255, 255, 255]),
                _ => {}
            }
        }
    }
    (W as u16, H as u16, 0, 0, rgba)
}

// ---------------------------------------------------------------------------
// Optional GNOME / KDE XDG Desktop Portal readiness probe
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct XdgPortalProbe {
    pub desktop_env: String,
    pub dbus_present: bool,
    pub screencast_portal: bool,
    pub remote_desktop_portal: bool,
    pub summary: String,
}

/// Safely probe `org.freedesktop.portal.Desktop` (`ScreenCast` & `RemoteDesktop`) for
/// optional GNOME / KDE host sessions without blocking when headless.
pub fn probe_xdg_portal() -> XdgPortalProbe {
    let desktop_env = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "unknown".into());
    let dbus_present = std::env::var_os("DBUS_SESSION_BUS_ADDRESS")
        .map(|s| !s.is_empty())
        .unwrap_or(false);

    if !dbus_present {
        return XdgPortalProbe {
            desktop_env: desktop_env.clone(),
            dbus_present: false,
            screencast_portal: false,
            remote_desktop_portal: false,
            summary: format!(
                "Linux XDG Portal (GNOME/KDE): D-Bus session unset (headless | desktop={desktop_env})"
            ),
        };
    }

    let check_iface = |iface: &str| -> bool {
        Command::new("busctl")
            .args([
                "--user",
                "--timeout=1",
                "introspect",
                "org.freedesktop.portal.Desktop",
                "/org/freedesktop/portal/desktop",
                iface,
            ])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    };

    let screencast_portal = check_iface("org.freedesktop.portal.ScreenCast");
    let remote_desktop_portal = check_iface("org.freedesktop.portal.RemoteDesktop");

    let summary = format!(
        "Linux XDG Portal (GNOME/KDE): desktop={desktop_env} | ScreenCast={screencast_portal} | RemoteDesktop={remote_desktop_portal}"
    );
    XdgPortalProbe {
        desktop_env,
        dbus_present,
        screencast_portal,
        remote_desktop_portal,
        summary,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_tracker_emits_shape_and_switches_mouse_modes() {
        let mut tracker = LinuxCursorTracker::new();
        let mut msgs = Vec::new();
        tracker.poll(MouseModePolicy::Auto, false, &mut msgs);
        assert!(matches!(msgs.first(), Some(HostMsg::CursorShape { width: 24, height: 24, .. })));
        assert!(msgs.contains(&HostMsg::MouseMode(MouseMode::Absolute)));
        assert!(msgs.iter().any(|m| matches!(m, HostMsg::CursorSet { id: Some(_) })));

        msgs.clear();
        tracker.poll(MouseModePolicy::ForceRelative, true, &mut msgs);
        assert_eq!(
            msgs,
            vec![
                HostMsg::MouseMode(MouseMode::Relative),
                HostMsg::CursorSet { id: None },
            ]
        );

        msgs.clear();
        tracker.reset_shape_cache();
        tracker.poll(MouseModePolicy::ForceAbsolute, false, &mut msgs);
        assert!(matches!(msgs.first(), Some(HostMsg::CursorShape { width: 24, height: 24, .. })));
        assert!(msgs.contains(&HostMsg::MouseMode(MouseMode::Absolute)));
        assert!(msgs.iter().any(|m| matches!(m, HostMsg::CursorSet { id: Some(_) })));
    }

    #[test]
    fn probe_xdg_portal_never_panics_headless() {
        let p = probe_xdg_portal();
        assert!(!p.summary.is_empty());
    }
}
