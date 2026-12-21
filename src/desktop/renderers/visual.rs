//! Unified studio image canvas (`ImageCanvas`) and built-in raster & SVG renderers.

use super::{
    canvas_kit::{
        apply_glass_hud_widget_visuals, floating_glass_hud_frame, floating_glass_hud_palette,
        glass_hud_btn, glass_hud_divider, paint_checkerboard,
    },
    FileProbe, FileRenderer, MetadataChip, RenderInput, RenderProfile, RenderedView,
    RendererDescriptor, RendererGroup, RendererRegistry, ShellAction, ViewCapabilities,
    ViewCommand,
};
use crate::desktop::{
    page_view::{self, Orientation},
    theme,
};
use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, FontId, Pos2, Rect, RichText, Sense, Stroke,
    StrokeKind, Ui, UiBuilder, Vec2,
};
use std::{
    io::Cursor,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc,
    },
};

const MAX_RASTER_BYTES: u64 = 128 * 1024 * 1024;
const MAX_SVG_BYTES: u64 = 32 * 1024 * 1024;
const DOWNSCALE_PIXELS_LIMIT: u64 = 24_000_000;
const HARD_DECODE_PIXELS_LIMIT: u64 = 256_000_000;
const MIN_ZOOM: f32 = 0.10;
const MAX_ZOOM: f32 = 16.0;
const PIXEL_GRID_ZOOM_THRESHOLD: f32 = 4.0;
const SVG_RERASTER_ZOOM_THRESHOLD: f32 = 2.5;
const SVG_MAX_RASTER_DIM: u32 = 4096;

static NEXT_TEXTURE_ID: AtomicU64 = AtomicU64::new(1);

fn next_texture_name(prefix: &str) -> String {
    let id = NEXT_TEXTURE_ID.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{id}")
}

/// 3-way backdrop mat mode for the studio image canvas.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ImageBackdrop {
    /// Neutral mid-tone transparency checkerboard legible for both dark and light strokes.
    #[default]
    Checker,
    /// Archival warm paper mat.
    Paper,
    /// Deep studio dark mat.
    Dark,
}

/// Interactive viewport state for [`show`].
#[derive(Clone, Debug)]
pub struct ImageCanvasState {
    /// When true, automatically fits the specimen inside the viewport on resize.
    pub fit_mode: bool,
    /// Current scale factor in native image pixels (`1.0` = 100%, range `0.10..=16.0`).
    pub zoom: f32,
    /// Pan offset in logical screen points relative to viewport center.
    pub pan: Vec2,
    /// Active backdrop mat (`Checker` | `Paper` | `Dark`).
    pub backdrop: ImageBackdrop,
    /// Pixel grid overlay toggle (renders 1px source-pixel grid at `>= 400%` zoom).
    pub show_grid: bool,
    orientation: Orientation,
    prev_hud_rect: Option<Rect>,
    cached_zoom_pct: Option<u32>,
    cached_zoom_label: String,
    cached_dims: Option<(u32, u32)>,
    cached_dims_label: String,
    cached_dims_tip: String,
    cached_hover_px: Option<(u32, u32)>,
    cached_hover_label: String,
}

impl Default for ImageCanvasState {
    fn default() -> Self {
        Self::new()
    }
}

impl ImageCanvasState {
    pub fn new() -> Self {
        Self {
            fit_mode: true,
            zoom: 1.0,
            pan: Vec2::ZERO,
            backdrop: ImageBackdrop::Checker,
            show_grid: false,
            orientation: Orientation::Original,
            prev_hud_rect: None,
            cached_zoom_pct: None,
            cached_zoom_label: String::new(),
            cached_dims: None,
            cached_dims_label: String::new(),
            cached_dims_tip: String::new(),
            cached_hover_px: None,
            cached_hover_label: String::new(),
        }
    }

    pub fn with_backdrop(backdrop: ImageBackdrop) -> Self {
        Self {
            backdrop,
            ..Self::new()
        }
    }

    pub fn reset(&mut self) {
        self.fit_mode = true;
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
    }

    pub fn rotate_cw(&mut self) {
        self.orientation = self.orientation.rotate_cw();
        self.pan = Vec2::ZERO;
    }

    pub fn rotate_ccw(&mut self) {
        self.orientation = self.orientation.rotate_ccw();
        self.pan = Vec2::ZERO;
    }

    pub fn reset_orientation(&mut self) {
        self.orientation = Orientation::Original;
        self.pan = Vec2::ZERO;
    }

    pub fn rotation_degrees(&self) -> u16 {
        self.orientation.degrees()
    }
}

/// Render the reusable studio `ImageCanvas` widget edge-to-edge (0px top chrome) with
/// pointer-anchored zoom, clamped drag pan, 90° rotation, 3-way backdrop mat switcher,
/// optional pixel grid at `>= 400%` zoom, keyboard shortcuts, live `(x, y)` hover readout,
/// and an interactive floating translucent glass HUD capsule inside the canvas rect.
pub fn show(
    ui: &mut Ui,
    texture: &egui::TextureHandle,
    state: &mut ImageCanvasState,
    source_dims: Option<(u32, u32)>,
) -> egui::Response {
    show_impl(ui, texture, state, source_dims, None)
}

