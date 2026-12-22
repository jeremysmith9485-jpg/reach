use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::theme::ThemeMode;

fn default_true() -> bool {
    true
}

fn default_ptt_hotkey() -> String {
    PttHotkeyPreset::RightAlt.id().to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PttHotkeyPreset {
    #[default]
    RightAlt,
    RightCtrl,
    CapsLock,
    F9,
    MouseBack,
}

impl PttHotkeyPreset {
    pub const ALL: [Self; 5] = [
        Self::RightAlt,
        Self::RightCtrl,
        Self::CapsLock,
        Self::F9,
        Self::MouseBack,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::RightAlt => "right_alt",
            Self::RightCtrl => "right_ctrl",
            Self::CapsLock => "caps_lock",
            Self::F9 => "f9",
            Self::MouseBack => "mouse_back",
        }
    }

    pub fn from_id(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "right_ctrl" => Self::RightCtrl,
            "caps_lock" => Self::CapsLock,
            "f9" => Self::F9,
            "mouse_back" => Self::MouseBack,
            _ => Self::RightAlt,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::RightAlt => "Right Alt",
            Self::RightCtrl => "Right Ctrl",
            Self::CapsLock => "Caps Lock",
            Self::F9 => "F9",
            Self::MouseBack => "Mouse Back (Button 4)",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::RightAlt => "RAlt",
            Self::RightCtrl => "RCtrl",
            Self::CapsLock => "Caps",
            Self::F9 => "F9",
            Self::MouseBack => "M4",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::RightAlt => Self::RightCtrl,
            Self::RightCtrl => Self::CapsLock,
            Self::CapsLock => Self::F9,
            Self::F9 => Self::MouseBack,
            Self::MouseBack => Self::RightAlt,
        }
    }

    /// Match a Windows virtual key code (with `is_extended` distinguishing Right Alt/Ctrl).
    pub fn matches_win_vk(self, vk: u32, is_extended: bool) -> bool {
        match self {
            Self::RightAlt => vk == 0xA5 || (vk == 0x12 && is_extended),
            Self::RightCtrl => vk == 0xA3 || (vk == 0x11 && is_extended),
            Self::CapsLock => vk == 0x14,
            Self::F9 => vk == 0x78,
            Self::MouseBack => false,
        }
    }

    /// Match a Linux evdev key code (`KEY_RIGHTALT`, `KEY_RIGHTCTRL`, `KEY_CAPSLOCK`, `KEY_F9`).
    #[allow(dead_code)]
    pub fn matches_linux_evdev_key(self, evdev_key: u32) -> bool {
        match self {
            Self::RightAlt => evdev_key == 100,
            Self::RightCtrl => evdev_key == 97,
            Self::CapsLock => evdev_key == 58,
            Self::F9 => evdev_key == 67,
            Self::MouseBack => false,
        }
    }

    pub fn is_mouse_back(self) -> bool {
        self == Self::MouseBack
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UiPrefs {
    pub theme_mode: String,
    pub ui_scale: f32,
    pub custom_inbox_dir: Option<String>,
    pub default_show_hud: bool,
    #[serde(default = "default_true")]
    pub minimize_to_tray: bool,
    #[serde(default)]
    pub start_on_login: bool,
    #[serde(default)]
    pub auto_host_on_launch: bool,
    #[serde(default)]
    pub show_viewer_corner_pill: bool,
    #[serde(default = "default_true")]
    pub crisp_text_sharpening: bool,
    #[serde(default = "default_true")]
    pub auto_prompt_link_handoff: bool,
    #[serde(default)]
    pub mic_push_to_talk: bool,
    #[serde(default = "default_ptt_hotkey")]
    pub ptt_hotkey: String,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            theme_mode: "dark".to_string(),
            ui_scale: 1.0,
            custom_inbox_dir: None,
            default_show_hud: false,
            minimize_to_tray: true,
            start_on_login: false,
            auto_host_on_launch: false,
            show_viewer_corner_pill: false,
            crisp_text_sharpening: true,
            auto_prompt_link_handoff: true,
            mic_push_to_talk: false,
            ptt_hotkey: default_ptt_hotkey(),
        }
    }
}

