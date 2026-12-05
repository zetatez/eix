//! One restrained dark palette and one place that installs it.
//!
//! Every colour, radius and spacing value the workbench draws comes from here,
//! so the rail, the conversation and the settings page share a hierarchy
//! instead of each inventing its own grey. The palette is a generic
//! "terminal-under-glass" scheme — deep neutral surfaces, one cool accent — not
//! a copy of any product's assets.

use eframe::egui;

/// Deepest surface: the window behind the content.
pub const BG: egui::Color32 = egui::Color32::from_rgb(0x0E, 0x10, 0x14);
/// Navigation rail and top bar.
pub const SURFACE: egui::Color32 = egui::Color32::from_rgb(0x15, 0x18, 0x1E);
/// Cards, the composer, list rows.
pub const CARD: egui::Color32 = egui::Color32::from_rgb(0x1B, 0x1F, 0x27);
/// Hovered card.
pub const CARD_HOVER: egui::Color32 = egui::Color32::from_rgb(0x23, 0x28, 0x33);
/// One step brighter than a card, for chips and inputs.
pub const RAISED: egui::Color32 = egui::Color32::from_rgb(0x26, 0x2C, 0x38);
pub const BORDER: egui::Color32 = egui::Color32::from_rgb(0x2A, 0x30, 0x3C);
pub const TEXT: egui::Color32 = egui::Color32::from_rgb(0xE6, 0xE9, 0xEF);
pub const MUTED: egui::Color32 = egui::Color32::from_rgb(0xA8, 0xB0, 0xBE);
pub const DIM: egui::Color32 = egui::Color32::from_rgb(0x74, 0x7D, 0x8D);
/// The single accent: selection, focus, the send button, status dots.
pub const ACCENT: egui::Color32 = egui::Color32::from_rgb(0x6E, 0x9B, 0xFF);
pub const ACCENT_SOFT: egui::Color32 = egui::Color32::from_rgb(0x1D, 0x2A, 0x46);
pub const SUCCESS: egui::Color32 = egui::Color32::from_rgb(0x4A, 0xD1, 0x9A);
pub const WARNING: egui::Color32 = egui::Color32::from_rgb(0xE8, 0xB3, 0x5A);
pub const DANGER: egui::Color32 = egui::Color32::from_rgb(0xEF, 0x7A, 0x7A);

/// Corner radius shared by cards, rows and inputs.
pub const RADIUS: u8 = 10;
/// Padding inside a card.
pub const CARD_PAD: i8 = 12;

/// Body size before the user's text-scale multiplier.
pub const BODY_POINT_SIZE: f32 = 15.0;

/// Install the palette and density. Rebuilt from defaults each call so a
/// repeated application cannot compound the scale.
pub fn apply(ctx: &egui::Context, scale: f32, compact: bool) {
    let mut style = egui::Style::default();
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG;
    visuals.window_fill = SURFACE;
    visuals.extreme_bg_color = BG;
    visuals.faint_bg_color = CARD;
    visuals.code_bg_color = CARD;
    visuals.override_text_color = Some(TEXT);
    visuals.hyperlink_color = ACCENT;
    visuals.window_corner_radius = egui::CornerRadius::same(RADIUS);
    visuals.menu_corner_radius = egui::CornerRadius::same(RADIUS);
    visuals.selection = egui::style::Selection {
        bg_fill: ACCENT_SOFT,
        stroke: egui::Stroke::new(1.0, ACCENT),
    };

    let widgets = &mut visuals.widgets;
    for widget in [
        &mut widgets.noninteractive,
        &mut widgets.inactive,
        &mut widgets.hovered,
        &mut widgets.active,
        &mut widgets.open,
    ] {
        widget.corner_radius = egui::CornerRadius::same(RADIUS);
        widget.bg_stroke = egui::Stroke::NONE;
        widget.fg_stroke = egui::Stroke::new(1.0, TEXT);
    }
    widgets.noninteractive.bg_fill = egui::Color32::TRANSPARENT;
    widgets.noninteractive.weak_bg_fill = egui::Color32::TRANSPARENT;
    widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, MUTED);
    widgets.inactive.bg_fill = CARD;
    widgets.inactive.weak_bg_fill = CARD;
    widgets.hovered.bg_fill = CARD_HOVER;
    widgets.hovered.weak_bg_fill = CARD_HOVER;
    widgets.hovered.bg_stroke = egui::Stroke::new(1.0, BORDER);
    widgets.active.bg_fill = ACCENT_SOFT;
    widgets.active.weak_bg_fill = ACCENT_SOFT;
    widgets.active.bg_stroke = egui::Stroke::new(1.0, ACCENT);
    widgets.open.bg_fill = CARD;
    widgets.open.weak_bg_fill = CARD;
    style.visuals = visuals;

    style.text_styles.insert(
        egui::TextStyle::Body,
        egui::FontId::proportional(BODY_POINT_SIZE),
    );
    style.text_styles.insert(
        egui::TextStyle::Button,
        egui::FontId::proportional(BODY_POINT_SIZE),
    );
    style
        .text_styles
        .insert(egui::TextStyle::Heading, egui::FontId::proportional(19.0));
    for font in style.text_styles.values_mut() {
        font.size = (font.size * scale).max(6.0);
    }
    if compact {
        style.spacing.item_spacing = egui::vec2(6.0, 5.0);
        style.spacing.button_padding = egui::vec2(8.0, 4.0);
        style.spacing.interact_size.y = 30.0;
    } else {
        // Touch targets: 38 pt rows are comfortable for a thumb on a handheld.
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(10.0, 6.0);
        style.spacing.interact_size.y = 38.0;
    }
    ctx.set_style(style);
}