fn show_impl(
    ui: &mut Ui,
    texture: &egui::TextureHandle,
    state: &mut ImageCanvasState,
    source_dims: Option<(u32, u32)>,
    logical_size_override: Option<Vec2>,
) -> egui::Response {
    let dark = ui.visuals().dark_mode;
    let p = theme::palette(ui);
    let tex_size = texture.size_vec2();
    let display_size = logical_size_override
        .unwrap_or(tex_size)
        .max(Vec2::splat(1.0_f32));

    // Edge-to-edge viewport canvas allocation (0px top chrome).
    let (rect, mut response) = ui.allocate_exact_size(
        ui.available_size().max(egui::vec2(64.0_f32, 64.0_f32)),
        Sense::click_and_drag(),
    );

    let hud_visible = rect.width() >= 140.0_f32 && rect.height() >= 56.0_f32;
    let pad = (rect.width().min(rect.height()) * 0.035_f32).clamp(12.0_f32, 20.0_f32);
    // 10px bottom inset + 26px HUD capsule + symmetric `pad` clearance (~48–56px).
    let bottom_hud_pad = if hud_visible && rect.height() >= 160.0_f32 {
        36.0_f32 + pad
    } else {
        pad
    };
    let stage = Rect::from_min_max(
        egui::pos2(rect.left() + pad, rect.top() + pad),
        egui::pos2(
            (rect.right() - pad).max(rect.left() + pad + 1.0_f32),
            (rect.bottom() - bottom_hud_pad).max(rect.top() + pad + 1.0_f32),
        ),
    );
    let stage_center = stage.center();

    // Compute pre-shortcut fit scale from actual canvas dimensions for keyboard `+`/`-`.
    let pre_oriented = state.orientation.size(display_size);
    let pre_fit = (stage.width() / pre_oriented.x.max(1.0_f32))
        .min(stage.height() / pre_oriented.y.max(1.0_f32))
        .max(0.01_f32);
    let preview_scale = if state.fit_mode {
        pre_fit
    } else {
        state.zoom.clamp(MIN_ZOOM.min(pre_fit), MAX_ZOOM)
    };

    // Keyboard shortcuts (guarded against focused text boxes and open popups).
    let popup_open = egui::Popup::is_any_open(ui.ctx());
    if !ui.ctx().wants_keyboard_input() && !popup_open {
        let (zoom_in, zoom_out, fit_key, actual_key, grid_key, rot_ccw, rot_cw) =
            ui.input_mut(|i| {
                let zoom_in = i.consume_key(egui::Modifiers::NONE, egui::Key::Plus)
                    || i.consume_key(egui::Modifiers::SHIFT, egui::Key::Plus)
                    || i.consume_key(egui::Modifiers::NONE, egui::Key::Equals)
                    || i.consume_key(egui::Modifiers::SHIFT, egui::Key::Equals);
                let zoom_out = i.consume_key(egui::Modifiers::NONE, egui::Key::Minus)
                    || i.consume_key(egui::Modifiers::SHIFT, egui::Key::Minus);
                let fit_key = i.consume_key(egui::Modifiers::NONE, egui::Key::Num0);
                let actual_key = i.consume_key(egui::Modifiers::NONE, egui::Key::Num1);
                let grid_key = i.consume_key(egui::Modifiers::NONE, egui::Key::G);
                let rot_ccw = i.consume_key(egui::Modifiers::SHIFT, egui::Key::R);
                let rot_cw = !rot_ccw && i.consume_key(egui::Modifiers::NONE, egui::Key::R);
                (
                    zoom_in, zoom_out, fit_key, actual_key, grid_key, rot_ccw, rot_cw,
                )
            });

        if fit_key {
            state.reset();
        } else if actual_key {
            state.fit_mode = false;
            state.zoom = 1.0_f32;
            state.pan = Vec2::ZERO;
        } else if zoom_in {
            let base = if state.fit_mode { preview_scale } else { state.zoom };
            state.fit_mode = false;
            state.zoom = (base * 1.25_f32).clamp(MIN_ZOOM, MAX_ZOOM);
        } else if zoom_out {
            let base = if state.fit_mode { preview_scale } else { state.zoom };
            state.fit_mode = false;
            state.zoom = (base / 1.25_f32).clamp(MIN_ZOOM, MAX_ZOOM);
        }
        if grid_key {
            state.show_grid = !state.show_grid;
        }
        if rot_ccw {
            state.rotate_ccw();
        } else if rot_cw {
            state.rotate_cw();
        }
    }

    // Exclude floating HUD area from canvas pan, wheel zoom, double-click, and grab cursor.
    let (pointer_pos, press_origin) =
        ui.input(|i| (i.pointer.hover_pos(), i.pointer.press_origin()));
    let interact_pos = response.interact_pointer_pos();
    let hud_contains = |pos: Pos2| state.prev_hud_rect.is_some_and(|r| r.contains(pos));
    let pointer_over_hud = popup_open || pointer_pos.is_some_and(hud_contains);
    let press_in_hud = popup_open
        || press_origin.is_some_and(hud_contains)
        || interact_pos.is_some_and(hud_contains);

    if response.dragged() && !press_in_hud {
        response = response.on_hover_cursor(CursorIcon::Grabbing);
    } else if response.hovered() && !pointer_over_hud {
        response = response.on_hover_cursor(CursorIcon::Grab);
    }

    let oriented_size = state.orientation.size(display_size);
    let fit_scale = (stage.width() / oriented_size.x.max(1.0_f32))
        .min(stage.height() / oriented_size.y.max(1.0_f32))
        .max(0.01_f32);
    let min_zoom = MIN_ZOOM.min(fit_scale);

    let mut scale = if state.fit_mode {
        fit_scale
    } else {
        state.zoom.clamp(min_zoom, MAX_ZOOM)
    };

    // Drag pan (excluded when drag started on HUD).
    if response.dragged() && !press_in_hud {
        state.pan += ui.input(|i| i.pointer.delta());
    }

    // Pointer-anchored Ctrl+scroll / wheel zoom (10%..1600%, excluded over HUD).
    if response.hovered() && !pointer_over_hud {
        let (zoom_delta, scroll_y) = ui.input(|i| (i.zoom_delta(), i.smooth_scroll_delta.y));
        let wheel_factor = if (zoom_delta - 1.0_f32).abs() > 1e-4_f32 {
            zoom_delta
        } else if scroll_y.abs() > 0.01_f32 {
            (scroll_y * 0.003_f32).exp()
        } else {
            1.0_f32
        };
        if (wheel_factor - 1.0_f32).abs() > 1e-4_f32 {
            let prev_scale = scale;
            let next_scale = (prev_scale * wheel_factor).clamp(MIN_ZOOM, MAX_ZOOM);
            if let Some(cursor) = response.hover_pos() {
                let anchor = cursor - stage_center;
                let ratio = next_scale / prev_scale.max(1e-4_f32);
                state.pan = anchor * (1.0_f32 - ratio) + state.pan * ratio;
            }
            state.fit_mode = false;
            scale = next_scale;
        }
    }

    // Double-click toggles Fit / 100% (excluded over HUD).
    if response.double_clicked() && !press_in_hud && !pointer_over_hud {
        let near_fit = state.fit_mode
            || ((scale - fit_scale).abs() < 0.025_f32 * fit_scale
                && state.pan.length_sq() < 16.0_f32);
        if near_fit {
            let prev_scale = scale;
            let next_scale = 1.0_f32;
            if let Some(cursor) = response.interact_pointer_pos() {
                let anchor = cursor - stage_center;
                let ratio = next_scale / prev_scale.max(1e-4_f32);
                state.pan = anchor * (1.0_f32 - ratio) + state.pan * ratio;
            } else {
                state.pan = Vec2::ZERO;
            }
            state.fit_mode = false;
            scale = next_scale;
        } else {
            state.fit_mode = true;
            scale = fit_scale;
            state.pan = Vec2::ZERO;
        }
    }

    // Clamp pan strictly so the image can never be lost off-screen.
    let img_w = oriented_size.x * scale;
    let img_h = oriented_size.y * scale;
    let overshoot_x = 24.0_f32.min(stage.width() * 0.2_f32);
    let overshoot_y = 24.0_f32.min(stage.height() * 0.2_f32);
    let max_pan_x = ((img_w - stage.width()) * 0.5_f32 + overshoot_x)
        .max(((stage.width() - img_w) * 0.5_f32).max(0.0_f32));
    let max_pan_y = ((img_h - stage.height()) * 0.5_f32 + overshoot_y)
        .max(((stage.height() - img_h) * 0.5_f32).max(0.0_f32));
    state.pan.x = state.pan.x.clamp(-max_pan_x, max_pan_x);
    state.pan.y = state.pan.y.clamp(-max_pan_y, max_pan_y);
    state.zoom = scale;

    // Paint full-bleed viewport surround strictly with `p.plinth` so Paper mat never
    // flashbangs dark mode (Paper backing + elevation shadow stay inside specimen rect).
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, CornerRadius::ZERO, p.plinth);

    // Paint image backdrop mat strictly behind specimen bounds.
    let target = Rect::from_center_size(stage_center + state.pan, oriented_size * scale);
    let visible_target = target.intersect(rect);
    if visible_target.width() > 0.0_f32 && visible_target.height() > 0.0_f32 {
        match state.backdrop {
            ImageBackdrop::Checker => {
                paint_checkerboard(ui.ctx(), &painter, visible_target, target.min);
            }
            ImageBackdrop::Paper => {
                if dark {
                    painter.rect_filled(
                        target.translate(egui::vec2(0.0_f32, 4.0_f32)).expand(4.0_f32),
                        CornerRadius::same(2),
                        Color32::from_rgba_unmultiplied(0, 0, 0, 62),
                    );
                    painter.rect_filled(
                        target.translate(egui::vec2(0.0_f32, 2.0_f32)).expand(1.5_f32),
                        CornerRadius::same(1),
                        Color32::from_rgba_unmultiplied(0, 0, 0, 88),
                    );
                } else {
                    painter.rect_filled(
                        target.translate(egui::vec2(0.0_f32, 3.0_f32)).expand(3.5_f32),
                        CornerRadius::same(2),
                        Color32::from_rgba_unmultiplied(40, 36, 28, 24),
                    );
                    painter.rect_filled(
                        target.translate(egui::vec2(0.0_f32, 1.5_f32)).expand(1.0_f32),
                        CornerRadius::same(1),
                        Color32::from_rgba_unmultiplied(40, 36, 28, 42),
                    );
                }
                painter.rect_filled(
                    visible_target,
                    CornerRadius::ZERO,
                    Color32::from_rgb(252, 250, 245),
                );
            }
            ImageBackdrop::Dark => {
                painter.rect_filled(
                    visible_target,
                    CornerRadius::ZERO,
                    Color32::from_rgb(22, 24, 28),
                );
            }
        }
    }

    // Paint texture with active orientation.
    state.orientation.paint(&painter, texture.id(), target);

    // Crisp outer border around the specimen.
    let specimen_border = if dark {
        Color32::from_rgba_unmultiplied(245, 242, 236, 48)
    } else {
        Color32::from_rgba_unmultiplied(112, 108, 100, 124)
    };
    painter.rect_stroke(
        target,
        CornerRadius::ZERO,
        Stroke::new(0.85_f32, specimen_border),
        StrokeKind::Outside,
    );

    // Pixel grid overlay at >= 400% zoom when toggled on.
    if state.show_grid && scale >= PIXEL_GRID_ZOOM_THRESHOLD && visible_target.width() > 0.0_f32 {
        paint_pixel_grid(&painter, visible_target, target, scale, state.backdrop);
    }

    // Glass HUD matches active app theme (`!dark` => light glass; `dark` => dark glass over `p.plinth`).
    let light_glass = !dark;

    // Dimensions for the floating HUD readout.
    let (base_w, base_h) = source_dims.unwrap_or((
        tex_size.x.round().max(1.0_f32) as u32,
        tex_size.y.round().max(1.0_f32) as u32,
    ));
    let (hud_w, hud_h) = match state.orientation {
        Orientation::Right | Orientation::Left => (base_h, base_w),
        Orientation::Original | Orientation::Half => (base_w, base_h),
    };
    let zoom_pct = (scale * 100.0_f32).round().max(1.0_f32) as u32;
    if state.cached_zoom_pct != Some(zoom_pct) {
        state.cached_zoom_pct = Some(zoom_pct);
        state.cached_zoom_label = format!("{zoom_pct}%");
    }
    if state.cached_dims != Some((hud_w, hud_h)) {
        state.cached_dims = Some((hud_w, hud_h));
        state.cached_dims_label = format!("{hud_w}×{hud_h}");
        state.cached_dims_tip = format!("{hud_w} × {hud_h} px");
    }

    // Interactive floating translucent glass HUD capsule anchored at bottom-center.
    let mut active_hud_rect: Option<Rect> = None;
    if hud_visible {
        let inset = 10.0_f32;
        let capsule_h = 26.0_f32;
        let show_dims = rect.width() >= 370.0_f32;
        let show_extended = rect.width() >= 286.0_f32;
        let est_w = 168.0_f32
            + if show_extended { 96.0_f32 } else { 0.0_f32 }
            + if show_dims { 74.0_f32 } else { 0.0_f32 }
            + if state.rotation_degrees() != 0 {
                34.0_f32
            } else {
                0.0_f32
            };
        let safe = super::shell::hud_safe_zones(ui.ctx());
        let right_reserve = if safe.bottom_right_width > 0.0_f32 {
            safe.bottom_right_width + 8.0_f32
        } else {
            0.0_f32
        };
        let max_avail_w = (rect.width() - inset * 2.0_f32).max(80.0_f32);
        let prev_w = state.prev_hud_rect.map(|r| r.width());
        let desired_w = prev_w.unwrap_or(est_w).min(max_avail_w);
        let right_limit = (rect.right() - inset - right_reserve).max(rect.left() + inset + 40.0_f32);
        let ideal_left = rect.center().x - desired_w * 0.5_f32;
        let left = if ideal_left + desired_w <= right_limit {
            ideal_left.max(rect.left() + inset)
        } else {
            (right_limit - desired_w).max(rect.left() + inset)
        };
        let hud_max = Rect::from_min_max(
            egui::pos2(left, rect.bottom() - inset - capsule_h),
            egui::pos2(right_limit.max(left + 40.0_f32), rect.bottom() - inset),
        );

        let g = floating_glass_hud_palette(dark, p);
        let (hud_border, hud_text, hud_muted, hud_accent, hud_active_bg) =
            (g.border, g.text, g.muted, g.accent, g.active_bg);

        let is_fit_now = state.fit_mode
            || ((scale - fit_scale).abs() < 0.025_f32 * fit_scale
                && state.pan.length_sq() < 16.0_f32);
        let mut hud_changed = false;

        let hud_resp = ui.scope_builder(
            UiBuilder::new()
                .id_salt(("visual-canvas-hud", texture.id()))
                .max_rect(hud_max)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                ui.set_clip_rect(rect.intersect(ui.clip_rect()));
                apply_glass_hud_widget_visuals(ui, &g);
                floating_glass_hud_frame(dark, p)
                    .show(ui, |ui| {
                        ui.set_height(20.0_f32);
                        ui.spacing_mut().item_spacing = egui::vec2(2.0_f32, 0.0_f32);
                        ui.spacing_mut().button_padding = egui::vec2(5.0_f32, 1.0_f32);
                        ui.spacing_mut().interact_size = egui::vec2(18.0_f32, 20.0_f32);

                        // [ − | 100% (click: Fit/1:1) | + ]
                        if glass_hud_btn(ui, "−", hud_text, false, hud_active_bg, true)
                            .on_hover_text("Zoom out (-)")
                            .clicked()
                        {
                            state.fit_mode = false;
                            state.zoom = (scale / 1.25_f32).clamp(MIN_ZOOM, MAX_ZOOM);
                            hud_changed = true;
                        }
                        let zoom_tip = if is_fit_now {
                            "Fit active — click for 1:1 actual size (1)"
                        } else {
                            "Click to fit image inside viewport (0)"
                        };
                        if glass_hud_btn(
                            ui,
                            state.cached_zoom_label.as_str(),
                            if is_fit_now { hud_text } else { hud_accent },
                            false,
                            hud_active_bg,
                            true,
                        )
                        .on_hover_text(zoom_tip)
                        .clicked()
                        {
                            if is_fit_now {
                                state.fit_mode = false;
                                state.zoom = 1.0_f32;
                                state.pan = Vec2::ZERO;
                            } else {
                                state.reset();
                            }
                            hud_changed = true;
                        }
                        if glass_hud_btn(ui, "+", hud_text, false, hud_active_bg, true)
                            .on_hover_text("Zoom in (+)")
                            .clicked()
                        {
                            state.fit_mode = false;
                            state.zoom = (scale * 1.25_f32).clamp(MIN_ZOOM, MAX_ZOOM);
                            hud_changed = true;
                        }
                        glass_hud_divider(ui, hud_border);
                        if glass_hud_btn(
                            ui,
                            "Fit",
                            if is_fit_now { hud_accent } else { hud_muted },
                            is_fit_now,
                            hud_active_bg,
                            false,
                        )
                        .on_hover_text("Fit image inside viewport (0)")
                        .clicked()
                        {
                            state.reset();
                            hud_changed = true;
                        }

                        // [ ⟲ ⟳ ]
                        if show_extended {
                            glass_hud_divider(ui, hud_border);
                            if glass_hud_btn(ui, "⟲", hud_text, false, hud_active_bg, false)
                                .on_hover_text("Rotate 90° counter-clockwise (Shift+R)")
                                .clicked()
                            {
                                state.rotate_ccw();
                                hud_changed = true;
                            }
                            if glass_hud_btn(ui, "⟳", hud_text, false, hud_active_bg, false)
                                .on_hover_text("Rotate 90° clockwise (R)")
                                .clicked()
                            {
                                state.rotate_cw();
                                hud_changed = true;
                            }
                            if state.rotation_degrees() != 0 {
                                let deg_lbl = match state.rotation_degrees() {
                                    90 => "90°",
                                    180 => "180°",
                                    270 => "270°",
                                    _ => "0°",
                                };
                                if glass_hud_btn(ui, deg_lbl, hud_accent, true, hud_active_bg, true)
                                    .on_hover_text("Reset rotation to 0°")
                                    .clicked()
                                {
                                    state.reset_orientation();
                                    hud_changed = true;
                                }
                            }
                        }

                        // [ Paper / Checker / Dark swatch dots ]
                        glass_hud_divider(ui, hud_border);
                        for mat in [
                            ImageBackdrop::Paper,
                            ImageBackdrop::Checker,
                            ImageBackdrop::Dark,
                        ] {
                            let active = state.backdrop == mat;
                            let tip = match mat {
                                ImageBackdrop::Paper => "Paper backdrop — archival warm mat",
                                ImageBackdrop::Checker => {
                                    "Checker backdrop — neutral transparency grid"
                                }
                                ImageBackdrop::Dark => "Dark backdrop — deep studio mat",
                            };
                            if backdrop_swatch_dot(ui, mat, active, hud_accent, light_glass)
                                .on_hover_text(tip)
                                .clicked()
                            {
                                state.backdrop = mat;
                                hud_changed = true;
                            }
                        }

                        // [ Grid ]
                        if show_extended {
                            glass_hud_divider(ui, hud_border);
                            let grid_tip = if state.show_grid && scale < PIXEL_GRID_ZOOM_THRESHOLD {
                                "Pixel grid armed — appears at ≥ 400% zoom (G)"
                            } else {
                                "Toggle source pixel grid overlay at ≥ 400% zoom (G)"
                            };
                            if glass_hud_btn(
                                ui,
                                "Grid",
                                if state.show_grid {
                                    hud_accent
                                } else {
                                    hud_muted
                                },
                                state.show_grid,
                                hud_active_bg,
                                false,
                            )
                            .on_hover_text(grid_tip)
                            .clicked()
                            {
                                state.show_grid = !state.show_grid;
                                hud_changed = true;
                            }
                        }

                        // W×H readout
                        if show_dims {
                            glass_hud_divider(ui, hud_border);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(state.cached_dims_label.as_str())
                                        .monospace()
                                        .size(11.0_f32)
                                        .color(hud_muted),
                                )
                                .selectable(false),
                            )
                            .on_hover_text(state.cached_dims_tip.as_str());
                        }
                    })
                    .response
                    .rect
            },
        );

        let actual_rect = hud_resp.inner;
        active_hud_rect = Some(actual_rect);
        let width_shifted = prev_w.is_none_or(|w| (w - actual_rect.width()).abs() > 0.5_f32);
        state.prev_hud_rect = Some(actual_rect);
        if hud_changed || width_shifted {
            ui.ctx().request_repaint();
        }
    } else {
        state.prev_hud_rect = None;
    }

    // Optional live pixel coordinate readout on bottom-left when hovering inside image
    // at high zoom or grid mode (stacks cleanly above HUD on narrow viewports).
    if !pointer_over_hud {
        if let Some(cursor) = response.hover_pos() {
            if target.contains(cursor)
                && scale > 1e-4_f32
                && (state.show_grid || scale >= 2.0_f32)
            {
                let px = ((cursor.x - target.left()) / scale)
                    .floor()
                    .clamp(0.0_f32, (oriented_size.x - 1.0_f32).max(0.0_f32))
                    as u32;
                let py = ((cursor.y - target.top()) / scale)
                    .floor()
                    .clamp(0.0_f32, (oriented_size.y - 1.0_f32).max(0.0_f32))
                    as u32;
                if state.cached_hover_px != Some((px, py)) {
                    state.cached_hover_px = Some((px, py));
                    state.cached_hover_label = format!("x: {px}  y: {py}");
                }
                let coord_y = match active_hud_rect {
                    Some(hr) if rect.left() + 10.0_f32 + 96.0_f32 > hr.left() - 6.0_f32 => {
                        hr.top() - 6.0_f32
                    }
                    _ => rect.bottom() - 10.0_f32,
                };
                paint_hud_pill(
                    &painter,
                    egui::pos2(rect.left() + 10.0_f32, coord_y),
                    egui::Align2::LEFT_BOTTOM,
                    state.cached_hover_label.as_str(),
                    light_glass,
                );
            }
        }
    }

    response
}

