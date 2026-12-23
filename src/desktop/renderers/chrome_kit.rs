//! Shared viewer chrome primitives: copy feedback button, pills, and segmented controls.

use crate::desktop::{
    design,
    theme::{self, Palette},
};
use eframe::egui::{self, Color32, CursorIcon, Response, RichText, Stroke, Ui};

/// Compact Copy button with an automatic 1.4-second `"Copied ✓"` confirmation state.
pub fn copy_button_with_feedback(
    ui: &mut Ui,
    id: egui::Id,
    label: &str,
    text_to_copy: &str,
    p: Palette,
) -> Response {
    let now = ui.input(|i| i.time);
    let until = ui.data(|d| d.get_temp::<f64>(id)).unwrap_or(0.0);
    let copied = now < until;
    if copied {
        let remaining_ms = ((until - now) * 1000.0).clamp(50.0, 1500.0) as u64;
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(remaining_ms));
    }
    let text = if copied {
        design::semibold("Copied ✓", theme::SMALL_TEXT).color(p.ink(theme::GREEN))
    } else {
        design::medium(label, theme::SMALL_TEXT)
    };
    let resp = ui
        .add(
            egui::Button::new(text)
                .small()
                .corner_radius(theme::RADIUS_SM),
        )
        .on_hover_cursor(CursorIcon::PointingHand);
    if resp.clicked() {
        ui.ctx().copy_text(text_to_copy.to_owned());
        ui.data_mut(|d| d.insert_temp(id, now + 1.4_f64));
    }
    resp
}

/// Semantic tinted badge pill with WCAG-calibrated ink contrast.
pub fn tinted_pill(ui: &mut Ui, label: &str, tone: Color32, p: Palette) -> Response {
    let tint = p.ink(tone);
    let fill = tint.gamma_multiply(0.11_f32);
    let fg = p.ink_on(tone, fill);
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.75_f32, tint.gamma_multiply(0.30_f32)))
        .corner_radius(theme::RADIUS_XS)
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(design::mono_bold(label, theme::CAPTION_TEXT).color(fg))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .selectable(false),
            );
        })
        .response
}

/// Neutral plinth-filled metadata pill with hairline frame.
pub fn neutral_pill(ui: &mut Ui, label: &str, p: Palette) -> Response {
    neutral_pill_colored(ui, label, p.muted, p)
}

/// Neutral plinth-filled metadata pill with hairline frame and explicit ink color.
pub fn neutral_pill_colored(ui: &mut Ui, text: &str, color: Color32, p: theme::Palette) -> Response {
    egui::Frame::new()
        .fill(p.plinth)
        .stroke(Stroke::new(0.75_f32, p.hairline))
        .corner_radius(theme::RADIUS_XS)
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(text)
                        .monospace()
                        .size(theme::CAPTION_TEXT)
                        .color(p.ink_on(color, p.plinth)),
                )
                .wrap_mode(egui::TextWrapMode::Extend)
                .selectable(false),
            );
        })
        .response
}

/// Compact segmented toggle / mode button for viewer toolbars and header strips.
pub fn compact_seg_button(ui: &mut Ui, label: &str, active: bool, p: Palette) -> Response {
    let fill = if active {
        p.selection
    } else {
        Color32::TRANSPARENT
    };
    let fg = if active {
        p.ink_on(p.accent, fill)
    } else {
        p.muted
    };
    let rt = if active {
        design::semibold(label, theme::SMALL_TEXT).color(fg)
    } else {
        design::medium(label, theme::SMALL_TEXT).color(fg)
    };
    let mut btn = egui::Button::new(rt)
        .small()
        .corner_radius(theme::RADIUS_XS)
        .wrap_mode(egui::TextWrapMode::Extend);
    if active {
        btn = btn
            .fill(fill)
            .stroke(Stroke::new(0.75_f32, p.accent.gamma_multiply(0.45_f32)));
    } else {
        btn = btn.frame_when_inactive(false);
    }
    ui.add(btn).on_hover_cursor(CursorIcon::PointingHand)
}

/// Warm honey amber tint for truncation, partial-parse, and display-cap chips and badges.
pub const AMBER_TONE: Color32 = theme::AMBER;

/// Slim always-visible amber honesty banner for truncation, partial parses, and display caps.
pub fn amber_notice_banner(ui: &mut Ui, message: &str) {
    let dark = ui.visuals().dark_mode;
    let p = theme::palette(ui);
    let fill = p
        .amber
        .gamma_multiply(if dark { 0.16_f32 } else { 0.12_f32 });
    let surface = p.panel.blend(fill);
    let ink = p.ink_on(p.amber, surface);
    let resp = egui::Frame::new()
        .fill(surface)
        .stroke(Stroke::NONE)
        .inner_margin(egui::Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width().max(1.0_f32));
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                let badge_fill = p
                    .amber
                    .gamma_multiply(if dark { 0.28_f32 } else { 0.22_f32 });
                let badge_surface = surface.blend(badge_fill);
                egui::Frame::new()
                    .fill(badge_surface)
                    .stroke(Stroke::new(0.75_f32, p.amber.gamma_multiply(0.50_f32)))
                    .corner_radius(theme::RADIUS_XS)
                    .inner_margin(egui::Margin::symmetric(4, 0))
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                design::mono_bold("!", theme::CAPTION_TEXT)
                                    .color(p.ink_on(p.amber, badge_surface)),
                            )
                            .selectable(false),
                        );
                    });
                ui.add(
                    egui::Label::new(design::medium(message, theme::SMALL_TEXT).color(ink))
                        .truncate(),
                )
                .on_hover_text(message);
            });
        })
        .response;
    let r = resp.rect;
    ui.painter().line_segment(
        [
            egui::pos2(r.left(), r.bottom() - 0.5_f32),
            egui::pos2(r.right(), r.bottom() - 0.5_f32),
        ],
        Stroke::new(0.85_f32, p.amber.gamma_multiply(0.42_f32)),
    );
}
