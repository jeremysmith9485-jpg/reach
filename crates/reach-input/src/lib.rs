//! Physical-key translation tables using USB HID Keyboard/Keypad Page (0x07) usages as the
//! neutral wire format, plus cross-platform gamepad normalization and virtual-pad traits.
//!
//! Wayland `wl_keyboard::Event::Key` delivers raw Linux `evdev` keycodes (NOT X11 +8 keycodes).
//! Windows `SendInput` consumes PS/2 Set 1 scancodes with `KEYEVENTF_SCANCODE` (+ `KEYEVENTF_EXTENDEDKEY`).

pub mod gamepad;

/// Single source of truth: `(linux_evdev, usb_hid_0x07, win_set1_scancode, win_extended)`.
const KEY_MAP: &[(u32, u16, u16, bool)] = &[
    // Row 0: Esc, Function keys
    (1, 0x29, 0x01, false),   // Esc
    (59, 0x3A, 0x3B, false),  // F1
    (60, 0x3B, 0x3C, false),  // F2
    (61, 0x3C, 0x3D, false),  // F3
    (62, 0x3D, 0x3E, false),  // F4
    (63, 0x3E, 0x3F, false),  // F5
    (64, 0x3F, 0x40, false),  // F6
    (65, 0x40, 0x41, false),  // F7
    (66, 0x41, 0x42, false),  // F8
    (67, 0x42, 0x43, false),  // F9
    (68, 0x43, 0x44, false),  // F10
    (87, 0x44, 0x57, false),  // F11
    (88, 0x45, 0x58, false),  // F12
    (99, 0x46, 0x37, true),   // PrintScreen / SysRq
    (70, 0x47, 0x46, false),  // ScrollLock
    (119, 0x48, 0x45, false), // Pause
    // Row 1: Number row
    (41, 0x35, 0x29, false), // Grave (` ~)
    (2, 0x1E, 0x02, false),  // 1
    (3, 0x1F, 0x03, false),  // 2
    (4, 0x20, 0x04, false),  // 3
    (5, 0x21, 0x05, false),  // 4
    (6, 0x22, 0x06, false),  // 5
    (7, 0x23, 0x07, false),  // 6
    (8, 0x24, 0x08, false),  // 7
    (9, 0x25, 0x09, false),  // 8
    (10, 0x26, 0x0A, false), // 9
    (11, 0x27, 0x0B, false), // 0
    (12, 0x2D, 0x0C, false), // Minus
    (13, 0x2E, 0x0D, false), // Equal
    (14, 0x2A, 0x0E, false), // Backspace
    // Row 2: QWERTY
    (15, 0x2B, 0x0F, false), // Tab
    (16, 0x14, 0x10, false), // Q
    (17, 0x1A, 0x11, false), // W
    (18, 0x08, 0x12, false), // E
    (19, 0x15, 0x13, false), // R
    (20, 0x17, 0x14, false), // T
    (21, 0x1C, 0x15, false), // Y
    (22, 0x18, 0x16, false), // U
    (23, 0x0C, 0x17, false), // I
    (24, 0x12, 0x18, false), // O
    (25, 0x13, 0x19, false), // P
    (26, 0x2F, 0x1A, false), // LeftBracket
    (27, 0x30, 0x1B, false), // RightBracket
    (43, 0x31, 0x2B, false), // Backslash
    // Row 3: ASDF
    (58, 0x39, 0x3A, false), // CapsLock
    (30, 0x04, 0x1E, false), // A
    (31, 0x16, 0x1F, false), // S
    (32, 0x07, 0x20, false), // D
    (33, 0x09, 0x21, false), // F
    (34, 0x0A, 0x22, false), // G
    (35, 0x0B, 0x23, false), // H
    (36, 0x0D, 0x24, false), // J
    (37, 0x0E, 0x25, false), // K
    (38, 0x0F, 0x26, false), // L
    (39, 0x33, 0x27, false), // Semicolon
    (40, 0x34, 0x28, false), // Apostrophe
    (28, 0x28, 0x1C, false), // Enter
    // Row 4: ZXCV
    (42, 0xE1, 0x2A, false), // LeftShift
    (86, 0x64, 0x56, false), // Non-US Backslash (ISO 102nd)
    (44, 0x1D, 0x2C, false), // Z
    (45, 0x1B, 0x2D, false), // X
    (46, 0x06, 0x2E, false), // C
    (47, 0x19, 0x2F, false), // V
    (48, 0x05, 0x30, false), // B
    (49, 0x11, 0x31, false), // N
    (50, 0x10, 0x32, false), // M
    (51, 0x36, 0x33, false), // Comma
    (52, 0x37, 0x34, false), // Period
    (53, 0x38, 0x35, false), // Slash
    (54, 0xE5, 0x36, false), // RightShift
    // Row 5: Modifiers & Space
    (29, 0xE0, 0x1D, false),  // LeftCtrl
    (125, 0xE3, 0x5B, true),  // LeftMeta / Super / Win
    (56, 0xE2, 0x38, false),  // LeftAlt
    (57, 0x2C, 0x39, false),  // Space
    (100, 0xE6, 0x38, true),  // RightAlt
    (126, 0xE7, 0x5C, true),  // RightMeta / Super / Win
    (127, 0x65, 0x5D, true),  // Compose / Menu / Application
    (97, 0xE4, 0x1D, true),   // RightCtrl
    // Navigation & Arrows
    (110, 0x49, 0x52, true), // Insert
    (102, 0x4A, 0x47, true), // Home
    (104, 0x4B, 0x49, true), // PageUp
    (111, 0x4C, 0x53, true), // Delete
    (107, 0x4D, 0x4F, true), // End
    (109, 0x4E, 0x51, true), // PageDown
    (103, 0x52, 0x48, true), // Up
    (105, 0x50, 0x4B, true), // Left
    (108, 0x51, 0x50, true), // Down
    (106, 0x4F, 0x4D, true), // Right
    // Numpad
    (69, 0x53, 0x45, true),  // NumLock
    (98, 0x54, 0x35, true),  // KP Divide
    (55, 0x55, 0x37, false), // KP Multiply
    (74, 0x56, 0x4A, false), // KP Minus
    (78, 0x57, 0x4E, false), // KP Plus
    (96, 0x58, 0x1C, true),  // KP Enter
    (79, 0x59, 0x4F, false), // KP 1
    (80, 0x5A, 0x50, false), // KP 2
    (81, 0x5B, 0x51, false), // KP 3
    (75, 0x5C, 0x4B, false), // KP 4
    (76, 0x5D, 0x4C, false), // KP 5
    (77, 0x5E, 0x4D, false), // KP 6
    (71, 0x5F, 0x47, false), // KP 7
    (72, 0x60, 0x48, false), // KP 8
    (73, 0x61, 0x49, false), // KP 9
    (82, 0x62, 0x52, false), // KP 0
    (83, 0x63, 0x53, false), // KP Dot
];