fn backdrop_swatch_dot(
    ui: &mut Ui,
    mat: ImageBackdrop,
    active: bool,
    accent: Color32,
    light_glass: bool,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(18.0_f32, 20.0_f32), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let c = rect.center();
        let rad = 5.0_f32;
        let ring_col = if active {
            accent
        } else if resp.hovered() {
            if light_glass {
                Color32::from_rgba_unmultiplied(34, 35, 32, 120)
            } else {
                Color32::from_rgba_unmultiplied(236, 234, 228, 130)
            }
        } else {
            Color32::TRANSPARENT
        };
        if ring_col != Color32::TRANSPARENT {
            painter.circle_stroke(
                c,
                rad + 2.0_f32,
                Stroke::new(if active { 1.5_f32 } else { 1.0_f32 }, ring_col),
            );
        }
        match mat {
            ImageBackdrop::Paper => {
                painter.circle_filled(c, rad, Color32::from_rgb(248, 245, 236));
                painter.circle_stroke(
                    c,
                    rad,
                    Stroke::new(0.85_f32, Color32::from_rgba_unmultiplied(134, 128, 118, 210)),
                );
            }
            ImageBackdrop::Checker => {
                let sq = Rect::from_center_size(c, egui::vec2(10.0_f32, 10.0_f32));
                painter.rect_filled(sq, CornerRadius::same(3), Color32::from_rgb(202, 206, 212));
                let dark_tile = Color32::from_rgb(92, 96, 104);
                painter.rect_filled(
                    Rect::from_min_max(
                        egui::pos2(c.x, sq.top() + 0.5_f32),
                        egui::pos2(sq.right() - 0.5_f32, c.y),
                    ),
                    CornerRadius {
                        ne: 2,
                        ..CornerRadius::ZERO
                    },
                    dark_tile,
                );
                painter.rect_filled(
                    Rect::from_min_max(
                        egui::pos2(sq.left() + 0.5_f32, c.y),
                        egui::pos2(c.x, sq.bottom() - 0.5_f32),
                    ),
                    CornerRadius {
                        sw: 2,
                        ..CornerRadius::ZERO
                    },
                    dark_tile,
                );
                painter.rect_stroke(
                    sq,
                    CornerRadius::same(3),
                    Stroke::new(0.85_f32, Color32::from_rgba_unmultiplied(134, 138, 146, 205)),
                    StrokeKind::Inside,
                );
            }
            ImageBackdrop::Dark => {
                painter.circle_filled(c, rad, Color32::from_rgb(24, 26, 30));
                painter.circle_stroke(
                    c,
                    rad,
                    Stroke::new(0.85_f32, Color32::from_rgba_unmultiplied(146, 150, 158, 200)),
                );
            }
        }
    }
    resp
}

