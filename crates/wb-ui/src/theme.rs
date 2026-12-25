//! Custom dark theme (one accent colour), reusable widgets, generated window icon.

use egui::{Color32, CornerRadius, FontFamily, FontId, Margin, RichText, Stroke, TextStyle, Vec2};

pub const BG: Color32 = Color32::from_rgb(0x15, 0x17, 0x1d);
pub const NAV_BG: Color32 = Color32::from_rgb(0x0f, 0x11, 0x16);
pub const CARD: Color32 = Color32::from_rgb(0x1f, 0x23, 0x2c);
pub const CARD_HOVER: Color32 = Color32::from_rgb(0x27, 0x2c, 0x37);
pub const TEXT: Color32 = Color32::from_rgb(0xe8, 0xeb, 0xf2);
pub const MUTED: Color32 = Color32::from_rgb(0x98, 0xa0, 0xb3);
pub const ACCENT: Color32 = Color32::from_rgb(0x6c, 0x8c, 0xff);
pub const ACCENT_DARK: Color32 = Color32::from_rgb(0x4a, 0x68, 0xe0);
pub const OK: Color32 = Color32::from_rgb(0x3e, 0xcf, 0x8e);
pub const WARN: Color32 = Color32::from_rgb(0xf5, 0xb9, 0x42);
pub const BAD: Color32 = Color32::from_rgb(0xf0, 0x6a, 0x6a);
pub const IDLE: Color32 = Color32::from_rgb(0x6b, 0x72, 0x84);

pub fn apply(ctx: &egui::Context) {
    let mut style = (*ctx.global_style()).clone();
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = CARD;
    v.extreme_bg_color = Color32::from_rgb(0x10, 0x12, 0x17);
    v.faint_bg_color = CARD;
    v.override_text_color = Some(TEXT);
    v.hyperlink_color = ACCENT;
    v.selection.bg_fill = ACCENT_DARK;
    v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    let r = CornerRadius::same(10);
    v.widgets.noninteractive.bg_fill = CARD;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0x2b, 0x30, 0x3b));
    v.widgets.noninteractive.corner_radius = r;
    v.widgets.inactive.bg_fill = Color32::from_rgb(0x2a, 0x2f, 0x3b);
    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(0x2a, 0x2f, 0x3b);
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0x4a, 0x51, 0x63));
    v.widgets.inactive.corner_radius = r;
    v.widgets.hovered.bg_fill = Color32::from_rgb(0x35, 0x3b, 0x4b);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(0x35, 0x3b, 0x4b);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT);
    v.widgets.hovered.corner_radius = r;
    v.widgets.active.bg_fill = ACCENT_DARK;
    v.widgets.active.weak_bg_fill = ACCENT_DARK;
    v.widgets.active.corner_radius = r;
    v.widgets.open.corner_radius = r;
    style.visuals = v;
    style.spacing.item_spacing = Vec2::new(12.0, 12.0);
    style.spacing.button_padding = Vec2::new(18.0, 9.0);
    style.spacing.interact_size.y = 36.0;
    style.spacing.text_edit_width = 320.0;
    style.spacing.scroll.bar_width = 8.0;
    style.text_styles = [
        (
            TextStyle::Heading,
            FontId::new(28.0, FontFamily::Proportional),
        ),
        (TextStyle::Body, FontId::new(16.0, FontFamily::Proportional)),
        (
            TextStyle::Button,
            FontId::new(16.0, FontFamily::Proportional),
        ),
        (
            TextStyle::Small,
            FontId::new(13.5, FontFamily::Proportional),
        ),
        (
            TextStyle::Monospace,
            FontId::new(14.5, FontFamily::Monospace),
        ),
    ]
    .into();
    ctx.set_global_style(style);
}

pub fn card() -> egui::Frame {
    egui::Frame::new()
        .fill(CARD)
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::same(18))
}

pub fn heading(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(28.0).strong());
}

pub fn subheading(ui: &mut egui::Ui, text: &str) {
    ui.add_space(6.0);
    ui.label(RichText::new(text).size(19.0).strong());
}