/// USB HID usage for Left Meta / Super / Windows key.
pub const HID_LEFT_META: u16 = 0xE3;
/// USB HID usage for Right Meta / Super / Windows key.
pub const HID_RIGHT_META: u16 = 0xE7;

/// Convert a Linux Wayland `evdev` keycode to a USB HID Keyboard/Keypad Page (0x07) usage.
pub fn evdev_to_hid(evdev_code: u32) -> Option<u16> {
    KEY_MAP.iter().find(|&&(ev, _, _, _)| ev == evdev_code).map(|&(_, hid, _, _)| hid)
}

/// Convert a USB HID Keyboard/Keypad Page (0x07) usage back to a Linux `evdev` keycode.
pub fn hid_to_evdev(hid_usage: u16) -> Option<u32> {
    KEY_MAP.iter().find(|&&(_, hid, _, _)| hid == hid_usage).map(|&(ev, _, _, _)| ev)
}

/// Convert a USB HID usage (0x07) to Windows PS/2 Set 1 `(scancode, is_extended)`.
pub fn hid_to_win_scancode(hid_usage: u16) -> Option<(u16, bool)> {
    KEY_MAP.iter().find(|&&(_, hid, _, _)| hid == hid_usage).map(|&(_, _, sc, ext)| (sc, ext))
}