/// Paint a 1×1 source-pixel grid overlay when zoomed to >= 400%.
fn paint_pixel_grid(
    painter: &egui::Painter,
    visible: Rect,
    target: Rect,
    scale: f32,
    backdrop: ImageBackdrop,
) {
    let (minor_col, major_col) = match backdrop {
        ImageBackdrop::Paper => (
            Color32::from_rgba_unmultiplied(36, 48, 64, 48),
            Color32::from_rgba_unmultiplied(36, 48, 64, 108),
        ),
        ImageBackdrop::Checker | ImageBackdrop::Dark => (
            Color32::from_rgba_unmultiplied(245, 244, 238, 42),
            Color32::from_rgba_unmultiplied(245, 244, 238, 96),
        ),
    };
    let minor = Stroke::new(0.6_f32, minor_col);
    let major = Stroke::new(0.95_f32, major_col);

    let x0 = ((visible.left() - target.left()) / scale).floor() as i32;
    let x1 = ((visible.right() - target.left()) / scale).ceil() as i32;
    let y0 = ((visible.top() - target.top()) / scale).floor() as i32;
    let y1 = ((visible.bottom() - target.top()) / scale).ceil() as i32;

    let nx = (x1 - x0).abs();
    let ny = (y1 - y0).abs();
    let cap = (if nx <= 600 { nx as usize + 1 } else { 0 })
        + (if ny <= 600 { ny as usize + 1 } else { 0 });
    let mut shapes = Vec::with_capacity(cap);

    if nx <= 600 {
        for ix in x0..=x1 {
            let x = target.left() + (ix as f32) * scale;
            if x >= visible.left() && x <= visible.right() {
                let stroke = if ix.rem_euclid(8) == 0 { major } else { minor };
                shapes.push(egui::Shape::line_segment(
                    [egui::pos2(x, visible.top()), egui::pos2(x, visible.bottom())],
                    stroke,
                ));
            }
        }
    }

    if ny <= 600 {
        for iy in y0..=y1 {
            let y = target.top() + (iy as f32) * scale;
            if y >= visible.top() && y <= visible.bottom() {
                let stroke = if iy.rem_euclid(8) == 0 { major } else { minor };
                shapes.push(egui::Shape::line_segment(
                    [egui::pos2(visible.left(), y), egui::pos2(visible.right(), y)],
                    stroke,
                ));
            }
        }
    }

    if !shapes.is_empty() {
        painter.extend(shapes);
    }
}