impl UiPrefs {
    pub fn load(path: &Path) -> Self {
        let Ok(raw) = std::fs::read(path) else {
            return Self::default();
        };
        let mut parsed: Self = serde_json::from_slice(&raw).unwrap_or_default();
        parsed.ui_scale = parsed.ui_scale.clamp(0.85, 1.50);
        parsed.ptt_hotkey = PttHotkeyPreset::from_id(&parsed.ptt_hotkey).id().to_string();
        parsed
    }

    pub fn save(&self, path: &Path) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec_pretty(self) {
            let _ = std::fs::write(path, bytes);
        }
    }

    pub fn theme_mode_enum(&self) -> ThemeMode {
        match self.theme_mode.as_str() {
            "light" => ThemeMode::Light,
            "high_contrast" => ThemeMode::HighContrast,
            _ => ThemeMode::Dark,
        }
    }

    pub fn set_theme_mode_enum(&mut self, mode: ThemeMode) {
        self.theme_mode = match mode {
            ThemeMode::Dark => "dark".to_string(),
            ThemeMode::Light => "light".to_string(),
            ThemeMode::HighContrast => "high_contrast".to_string(),
        };
    }

    pub fn effective_inbox_dir(&self) -> PathBuf {
        self.custom_inbox_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(reach_files::default_inbox_dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_prefs_defaults_and_roundtrip() {
        let dir = std::env::temp_dir().join(format!("reach-prefs-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("ui_prefs.json");

        let def = UiPrefs::load(&path);
        assert_eq!(def.theme_mode_enum(), ThemeMode::Dark);
        assert_eq!(def.ui_scale, 1.0);
        assert!(!def.default_show_hud);
        assert!(def.custom_inbox_dir.is_none());
        assert!(def.minimize_to_tray);
        assert!(!def.start_on_login);
        assert!(!def.auto_host_on_launch);
        assert!(!def.show_viewer_corner_pill);
        assert!(def.crisp_text_sharpening);
        assert!(def.auto_prompt_link_handoff);
        assert!(!def.mic_push_to_talk);
        assert_eq!(def.ptt_hotkey, "right_alt");

        let mut custom = def;
        custom.set_theme_mode_enum(ThemeMode::HighContrast);
        custom.ui_scale = 1.15;
        custom.default_show_hud = true;
        custom.minimize_to_tray = false;
        custom.start_on_login = true;
        custom.auto_host_on_launch = true;
        custom.show_viewer_corner_pill = true;
        custom.crisp_text_sharpening = false;
        custom.auto_prompt_link_handoff = false;
        custom.mic_push_to_talk = true;
        custom.ptt_hotkey = PttHotkeyPreset::F9.id().to_string();
        custom.custom_inbox_dir = Some(dir.join("CustomInbox").to_string_lossy().into_owned());
        custom.save(&path);

        let loaded = UiPrefs::load(&path);
        assert_eq!(loaded, custom);
        assert_eq!(loaded.theme_mode_enum(), ThemeMode::HighContrast);
        assert_eq!(
            loaded.effective_inbox_dir(),
            dir.join("CustomInbox")
        );

        std::fs::write(&path, r#"{"theme_mode":"light","ui_scale":1.2}"#).unwrap();
        let legacy = UiPrefs::load(&path);
        assert_eq!(legacy.theme_mode_enum(), ThemeMode::Light);
        assert_eq!(legacy.ui_scale, 1.2);
        assert!(legacy.minimize_to_tray);
        assert!(!legacy.start_on_login);
        assert!(!legacy.auto_host_on_launch);
        assert!(!legacy.show_viewer_corner_pill);
        assert!(legacy.crisp_text_sharpening);
        assert!(legacy.auto_prompt_link_handoff);
        assert!(!legacy.mic_push_to_talk);
        assert_eq!(legacy.ptt_hotkey, "right_alt");

        assert_eq!(PttHotkeyPreset::RightAlt.next(), PttHotkeyPreset::RightCtrl);
        assert_eq!(PttHotkeyPreset::MouseBack.next(), PttHotkeyPreset::RightAlt);
        assert!(PttHotkeyPreset::RightAlt.matches_win_vk(0x12, true));
        assert!(!PttHotkeyPreset::RightAlt.matches_win_vk(0x12, false));
        assert!(PttHotkeyPreset::MouseBack.is_mouse_back());
        assert!(PttHotkeyPreset::F9.matches_linux_evdev_key(67));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