/// Convert a Windows PS/2 Set 1 `(scancode, is_extended)` from `WM_KEYDOWN`/`WM_KEYUP` (`lParam`)
/// to a USB HID Keyboard/Keypad Page (0x07) usage.
pub fn win_scancode_to_hid(scancode: u16, extended: bool) -> Option<u16> {
    KEY_MAP
        .iter()
        .find(|&&(_, _, sc, ext)| sc == scancode && ext == extended)
        .map(|&(_, hid, _, _)| hid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_gaming_wasd_and_modifiers() {
        assert_eq!(evdev_to_hid(17), Some(0x1A)); // W
        assert_eq!(evdev_to_hid(30), Some(0x04)); // A
        assert_eq!(evdev_to_hid(31), Some(0x16)); // S
        assert_eq!(evdev_to_hid(32), Some(0x07)); // D
        assert_eq!(hid_to_win_scancode(0x1A), Some((0x11, false))); // W
        assert_eq!(hid_to_win_scancode(0x04), Some((0x1E, false))); // A
        assert_eq!(hid_to_win_scancode(0x16), Some((0x1F, false))); // S
        assert_eq!(hid_to_win_scancode(0x07), Some((0x20, false))); // D

        // Super / Meta
        let lwin = evdev_to_hid(125).unwrap();
        assert_eq!(lwin, HID_LEFT_META);
        assert_eq!(hid_to_win_scancode(lwin), Some((0x5B, true)));

        // Extended arrows vs normal keys
        assert_eq!(hid_to_win_scancode(evdev_to_hid(103).unwrap()), Some((0x48, true))); // Up
        assert_eq!(hid_to_win_scancode(evdev_to_hid(1).unwrap()), Some((0x01, false))); // Esc
        assert_eq!(hid_to_win_scancode(evdev_to_hid(28).unwrap()), Some((0x1C, false))); // Enter
        assert_eq!(hid_to_win_scancode(evdev_to_hid(57).unwrap()), Some((0x39, false))); // Space
        assert_eq!(hid_to_win_scancode(evdev_to_hid(88).unwrap()), Some((0x58, false))); // F12
    }

    #[test]
    fn win_scancode_to_hid_roundtrips_all_entries() {
        // Every entry in KEY_MAP has a unique (win_scancode, win_extended) pair.
        for &(_, hid, sc, ext) in KEY_MAP {
            assert_eq!(
                win_scancode_to_hid(sc, ext),
                Some(hid),
                "roundtrip failed for sc=0x{sc:02X} ext={ext}"
            );
        }
        // Extended vs non-extended disambiguation (Arrow Up vs Numpad 8)
        assert_eq!(win_scancode_to_hid(0x48, true), Some(0x52)); // Up Arrow
        assert_eq!(win_scancode_to_hid(0x48, false), Some(0x60)); // KP 8
        // Left vs Right Ctrl/Alt/Shift/Win
        assert_eq!(win_scancode_to_hid(0x1D, false), Some(0xE0)); // LeftCtrl
        assert_eq!(win_scancode_to_hid(0x1D, true), Some(0xE4)); // RightCtrl
        assert_eq!(win_scancode_to_hid(0x38, false), Some(0xE2)); // LeftAlt
        assert_eq!(win_scancode_to_hid(0x38, true), Some(0xE6)); // RightAlt
        assert_eq!(win_scancode_to_hid(0x2A, false), Some(0xE1)); // LeftShift
        assert_eq!(win_scancode_to_hid(0x36, false), Some(0xE5)); // RightShift
        assert_eq!(win_scancode_to_hid(0x5B, true), Some(0xE3)); // LeftWin
        assert_eq!(win_scancode_to_hid(0x5C, true), Some(0xE7)); // RightWin
        // Unknown scancode
        assert_eq!(win_scancode_to_hid(0xFF, false), None);
    }

    #[test]
    fn no_duplicate_evdev_or_hid_entries() {
        for (i, &(ev1, hid1, _, _)) in KEY_MAP.iter().enumerate() {
            for &(ev2, hid2, _, _) in &KEY_MAP[i + 1..] {
                assert_ne!(ev1, ev2, "duplicate evdev {ev1}");
                assert_ne!(hid1, hid2, "duplicate hid 0x{hid1:02X}");
            }
        }
    }

    #[test]
    fn hid_to_evdev_roundtrips_all_entries() {
        for &(ev, hid, _, _) in KEY_MAP {
            assert_eq!(
                hid_to_evdev(hid),
                Some(ev),
                "hid_to_evdev roundtrip failed for hid=0x{hid:02X}"
            );
        }
        assert_eq!(hid_to_evdev(0xFFFF), None);
    }
}