fn paint_hud_pill(
    painter: &egui::Painter,
    anchor: Pos2,
    align: egui::Align2,
    text: &str,
    light_mat: bool,
) {
    let (bg, border, fg) = if light_mat {
        (
            Color32::from_rgba_unmultiplied(248, 246, 240, 230),
            Color32::from_rgba_unmultiplied(166, 162, 152, 190),
            Color32::from_rgb(34, 35, 32),
        )
    } else {
        (
            Color32::from_rgba_unmultiplied(22, 24, 28, 215),
            Color32::from_rgba_unmultiplied(92, 96, 106, 175),
            Color32::from_rgb(236, 234, 228),
        )
    };
    let galley = painter.layout_no_wrap(
        text.to_owned(),
        FontId::new(11.0_f32, theme::font_mono_bold()),
        fg,
    );
    let size = galley.size() + egui::vec2(14.0_f32, 6.0_f32);
    let min = egui::pos2(
        match align.x() {
            egui::Align::Min => anchor.x,
            egui::Align::Center => anchor.x - size.x * 0.5_f32,
            egui::Align::Max => anchor.x - size.x,
        },
        match align.y() {
            egui::Align::Min => anchor.y,
            egui::Align::Center => anchor.y - size.y * 0.5_f32,
            egui::Align::Max => anchor.y - size.y,
        },
    );
    let pill = Rect::from_min_size(min, size);
    painter.rect_filled(pill, CornerRadius::same(8), bg);
    painter.rect_stroke(
        pill,
        CornerRadius::same(8),
        Stroke::new(1.0_f32, border),
        StrokeKind::Inside,
    );
    painter.galley(
        egui::pos2(pill.left() + 7.0_f32, pill.center().y - galley.size().y * 0.5_f32),
        galley,
        fg,
    );
}

// ---------------------------------------------------------------------------
// RasterImageRenderer & SvgVectorRenderer
// ---------------------------------------------------------------------------

const RASTER_EXTENSIONS: &[&str] = &[
    "png", "apng", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "tiff", "tif", "ppm", "pgm", "pbm",
    "pnm", "qoi", "tga", "hdr", "dds", "ff",
];

struct RasterImageRenderer {
    desc: RendererDescriptor,
}

impl RasterImageRenderer {
    fn new() -> Self {
        Self {
            desc: RendererDescriptor::builtin(
                "builtin.image",
                "Image",
                RendererGroup::Visual,
                92,
                Some(MAX_RASTER_BYTES),
                true,
                "Raster image studio viewport with zoom, pan, rotation, backdrop mats, and pixel grid",
            ),
        }
    }
}

impl FileRenderer for RasterImageRenderer {
    fn descriptor(&self) -> &RendererDescriptor {
        &self.desc
    }

    fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
        let ext = probe.ext.as_str();
        let fmt = probe.format_id.as_str();
        if RASTER_EXTENSIONS.contains(&ext) || RASTER_EXTENSIONS.contains(&fmt) {
            return Some(if probe.is_animated { 86 } else { 92 });
        }
        let mime = probe.declared_mime.to_ascii_lowercase();
        if mime.starts_with("image/") && !mime.contains("svg") {
            return Some(if probe.is_animated { 84 } else { 86 });
        }
        None
    }

    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
        let (bytes, truncated) = input.read_bytes_capped(MAX_RASTER_BYTES)?;
        if truncated {
            return Err("Raster image exceeds the 128 MB decode limit.".into());
        }

        let make_reader = || -> image::ImageReader<Cursor<&[u8]>> {
            let mut reader = image::ImageReader::new(Cursor::new(bytes.as_slice()))
                .with_guessed_format()
                .unwrap_or_else(|_| image::ImageReader::new(Cursor::new(bytes.as_slice())));
            if reader.format().is_none() {
                if let Some(fmt) = image::ImageFormat::from_extension(&input.probe.ext) {
                    reader.set_format(fmt);
                }
            }
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(16_384);
            limits.max_image_height = Some(16_384);
            limits.max_alloc = Some(256 * 1024 * 1024);
            reader.limits(limits);
            reader
        };

        let probe_reader = make_reader();
        let detected_fmt = probe_reader.format();
        if let Ok((w, h)) = probe_reader.into_dimensions() {
            let pixels = u64::from(w).saturating_mul(u64::from(h));
            if w > 16_384 || h > 16_384 || pixels > HARD_DECODE_PIXELS_LIMIT {
                return Err(format!(
                    "Image dimensions {w} × {h} px exceed the safe 16384px / 256 MiB decode ceiling."
                ));
            }
        }

        let decoded = make_reader()
            .decode()
            .map_err(|e| format!("Could not decode raster image: {e}"))?;
        let orig_w = decoded.width().max(1);
        let orig_h = decoded.height().max(1);
        let color_type = decoded.color();
        let has_alpha = color_type.has_alpha();

        let total_pixels = u64::from(orig_w).saturating_mul(u64::from(orig_h));
        let (display_img, downscaled_to) = if total_pixels > DOWNSCALE_PIXELS_LIMIT {
            let factor = (DOWNSCALE_PIXELS_LIMIT as f64 / total_pixels as f64).sqrt();
            let target_w = ((orig_w as f64) * factor).floor().max(1.0) as u32;
            let target_h = ((orig_h as f64) * factor).floor().max(1.0) as u32;
            let resized =
                decoded.resize(target_w, target_h, image::imageops::FilterType::Triangle);
            let rw = resized.width().max(1);
            let rh = resized.height().max(1);
            (resized.into_rgba8(), Some((rw, rh)))
        } else {
            (decoded.into_rgba8(), None)
        };

        let color_image = egui::ColorImage::from_rgba_unmultiplied(
            [display_img.width() as usize, display_img.height() as usize],
            display_img.as_raw(),
        );

        let fmt_label = detected_fmt
            .map(image_format_label)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| input.probe.ext.to_ascii_uppercase());
        let color_label = color_type_label(color_type);
        let aspect = format_aspect_ratio(orig_w, orig_h);

        let mut chips = Vec::new();
        if !fmt_label.is_empty() {
            chips.push(MetadataChip::tinted(fmt_label.clone(), theme::BLUE));
        }
        chips.push(MetadataChip::plain(format!("{orig_w} × {orig_h} px")));
        chips.push(MetadataChip::plain(color_label));
        chips.push(MetadataChip::plain(format!("Ratio {aspect}")));
        let truncation_notice = downscaled_to.map(|(dw, dh)| {
            chips.push(MetadataChip::tinted(
                format!("Scaled {dw}×{dh}"),
                super::chrome_kit::AMBER_TONE,
            ));
            format!(
                "Image downscaled from {orig_w} × {orig_h} px to {dw} × {dh} px for preview (>24 MP limit)."
            )
        });

        let summary = format!(
            "{} · {} × {} px · {} · aspect {}",
            input.display_name, orig_w, orig_h, color_label, aspect
        );
        let backdrop = if has_alpha {
            ImageBackdrop::Checker
        } else {
            ImageBackdrop::Dark
        };

        Ok(Box::new(ImageCanvasView {
            renderer_id: "builtin.image",
            label: "Image",
            tex_name: next_texture_name("raster-view"),
            pending: Some(color_image),
            texture: None,
            canvas: ImageCanvasState::with_backdrop(backdrop),
            source_dims: (orig_w, orig_h),
            chips,
            copy_payload: summary,
            svg_reraster: None,
            truncation_notice,
        }))
    }
}

struct SvgVectorRenderer {
    desc: RendererDescriptor,
}

impl SvgVectorRenderer {
    fn new() -> Self {
        Self {
            desc: RendererDescriptor::builtin(
                "builtin.svg",
                "Vector",
                RendererGroup::Visual,
                94,
                Some(MAX_SVG_BYTES),
                true,
                "HiDPI SVG vector rasterizer with transparency checkerboard mat and geometry metadata",
            ),
        }
    }
}

impl FileRenderer for SvgVectorRenderer {
    fn descriptor(&self) -> &RendererDescriptor {
        &self.desc
    }

    fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
        if probe.ext == "svg" || probe.format_id == "svg" {
            return Some(94);
        }
        if probe.declared_mime.to_ascii_lowercase().contains("svg") {
            return Some(92);
        }
        None
    }

    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
        let (bytes, truncated) = input.read_bytes_capped(MAX_SVG_BYTES)?;
        if truncated {
            return Err("SVG file exceeds the 32 MB decode limit.".into());
        }

        let resources = if input.allow_adjacent_resources {
            input.path.as_deref().and_then(Path::parent)
        } else {
            None
        };
        // Crisp HiDPI 3× upscale cap (bounded to 2400px longest side inside `vector_preview`).
        let (preview, tree) =
            ai_personas::vector_preview::render_with_tree(&bytes, 3.0_f32, resources)?;
        let pixmap = preview.pixels;
        let pw = pixmap.width().max(1);
        let ph = pixmap.height().max(1);
        let color_image = egui::ColorImage::from_rgba_premultiplied(
            [pw as usize, ph as usize],
            pixmap.data(),
        );

        let logical = tree.size();
        let lw = logical.width().max(1.0_f32);
        let lh = logical.height().max(1.0_f32);

        let svg_text = std::str::from_utf8(&bytes).ok().map(str::to_owned);
        let xml_meta = svg_text.as_deref().and_then(extract_svg_xml_meta);

        let mut chips = vec![MetadataChip::tinted("SVG", theme::GREEN)];
        if let Some(meta) = &xml_meta {
            if let Some(vb) = &meta.view_box {
                chips.push(MetadataChip::plain(format!("viewBox {vb}")));
            }
            if let (Some(w), Some(h)) = (&meta.width, &meta.height) {
                chips.push(MetadataChip::plain(format!("{w} × {h}")));
            }
        }
        if xml_meta
            .as_ref()
            .is_none_or(|m| m.width.is_none() || m.height.is_none())
        {
            chips.push(MetadataChip::plain(format!(
                "{} × {} u",
                format_svg_dim(lw),
                format_svg_dim(lh)
            )));
        }
        chips.push(MetadataChip::plain(format!("Raster {pw} × {ph} px")));
        chips.push(MetadataChip::plain(format!(
            "Ratio {}",
            format_aspect_ratio(lw.round().max(1.0) as u32, lh.round().max(1.0) as u32)
        )));
        let truncation_notice = if preview.omitted_external_images > 0 {
            let noun = if preview.omitted_external_images == 1 {
                "image"
            } else {
                "images"
            };
            chips.push(MetadataChip::tinted(
                format!("{} external {noun} omitted", preview.omitted_external_images),
                super::chrome_kit::AMBER_TONE,
            ));
            Some(format!(
                "{} external SVG {noun} omitted for safety during rendering.",
                preview.omitted_external_images
            ))
        } else {
            None
        };

        let copy_payload = svg_text.unwrap_or_else(|| {
            format!(
                "{} · SVG {} × {} (raster {} × {} px)",
                input.display_name,
                format_svg_dim(lw),
                format_svg_dim(lh),
                pw,
                ph
            )
        });

        Ok(Box::new(ImageCanvasView {
            renderer_id: "builtin.svg",
            label: "Vector",
            tex_name: next_texture_name("svg-view"),
            pending: Some(color_image),
            texture: None,
            canvas: ImageCanvasState::with_backdrop(default_svg_backdrop(&pixmap)),
            source_dims: (pw, ph),
            chips,
            copy_payload,
            svg_reraster: Some(SvgRerasterState {
                tree: Arc::new(tree),
                base_size: Vec2::new(pw as f32, ph as f32),
                raster_max_dim: pw.max(ph),
                pending: None,
            }),
            truncation_notice,
        }))
    }
}