/// A rounded surface used for the top bar chips, cards and the composer.
///
/// Returns whatever the closure produced, so a card wrapping a `TextEdit` can
/// hand back that widget's response.
pub fn card<R>(
    ui: &mut egui::Ui,
    fill: egui::Color32,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    egui::Frame::new()
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, BORDER))
        .corner_radius(egui::CornerRadius::same(RADIUS))
        .inner_margin(egui::Margin::same(CARD_PAD))
        .show(ui, add_contents)
        .inner
}

/// A small status chip: coloured dot plus label, on the accent-soft surface.
pub fn chip(ui: &mut egui::Ui, colour: egui::Color32, label: &str) {
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        egui::FontId::proportional(
            11.5 * (ui.style().text_styles[&egui::TextStyle::Body].size / BODY_POINT_SIZE),
        ),
        MUTED,
    );
    let dot = 7.0;
    let pad = egui::vec2(9.0, 4.0);
    let size = egui::vec2(
        galley.size().x + dot + 6.0 + pad.x * 2.0,
        galley.size().y + pad.y * 2.0,
    );
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter()
        .rect_filled(rect, egui::CornerRadius::same(9), ACCENT_SOFT);
    let centre = egui::pos2(rect.left() + pad.x + dot / 2.0, rect.center().y);
    ui.painter().circle_filled(centre, dot / 2.0, colour);
    ui.painter().galley(
        egui::pos2(
            centre.x + dot / 2.0 + 6.0,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        MUTED,
    );
}

/// One thread row: a full-width card that highlights when it is the open
/// thread, with the daemon's own state word as a badge on the right.
///
/// Returns the click response for the whole card so the caller decides what
/// opening means; the row owns no navigation state. The state word is whatever
/// the daemon said — "unknown" when it said nothing.
pub fn session_row(ui: &mut egui::Ui, title: &str, state: &str, selected: bool) -> egui::Response {
    let fill = if selected { ACCENT_SOFT } else { CARD };
    let stroke = if selected {
        egui::Stroke::new(1.0, ACCENT)
    } else {
        egui::Stroke::new(1.0, BORDER)
    };
    let card = egui::Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(egui::CornerRadius::same(RADIUS))
        .inner_margin(egui::Margin::symmetric(CARD_PAD, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.add(
                    egui::Label::new(egui::RichText::new(title).size(13.0).color(if selected {
                        TEXT
                    } else {
                        MUTED
                    }))
                    .wrap()
                    .sense(egui::Sense::click()),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new(state).size(10.5).color(DIM));
                });
            })
        });
    // The whole card is the target, not just the title text: a thumb aims at
    // the row, and the badge must not swallow the click.
    ui.interact(
        card.response.rect,
        ui.id().with(("thread", title)),
        egui::Sense::click(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The accent is used sparingly: the palette must stay dark and only one
    /// colour may carry emphasis. This pins the values a restyle would drift.
    #[test]
    fn the_palette_is_dark_with_a_single_accent() {
        let luminance = |c: egui::Color32| {
            0.2126 * f32::from(c.r()) + 0.7152 * f32::from(c.g()) + 0.0722 * f32::from(c.b())
        };
        assert!(luminance(BG) < 30.0, "background is not dark");
        assert!(luminance(SURFACE) < luminance(BG) + 20.0);
        assert!(
            luminance(TEXT) > 200.0,
            "body text must read on the dark surface"
        );
        assert!(luminance(MUTED) > 140.0 && luminance(MUTED) < 210.0);
        // The accent is the only saturated hue: blue leads red by a clear margin.
        assert!(f32::from(ACCENT.b()) > f32::from(ACCENT.r()) + 60.0);
        assert_eq!(RADIUS, 10);
    }

    /// Applying twice with one scale must not compound the font size — the
    /// earlier bug scaled the already-scaled style on every frame.
    #[test]
    fn applying_a_appearance_twice_is_idempotent() {
        let ctx = egui::Context::default();
        apply(&ctx, 1.25, false);
        let first = ctx.style().text_styles[&egui::TextStyle::Body].size;
        apply(&ctx, 1.25, false);
        let second = ctx.style().text_styles[&egui::TextStyle::Body].size;
        assert_eq!(first, second);
        assert!((first - 15.0 * 1.25).abs() < 0.01);
    }
}
