use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::theme::ThemeMode;

fn default_true() -> bool {
    true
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

        let _ = std::fs::remove_dir_all(&dir);
    }
}