fn default_svg_backdrop(pixmap: &resvg::tiny_skia::Pixmap) -> ImageBackdrop {
    const MAX_SAMPLES: usize = 16_384;
    let w = pixmap.width() as usize;
    let h = pixmap.height() as usize;
    let data = pixmap.data();
    let total_px = w.saturating_mul(h);
    if total_px == 0 || data.len() < total_px.saturating_mul(4) {
        return ImageBackdrop::Checker;
    }

    let step = if total_px <= MAX_SAMPLES {
        1
    } else {
        ((total_px as f64 / MAX_SAMPLES as f64).sqrt().ceil() as usize).max(1)
    };
    let start_x = (step / 2).min(w - 1);
    let start_y = (step / 2).min(h - 1);

    let mut visible_px: u64 = 0;
    let mut transparent_px: u64 = 0;
    let mut light_px: u64 = 0;
    let mut dark_px: u64 = 0;
    let mut luma_sum: f64 = 0.0;

    let row_bytes = w * 4;
    for y in (start_y..h).step_by(step) {
        let row = &data[y * row_bytes..(y + 1) * row_bytes];
        for px in row.chunks_exact(4).skip(start_x).step_by(step) {
            let a = px[3];
            if a < 24 {
                transparent_px += 1;
                continue;
            }
            visible_px += 1;
            let inv_a = 1.0_f64 / f64::from(a);
            let r = (f64::from(px[0]) * inv_a).min(1.0);
            let g = (f64::from(px[1]) * inv_a).min(1.0);
            let b = (f64::from(px[2]) * inv_a).min(1.0);
            let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            luma_sum += luma;
            if luma >= 0.78 {
                light_px += 1;
            } else if luma <= 0.45 {
                dark_px += 1;
            }
        }
    }

    if visible_px == 0 {
        return ImageBackdrop::Checker;
    }
    if transparent_px > 0 && light_px * 100 >= visible_px * 85 && dark_px * 100 <= visible_px * 5 {
        return ImageBackdrop::Dark;
    }
    let mean_luma = luma_sum / (visible_px as f64);
    if transparent_px == 0 && mean_luma < 0.35 {
        return ImageBackdrop::Dark;
    }
    ImageBackdrop::Paper
}

struct PendingSvgReraster {
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Option<(egui::ColorImage, u32, u32)>>,
}

struct SvgRerasterState {
    tree: Arc<resvg::usvg::Tree>,
    base_size: Vec2,
    raster_max_dim: u32,
    pending: Option<PendingSvgReraster>,
}

impl Drop for SvgRerasterState {
    fn drop(&mut self) {
        if let Some(job) = self.pending.take() {
            job.cancel.store(true, Ordering::Release);
        }
    }
}

fn reraster_svg_tree(
    tree: &resvg::usvg::Tree,
    max_dim: u32,
    cancel: &AtomicBool,
) -> Option<(egui::ColorImage, u32, u32)> {
    if cancel.load(Ordering::Acquire) {
        return None;
    }
    let clamped_max = max_dim.clamp(1, SVG_MAX_RASTER_DIM);
    let size = tree.size();
    let lw = size.width().max(1.0_f32);
    let lh = size.height().max(1.0_f32);
    let scale = (clamped_max as f32) / lw.max(lh);
    if !scale.is_finite() || scale <= 0.0_f32 {
        return None;
    }
    let pw = (lw * scale).round().clamp(1.0_f32, SVG_MAX_RASTER_DIM as f32) as u32;
    let ph = (lh * scale).round().clamp(1.0_f32, SVG_MAX_RASTER_DIM as f32) as u32;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(pw, ph)?;
    if cancel.load(Ordering::Acquire) {
        return None;
    }
    let sx = pw as f32 / lw;
    let sy = ph as f32 / lh;
    resvg::render(
        tree,
        resvg::tiny_skia::Transform::from_scale(sx, sy),
        &mut pixmap.as_mut(),
    );
    if cancel.load(Ordering::Acquire) {
        return None;
    }
    let img = egui::ColorImage::from_rgba_premultiplied(
        [pw as usize, ph as usize],
        pixmap.data(),
    );
    Some((img, pw, ph))
}

struct ImageCanvasView {
    renderer_id: &'static str,
    label: &'static str,
    tex_name: String,
    pending: Option<egui::ColorImage>,
    texture: Option<egui::TextureHandle>,
    canvas: ImageCanvasState,
    source_dims: (u32, u32),
    chips: Vec<MetadataChip>,
    copy_payload: String,
    svg_reraster: Option<SvgRerasterState>,
    truncation_notice: Option<String>,
}

