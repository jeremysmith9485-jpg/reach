use eframe::egui;
use eframe::egui::{Color32, CornerRadius, FontFamily, FontId, Margin, Stroke, TextStyle, Vec2};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
    HighContrast,
}

impl ThemeMode {
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::Light => "Light",
            Self::HighContrast => "High Contrast",
        }
    }

    pub fn is_dark(self) -> bool {
        !matches!(self, Self::Light)
    }

    pub fn all() -> [Self; 3] {
        [Self::Dark, Self::Light, Self::HighContrast]
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub bg_canvas: Color32,
    pub bg_topbar: Color32,
    pub bg_card: Color32,
    pub bg_elevated: Color32,
    pub bg_control: Color32,
    pub bg_control_hover: Color32,
    pub border_subtle: Color32,
    pub card_stroke_width: f32,
    pub text_primary: Color32,
    pub text_secondary: Color32,
    pub text_muted: Color32,
    pub accent_fg: Color32,
    pub accent_fill: Color32,
    pub accent_on_fill: Color32,
    pub success_fg: Color32,
    pub success_fill: Color32,
    pub success_on_fill: Color32,
    pub warning_fg: Color32,
    pub warning_bg: Color32,
    pub danger_fg: Color32,
    pub danger_fill: Color32,
    pub danger_on_fill: Color32,
    pub pill_bg: Color32,
}

pub fn palette(mode: ThemeMode) -> Palette {
    match mode {
        ThemeMode::Dark => Palette {
            bg_canvas: Color32::from_rgb(9, 13, 20),
            bg_topbar: Color32::from_rgb(13, 19, 29),
            bg_card: Color32::from_rgb(17, 24, 36),
            bg_elevated: Color32::from_rgb(24, 34, 51),
            bg_control: Color32::from_rgb(27, 38, 56),
            bg_control_hover: Color32::from_rgb(38, 53, 78),
            border_subtle: Color32::from_rgb(40, 54, 77),
            card_stroke_width: 1.0,
            text_primary: Color32::from_rgb(232, 238, 247),
            text_secondary: Color32::from_rgb(168, 183, 203),
            text_muted: Color32::from_rgb(132, 148, 171),
            accent_fg: Color32::from_rgb(106, 173, 255),
            accent_fill: Color32::from_rgb(29, 78, 216),
            accent_on_fill: Color32::WHITE,
            success_fg: Color32::from_rgb(66, 218, 160),
            success_fill: Color32::from_rgb(4, 120, 87),
            success_on_fill: Color32::WHITE,
            warning_fg: Color32::from_rgb(251, 191, 36),
            warning_bg: Color32::from_rgb(48, 36, 14),
            danger_fg: Color32::from_rgb(252, 129, 129),
            danger_fill: Color32::from_rgb(185, 28, 28),
            danger_on_fill: Color32::WHITE,
            pill_bg: Color32::from_rgb(24, 34, 51),
        },
        ThemeMode::Light => Palette {
            bg_canvas: Color32::from_rgb(243, 246, 251),
            bg_topbar: Color32::from_rgb(255, 255, 255),
            bg_card: Color32::from_rgb(255, 255, 255),
            bg_elevated: Color32::from_rgb(235, 241, 249),
            bg_control: Color32::from_rgb(233, 239, 247),
            bg_control_hover: Color32::from_rgb(217, 227, 241),
            border_subtle: Color32::from_rgb(209, 219, 232),
            card_stroke_width: 1.0,
            text_primary: Color32::from_rgb(15, 23, 42),
            text_secondary: Color32::from_rgb(64, 78, 99),
            text_muted: Color32::from_rgb(90, 104, 125),
            accent_fg: Color32::from_rgb(29, 78, 216),
            accent_fill: Color32::from_rgb(29, 78, 216),
            accent_on_fill: Color32::WHITE,
            success_fg: Color32::from_rgb(4, 120, 87),
            success_fill: Color32::from_rgb(4, 120, 87),
            success_on_fill: Color32::WHITE,
            warning_fg: Color32::from_rgb(161, 78, 4),
            warning_bg: Color32::from_rgb(254, 243, 199),
            danger_fg: Color32::from_rgb(185, 28, 28),
            danger_fill: Color32::from_rgb(185, 28, 28),
            danger_on_fill: Color32::WHITE,
            pill_bg: Color32::from_rgb(232, 238, 247),
        },
        ThemeMode::HighContrast => Palette {
            bg_canvas: Color32::BLACK,
            bg_topbar: Color32::from_rgb(10, 14, 20),
            bg_card: Color32::from_rgb(13, 17, 23),
            bg_elevated: Color32::from_rgb(22, 29, 39),
            bg_control: Color32::from_rgb(22, 29, 39),
            bg_control_hover: Color32::from_rgb(36, 48, 66),
            border_subtle: Color32::from_rgb(125, 211, 252),
            card_stroke_width: 1.5,
            text_primary: Color32::WHITE,
            text_secondary: Color32::from_rgb(226, 232, 240),
            text_muted: Color32::from_rgb(203, 213, 225),
            accent_fg: Color32::from_rgb(125, 211, 252),
            accent_fill: Color32::from_rgb(125, 211, 252),
            accent_on_fill: Color32::BLACK,
            success_fg: Color32::from_rgb(110, 231, 183),
            success_fill: Color32::from_rgb(110, 231, 183),
            success_on_fill: Color32::BLACK,
            warning_fg: Color32::from_rgb(253, 224, 71),
            warning_bg: Color32::from_rgb(50, 40, 0),
            danger_fg: Color32::from_rgb(252, 165, 165),
            danger_fill: Color32::from_rgb(252, 165, 165),
            danger_on_fill: Color32::BLACK,
            pill_bg: Color32::from_rgb(20, 28, 38),
        },
    }
}