pub fn muted(text: impl Into<String>) -> RichText {
    RichText::new(text.into()).color(MUTED)
}

pub fn primary_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text).color(Color32::WHITE).strong())
        .fill(ACCENT_DARK)
        .corner_radius(CornerRadius::same(10))
        .min_size(Vec2::new(110.0, 38.0))
}

pub fn secondary_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(text)
        .corner_radius(CornerRadius::same(10))
        .min_size(Vec2::new(90.0, 38.0))
}

/// Coloured status dot followed by text, returns nothing.
pub fn dot(ui: &mut egui::Ui, colour: Color32, radius: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(radius * 2.0 + 6.0), egui::Sense::hover());
    ui.painter()
        .circle_filled(rect.center(), radius + 3.0, colour.gamma_multiply(0.25));
    ui.painter().circle_filled(rect.center(), radius, colour);
}

/// One row of the left menu. Returns true when clicked.
pub fn nav_item(ui: &mut egui::Ui, label: &str, selected: bool) -> bool {
    let size = Vec2::new(ui.available_width(), 42.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let p = ui.painter();
    if selected {
        p.rect_filled(rect, CornerRadius::same(10), CARD_HOVER);
        let bar = egui::Rect::from_min_size(
            rect.left_top() + Vec2::new(0.0, 9.0),
            Vec2::new(4.0, rect.height() - 18.0),
        );
        p.rect_filled(bar, CornerRadius::same(2), ACCENT);
    } else if resp.hovered() {
        p.rect_filled(rect, CornerRadius::same(10), CARD);
    }
    let colour = if selected { TEXT } else { MUTED };
    p.text(
        rect.left_center() + Vec2::new(18.0, 0.0),
        egui::Align2::LEFT_CENTER,
        label,
        FontId::new(16.0, FontFamily::Proportional),
        colour,
    );
    resp.clicked()
}

/// 64x64 RGBA window icon: accent rounded square with two overlapping window outlines.
pub fn icon_rgba() -> (Vec<u8>, u32, u32) {
    const N: u32 = 64;
    let mut px = vec![0u8; (N * N * 4) as usize];
    let set = |px: &mut [u8], x: u32, y: u32, c: [u8; 4]| {
        let i = ((y * N + x) * 4) as usize;
        px[i..i + 4].copy_from_slice(&c);
    };
    let rr = |x: f32, y: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32| -> bool {
        let cx = x.clamp(x0 + r, x1 - r);
        let cy = y.clamp(y0 + r, y1 - r);
        (x - cx).powi(2) + (y - cy).powi(2) <= r * r && x >= x0 && x <= x1 && y >= y0 && y <= y1
    };
    for y in 0..N {
        for x in 0..N {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            if !rr(fx, fy, 2.0, 2.0, 62.0, 62.0, 14.0) {
                continue;
            }
            let mut c = [0x4a, 0x68, 0xe0, 255];
            // back window (outline), front window (filled)
            let back =
                rr(fx, fy, 12.0, 12.0, 42.0, 38.0, 4.0) && !rr(fx, fy, 15.0, 15.0, 39.0, 35.0, 2.0);
            let front = rr(fx, fy, 24.0, 26.0, 52.0, 50.0, 4.0);
            let bar = rr(fx, fy, 24.0, 26.0, 52.0, 34.0, 3.0);
            if front {
                c = if bar {
                    [0xff, 0xff, 0xff, 255]
                } else {
                    [0xdc, 0xe4, 0xff, 255]
                };
            } else if back {
                c = [0xff, 0xff, 0xff, 200];
            }
            set(&mut px, x, y, c);
        }
    }
    (px, N, N)
}

#[cfg(test)]
mod tests {
    #[test]
    fn icon_renders_without_panicking() {
        let (px, w, h) = super::icon_rgba();
        assert_eq!(px.len(), (w * h * 4) as usize);
        assert!(px.chunks(4).any(|p| p[3] == 255));
    }
}