impl ImageCanvasView {
    fn poll_svg_reraster(&mut self) {
        let finished = self.svg_reraster.as_ref().and_then(|svg| {
            let rx = &svg.pending.as_ref()?.rx;
            match rx.try_recv() {
                Ok(result) => Some(Ok(result)),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Err(())),
            }
        });
        let Some(outcome) = finished else {
            return;
        };
        if let Some(svg) = &mut self.svg_reraster {
            svg.pending = None;
        }
        if let Ok(Some((img, rw, rh))) = outcome {
            if let Some(tex) = &mut self.texture {
                tex.set(img, page_view::SAMPLING);
            } else {
                self.pending = Some(img);
            }
            if let Some(svg) = &mut self.svg_reraster {
                svg.raster_max_dim = rw.max(rh);
            }
            self.source_dims = (rw, rh);
            for chip in &mut self.chips {
                if chip.label.starts_with("Raster ") {
                    chip.label = format!("Raster {rw} × {rh} px");
                    break;
                }
            }
        }
    }

    fn maybe_request_svg_reraster(&mut self, ctx: &egui::Context) {
        let Some(svg) = &mut self.svg_reraster else {
            return;
        };
        if self.canvas.zoom <= SVG_RERASTER_ZOOM_THRESHOLD
            || svg.raster_max_dim >= SVG_MAX_RASTER_DIM
            || svg.pending.is_some()
        {
            return;
        }
        let base_longest = svg.base_size.x.max(svg.base_size.y).max(1.0_f32);
        let ppp = ctx.pixels_per_point().clamp(1.0_f32, 4.0_f32);
        let clamped_needed = (base_longest * self.canvas.zoom * ppp)
            .ceil()
            .min(SVG_MAX_RASTER_DIM as f32);
        if clamped_needed <= (svg.raster_max_dim as f32) * 1.15_f32 {
            return;
        }
        let boosted = (clamped_needed * 1.25_f32)
            .ceil()
            .min(SVG_MAX_RASTER_DIM as f32) as u32;
        let quantized = (boosted.saturating_add(255) / 256).saturating_mul(256);
        let target_max_dim =
            quantized.clamp(svg.raster_max_dim.saturating_add(1), SVG_MAX_RASTER_DIM);

        let tree = Arc::clone(&svg.tree);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let worker_ctx = ctx.clone();
        let (tx, rx) = mpsc::channel();
        if std::thread::Builder::new()
            .name("svg-hidpi-reraster".into())
            .spawn(move || {
                let out = reraster_svg_tree(&tree, target_max_dim, &worker_cancel);
                if tx.send(out).is_ok() {
                    worker_ctx.request_repaint();
                }
            })
            .is_ok()
        {
            svg.pending = Some(PendingSvgReraster { cancel, rx });
        }
    }
}

impl RenderedView for ImageCanvasView {
    fn renderer_id(&self) -> &str {
        self.renderer_id
    }

    fn label(&self) -> &str {
        self.label
    }

    fn capabilities(&self) -> ViewCapabilities {
        ViewCapabilities {
            searchable: false,
            copyable: true,
            zoomable: true,
            wrappable: false,
        }
    }

    fn has_own_hud(&self) -> bool {
        true
    }

    fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
        match cmd {
            ViewCommand::ResetZoom => {
                self.canvas.reset();
                self.canvas.reset_orientation();
            }
            ViewCommand::Copy => {
                ctx.copy_text(self.copy_payload.clone());
            }
            ViewCommand::Find(_) | ViewCommand::ToggleWrap => {}
        }
    }

    fn metadata_chips(&self) -> Vec<MetadataChip> {
        self.chips.clone()
    }

    fn truncation_notice(&self) -> Option<String> {
        self.truncation_notice.clone()
    }

    fn ui(&mut self, ui: &mut Ui, _actions: &mut Vec<ShellAction>) {
        if let Some(msg) = &self.truncation_notice {
            if !super::shell::shell_truncation_banner_active(ui.ctx()) {
                super::chrome_kit::amber_notice_banner(ui, msg);
            }
        }
        self.poll_svg_reraster();
        if self.texture.is_none() {
            if let Some(img) = self.pending.take() {
                self.texture = Some(ui.ctx().load_texture(
                    std::mem::take(&mut self.tex_name),
                    img,
                    page_view::SAMPLING,
                ));
            }
        }
        let logical_override = self.svg_reraster.as_ref().map(|s| s.base_size);
        let rendered = if let Some(tex) = &self.texture {
            show_impl(
                ui,
                tex,
                &mut self.canvas,
                Some(self.source_dims),
                logical_override,
            );
            true
        } else {
            ui.weak("No image pixels available.");
            false
        };
        if rendered {
            self.maybe_request_svg_reraster(ui.ctx());
        }
    }
}

struct SvgXmlMeta {
    view_box: Option<String>,
    width: Option<String>,
    height: Option<String>,
}

fn extract_svg_xml_meta(text: &str) -> Option<SvgXmlMeta> {
    let doc = roxmltree::Document::parse(text).ok()?;
    let root = doc.root_element();
    if !root.tag_name().name().eq_ignore_ascii_case("svg") {
        return None;
    }
    let clean = |attr: &str| -> Option<String> {
        root.attribute(attr)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
    };
    Some(SvgXmlMeta {
        view_box: clean("viewBox").or_else(|| clean("viewbox")),
        width: clean("width"),
        height: clean("height"),
    })
}

fn format_svg_dim(v: f32) -> String {
    if (v - v.round()).abs() < 0.05_f32 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v:.1}")
    }
}

fn image_format_label(fmt: image::ImageFormat) -> &'static str {
    match fmt {
        image::ImageFormat::Png => "PNG",
        image::ImageFormat::Jpeg => "JPEG",
        image::ImageFormat::Gif => "GIF",
        image::ImageFormat::WebP => "WebP",
        image::ImageFormat::Pnm => "PNM",
        image::ImageFormat::Tiff => "TIFF",
        image::ImageFormat::Tga => "TGA",
        image::ImageFormat::Dds => "DDS",
        image::ImageFormat::Bmp => "BMP",
        image::ImageFormat::Ico => "ICO",
        image::ImageFormat::Hdr => "HDR",
        image::ImageFormat::Farbfeld => "Farbfeld",
        image::ImageFormat::Qoi => "QOI",
        _ => "Raster",
    }
}

fn color_type_label(ct: image::ColorType) -> &'static str {
    match ct {
        image::ColorType::L8 => "Gray8",
        image::ColorType::La8 => "GrayA8",
        image::ColorType::Rgb8 => "RGB8",
        image::ColorType::Rgba8 => "RGBA8",
        image::ColorType::L16 => "Gray16",
        image::ColorType::La16 => "GrayA16",
        image::ColorType::Rgb16 => "RGB16",
        image::ColorType::Rgba16 => "RGBA16",
        image::ColorType::Rgb32F => "RGB32F",
        image::ColorType::Rgba32F => "RGBA32F",
        _ => "Color",
    }
}

fn format_aspect_ratio(w: u32, h: u32) -> String {
    if w == 0 || h == 0 {
        return "—".into();
    }
    let g = gcd_u32(w, h).max(1);
    let rw = w / g;
    let rh = h / g;
    if rw <= 32 && rh <= 32 {
        return format!("{rw}:{rh}");
    }
    let ratio = (w as f64) / (h as f64);
    for (label, target) in [
        ("16:9", 16.0 / 9.0),
        ("16:10", 16.0 / 10.0),
        ("3:2", 1.5),
        ("4:3", 4.0 / 3.0),
        ("21:9", 21.0 / 9.0),
        ("9:16", 9.0 / 16.0),
        ("2:3", 2.0 / 3.0),
        ("3:4", 3.0 / 4.0),
    ] {
        if (ratio - target).abs() < 0.015 {
            return format!("≈{label}");
        }
    }
    if ratio >= 1.0 {
        format!("{ratio:.2}:1")
    } else {
        format!("1:{:.2}", 1.0 / ratio)
    }
}

fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

pub fn register(reg: &mut RendererRegistry) {
    reg.register(Arc::new(RasterImageRenderer::new()));
    reg.register(Arc::new(SvgVectorRenderer::new()));
}
