//! Color themes and the overall look of the app.

use eframe::egui::{self, Color32, CornerRadius, FontId, Stroke, TextStyle, Theme, vec2};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Palette {
    pub dark: bool,
    pub bg: [u8; 3],
    pub panel: [u8; 3],
    pub card: [u8; 3],
    pub text: [u8; 3],
    pub accent: [u8; 3],
}

pub const THEMES: &[(&str, Palette)] = &[
    ("Dark", Palette { dark: true, bg: [16, 17, 20], panel: [24, 25, 30], card: [36, 38, 45], text: [226, 228, 234], accent: [99, 140, 255] }),
    ("Light", Palette { dark: false, bg: [236, 238, 242], panel: [248, 249, 251], card: [255, 255, 255], text: [28, 30, 36], accent: [52, 100, 230] }),
    ("Midnight", Palette { dark: true, bg: [9, 13, 26], panel: [15, 21, 40], card: [26, 34, 60], text: [214, 222, 245], accent: [130, 110, 255] }),
    ("OLED", Palette { dark: true, bg: [0, 0, 0], panel: [8, 8, 8], card: [24, 24, 24], text: [235, 235, 235], accent: [255, 255, 255] }),
    ("Sepia", Palette { dark: false, bg: [232, 220, 196], panel: [244, 234, 213], card: [251, 244, 228], text: [68, 52, 36], accent: [165, 98, 45] }),
    ("Forest", Palette { dark: true, bg: [14, 22, 18], panel: [20, 31, 25], card: [31, 46, 38], text: [218, 232, 222], accent: [92, 196, 128] }),
    ("Rose", Palette { dark: true, bg: [24, 15, 20], panel: [34, 21, 29], card: [52, 32, 44], text: [244, 224, 234], accent: [245, 112, 160] }),
    ("Frost", Palette { dark: true, bg: [36, 41, 51], panel: [46, 52, 64], card: [59, 66, 82], text: [229, 233, 240], accent: [136, 192, 208] }),
    ("Sunset", Palette { dark: true, bg: [26, 18, 14], panel: [36, 25, 19], card: [54, 38, 29], text: [245, 228, 214], accent: [255, 146, 72] }),
];

fn c([r, g, b]: [u8; 3]) -> Color32 {
    Color32::from_rgb(r, g, b)
}

fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()))
}

/// Text color that stays readable on top of `bg`.
pub fn on(bg: Color32) -> Color32 {
    let luma = 0.299 * bg.r() as f32 + 0.587 * bg.g() as f32 + 0.114 * bg.b() as f32;
    if luma > 150.0 { Color32::from_rgb(20, 20, 24) } else { Color32::WHITE }
}

pub fn apply(ctx: &egui::Context, p: &Palette) {
    let (bg, panel, card, text, accent) = (c(p.bg), c(p.panel), c(p.card), c(p.text), c(p.accent));
    let mut v = if p.dark { egui::Visuals::dark() } else { egui::Visuals::light() };
    v.override_text_color = Some(text);
    v.panel_fill = panel;
    v.window_fill = panel;
    v.extreme_bg_color = bg;
    v.faint_bg_color = card;
    v.text_edit_bg_color = Some(bg);
    v.hyperlink_color = accent;
    v.window_stroke = Stroke::new(1.0, mix(panel, text, 0.12));
    v.window_corner_radius = CornerRadius::same(12);
    v.menu_corner_radius = CornerRadius::same(10);
    v.selection.bg_fill = mix(panel, accent, 0.55);
    v.selection.stroke = Stroke::new(1.5, accent);
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = panel;
    w.noninteractive.weak_bg_fill = panel;
    w.noninteractive.bg_stroke = Stroke::new(1.0, mix(panel, text, 0.10));
    w.noninteractive.fg_stroke = Stroke::new(1.0, text);
    for (s, t) in [(&mut w.inactive, 0.0), (&mut w.hovered, 0.10), (&mut w.active, 0.25), (&mut w.open, 0.10)] {
        let fill = mix(card, accent, t);
        s.bg_fill = fill;
        s.weak_bg_fill = fill;
        s.bg_stroke = if t > 0.0 { Stroke::new(1.0, mix(card, accent, 0.6)) } else { Stroke::NONE };
        s.fg_stroke = Stroke::new(1.5, text);
        s.corner_radius = CornerRadius::same(8);
        s.expansion = 0.0;
    }
    for theme in [Theme::Dark, Theme::Light] {
        ctx.set_visuals_of(theme, v.clone());
    }
    ctx.set_theme(if p.dark { Theme::Dark } else { Theme::Light });
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = vec2(8.0, 7.0);
        s.spacing.button_padding = vec2(10.0, 5.0);
        s.spacing.interact_size.y = 26.0;
        s.text_styles.insert(TextStyle::Body, FontId::proportional(15.0));
        s.text_styles.insert(TextStyle::Button, FontId::proportional(15.0));
        s.text_styles.insert(TextStyle::Heading, FontId::proportional(24.0));
        s.text_styles.insert(TextStyle::Small, FontId::proportional(12.0));
    });
}

/// A filled pill button in the accent color, for the main action on a screen.
pub fn primary(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let accent = ui.visuals().selection.stroke.color;
    ui.add(egui::Button::new(egui::RichText::new(text).color(on(accent)).strong()).fill(accent).corner_radius(14))
}
