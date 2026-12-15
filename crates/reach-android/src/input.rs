//! Pure-Rust Android pointer encoding (MouseAbs / redundant MouseRel) and Android
//! `KeyEvent` keycode -> USB HID Page 0x07 usage translation.

use std::collections::VecDeque;

use reach_proto::datagram::{GamepadStateDatagram, MouseAbs, MouseRel};

pub struct AndroidInputState {
    abs_seq: u32,
    rel_seq: u32,
    rel_history: VecDeque<(i16, i16)>,
    gamepad_seq: [u32; 4],
}

impl Default for AndroidInputState {
    fn default() -> Self {
        Self::new()
    }
}

impl AndroidInputState {
    pub fn new() -> Self {
        Self {
            abs_seq: 0,
            rel_seq: 0,
            rel_history: VecDeque::with_capacity(MouseRel::MAX_DELTAS),
            gamepad_seq: [0; 4],
        }
    }

    pub fn reset_gamepad_seq(&mut self, pad_id: u8) {
        if let Some(s) = self.gamepad_seq.get_mut(pad_id as usize) {
            *s = 0;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn encode_gamepad(
        &mut self,
        pad_id: u8,
        buttons: u16,
        left_trigger: u8,
        right_trigger: u8,
        thumb_lx: i16,
        thumb_ly: i16,
        thumb_rx: i16,
        thumb_ry: i16,
    ) -> Option<Vec<u8>> {
        let slot = self.gamepad_seq.get_mut(pad_id as usize)?;
        *slot = slot.wrapping_add(1);
        let msg = GamepadStateDatagram {
            pad_id,
            seq: *slot,
            buttons,
            left_trigger,
            right_trigger,
            thumb_lx,
            thumb_ly,
            thumb_rx,
            thumb_ry,
        };
        let mut out = Vec::with_capacity(GamepadStateDatagram::FIXED);
        msg.encode(&mut out);
        Some(out)
    }

    pub fn encode_abs(&mut self, x_norm: f32, y_norm: f32) -> Vec<u8> {
        self.abs_seq = self.abs_seq.wrapping_add(1);
        let nx = (x_norm.clamp(0.0, 1.0) * (u16::MAX as f32)).round() as u16;
        let ny = (y_norm.clamp(0.0, 1.0) * (u16::MAX as f32)).round() as u16;
        let msg = MouseAbs { seq: self.abs_seq, x: nx, y: ny };
        let mut out = Vec::with_capacity(MouseAbs::LEN);
        msg.encode(&mut out);
        out
    }

    pub fn encode_rel(&mut self, dx: i32, dy: i32) -> Option<Vec<u8>> {
        if dx == 0 && dy == 0 {
            return None;
        }
        let cdx = dx.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let cdy = dy.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        self.rel_seq = self.rel_seq.wrapping_add(1);
        self.rel_history.push_front((cdx, cdy));
        while self.rel_history.len() > MouseRel::MAX_DELTAS {
            self.rel_history.pop_back();
        }
        let deltas: Vec<(i16, i16)> = self.rel_history.iter().copied().collect();
        let msg = MouseRel { newest_seq: self.rel_seq, deltas };
        let mut out = Vec::with_capacity(8 + msg.deltas.len() * 4);
        msg.encode(&mut out);
        Some(out)
    }
}

/// Map an Android `android.view.KeyEvent` `KEYCODE_*` constant to a USB HID Keyboard/Keypad
/// Page (0x07) usage ID.
pub fn android_keycode_to_hid(keycode: u32) -> Option<u16> {
    match keycode {
        // Letters KEYCODE_A (29) .. KEYCODE_Z (54) -> HID 0x04 .. 0x1D
        29..=54 => Some(0x04 + (keycode - 29) as u16),
        // KEYCODE_0 (7) -> HID 0x27, KEYCODE_1 (8) .. KEYCODE_9 (16) -> HID 0x1E .. 0x26
        7 => Some(0x27),
        8..=16 => Some(0x1E + (keycode - 8) as u16),
        // KEYCODE_F1 (131) .. KEYCODE_F12 (142) -> HID 0x3A .. 0x45
        131..=142 => Some(0x3A + (keycode - 131) as u16),
        // Modifiers
        59 => Some(0xE1),  // KEYCODE_SHIFT_LEFT
        60 => Some(0xE5),  // KEYCODE_SHIFT_RIGHT
        113 => Some(0xE0), // KEYCODE_CTRL_LEFT
        114 => Some(0xE4), // KEYCODE_CTRL_RIGHT
        57 => Some(0xE2),  // KEYCODE_ALT_LEFT
        58 => Some(0xE6),  // KEYCODE_ALT_RIGHT
        117 => Some(0xE3), // KEYCODE_META_LEFT
        118 => Some(0xE7), // KEYCODE_META_RIGHT
        // Editing & Navigation
        66 => Some(0x28),  // KEYCODE_ENTER
        67 => Some(0x2A),  // KEYCODE_DEL (Backspace)
        112 => Some(0x4C), // KEYCODE_FORWARD_DEL (Delete)
        61 => Some(0x2B),  // KEYCODE_TAB
        62 => Some(0x2C),  // KEYCODE_SPACE
        111 => Some(0x29), // KEYCODE_ESCAPE
        115 => Some(0x39), // KEYCODE_CAPS_LOCK
        124 => Some(0x49), // KEYCODE_INSERT
        122 => Some(0x4A), // KEYCODE_MOVE_HOME
        123 => Some(0x4D), // KEYCODE_MOVE_END
        92 => Some(0x4B),  // KEYCODE_PAGE_UP
        93 => Some(0x4E),  // KEYCODE_PAGE_DOWN
        120 => Some(0x46), // KEYCODE_SYSRQ (PrintScreen)
        116 => Some(0x47), // KEYCODE_SCROLL_LOCK
        121 => Some(0x48), // KEYCODE_BREAK (Pause)
        19 => Some(0x52),  // KEYCODE_DPAD_UP
        20 => Some(0x51),  // KEYCODE_DPAD_DOWN
        21 => Some(0x50),  // KEYCODE_DPAD_LEFT
        22 => Some(0x4F),  // KEYCODE_DPAD_RIGHT
        82 => Some(0x65),  // KEYCODE_MENU (Application)
        // Punctuation
        68 => Some(0x35), // KEYCODE_GRAVE
        69 => Some(0x2D), // KEYCODE_MINUS
        70 => Some(0x2E), // KEYCODE_EQUALS
        71 => Some(0x2F), // KEYCODE_LEFT_BRACKET
        72 => Some(0x30), // KEYCODE_RIGHT_BRACKET
        73 => Some(0x31), // KEYCODE_BACKSLASH
        74 => Some(0x33), // KEYCODE_SEMICOLON
        75 => Some(0x34), // KEYCODE_APOSTROPHE
        55 => Some(0x36), // KEYCODE_COMMA
        56 => Some(0x37), // KEYCODE_PERIOD
        76 => Some(0x38), // KEYCODE_SLASH
        // Numpad
        143 => Some(0x53),       // KEYCODE_NUM_LOCK
        144 => Some(0x62),       // KEYCODE_NUMPAD_0
        145..=153 => Some(0x59 + (keycode - 145) as u16), // KEYCODE_NUMPAD_1..9
        154 => Some(0x54),       // KEYCODE_NUMPAD_DIVIDE
        155 => Some(0x55),       // KEYCODE_NUMPAD_MULTIPLY
        156 => Some(0x56),       // KEYCODE_NUMPAD_SUBTRACT
        157 => Some(0x57),       // KEYCODE_NUMPAD_ADD
        158 => Some(0x63),       // KEYCODE_NUMPAD_DOT
        160 => Some(0x58),       // KEYCODE_NUMPAD_ENTER
        _ => None,
    }
}

/// Map a USB HID Keyboard/Keypad Page (0x07) usage ID back to an Android `KeyEvent.KEYCODE_*`
/// constant (exact inverse of [`android_keycode_to_hid`]).
pub fn hid_to_android_keycode(usage: u16) -> Option<u32> {
    let u = usage as u32;
    match usage {
        // Letters HID 0x04..=0x1D -> KEYCODE_A (29)..=KEYCODE_Z (54)
        0x04..=0x1D => Some(29 + (u - 0x04)),
        // Digits HID 0x1E..=0x26 -> KEYCODE_1 (8)..=KEYCODE_9 (16), 0x27 -> KEYCODE_0 (7)
        0x1E..=0x26 => Some(8 + (u - 0x1E)),
        0x27 => Some(7),
        // F1..=F12 HID 0x3A..=0x45 -> KEYCODE_F1 (131)..=KEYCODE_F12 (142)
        0x3A..=0x45 => Some(131 + (u - 0x3A)),
        // Modifiers
        0xE1 => Some(59),  // KEYCODE_SHIFT_LEFT
        0xE5 => Some(60),  // KEYCODE_SHIFT_RIGHT
        0xE0 => Some(113), // KEYCODE_CTRL_LEFT
        0xE4 => Some(114), // KEYCODE_CTRL_RIGHT
        0xE2 => Some(57),  // KEYCODE_ALT_LEFT
        0xE6 => Some(58),  // KEYCODE_ALT_RIGHT
        0xE3 => Some(117), // KEYCODE_META_LEFT
        0xE7 => Some(118), // KEYCODE_META_RIGHT
        // Editing & Navigation
        0x28 => Some(66),  // KEYCODE_ENTER
        0x2A => Some(67),  // KEYCODE_DEL (Backspace)
        0x4C => Some(112), // KEYCODE_FORWARD_DEL (Delete)
        0x2B => Some(61),  // KEYCODE_TAB
        0x2C => Some(62),  // KEYCODE_SPACE
        0x29 => Some(111), // KEYCODE_ESCAPE
        0x39 => Some(115), // KEYCODE_CAPS_LOCK
        0x49 => Some(124), // KEYCODE_INSERT
        0x4A => Some(122), // KEYCODE_MOVE_HOME
        0x4D => Some(123), // KEYCODE_MOVE_END
        0x4B => Some(92),  // KEYCODE_PAGE_UP
        0x4E => Some(93),  // KEYCODE_PAGE_DOWN
        0x46 => Some(120), // KEYCODE_SYSRQ (PrintScreen)
        0x47 => Some(116), // KEYCODE_SCROLL_LOCK
        0x48 => Some(121), // KEYCODE_BREAK (Pause)
        0x52 => Some(19),  // KEYCODE_DPAD_UP
        0x51 => Some(20),  // KEYCODE_DPAD_DOWN
        0x50 => Some(21),  // KEYCODE_DPAD_LEFT
        0x4F => Some(22),  // KEYCODE_DPAD_RIGHT
        0x65 => Some(82),  // KEYCODE_MENU (Application)
        // Punctuation
        0x35 => Some(68), // KEYCODE_GRAVE
        0x2D => Some(69), // KEYCODE_MINUS
        0x2E => Some(70), // KEYCODE_EQUALS
        0x2F => Some(71), // KEYCODE_LEFT_BRACKET
        0x30 => Some(72), // KEYCODE_RIGHT_BRACKET
        0x31 => Some(73), // KEYCODE_BACKSLASH
        0x33 => Some(74), // KEYCODE_SEMICOLON
        0x34 => Some(75), // KEYCODE_APOSTROPHE
        0x36 => Some(55), // KEYCODE_COMMA
        0x37 => Some(56), // KEYCODE_PERIOD
        0x38 => Some(76), // KEYCODE_SLASH
        // Numpad
        0x53 => Some(143),                     // KEYCODE_NUM_LOCK
        0x62 => Some(144),                     // KEYCODE_NUMPAD_0
        0x59..=0x61 => Some(145 + (u - 0x59)), // KEYCODE_NUMPAD_1..9
        0x54 => Some(154),                     // KEYCODE_NUMPAD_DIVIDE
        0x55 => Some(155),                     // KEYCODE_NUMPAD_MULTIPLY
        0x56 => Some(156),                     // KEYCODE_NUMPAD_SUBTRACT
        0x57 => Some(157),                     // KEYCODE_NUMPAD_ADD
        0x63 => Some(158),                     // KEYCODE_NUMPAD_DOT
        0x58 => Some(160),                     // KEYCODE_NUMPAD_ENTER
        _ => None,
    }
}

/// Map a printable USB HID Page 0x07 usage + shift state to an ASCII character for Accessibility
/// text-entry fallback.
pub fn hid_to_ascii(usage: u16, shift: bool) -> Option<char> {
    let ch = match usage {
        0x04..=0x1D => {
            let base = if shift { b'A' } else { b'a' };
            (base + (usage - 0x04) as u8) as char
        }
        0x1E..=0x26 => {
            if shift {
                b"!@#$%^&*("[(usage - 0x1E) as usize] as char
            } else {
                (b'1' + (usage - 0x1E) as u8) as char
            }
        }
        0x27 => if shift { ')' } else { '0' },
        0x2C => ' ',
        0x35 => if shift { '~' } else { '`' },
        0x2D => if shift { '_' } else { '-' },
        0x2E => if shift { '+' } else { '=' },
        0x2F => if shift { '{' } else { '[' },
        0x30 => if shift { '}' } else { ']' },
        0x31 => if shift { '|' } else { '\\' },
        0x33 => if shift { ':' } else { ';' },
        0x34 => if shift { '"' } else { '\'' },
        0x36 => if shift { '<' } else { ',' },
        0x37 => if shift { '>' } else { '.' },
        0x38 => if shift { '?' } else { '/' },
        // Numpad digits & operators
        0x59..=0x61 => (b'1' + (usage - 0x59) as u8) as char,
        0x62 => '0',
        0x54 => '/',
        0x55 => '*',
        0x56 => '-',
        0x57 => '+',
        0x63 => '.',
        _ => return None,
    };
    Some(ch)
}

/// Map a printable ASCII character (from Android IME when modifier keys are latched) to HID 0x07.
pub fn ascii_char_to_hid(c: char) -> Option<u16> {
    match c {
        'a'..='z' => Some(0x04 + (c as u8 - b'a') as u16),
        'A'..='Z' => Some(0x04 + (c as u8 - b'A') as u16),
        '1'..='9' => Some(0x1E + (c as u8 - b'1') as u16),
        '0' => Some(0x27),
        ' ' => Some(0x2C),
        '\n' | '\r' => Some(0x28),
        '\t' => Some(0x2B),
        '`' | '~' => Some(0x35),
        '-' | '_' => Some(0x2D),
        '=' | '+' => Some(0x2E),
        '[' | '{' => Some(0x2F),
        ']' | '}' => Some(0x30),
        '\\' | '|' => Some(0x31),
        ';' | ':' => Some(0x33),
        '\'' | '"' => Some(0x34),
        ',' | '<' => Some(0x36),
        '.' | '>' => Some(0x37),
        '/' | '?' => Some(0x38),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_keycode_mapping_covers_wasd_modifiers_and_navigation() {
        // W A S D
        assert_eq!(android_keycode_to_hid(51), Some(0x1A)); // KEYCODE_W
        assert_eq!(android_keycode_to_hid(29), Some(0x04)); // KEYCODE_A
        assert_eq!(android_keycode_to_hid(47), Some(0x16)); // KEYCODE_S
        assert_eq!(android_keycode_to_hid(32), Some(0x07)); // KEYCODE_D
        // Modifiers
        assert_eq!(android_keycode_to_hid(113), Some(0xE0)); // LCtrl
        assert_eq!(android_keycode_to_hid(59), Some(0xE1)); // LShift
        assert_eq!(android_keycode_to_hid(57), Some(0xE2)); // LAlt
        assert_eq!(android_keycode_to_hid(117), Some(0xE3)); // LMeta
        // Navigation + F-keys
        assert_eq!(android_keycode_to_hid(111), Some(0x29)); // Esc
        assert_eq!(android_keycode_to_hid(19), Some(0x52)); // Up
        assert_eq!(android_keycode_to_hid(131), Some(0x3A)); // F1
        assert_eq!(android_keycode_to_hid(142), Some(0x45)); // F12
        // ASCII helper for soft-keyboard modifier combos
        assert_eq!(ascii_char_to_hid('c'), Some(0x06));
        assert_eq!(ascii_char_to_hid('V'), Some(0x19));
    }

    #[test]
    fn mouse_rel_sender_packs_redundancy_history_and_decodes() {
        let mut st = AndroidInputState::new();
        assert!(st.encode_rel(0, 0).is_none());

        let _ = st.encode_rel(3, -1).unwrap();
        let d2 = st.encode_rel(5, 2).unwrap();
        let decoded = MouseRel::decode(&d2).unwrap();
        assert_eq!(decoded.newest_seq, 2);
        assert_eq!(decoded.deltas, vec![(5, 2), (3, -1)]);

        // Exceed MAX_DELTAS (16) and verify bounded history.
        let mut latest = Vec::new();
        for i in 1..=20 {
            latest = st.encode_rel(i, -i).unwrap();
        }
        let d_latest = MouseRel::decode(&latest).unwrap();
        assert_eq!(d_latest.newest_seq, 22);
        assert_eq!(d_latest.deltas.len(), MouseRel::MAX_DELTAS);
        assert_eq!(d_latest.deltas[0], (20, -20));
    }

    #[test]
    fn mouse_abs_tracker_clamps_and_increments_seq() {
        let mut st = AndroidInputState::new();
        let p1 = st.encode_abs(-0.5, 2.0);
        let m1 = MouseAbs::decode(&p1).unwrap();
        assert_eq!((m1.seq, m1.x, m1.y), (1, 0, u16::MAX));

        let p2 = st.encode_abs(0.5, 0.5);
        let m2 = MouseAbs::decode(&p2).unwrap();
        assert_eq!(m2.seq, 2);
        assert!((32767..=32768).contains(&m2.x));
        assert!((32767..=32768).contains(&m2.y));
    }

    #[test]
    fn gamepad_sender_encodes_per_pad_seq() {
        let mut st = AndroidInputState::new();
        let pkt1 = st.encode_gamepad(0, 0x1000, 0, 255, 1000, -1000, 0, 0).unwrap();
        let d1 = GamepadStateDatagram::decode(&pkt1).unwrap();
        assert_eq!((d1.pad_id, d1.seq, d1.buttons, d1.right_trigger), (0, 1, 0x1000, 255));
        let pkt2 = st.encode_gamepad(1, 0x2000, 128, 0, 0, 0, 500, -500).unwrap();
        let d2 = GamepadStateDatagram::decode(&pkt2).unwrap();
        assert_eq!((d2.pad_id, d2.seq), (1, 1));
        assert!(st.encode_gamepad(4, 0, 0, 0, 0, 0, 0, 0).is_none());
    }

    #[test]
    fn hid_to_android_keycode_roundtrips_and_ascii_fallback_works() {
        for kc in [
            7u32, 8, 16, 19, 20, 21, 22, 29, 41, 54, 55, 56, 57, 58, 59, 60, 61, 62, 66, 67, 68,
            69, 70, 71, 72, 73, 74, 75, 76, 82, 92, 93, 111, 112, 113, 114, 115, 116, 117, 118,
            120, 121, 122, 123, 124, 131, 142, 143, 144, 150, 154, 158, 160,
        ] {
            let hid = android_keycode_to_hid(kc).expect("expected hid mapping");
            assert_eq!(hid_to_android_keycode(hid), Some(kc), "roundtrip failed for kc={kc}");
        }
        assert_eq!(hid_to_ascii(0x04, false), Some('a'));
        assert_eq!(hid_to_ascii(0x04, true), Some('A'));
        assert_eq!(hid_to_ascii(0x1E, false), Some('1'));
        assert_eq!(hid_to_ascii(0x1E, true), Some('!'));
        assert_eq!(hid_to_ascii(0x27, true), Some(')'));
        assert_eq!(hid_to_ascii(0x2C, false), Some(' '));
        assert_eq!(hid_to_ascii(0x29, false), None); // Esc
    }
}