pub fn apply_theme(ctx: &egui::Context, mode: ThemeMode, ui_scale: f32) {
    let p = palette(mode);
    ctx.set_theme(if mode.is_dark() {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    });

    let mut visuals = if mode.is_dark() {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };

    visuals.override_text_color = Some(p.text_primary);
    visuals.panel_fill = p.bg_canvas;
    visuals.window_fill = p.bg_card;
    visuals.faint_bg_color = p.bg_elevated;
    visuals.extreme_bg_color = if mode.is_dark() {
        Color32::from_rgb(6, 9, 14)
    } else {
        Color32::from_rgb(232, 237, 245)
    };
    visuals.window_corner_radius = CornerRadius::same(12);
    visuals.window_stroke = Stroke::new(p.card_stroke_width, p.border_subtle);
    visuals.hyperlink_color = p.accent_fg;
    visuals.warn_fg_color = p.warning_fg;
    visuals.error_fg_color = p.danger_fg;

    visuals.selection.bg_fill = p.accent_fill;
    visuals.selection.stroke = Stroke::new(1.5, p.accent_on_fill);

    visuals.widgets.noninteractive.bg_fill = p.bg_card;
    visuals.widgets.noninteractive.weak_bg_fill = p.bg_elevated;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.border_subtle);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text_secondary);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);

    visuals.widgets.inactive.bg_fill = p.bg_control;
    visuals.widgets.inactive.weak_bg_fill = p.bg_control;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, p.border_subtle);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.2, p.text_primary);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(8);

    visuals.widgets.hovered.bg_fill = p.bg_control_hover;
    visuals.widgets.hovered.weak_bg_fill = p.bg_control_hover;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.5, p.accent_fg);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.5, p.text_primary);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(8);

    visuals.widgets.active.bg_fill = p.accent_fill;
    visuals.widgets.active.weak_bg_fill = p.accent_fill;
    visuals.widgets.active.bg_stroke = Stroke::new(2.0, p.accent_fg);
    visuals.widgets.active.fg_stroke = Stroke::new(1.5, p.accent_on_fill);
    visuals.widgets.active.corner_radius = CornerRadius::same(8);

    visuals.widgets.open.bg_fill = p.bg_elevated;
    visuals.widgets.open.weak_bg_fill = p.bg_elevated;
    visuals.widgets.open.bg_stroke = Stroke::new(1.5, p.accent_fg);
    visuals.widgets.open.fg_stroke = Stroke::new(1.5, p.text_primary);
    visuals.widgets.open.corner_radius = CornerRadius::same(8);

    ctx.set_visuals(visuals.clone());
    ctx.all_styles_mut(|style| {
        style.visuals = visuals.clone();
        style.spacing.item_spacing = Vec2::new(8.0, 8.0);
        style.spacing.button_padding = Vec2::new(12.0, 6.0);
        style.spacing.window_margin = Margin::same(14);
        style.spacing.menu_margin = Margin::same(8);
        style.spacing.interact_size = Vec2::new(40.0, 28.0);
        style.spacing.slider_rail_height = 6.0;
        style.spacing.icon_width = 16.0;
        style.spacing.icon_width_inner = 8.0;
        style.spacing.icon_spacing = 6.0;
        style.text_styles.insert(
            TextStyle::Heading,
            FontId::new(19.0, FontFamily::Proportional),
        );
        style
            .text_styles
            .insert(TextStyle::Body, FontId::new(14.0, FontFamily::Proportional));
        style.text_styles.insert(
            TextStyle::Button,
            FontId::new(13.5, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Monospace,
            FontId::new(12.5, FontFamily::Monospace),
        );
        style.text_styles.insert(
            TextStyle::Small,
            FontId::new(12.0, FontFamily::Proportional),
        );
    });
    ctx.set_zoom_factor(ui_scale.clamp(0.85, 1.50));
}

