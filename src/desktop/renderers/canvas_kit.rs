//! Shared HUD and scale-bar helpers for canvas-based file renderers.

use crate::desktop::{design, theme::Palette};
use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, Pos2, Rect, Response, RichText, Sense, Stroke, Ui,
    Vec2,
};

#[inline]
fn hud_bg(p: Palette) -> Color32 {
    Color32::from_rgba_unmultiplied(
        p.panel.r(),
        p.panel.g(),
        p.panel.b(),
        if p.dark { 224 } else { 236 },
    )
}

#[inline]
fn hud_border(p: Palette) -> Color32 {
    Color32::from_rgba_unmultiplied(
        p.border.r(),
        p.border.g(),
        p.border.b(),
        if p.dark { 200 } else { 210 },
    )
}

#[inline]
fn hud_active_bg(p: Palette) -> Color32 {
    Color32::from_rgba_unmultiplied(
        p.accent.r(),
        p.accent.g(),
        p.accent.b(),
        if p.dark { 38 } else { 28 },
    )
}

/// Compact borderless button styled for floating canvas glass HUD capsules.
pub fn hud_btn(ui: &mut Ui, label: &str, active: bool, p: Palette) -> Response {
    hud_btn_enabled(ui, label, active, true, p)
}

/// Compact borderless HUD button with explicit enabled/disabled state.
pub fn hud_btn_enabled(
    ui: &mut Ui,
    label: &str,
    active: bool,
    enabled: bool,
    p: Palette,
) -> Response {
    let bg = hud_bg(p);
    let active_bg = hud_active_bg(p);
    let fg = if !enabled {
        p.ink_on(p.muted, bg).gamma_multiply(0.55_f32)
    } else if active {
        p.ink_on(p.accent, active_bg)
    } else {
        p.ink_on(p.text, bg)
    };
    let rt = if active && enabled {
        design::semibold(label, 11.0_f32).color(fg)
    } else {
        design::medium(label, 11.0_f32).color(fg)
    };
    let resp = ui.add_enabled(
        enabled,
        egui::Button::new(rt)
            .fill(if active && enabled {
                active_bg
            } else {
                Color32::TRANSPARENT
            })
            .stroke(Stroke::NONE)
            .corner_radius(CornerRadius::same(5))
            .min_size(Vec2::new(18.0_f32, 20.0_f32)),
    );
    if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// Subtle vertical hairline separator between control groups inside a floating HUD capsule.
pub fn hud_divider(ui: &mut Ui, p: Palette) {
    glass_hud_divider(ui, hud_border(p));
}

/// Compact borderless HUD button with explicit color, active fill, and font style
/// (shared across floating glass HUD capsules in PDF, Visual, and Animation viewers).
pub fn glass_hud_btn(
    ui: &mut Ui,
    label: &str,
    color: Color32,
    active: bool,
    active_bg: Color32,
    mono: bool,
) -> Response {
    glass_hud_btn_sized(ui, label, 11.0_f32, color, true, active, active_bg, mono)
}

/// Compact borderless HUD button with explicit font size, enabled state, color,
/// active fill, and monospace toggle.
#[allow(clippy::too_many_arguments)]
pub fn glass_hud_btn_sized(
    ui: &mut Ui,
    label: &str,
    font_size: f32,
    color: Color32,
    enabled: bool,
    active: bool,
    active_bg: Color32,
    mono: bool,
) -> Response {
    let rt = if mono {
        if active {
            design::mono_bold(label, font_size).color(color)
        } else {
            RichText::new(label)
                .monospace()
                .size(font_size)
                .color(color)
        }
    } else if active {
        design::semibold(label, font_size).color(color)
    } else {
        design::medium(label, font_size).color(color)
    };
    let resp = ui.add_enabled(
        enabled,
        egui::Button::new(rt)
            .fill(if active && enabled {
                active_bg
            } else {
                Color32::TRANSPARENT
            })
            .stroke(Stroke::NONE)
            .corner_radius(CornerRadius::same(5))
            .min_size(Vec2::new(18.0_f32, 20.0_f32)),
    );
    if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// Subtle vertical hairline separator between control groups using an explicit border color.
pub fn glass_hud_divider(ui: &mut Ui, border: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(5.0_f32, 16.0_f32), Sense::hover());
    if ui.is_rect_visible(rect) {
        let x = rect.center().x;
        ui.painter().line_segment(
            [
                egui::pos2(x, rect.top() + 2.5_f32),
                egui::pos2(x, rect.bottom() - 2.5_f32),
            ],
            Stroke::new(1.0_f32, border.gamma_multiply(0.75_f32)),
        );
    }
}

/// Unified visual tokens for translucent floating canvas glass HUD capsules
/// across Visual (SVG/raster), PDF, 3D Mesh, and fallback Image previewers.
#[derive(Clone, Copy, Debug)]
pub struct GlassHudPalette {
    pub bg: Color32,
    pub border: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub active_bg: Color32,
    pub hover_bg: Color32,
}

/// Build unified glass HUD colors keyed strictly to dark vs light glass polarity
/// (`dark == true` renders dark-glass in dark mode regardless of specimen paper mat).
pub fn floating_glass_hud_palette(dark: bool, p: Palette) -> GlassHudPalette {
    if dark {
        GlassHudPalette {
            bg: Color32::from_rgba_unmultiplied(22, 24, 28, 226),
            border: Color32::from_rgba_unmultiplied(92, 96, 106, 180),
            text: Color32::from_rgb(238, 236, 230),
            muted: Color32::from_rgb(164, 166, 172),
            accent: p.accent,
            active_bg: Color32::from_rgba_unmultiplied(
                p.accent.r(),
                p.accent.g(),
                p.accent.b(),
                36,
            ),
            hover_bg: Color32::from_rgba_unmultiplied(255, 252, 246, 24),
        }
    } else {
        GlassHudPalette {
            bg: Color32::from_rgba_unmultiplied(250, 248, 242, 236),
            border: Color32::from_rgba_unmultiplied(166, 162, 152, 195),
            text: Color32::from_rgb(34, 35, 32),
            muted: Color32::from_rgb(96, 97, 90),
            accent: p.accent,
            active_bg: Color32::from_rgba_unmultiplied(
                p.accent.r(),
                p.accent.g(),
                p.accent.b(),
                28,
            ),
            hover_bg: Color32::from_rgba_unmultiplied(34, 32, 28, 18),
        }
    }
}

/// Unified floating glass HUD capsule frame (`CornerRadius::same(8)`, dark-glass in dark mode).
pub fn floating_glass_hud_frame(dark: bool, p: Palette) -> egui::Frame {
    let g = floating_glass_hud_palette(dark, p);
    egui::Frame::new()
        .fill(g.bg)
        .stroke(Stroke::new(1.0_f32, g.border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(8, 3))
}

/// Apply borderless glass hover/active fills inside a floating HUD scope.
pub fn apply_glass_hud_widget_visuals(ui: &mut Ui, g: &GlassHudPalette) {
    let w = &mut ui.visuals_mut().widgets;
    w.hovered.weak_bg_fill = g.hover_bg;
    w.hovered.bg_fill = g.hover_bg;
    w.hovered.bg_stroke = Stroke::NONE;
    w.active.weak_bg_fill = g.active_bg;
    w.active.bg_fill = g.active_bg;
    w.active.bg_stroke = Stroke::NONE;
}

/// Fetch or lazily upload the shared 2×2 repeating checkerboard backdrop texture.
fn checkerboard_texture_id(ctx: &egui::Context) -> egui::TextureId {
    let id = egui::Id::new("visual-checkerboard-2x2-tex");
    if let Some(tex_id) = ctx.data(|d| d.get_temp::<egui::TextureHandle>(id).map(|h| h.id())) {
        return tex_id;
    }
    // Mid-tone neutral grays ensure both #000 and #FFF transparent strokes stay legible.
    const PIXELS: [u8; 16] = [
        154, 158, 164, 255, // (0, 0) light
        116, 120, 126, 255, // (1, 0) dark
        116, 120, 126, 255, // (0, 1) dark
        154, 158, 164, 255, // (1, 1) light
    ];
    let image = egui::ColorImage::from_rgba_unmultiplied([2, 2], &PIXELS);
    let handle = ctx.load_texture(
        "visual-checkerboard-2x2",
        image,
        egui::TextureOptions::NEAREST_REPEAT,
    );
    let tex_id = handle.id();
    ctx.data_mut(|d| d.insert_temp(id, handle));
    tex_id
}

/// Paint a crisp neutral mid-tone transparency checkerboard in a single textured GPU quad.
pub fn paint_checkerboard(
    ctx: &egui::Context,
    painter: &egui::Painter,
    visible: Rect,
    origin: Pos2,
) {
    let tex_id = checkerboard_texture_id(ctx);
    let period = 24.0_f32; // 2×2 texels at 12 pt per checker cell
    let u0_raw = (visible.left() - origin.x) / period;
    let v0_raw = (visible.top() - origin.y) / period;
    let u_shift = u0_raw.floor();
    let v_shift = v0_raw.floor();
    let uv = Rect::from_min_max(
        egui::pos2(u0_raw - u_shift, v0_raw - v_shift),
        egui::pos2(
            (visible.right() - origin.x) / period - u_shift,
            (visible.bottom() - origin.y) / period - v_shift,
        ),
    );
    painter.image(tex_id, visible, uv, Color32::WHITE);
}

/// Choose a clean engineering scale-bar step in millimeters and its exact pixel width
/// closest to `target_px`, given the viewport scale in `mm_per_px`.
///
/// Returns `(step_mm, bar_px)`, or `(0.0, 0.0)` for non-positive/non-finite inputs.
pub fn nice_scale_bar_mm(mm_per_px: f32, target_px: f32) -> (f32, f32) {
    if !mm_per_px.is_finite()
        || mm_per_px <= 0.0_f32
        || !target_px.is_finite()
        || target_px <= 0.0_f32
    {
        return (0.0_f32, 0.0_f32);
    }
    let raw_mm = (mm_per_px * target_px).max(1e-6_f32);
    let exp = raw_mm.log10().floor();
    let pow10 = 10.0_f32.powf(exp);
    const MANTISSAS: [f32; 6] = [0.5_f32, 1.0_f32, 2.0_f32, 2.5_f32, 5.0_f32, 10.0_f32];
    let mut best_mm = pow10;
    let mut best_px = best_mm / mm_per_px;
    let mut best_err = (best_px - target_px).abs();
    for &m in &MANTISSAS {
        let cand_mm = m * pow10;
        let cand_px = cand_mm / mm_per_px;
        let err = (cand_px - target_px).abs();
        if err < best_err {
            best_mm = cand_mm;
            best_px = cand_px;
            best_err = err;
        }
    }
    (best_mm, best_px)
}

/// Format a scale-bar millimeter value cleanly (`µm`, `mm`, or `m`).
pub fn format_scale_mm(mm: f32) -> String {
    if !mm.is_finite() || mm <= 0.0_f32 {
        return "0 mm".to_owned();
    }
    if mm >= 1000.0_f32 {
        let meters = mm / 1000.0_f32;
        if (meters - meters.round()).abs() < 1e-4_f32 {
            format!("{meters:.0} m")
        } else {
            format!("{meters:.1} m")
        }
    } else if mm >= 1.0_f32 && (mm - mm.round()).abs() < 1e-4_f32 {
        format!("{mm:.0} mm")
    } else if mm >= 0.1_f32 {
        if (mm * 10.0_f32 - (mm * 10.0_f32).round()).abs() < 1e-4_f32 {
            format!("{mm:.1} mm")
        } else {
            format!("{mm:.2} mm")
        }
    } else if mm >= 0.01_f32 {
        format!("{mm:.2} mm")
    } else {
        let um = mm * 1000.0_f32;
        if (um - um.round()).abs() < 1e-3_f32 {
            format!("{um:.0} µm")
        } else {
            format!("{um:.1} µm")
        }
    }
}
