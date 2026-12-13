use windows::Win32::Foundation::RECT;
use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_RUNNING_D3D_FULL_SCREEN};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetDesktopWindow, GetForegroundWindow, GetShellWindow, GetWindowLongW,
    GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, GWL_STYLE,
    WS_CAPTION,
};

use crate::win::vdd::from_wide;

const SHELL_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "Windows.UI.Core.CoreWindow",
    "XamlExplorerHostIslandWindow",
];

fn rects_overlap(a: RECT, b: RECT) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

fn covers_monitor(win: RECT, mon: RECT) -> bool {
    win.left <= mon.left && win.top <= mon.top && win.right >= mon.right && win.bottom >= mon.bottom
}

/// Returns `Some(window_label)` if a borderless/D3D fullscreen window currently occupies `mon_rect`.
pub fn detect_fullscreen_on_monitor(mon_rect: RECT) -> Option<String> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid()
            || !IsWindowVisible(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
            || hwnd == GetDesktopWindow()
            || hwnd == GetShellWindow()
        {
            return None;
        }

        let mut cls_buf = [0u16; 128];
        let cls_len = GetClassNameW(hwnd, &mut cls_buf);
        let cls = if cls_len > 0 { from_wide(&cls_buf[..cls_len as usize]) } else { String::new() };
        if SHELL_CLASSES.iter().any(|&c| c == cls) {
            return None;
        }

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == std::process::id() && cls != "ReachTestCardWnd" {
            return None;
        }

        let mut wr = RECT::default();
        if GetWindowRect(hwnd, &mut wr).is_err() {
            return None;
        }
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let captionless = (style & WS_CAPTION.0) == 0;
        let covers = covers_monitor(wr, mon_rect) && captionless;
        let d3d_full = rects_overlap(wr, mon_rect)
            && matches!(SHQueryUserNotificationState(), Ok(QUNS_RUNNING_D3D_FULL_SCREEN));

        if covers || d3d_full {
            let mut title_buf = [0u16; 256];
            let tlen = GetWindowTextW(hwnd, &mut title_buf);
            let title =
                if tlen > 0 { from_wide(&title_buf[..tlen as usize]) } else { String::new() };
            Some(if title.is_empty() { cls } else { title })
        } else {
            None
        }
    }
}