pub fn section_card<R>(
    ui: &mut egui::Ui,
    p: Palette,
    title: &str,
    subtitle: Option<&str>,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let inner = egui::Frame::new()
        .fill(p.bg_card)
        .stroke(Stroke::new(p.card_stroke_width, p.border_subtle))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                egui::RichText::new(title)
                    .size(15.5)
                    .strong()
                    .color(p.text_primary),
            );
            if let Some(sub) = subtitle {
                ui.label(egui::RichText::new(sub).size(12.0).color(p.text_secondary));
            }
            ui.add_space(6.0);
            add_contents(ui)
        });
    ui.add_space(6.0);
    inner.inner
}

pub fn elevated_row_frame(p: Palette) -> egui::Frame {
    egui::Frame::new()
        .fill(p.bg_elevated)
        .stroke(Stroke::new(1.0, p.border_subtle))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(12, 10))
}

pub fn status_pill(ui: &mut egui::Ui, bg: Color32, fg: Color32, stroke: Color32, text: &str) {
    egui::Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0, stroke))
        .corner_radius(CornerRadius::same(255))
        .inner_margin(Margin::symmetric(10, 3))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).size(12.0).strong().color(fg));
        });
}

pub fn filled_button<'a>(text: &str, fill: Color32, text_color: Color32) -> egui::Button<'a> {
    egui::Button::new(egui::RichText::new(text).color(text_color).strong())
        .fill(fill)
        .corner_radius(CornerRadius::same(8))
}

pub fn tab_button(ui: &mut egui::Ui, p: Palette, selected: bool, label: &str) -> egui::Response {
    let (fill, stroke, text_col) = if selected {
        (p.accent_fill, Stroke::new(1.0, p.accent_fg), p.accent_on_fill)
    } else {
        (p.bg_elevated, Stroke::new(1.0, p.border_subtle), p.text_primary)
    };
    let btn = egui::Button::new(egui::RichText::new(label).color(text_col).strong())
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(9));
    ui.add(btn)
}

pub fn sidebar_nav_button(
    ui: &mut egui::Ui,
    p: Palette,
    selected: bool,
    label: &str,
    badge: Option<&str>,
) -> egui::Response {
    let (fill, stroke, text_col) = if selected {
        (p.accent_fill, Stroke::new(1.0, p.accent_fg), p.accent_on_fill)
    } else {
        (Color32::TRANSPARENT, Stroke::NONE, p.text_primary)
    };
    let text = match badge {
        Some(b) => format!("{label}   ({b})"),
        None => label.to_string(),
    };
    let btn = egui::Button::new(egui::RichText::new(text).size(14.5).strong().color(text_col))
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(10));
    ui.add_sized([ui.available_width(), 38.0], btn)
}

pub fn dropzone_frame(p: Palette, dragging_over: bool) -> egui::Frame {
    let (fill, stroke_col, stroke_w) = if dragging_over {
        (p.bg_elevated, p.accent_fg, 2.0)
    } else {
        (p.bg_card, p.border_subtle, p.card_stroke_width)
    };
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(stroke_w, stroke_col))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::symmetric(20, 20))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn srgb_channel(c: u8) -> f64 {
        let v = c as f64 / 255.0;
        if v <= 0.03928 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }

    fn relative_luminance(c: Color32) -> f64 {
        0.2126 * srgb_channel(c.r()) + 0.7152 * srgb_channel(c.g()) + 0.0722 * srgb_channel(c.b())
    }

    fn contrast_ratio(a: Color32, b: Color32) -> f64 {
        let l1 = relative_luminance(a);
        let l2 = relative_luminance(b);
        let (hi, lo) = if l1 > l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn palettes_meet_wcag_aa_contrast() {
        for mode in ThemeMode::all() {
            let p = palette(mode);
            assert!(
                contrast_ratio(p.text_primary, p.bg_card) >= 7.0,
                "{mode:?} primary text contrast on card"
            );
            assert!(
                contrast_ratio(p.text_secondary, p.bg_card) >= 4.5,
                "{mode:?} secondary text contrast on card"
            );
            assert!(
                contrast_ratio(p.accent_on_fill, p.accent_fill) >= 4.5,
                "{mode:?} accent button contrast"
            );
            assert!(
                contrast_ratio(p.success_on_fill, p.success_fill) >= 4.5,
                "{mode:?} success button contrast"
            );
            assert!(
                contrast_ratio(p.danger_on_fill, p.danger_fill) >= 4.5,
                "{mode:?} danger button contrast"
            );
        }
    }
}
