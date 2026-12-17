use eframe::egui::{self, Button, Color32, FontId, RichText, Stroke, TextStyle, Ui, vec2};

pub const NAVY: Color32 = Color32::from_rgb(16, 32, 53);
pub const INK: Color32 = Color32::from_rgb(30, 49, 72);
pub const MUTED: Color32 = Color32::from_rgb(85, 104, 125);
pub const LINE: Color32 = Color32::from_rgb(213, 222, 232);
pub const CANVAS: Color32 = Color32::from_rgb(233, 238, 244);
pub const TEAL: Color32 = Color32::from_rgb(0, 122, 113);
pub const MINT: Color32 = Color32::from_rgb(73, 226, 201);
pub const PALE: Color32 = Color32::from_rgb(222, 247, 242);
pub const RED: Color32 = Color32::from_rgb(174, 53, 62);
pub const AMBER: Color32 = Color32::from_rgb(148, 81, 0);

pub fn configure(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Light);
    ctx.options_mut(|o| o.zoom_with_keyboard = false);
    ctx.style_mut(|s| {
        s.spacing.item_spacing = vec2(8., 8.);
        s.spacing.button_padding = vec2(11., 6.);
        s.spacing.interact_size.y = 28.;
        s.text_styles
            .insert(TextStyle::Body, FontId::proportional(14.));
        s.text_styles
            .insert(TextStyle::Button, FontId::proportional(14.));
        s.text_styles
            .insert(TextStyle::Heading, FontId::proportional(20.));
        let v = &mut s.visuals;
        v.panel_fill = Color32::WHITE;
        v.window_fill = Color32::WHITE;
        v.window_stroke = Stroke::new(1_f32, LINE);
        v.widgets.noninteractive.bg_stroke = v.window_stroke;
        v.widgets.noninteractive.fg_stroke.color = INK;
        v.selection.bg_fill = PALE;
        v.selection.stroke = Stroke::new(1.5_f32, TEAL);
        v.hyperlink_color = TEAL;
        v.interact_cursor = Some(egui::CursorIcon::PointingHand);
        for w in [
            &mut v.widgets.inactive,
            &mut v.widgets.active,
            &mut v.widgets.hovered,
            &mut v.widgets.open,
        ] {
            w.corner_radius = 5.into();
            w.bg_stroke = Stroke::new(1_f32, TEAL);
            w.weak_bg_fill = PALE;
            w.fg_stroke.color = INK;
            w.expansion = 0.;
        }
        v.widgets.inactive.weak_bg_fill = Color32::from_rgb(247, 249, 252);
        v.widgets.inactive.bg_stroke = Stroke::new(1_f32, LINE);
    });
}

pub fn primary(text: &str) -> Button<'_> {
    Button::new(RichText::new(text).color(Color32::WHITE).strong())
        .fill(TEAL)
        .stroke(Stroke::NONE)
        .min_size(vec2(104., 34.))
}

pub fn section(ui: &mut Ui, text: &str) {
    ui.add_space(5.);
    ui.label(RichText::new(text).size(11.5).color(TEAL).strong());
}

pub fn hint(text: impl Into<String>) -> RichText {
    RichText::new(text).size(13.).color(MUTED)
}

// Small stacked pages, also used for the native window/taskbar icon.
pub fn icon() -> egui::IconData {
    let mut rgba = Vec::with_capacity(32 * 32 * 4);
    for y in 0..32 {
        for x in 0..32 {
            let pixel = match (x, y) {
                (12..=20, 9..=10 | 13..=14) | (12..=17, 17..=18) => TEAL,
                (9..=24, 5..=22) => Color32::WHITE,
                (7..=23, 7..=24) => NAVY,
                (5..=20, 9..=26) => MINT,
                _ => NAVY,
            };
            rgba.extend(pixel.to_array());
        }
    }
    egui::IconData {
        rgba,
        width: 32,
        height: 32,
    }
}
