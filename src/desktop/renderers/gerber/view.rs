//! `GerberCanvasRenderer`, `GerberCanvasView`, viewport transform, vector painter, and HUD.

use std::f64::consts::TAU;

use eframe::egui::{
    self, Align, Color32, CornerRadius, CursorIcon, FontId, Margin, Pos2, Rect, Sense, Shape,
    Stroke, StrokeKind, TextureId, Ui, UiBuilder, Vec2,
};

use super::super::canvas_kit::{format_scale_mm, hud_btn, hud_divider, nice_scale_bar_mm};
use super::super::kicad::geom::BBox;
use super::super::{
    FileProbe, FileRenderer, MetadataChip, RenderInput, RenderProfile, RenderedView,
    RendererDescriptor, RendererGroup, ShellAction, ViewCapabilities, ViewCommand,
};
use super::model::{
    parse_cam_document, Aperture, CamDoc, CamKind, DrillHit, DrillSlot, GerberPrim, LayerRole,
    Polarity,
};
use crate::desktop::theme;

const MAX_GERBER_BYTES: u64 = 16 * 1024 * 1024;
const MIN_ZOOM: f32 = 0.15;
const MAX_ZOOM: f32 = 64.0;
const FIT_PAD_PX: f64 = 28.0;
const HUD_INSET: f32 = 10.0;

/// Theme-native Gerber/Excellon palette calibrated for both Graphite Dark
/// (matte boardroom slate + luminous copper) and Paper Light (warm drafting
/// vellum + crisp etched copper/ink, WCAG AA contrast).
#[derive(Clone, Copy)]
struct GerberTheme {
    dark: bool,
    substrate: Color32,
    drill_core: Color32,
    grid_minor: Color32,
    grid_major: Color32,
    bounds_guide: Color32,
    hud_bg: Color32,
    hud_border: Color32,
    hud_text: Color32,
    hud_muted: Color32,
    hud_active_bg: Color32,
    hud_hover_bg: Color32,
    scale_fill_a: Color32,
    scale_fill_b: Color32,
}

impl GerberTheme {
    fn from_palette(p: theme::Palette) -> Self {
        if p.dark {
            Self {
                dark: true,
                substrate: Color32::from_rgb(20, 22, 26),
                drill_core: Color32::from_rgb(12, 14, 17),
                grid_minor: Color32::from_rgba_unmultiplied(154, 162, 172, 18),
                grid_major: Color32::from_rgba_unmultiplied(182, 190, 202, 38),
                bounds_guide: Color32::from_rgba_unmultiplied(212, 216, 222, 58),
                hud_bg: Color32::from_rgba_unmultiplied(22, 24, 28, 220),
                hud_border: Color32::from_rgba_unmultiplied(92, 96, 106, 180),
                hud_text: Color32::from_rgb(238, 236, 230),
                hud_muted: Color32::from_rgb(172, 174, 180),
                hud_active_bg: Color32::from_rgba_unmultiplied(
                    p.accent.r(),
                    p.accent.g(),
                    p.accent.b(),
                    36,
                ),
                hud_hover_bg: Color32::from_rgba_unmultiplied(255, 252, 246, 24),
                scale_fill_a: p.accent,
                scale_fill_b: Color32::from_rgb(56, 60, 68),
            }
        } else {
            Self {
                dark: false,
                substrate: Color32::from_rgb(246, 243, 236),
                drill_core: Color32::from_rgb(232, 228, 218),
                grid_minor: Color32::from_rgba_unmultiplied(108, 104, 96, 28),
                grid_major: Color32::from_rgba_unmultiplied(88, 84, 76, 56),
                bounds_guide: Color32::from_rgba_unmultiplied(74, 70, 62, 96),
                hud_bg: Color32::from_rgba_unmultiplied(250, 248, 242, 236),
                hud_border: Color32::from_rgba_unmultiplied(166, 162, 152, 195),
                hud_text: Color32::from_rgb(34, 35, 32),
                hud_muted: Color32::from_rgb(92, 93, 86),
                hud_active_bg: Color32::from_rgba_unmultiplied(
                    p.accent.r(),
                    p.accent.g(),
                    p.accent.b(),
                    28,
                ),
                hud_hover_bg: Color32::from_rgba_unmultiplied(34, 32, 28, 18),
                scale_fill_a: p.accent,
                scale_fill_b: Color32::from_rgb(212, 207, 196),
            }
        }
    }

    fn layer_color(self, role: LayerRole) -> Color32 {
        if self.dark {
            match role {
                LayerRole::TopCopper | LayerRole::GenericGerber => {
                    Color32::from_rgb(218, 128, 62)
                }
                LayerRole::BottomCopper => Color32::from_rgb(82, 156, 224),
                LayerRole::InnerCopper => Color32::from_rgb(226, 178, 86),
                LayerRole::TopMask | LayerRole::BottomMask => {
                    Color32::from_rgba_unmultiplied(46, 164, 114, 200)
                }
                LayerRole::TopSilk | LayerRole::BottomSilk => Color32::from_rgb(236, 234, 226),
                LayerRole::TopPaste | LayerRole::BottomPaste => Color32::from_rgb(184, 194, 204),
                LayerRole::EdgeOutline => Color32::from_rgb(238, 178, 68),
                LayerRole::DrillPth => Color32::from_rgb(232, 98, 94),
                LayerRole::DrillNpth => Color32::from_rgb(238, 162, 74),
            }
        } else {
            match role {
                LayerRole::TopCopper | LayerRole::GenericGerber => Color32::from_rgb(168, 78, 26),
                LayerRole::BottomCopper => Color32::from_rgb(32, 96, 168),
                LayerRole::InnerCopper => Color32::from_rgb(152, 104, 18),
                LayerRole::TopMask | LayerRole::BottomMask => {
                    Color32::from_rgba_unmultiplied(24, 118, 78, 195)
                }
                LayerRole::TopSilk | LayerRole::BottomSilk => Color32::from_rgb(36, 38, 35),
                LayerRole::TopPaste | LayerRole::BottomPaste => Color32::from_rgb(86, 94, 102),
                LayerRole::EdgeOutline => Color32::from_rgb(164, 96, 14),
                LayerRole::DrillPth => Color32::from_rgb(176, 46, 44),
                LayerRole::DrillNpth => Color32::from_rgb(168, 92, 18),
            }
        }
    }
}

/// Built-in visual renderer for RS-274X Gerber artwork and Excellon CNC drill files.
pub struct GerberCanvasRenderer {
    descriptor: RendererDescriptor,
}

impl GerberCanvasRenderer {
    pub fn new() -> Self {
        Self {
            descriptor: RendererDescriptor::builtin(
                "builtin.gerber_canvas",
                "Gerber Canvas",
                RendererGroup::Visual,
                90,
                Some(MAX_GERBER_BYTES),
                true,
                "Interactive pure-Rust vector canvas for RS-274X Gerber and Excellon drill layers",
            ),
        }
    }
}

impl Default for GerberCanvasRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl FileRenderer for GerberCanvasRenderer {
    fn descriptor(&self) -> &RendererDescriptor {
        &self.descriptor
    }

    fn score(&self, probe: &FileProbe, profile: RenderProfile) -> Option<i16> {
        if !probe.is_text {
            return None;
        }
        if probe.size > MAX_GERBER_BYTES {
            return None;
        }
        if let Some(limit) = profile.max_bytes() {
            if probe.size > limit {
                return None;
            }
        }
        let fmt = probe.format_id.as_str();
        let ext = probe.ext.as_str();
        if matches!(fmt, "gerber" | "excellon") || is_cam_ext(ext) {
            return Some(90);
        }
        None
    }

    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
        let (text, read_truncated) = input.read_text_capped(MAX_GERBER_BYTES)?;
        let doc = parse_cam_document(&text, &input.display_name, &input.probe, read_truncated)?;
        Ok(Box::new(GerberCanvasView::new(doc)))
    }
}

fn is_cam_ext(ext: &str) -> bool {
    matches!(
        ext,
        "gbr"
            | "ger"
            | "gerber"
            | "gtl"
            | "gbl"
            | "gts"
            | "gbs"
            | "gto"
            | "gbo"
            | "gtp"
            | "gbp"
            | "gko"
            | "gml"
            | "gm1"
            | "gm2"
            | "gm3"
            | "drl"
            | "xln"
            | "exc"
    ) || super::super::probe::is_numbered_gerber_ext(ext)
}

// ============================================================================
// Viewport Transform (Gerber/Excellon Cartesian +Y UP -> Screen +Y DOWN)
// ============================================================================

#[derive(Clone, Copy, Debug)]
struct CamViewport {
    world_center: [f64; 2],
    screen_center: Pos2,
    scale: f64,
    visible_world: BBox,
}

impl CamViewport {
    fn compute(bounds: BBox, canvas_rect: Rect, zoom: f32, pan: Vec2, pad_px: f64) -> Self {
        let bw = bounds.width().max(1.0);
        let bh = bounds.height().max(1.0);
        let inner_w = (canvas_rect.width() as f64 - pad_px * 2.0).max(8.0);
        let inner_h = (canvas_rect.height() as f64 - pad_px * 2.0).max(8.0);
        let fit_scale = (inner_w / bw).min(inner_h / bh).max(1e-4);
        let scale = (fit_scale * (zoom.max(1e-3) as f64)).max(1e-4);
        let world_center = if bounds.valid {
            bounds.center()
        } else {
            [0.0, 0.0]
        };
        let screen_center = canvas_rect.center() + pan;

        let inv = |pos: Pos2| -> [f64; 2] {
            let sx = (pos.x - screen_center.x) as f64 / scale;
            let sy = (pos.y - screen_center.y) as f64 / scale;
            [world_center[0] + sx, world_center[1] - sy]
        };
        let p0 = inv(canvas_rect.min);
        let p1 = inv(canvas_rect.max);
        let visible_world = BBox {
            min: [p0[0].min(p1[0]), p0[1].min(p1[1])],
            max: [p0[0].max(p1[0]), p0[1].max(p1[1])],
            valid: p0[0].is_finite()
                && p0[1].is_finite()
                && p1[0].is_finite()
                && p1[1].is_finite(),
        };

        Self {
            world_center,
            screen_center,
            scale,
            visible_world,
        }
    }

    #[inline]
    fn to_screen(self, pt: [f64; 2]) -> Pos2 {
        let dx = pt[0] - self.world_center[0];
        let dy = pt[1] - self.world_center[1];
        Pos2::new(
            self.screen_center.x + (dx * self.scale) as f32,
            self.screen_center.y - (dy * self.scale) as f32,
        )
    }

    #[inline]
    fn to_world(self, pos: Pos2) -> [f64; 2] {
        let sx = (pos.x - self.screen_center.x) as f64 / self.scale;
        let sy = (pos.y - self.screen_center.y) as f64 / self.scale;
        [self.world_center[0] + sx, self.world_center[1] - sy]
    }

    #[inline]
    fn rect_to_screen(&self, bbox: BBox) -> Rect {
        let a = self.to_screen(bbox.min);
        let b = self.to_screen(bbox.max);
        Rect::from_min_max(
            Pos2::new(a.x.min(b.x), a.y.min(b.y)),
            Pos2::new(a.x.max(b.x), a.y.max(b.y)),
        )
    }

    #[inline]
    fn len_px(&self, mm: f64) -> f32 {
        (mm * self.scale) as f32
    }
}

// ============================================================================
// Interactive egui Canvas View
// ============================================================================

struct GerberCanvasView {
    doc: CamDoc,
    fit_mode: bool,
    zoom: f32,
    pan: Vec2,
    show_grid: bool,
    invert_polarity: bool,
    cursor_world: Option<[f64; 2]>,
    prev_hud_rect: Option<Rect>,
    prev_scale_rect: Option<Rect>,
}

impl GerberCanvasView {
    fn new(doc: CamDoc) -> Self {
        Self {
            doc,
            fit_mode: true,
            zoom: 1.0,
            pan: Vec2::ZERO,
            show_grid: true,
            invert_polarity: false,
            cursor_world: None,
            prev_hud_rect: None,
            prev_scale_rect: None,
        }
    }

    fn reset_view(&mut self) {
        self.fit_mode = true;
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
    }

    fn step_zoom(&mut self, factor: f32) {
        let prev = self.zoom.max(1e-4_f32);
        let next = (prev * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        let ratio = next / prev;
        self.fit_mode = false;
        self.zoom = next;
        self.pan *= ratio;
    }

    fn copy_summary(&self) -> String {
        let dims = if self.doc.bounds.valid {
            format!(
                "{:.2} \u{00D7} {:.2} mm",
                self.doc.bounds.width(),
                self.doc.bounds.height()
            )
        } else {
            "empty".to_owned()
        };
        match self.doc.kind {
            CamKind::Gerber => format!(
                "{} | {} | {} | {} | {} apertures | {} draws, {} flashes, {} regions",
                self.doc.filename,
                self.doc.role.label(),
                self.doc.units.short_label(),
                dims,
                self.doc.aperture_or_tool_count,
                self.doc.draw_count,
                self.doc.flash_count,
                self.doc.region_count
            ),
            CamKind::Excellon => format!(
                "{} | {} | {} | {} | {} tools | {} hits, {} slots",
                self.doc.filename,
                self.doc.role.label(),
                self.doc.units.short_label(),
                dims,
                self.doc.aperture_or_tool_count,
                self.doc.hit_count,
                self.doc.slot_count
            ),
        }
    }

    fn paint_canvas(
        &self,
        painter: &egui::Painter,
        rect: Rect,
        xf: &CamViewport,
        gt: GerberTheme,
        br_reserve: f32,
    ) -> Option<Rect> {
        painter.rect_filled(rect, CornerRadius::ZERO, gt.substrate);

        if self.show_grid {
            paint_metric_grid(painter, rect, xf, gt);
        }

        let has_geom = !self.doc.gerber_prims.is_empty()
            || !self.doc.drill_hits.is_empty()
            || !self.doc.drill_slots.is_empty();

        if !has_geom {
            let msg = painter.layout_no_wrap(
                "No geometry primitives in layer".to_owned(),
                FontId::proportional(13.0_f32),
                gt.hud_muted,
            );
            let pos = Pos2::new(
                rect.center().x - msg.size().x * 0.5,
                rect.center().y - msg.size().y * 0.5,
            );
            painter.galley(pos, msg, gt.hud_muted);
            return None;
        }

        let fg = gt.layer_color(self.doc.role);
        let (dark_col, clear_col) = if self.invert_polarity {
            (gt.substrate, fg)
        } else {
            (fg, gt.substrate)
        };

        if self.doc.bounds.valid {
            let sr = xf.rect_to_screen(self.doc.bounds);
            if self.invert_polarity && self.doc.kind == CamKind::Gerber {
                // Negative polarity plane: flood board envelope with layer ink so Dark
                // primitives render as crisp clearances.
                let plane_rect = sr.expand(4.0_f32).intersect(rect);
                if plane_rect.width() > 0.0 && plane_rect.height() > 0.0 {
                    painter.rect_filled(plane_rect, CornerRadius::ZERO, fg);
                }
            }
            if self.doc.role != LayerRole::EdgeOutline && sr.width() >= 4.0 && sr.height() >= 4.0 {
                painter.rect_stroke(
                    sr,
                    CornerRadius::ZERO,
                    Stroke::new(0.8_f32, gt.bounds_guide),
                    StrokeKind::Outside,
                );
            }
        }

        match self.doc.kind {
            CamKind::Gerber => {
                for prim in &self.doc.gerber_prims {
                    paint_gerber_prim(painter, xf, prim, dark_col, clear_col);
                }
            }
            CamKind::Excellon => {
                let drill_ring = if self.invert_polarity {
                    gt.hud_text
                } else {
                    fg
                };
                for slot in &self.doc.drill_slots {
                    paint_drill_slot(painter, xf, slot, drill_ring);
                }
                for hit in &self.doc.drill_hits {
                    paint_drill_hit(painter, xf, hit, drill_ring, gt.drill_core);
                }
            }
        }

        // Top-left crisp floating layer role micro-badge (canvas-first; replaces the legacy top bar).
        paint_layer_badge_hud(painter, rect, &self.doc, fg, gt);

        paint_scale_and_cursor_hud(painter, rect, xf, self.cursor_world, gt, br_reserve)
    }
}

impl RenderedView for GerberCanvasView {
    fn renderer_id(&self) -> &str {
        "builtin.gerber_canvas"
    }

    fn label(&self) -> &str {
        match self.doc.kind {
            CamKind::Gerber => "Gerber Layer",
            CamKind::Excellon => "Excellon Drill",
        }
    }

    fn capabilities(&self) -> ViewCapabilities {
        ViewCapabilities {
            searchable: false,
            copyable: true,
            zoomable: false,
            wrappable: false,
        }
    }

    fn has_own_hud(&self) -> bool {
        true
    }

    fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
        match cmd {
            ViewCommand::ResetZoom => self.reset_view(),
            ViewCommand::Copy => ctx.copy_text(self.copy_summary()),
            ViewCommand::Find(_) | ViewCommand::ToggleWrap => {}
        }
    }

    fn metadata_chips(&self) -> Vec<MetadataChip> {
        let mut chips = vec![
            MetadataChip::tinted(self.doc.role.label(), self.doc.role.badge_color()),
            MetadataChip::plain(self.doc.units.short_label()),
        ];
        if self.doc.bounds.valid {
            chips.push(MetadataChip::plain(format!(
                "{:.1} \u{00D7} {:.1} mm",
                self.doc.bounds.width(),
                self.doc.bounds.height()
            )));
        }
        match self.doc.kind {
            CamKind::Gerber => {
                chips.push(MetadataChip::plain(plural_count(
                    self.doc.aperture_or_tool_count,
                    "aperture",
                    "apertures",
                )));
                chips.push(MetadataChip::plain(plural_count(
                    self.doc.draw_count,
                    "draw",
                    "draws",
                )));
                chips.push(MetadataChip::plain(plural_count(
                    self.doc.flash_count,
                    "flash",
                    "flashes",
                )));
            }
            CamKind::Excellon => {
                chips.push(MetadataChip::plain(plural_count(
                    self.doc.aperture_or_tool_count,
                    "tool",
                    "tools",
                )));
                chips.push(MetadataChip::plain(plural_count(
                    self.doc.hit_count,
                    "hit",
                    "hits",
                )));
            }
        }
        if self.doc.capped {
            chips.push(MetadataChip::tinted(
                "Capped",
                super::super::chrome_kit::AMBER_TONE,
            ));
        }
        chips
    }

    fn truncation_notice(&self) -> Option<String> {
        if !self.doc.capped {
            return None;
        }
        Some(match self.doc.kind {
            CamKind::Gerber => format!(
                "Gerber layer capped at preview limit ({} draws, {} flashes, {} regions shown; trailing geometry omitted)",
                self.doc.draw_count, self.doc.flash_count, self.doc.region_count
            ),
            CamKind::Excellon => format!(
                "Excellon drill file capped at preview limit ({} hits, {} slots shown; trailing geometry omitted)",
                self.doc.hit_count, self.doc.slot_count
            ),
        })
    }

    fn ui(&mut self, ui: &mut Ui, _actions: &mut Vec<ShellAction>) {
        let p = theme::palette(ui);
        let gt = GerberTheme::from_palette(p);

        // Full-bleed edge-to-edge canvas (0px top bar chrome).
        let avail = ui.available_rect_before_wrap();
        let canvas_rect = Rect::from_min_size(
            avail.min,
            Vec2::new(avail.width().max(48.0_f32), avail.height().max(48.0_f32)),
        );

        if self.fit_mode {
            self.zoom = 1.0;
            self.pan = Vec2::ZERO;
        }

        let popup_open = egui::Popup::is_any_open(ui.ctx());
        if !ui.ctx().wants_keyboard_input() && !popup_open {
            let (zoom_in, zoom_out, fit_key, grid_key, pol_key) = ui.input_mut(|i| {
                let zoom_in = i.consume_key(egui::Modifiers::NONE, egui::Key::Plus)
                    || i.consume_key(egui::Modifiers::SHIFT, egui::Key::Plus)
                    || i.consume_key(egui::Modifiers::NONE, egui::Key::Equals)
                    || i.consume_key(egui::Modifiers::SHIFT, egui::Key::Equals);
                let zoom_out = i.consume_key(egui::Modifiers::NONE, egui::Key::Minus)
                    || i.consume_key(egui::Modifiers::SHIFT, egui::Key::Minus);
                let fit_key = i.consume_key(egui::Modifiers::NONE, egui::Key::Num0);
                let grid_key = i.consume_key(egui::Modifiers::NONE, egui::Key::G);
                let pol_key = i.consume_key(egui::Modifiers::NONE, egui::Key::P);
                (zoom_in, zoom_out, fit_key, grid_key, pol_key)
            });
            if fit_key {
                self.reset_view();
            } else if zoom_in {
                self.step_zoom(1.25_f32);
            } else if zoom_out {
                self.step_zoom(1.0_f32 / 1.25_f32);
            }
            if grid_key {
                self.show_grid = !self.show_grid;
            }
            if pol_key {
                self.invert_polarity = !self.invert_polarity;
            }
        }

        let mut response = ui.allocate_rect(canvas_rect, Sense::click_and_drag());
        let (pointer_pos, press_origin) =
            ui.input(|i| (i.pointer.hover_pos(), i.pointer.press_origin()));
        let interact_pos = response.interact_pointer_pos();
        let in_hud = |pos: Pos2| {
            self.prev_hud_rect.is_some_and(|r| r.contains(pos))
                || self.prev_scale_rect.is_some_and(|r| r.contains(pos))
        };
        let pointer_over_hud = popup_open || pointer_pos.is_some_and(in_hud);
        let press_in_hud =
            popup_open || press_origin.is_some_and(in_hud) || interact_pos.is_some_and(in_hud);

        if response.dragged() && !press_in_hud {
            self.fit_mode = false;
            self.pan += ui.input(|i| i.pointer.delta());
            response = response.on_hover_cursor(CursorIcon::Grabbing);
        } else if response.hovered() && !pointer_over_hud {
            response = response.on_hover_cursor(CursorIcon::Grab);
        }

        if response.hovered() && !pointer_over_hud {
            let (zoom_delta, scroll_y) =
                ui.input(|i| (i.zoom_delta(), i.smooth_scroll_delta.y));
            let factor = if (zoom_delta - 1.0_f32).abs() > 1e-4_f32 {
                zoom_delta
            } else if scroll_y.abs() > 0.01_f32 {
                (scroll_y * 0.0028_f32).exp()
            } else {
                1.0_f32
            };
            if (factor - 1.0_f32).abs() > 1e-4_f32 {
                let prev = self.zoom;
                let next = (prev * factor).clamp(MIN_ZOOM, MAX_ZOOM);
                if let Some(cursor) = response.hover_pos() {
                    let anchor = cursor - canvas_rect.center();
                    let ratio = next / prev.max(1e-4_f32);
                    self.pan = anchor * (1.0_f32 - ratio) + self.pan * ratio;
                }
                self.fit_mode = false;
                self.zoom = next;
            }
        }

        if response.double_clicked() && !press_in_hud && !pointer_over_hud {
            self.reset_view();
        }

        if self.fit_mode {
            self.zoom = 1.0;
            self.pan = Vec2::ZERO;
        }

        let bounds = self.doc.bounds;
        let mut xf = CamViewport::compute(bounds, canvas_rect, self.zoom, self.pan, FIT_PAD_PX);
        if !self.fit_mode && bounds.valid {
            let max_pan_x = ((bounds.width() * xf.scale) as f32 * 0.72
                + canvas_rect.width() * 0.42)
                .max(120.0_f32);
            let max_pan_y = ((bounds.height() * xf.scale) as f32 * 0.72
                + canvas_rect.height() * 0.42)
                .max(120.0_f32);
            let clamped = Vec2::new(
                self.pan.x.clamp(-max_pan_x, max_pan_x),
                self.pan.y.clamp(-max_pan_y, max_pan_y),
            );
            if clamped != self.pan {
                self.pan = clamped;
                xf = CamViewport::compute(bounds, canvas_rect, self.zoom, self.pan, FIT_PAD_PX);
            }
        }

        self.cursor_world = if pointer_over_hud {
            None
        } else {
            response.hover_pos().map(|hp| xf.to_world(hp))
        };

        let safe = super::super::shell::hud_safe_zones(ui.ctx());
        let br_reserve = if safe.bottom_right_width > 0.0_f32 {
            safe.bottom_right_width + 8.0_f32
        } else {
            0.0_f32
        };
        let painter = ui.painter_at(canvas_rect);
        let scale_rect = self.paint_canvas(&painter, canvas_rect, &xf, gt, br_reserve);
        self.prev_scale_rect = scale_rect;

        // Unified floating bottom-center glass HUD pill:
        // `[−] 100% [+] [Fit] | [Grid] [Polarity]` matching kicad/canvas.rs & visual.rs
        if canvas_rect.width() >= 180.0_f32 && canvas_rect.height() >= 68.0_f32 {
            let dock_h = 26.0_f32;
            let left_floor = scale_rect
                .map(|r| r.right() + 8.0_f32)
                .unwrap_or(canvas_rect.left() + HUD_INSET);
            let bottom_row_right = canvas_rect.right() - HUD_INSET - br_reserve;
            let full_right = canvas_rect.right() - HUD_INSET;
            let prev_w = self.prev_hud_rect.map(|r| r.width());
            let max_avail_w = (full_right - canvas_rect.left() - HUD_INSET).max(120.0_f32);
            let dock_w = prev_w.unwrap_or(238.0_f32).min(max_avail_w);
            let ideal_left = canvas_rect.center().x - dock_w * 0.5_f32;
            // If scale bar + dock + bottom-right pill all fit on one line, place on bottom row;
            // otherwise float cleanly onto row 2 clear of both the scale bar and bottom-right pill.
            let fits_same_row = left_floor + dock_w <= bottom_row_right + 1.0_f32;
            let (dock_left, dock_bottom, dock_max_right) = if fits_same_row {
                let right_limit =
                    bottom_row_right.max(canvas_rect.left() + HUD_INSET + 80.0_f32);
                let l = ideal_left
                    .max(left_floor)
                    .min((right_limit - dock_w).max(canvas_rect.left() + HUD_INSET));
                (l, canvas_rect.bottom() - HUD_INSET, right_limit.max(l + 80.0_f32))
            } else {
                let l = ideal_left.clamp(
                    canvas_rect.left() + HUD_INSET,
                    (full_right - dock_w).max(canvas_rect.left() + HUD_INSET),
                );
                let above_scale = scale_rect
                    .map(|r| r.top() - 6.0_f32)
                    .unwrap_or(canvas_rect.bottom() - HUD_INSET);
                let above_info = if safe.bottom_right_height > 0.0_f32 {
                    canvas_rect.bottom() - HUD_INSET - safe.bottom_right_height - 6.0_f32
                } else {
                    canvas_rect.bottom() - HUD_INSET
                };
                let lifted = above_scale
                    .min(above_info)
                    .max(canvas_rect.top() + HUD_INSET + dock_h);
                (l, lifted, full_right.max(l + 80.0_f32))
            };
            let dock_max = Rect::from_min_max(
                Pos2::new(dock_left, dock_bottom - dock_h),
                Pos2::new(dock_max_right, dock_bottom),
            );

            let zoom_pct = (self.zoom * 100.0_f32).round().max(1.0_f32) as u32;
            let is_fit = self.fit_mode && self.pan.length_sq() < 4.0_f32;
            let mut hud_changed = false;

            let hud_resp = ui.scope_builder(
                UiBuilder::new()
                    .id_salt("gerber-canvas-hud")
                    .max_rect(dock_max)
                    .layout(egui::Layout::left_to_right(Align::Center)),
                |ui| {
                    ui.set_clip_rect(canvas_rect.intersect(ui.clip_rect()));
                    {
                        let w = &mut ui.visuals_mut().widgets;
                        w.hovered.weak_bg_fill = gt.hud_hover_bg;
                        w.hovered.bg_fill = gt.hud_hover_bg;
                        w.hovered.bg_stroke = Stroke::NONE;
                        w.active.weak_bg_fill = gt.hud_active_bg;
                        w.active.bg_fill = gt.hud_active_bg;
                        w.active.bg_stroke = Stroke::NONE;
                    }
                    egui::Frame::new()
                        .fill(gt.hud_bg)
                        .stroke(Stroke::new(0.95_f32, gt.hud_border))
                        .corner_radius(CornerRadius::same(13))
                        .inner_margin(Margin::symmetric(8, 2))
                        .show(ui, |ui| {
                            ui.set_height(22.0_f32);
                            ui.spacing_mut().item_spacing = Vec2::new(2.0_f32, 0.0_f32);
                            ui.spacing_mut().button_padding = Vec2::new(5.0_f32, 1.0_f32);
                            ui.spacing_mut().interact_size = Vec2::new(18.0_f32, 20.0_f32);

                            if hud_btn(ui, "−", false, p)
                                .on_hover_text("Zoom out (-)")
                                .clicked()
                            {
                                self.step_zoom(1.0_f32 / 1.25_f32);
                                hud_changed = true;
                            }
                            let zoom_lbl = format!("{zoom_pct}%");
                            if hud_btn(ui, &zoom_lbl, false, p)
                                .on_hover_text("Click to fit layer to canvas (0)")
                                .clicked()
                            {
                                self.reset_view();
                                hud_changed = true;
                            }
                            if hud_btn(ui, "+", false, p)
                                .on_hover_text("Zoom in (+)")
                                .clicked()
                            {
                                self.step_zoom(1.25_f32);
                                hud_changed = true;
                            }
                            if hud_btn(ui, "Fit", is_fit, p)
                                .on_hover_text("Reset zoom and center layer (double-click or 0)")
                                .clicked()
                            {
                                self.reset_view();
                                hud_changed = true;
                            }

                            hud_divider(ui, p);

                            if hud_btn(ui, "Grid", self.show_grid, p)
                                .on_hover_text("Toggle metric reference grid (G)")
                                .clicked()
                            {
                                self.show_grid = !self.show_grid;
                                hud_changed = true;
                            }
                            let pol_label = if self.invert_polarity {
                                "Polarity −"
                            } else {
                                "Polarity"
                            };
                            if hud_btn(ui, pol_label, self.invert_polarity, p)
                                .on_hover_text("Invert Gerber polarity (positive / negative plane) (P)")
                                .clicked()
                            {
                                self.invert_polarity = !self.invert_polarity;
                                hud_changed = true;
                            }
                        })
                        .response
                        .rect
                },
            );

            let actual_rect = hud_resp.inner;
            let width_shifted = prev_w.is_none_or(|w| (w - actual_rect.width()).abs() > 0.5_f32);
            self.prev_hud_rect = Some(actual_rect);
            if hud_changed || width_shifted {
                ui.ctx().request_repaint();
            }
        } else {
            self.prev_hud_rect = None;
        }
    }
}

// ============================================================================
// Vector Painting Helpers
// ============================================================================

fn paint_gerber_prim(
    painter: &egui::Painter,
    xf: &CamViewport,
    prim: &GerberPrim,
    dark_col: Color32,
    clear_col: Color32,
) {
    match prim {
        GerberPrim::Stroke {
            pts,
            width,
            polarity,
            round_cap,
            bbox,
        } => {
            if pts.is_empty() || (bbox.valid && !bbox.intersects(xf.visible_world)) {
                return;
            }
            let color = match polarity {
                Polarity::Dark => dark_col,
                Polarity::Clear => clear_col,
            };
            let w_px = xf.len_px(*width).max(1.15_f32);
            if pts.len() == 1 {
                let c = xf.to_screen(pts[0]);
                painter.circle_filled(c, (w_px * 0.5).max(1.25_f32), color);
                return;
            }
            if pts.len() == 2 {
                let a = xf.to_screen(pts[0]);
                let b = xf.to_screen(pts[1]);
                if (a - b).length_sq() < 0.01_f32 {
                    painter.circle_filled(a, (w_px * 0.5).max(1.25_f32), color);
                } else {
                    painter.line_segment([a, b], Stroke::new(w_px, color));
                    if *round_cap && w_px >= 2.5_f32 && color.a() >= 250 {
                        let r = w_px * 0.5;
                        painter.circle_filled(a, r, color);
                        painter.circle_filled(b, r, color);
                    }
                }
                return;
            }
            let screen_pts: Vec<Pos2> = pts.iter().map(|p| xf.to_screen(*p)).collect();
            let first = screen_pts[0];
            let last = screen_pts[screen_pts.len() - 1];
            painter.add(Shape::line(screen_pts, Stroke::new(w_px, color)));
            if *round_cap && w_px >= 2.5_f32 && color.a() >= 250 {
                let r = w_px * 0.5;
                painter.circle_filled(first, r, color);
                painter.circle_filled(last, r, color);
            }
        }
        GerberPrim::Flash {
            pos,
            aperture,
            polarity,
            bbox,
        } => {
            if bbox.valid && !bbox.intersects(xf.visible_world) {
                return;
            }
            let color = match polarity {
                Polarity::Dark => dark_col,
                Polarity::Clear => clear_col,
            };
            let c = xf.to_screen(*pos);
            let hole = match *aperture {
                Aperture::Circle { diameter, hole } => {
                    let r_px = (xf.len_px(diameter) * 0.5).max(1.25_f32);
                    painter.circle_filled(c, r_px, color);
                    hole
                }
                Aperture::Rect {
                    width,
                    height,
                    hole,
                } => {
                    let w_px = xf.len_px(width).max(2.0_f32);
                    let h_px = xf.len_px(height).max(2.0_f32);
                    painter.rect_filled(
                        Rect::from_center_size(c, Vec2::new(w_px, h_px)),
                        CornerRadius::ZERO,
                        color,
                    );
                    hole
                }
                Aperture::Obround {
                    width,
                    height,
                    hole,
                } => {
                    let w_px = xf.len_px(width).max(2.0_f32);
                    let h_px = xf.len_px(height).max(2.0_f32);
                    let r_px = (w_px.min(h_px) * 0.5).min(255.0_f32);
                    painter.rect_filled(
                        Rect::from_center_size(c, Vec2::new(w_px, h_px)),
                        CornerRadius::same(r_px.round() as u8),
                        color,
                    );
                    hole
                }
                Aperture::Polygon {
                    outer_diam,
                    vertices,
                    rotation_deg,
                    hole,
                } => {
                    let r_mm = (outer_diam * 0.5).max(1e-4);
                    let n = vertices.clamp(3, 64);
                    let base_rad = rotation_deg.to_radians();
                    let mut poly = Vec::with_capacity(n);
                    for k in 0..n {
                        let ang = base_rad + TAU * (k as f64 / n as f64);
                        let (sin, cos) = ang.sin_cos();
                        poly.push(xf.to_screen([pos[0] + r_mm * cos, pos[1] + r_mm * sin]));
                    }
                    painter.add(Shape::convex_polygon(poly, color, Stroke::NONE));
                    hole
                }
            };

            if hole > 0.0 && *polarity == Polarity::Dark {
                let hr_px = xf.len_px(hole) * 0.5;
                if hr_px >= 0.75_f32 {
                    painter.circle_filled(c, hr_px, clear_col);
                }
            }
        }
        GerberPrim::Region {
            verts,
            tris,
            polarity,
            bbox,
        } => {
            if verts.len() < 3 || (bbox.valid && !bbox.intersects(xf.visible_world)) {
                return;
            }
            let color = match polarity {
                Polarity::Dark => dark_col,
                Polarity::Clear => clear_col,
            };
            if !tris.is_empty() {
                paint_triangulated_region(painter, xf, verts, tris, color);
            } else {
                let mut pts: Vec<Pos2> = verts.iter().map(|p| xf.to_screen(*p)).collect();
                pts.push(pts[0]);
                painter.add(Shape::line(pts, Stroke::new(1.1_f32, color)));
            }
        }
    }
}

fn paint_triangulated_region(
    painter: &egui::Painter,
    xf: &CamViewport,
    verts: &[[f64; 2]],
    tris: &[[u32; 3]],
    color: Color32,
) {
    if verts.len() < 3 || tris.is_empty() || color.a() == 0 {
        return;
    }
    let clip = painter.clip_rect();
    let n = verts.len() as u32;
    let mut screen_pts = Vec::with_capacity(verts.len());
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for pt in verts {
        let sp = xf.to_screen(*pt);
        min_x = min_x.min(sp.x);
        min_y = min_y.min(sp.y);
        max_x = max_x.max(sp.x);
        max_y = max_y.max(sp.y);
        screen_pts.push(sp);
    }
    if max_x < clip.min.x || min_x > clip.max.x || max_y < clip.min.y || min_y > clip.max.y {
        return;
    }

    let mut mesh = egui::Mesh::with_texture(TextureId::default());
    let fully_inside = min_x >= clip.min.x
        && max_x <= clip.max.x
        && min_y >= clip.min.y
        && max_y <= clip.max.y;
    if fully_inside || tris.len() <= 64 {
        mesh.vertices.reserve(screen_pts.len());
        for sp in screen_pts {
            mesh.colored_vertex(sp, color);
        }
        mesh.indices.reserve(tris.len() * 3);
        for tri in tris {
            if tri[0] < n && tri[1] < n && tri[2] < n {
                mesh.add_triangle(tri[0], tri[1], tri[2]);
            }
        }
    } else {
        let mut remap = vec![u32::MAX; verts.len()];
        for tri in tris {
            let (i0, i1, i2) = (tri[0], tri[1], tri[2]);
            if i0 >= n || i1 >= n || i2 >= n {
                continue;
            }
            let p0 = screen_pts[i0 as usize];
            let p1 = screen_pts[i1 as usize];
            let p2 = screen_pts[i2 as usize];
            if p0.x.max(p1.x).max(p2.x) < clip.min.x
                || p0.x.min(p1.x).min(p2.x) > clip.max.x
                || p0.y.max(p1.y).max(p2.y) < clip.min.y
                || p0.y.min(p1.y).min(p2.y) > clip.max.y
            {
                continue;
            }
            let mut map_vert = |orig: u32, sp: Pos2| -> u32 {
                let slot = &mut remap[orig as usize];
                if *slot == u32::MAX {
                    let next = mesh.vertices.len() as u32;
                    mesh.colored_vertex(sp, color);
                    *slot = next;
                }
                *slot
            };
            let m0 = map_vert(i0, p0);
            let m1 = map_vert(i1, p1);
            let m2 = map_vert(i2, p2);
            mesh.add_triangle(m0, m1, m2);
        }
    }
    if !mesh.indices.is_empty() {
        painter.add(Shape::mesh(mesh));
    }
}

fn paint_drill_hit(
    painter: &egui::Painter,
    xf: &CamViewport,
    hit: &DrillHit,
    ring_col: Color32,
    drill_core: Color32,
) {
    let r_mm = hit.diameter * 0.5;
    let bb = BBox {
        min: [hit.pos[0] - r_mm, hit.pos[1] - r_mm],
        max: [hit.pos[0] + r_mm, hit.pos[1] + r_mm],
        valid: true,
    };
    if !bb.intersects(xf.visible_world) {
        return;
    }

    let c = xf.to_screen(hit.pos);
    let r_px = xf.len_px(r_mm).max(2.5_f32);
    let ring_w = (r_px * 0.24_f32).clamp(1.4_f32, 3.0_f32);
    let inner_tint = Color32::from_rgba_unmultiplied(ring_col.r(), ring_col.g(), ring_col.b(), 44);

    painter.circle_filled(c, r_px, drill_core);
    painter.circle_filled(c, r_px, inner_tint);
    painter.circle_stroke(c, r_px, Stroke::new(ring_w, ring_col));

    if r_px >= 5.5_f32 {
        let arm = (r_px * 0.45_f32).clamp(2.5_f32, 8.0_f32);
        let cross_col =
            Color32::from_rgba_unmultiplied(ring_col.r(), ring_col.g(), ring_col.b(), 170);
        let stroke = Stroke::new(0.9_f32, cross_col);
        painter.line_segment([Pos2::new(c.x - arm, c.y), Pos2::new(c.x + arm, c.y)], stroke);
        painter.line_segment([Pos2::new(c.x, c.y - arm), Pos2::new(c.x, c.y + arm)], stroke);
    }
}

fn paint_drill_slot(
    painter: &egui::Painter,
    xf: &CamViewport,
    slot: &DrillSlot,
    ring_col: Color32,
) {
    if slot.bbox.valid && !slot.bbox.intersects(xf.visible_world) {
        return;
    }
    let a = xf.to_screen(slot.start);
    let b = xf.to_screen(slot.end);
    let d_px = xf.len_px(slot.diameter).max(5.0_f32);
    let r_px = d_px * 0.5;
    let ring_w = (r_px * 0.22_f32).clamp(1.4_f32, 3.0_f32);
    let fill_col = Color32::from_rgba_unmultiplied(ring_col.r(), ring_col.g(), ring_col.b(), 54);

    painter.line_segment([a, b], Stroke::new(d_px, fill_col));
    painter.circle_filled(a, r_px, fill_col);
    painter.circle_filled(b, r_px, fill_col);

    let dir = b - a;
    let len = dir.length();
    if len > 0.5_f32 {
        let normal = Vec2::new(-dir.y / len, dir.x / len) * r_px;
        let stroke = Stroke::new(ring_w, ring_col);
        painter.line_segment([a + normal, b + normal], stroke);
        painter.line_segment([a - normal, b - normal], stroke);
        painter.circle_stroke(a, r_px, Stroke::new(ring_w * 0.85, ring_col));
        painter.circle_stroke(b, r_px, Stroke::new(ring_w * 0.85, ring_col));
    } else {
        painter.circle_stroke(a, r_px, Stroke::new(ring_w, ring_col));
    }
}

fn metric_grid_index_range(vis: BBox, step: f64) -> Option<((i64, i64), (i64, i64))> {
    if !vis.valid
        || !step.is_finite()
        || step <= 0.0
        || !vis.min[0].is_finite()
        || !vis.min[1].is_finite()
        || !vis.max[0].is_finite()
        || !vis.max[1].is_finite()
    {
        return None;
    }
    let fx0 = (vis.min[0] / step).floor();
    let fx1 = (vis.max[0] / step).ceil();
    let fy0 = (vis.min[1] / step).floor();
    let fy1 = (vis.max[1] / step).ceil();
    if !fx0.is_finite()
        || !fx1.is_finite()
        || !fy0.is_finite()
        || !fy1.is_finite()
        || fx0 < (i64::MIN as f64)
        || fx1 > (i64::MAX as f64)
        || fy0 < (i64::MIN as f64)
        || fy1 > (i64::MAX as f64)
    {
        return None;
    }
    let x0 = fx0 as i64;
    let x1 = fx1 as i64;
    let y0 = fy0 as i64;
    let y1 = fy1 as i64;
    if x1 < x0 || y1 < y0 || x0.abs_diff(x1) > 260 || y0.abs_diff(y1) > 260 {
        return None;
    }
    Some(((x0, x1), (y0, y1)))
}

fn paint_metric_grid(painter: &egui::Painter, rect: Rect, xf: &CamViewport, gt: GerberTheme) {
    const STEPS: [f64; 11] = [0.1, 0.25, 0.5, 1.0, 2.0, 2.5, 5.0, 10.0, 25.0, 50.0, 100.0];
    let step = STEPS
        .iter()
        .copied()
        .find(|&s| s * xf.scale >= 16.0)
        .unwrap_or(100.0);
    let Some(((x0, x1), (y0, y1))) = metric_grid_index_range(xf.visible_world, step) else {
        return;
    };
    for ix in x0..=x1 {
        let wx = (ix as f64) * step;
        let sx = xf.to_screen([wx, 0.0]).x;
        let col = if ix % 5 == 0 {
            gt.grid_major
        } else {
            gt.grid_minor
        };
        painter.line_segment(
            [Pos2::new(sx, rect.top()), Pos2::new(sx, rect.bottom())],
            Stroke::new(0.7_f32, col),
        );
    }
    for iy in y0..=y1 {
        let wy = (iy as f64) * step;
        let sy = xf.to_screen([0.0, wy]).y;
        let col = if iy % 5 == 0 {
            gt.grid_major
        } else {
            gt.grid_minor
        };
        painter.line_segment(
            [Pos2::new(rect.left(), sy), Pos2::new(rect.right(), sy)],
            Stroke::new(0.7_f32, col),
        );
    }
}

fn paint_layer_badge_hud(
    painter: &egui::Painter,
    rect: Rect,
    doc: &CamDoc,
    swatch_col: Color32,
    gt: GerberTheme,
) {
    if rect.width() < 160.0_f32 || rect.height() < 72.0_f32 {
        return;
    }
    let mut text = doc.role.label().to_owned();
    if doc.bounds.valid && rect.width() >= 280.0_f32 {
        text.push_str(&format!(
            " · {:.1}×{:.1} mm",
            doc.bounds.width(),
            doc.bounds.height()
        ));
    }
    if doc.capped {
        text.push_str(" · Capped");
    }
    let galley = painter.layout_no_wrap(
        text,
        FontId::new(10.5_f32, theme::font_mono_bold()),
        gt.hud_text,
    );
    let pad_x = 9.0_f32;
    let pad_y = 4.0_f32;
    let dot_space = 13.0_f32;
    let max_w = (rect.width() - HUD_INSET * 2.0_f32).max(60.0_f32);
    let pill_w = (pad_x * 2.0_f32 + dot_space + galley.size().x).min(max_w);
    let pill_h = (galley.size().y + pad_y * 2.0_f32).max(22.0_f32);
    let pill_rect = Rect::from_min_size(
        Pos2::new(rect.left() + HUD_INSET, rect.top() + HUD_INSET),
        Vec2::new(pill_w, pill_h),
    );
    painter.rect(
        pill_rect,
        CornerRadius::same(11),
        gt.hud_bg,
        Stroke::new(0.85_f32, gt.hud_border),
        StrokeKind::Inside,
    );
    let dot_c = Pos2::new(pill_rect.left() + pad_x + 3.5_f32, pill_rect.center().y);
    painter.circle_filled(dot_c, 3.8_f32, swatch_col.to_opaque());
    let text_pos = Pos2::new(
        pill_rect.left() + pad_x + dot_space,
        pill_rect.center().y - galley.size().y * 0.5_f32,
    );
    painter.galley(text_pos, galley, gt.hud_text);
}

fn paint_scale_and_cursor_hud(
    painter: &egui::Painter,
    rect: Rect,
    xf: &CamViewport,
    cursor_world: Option<[f64; 2]>,
    gt: GerberTheme,
    br_reserve: f32,
) -> Option<Rect> {
    if !xf.scale.is_finite() || xf.scale <= 0.0 {
        return None;
    }
    let mm_per_px = (1.0_f64 / xf.scale) as f32;
    let (step_mm, bar_px) = nice_scale_bar_mm(mm_per_px, 88.0_f32);
    if step_mm <= 0.0_f32 || bar_px <= 0.0_f32 || !bar_px.is_finite() {
        return None;
    }
    let label = format_scale_mm(step_mm);
    let zero_g = painter.layout_no_wrap("0".to_owned(), FontId::monospace(9.5_f32), gt.hud_muted);
    let lbl_g = painter.layout_no_wrap(
        label,
        FontId::new(10.0_f32, theme::font_mono_bold()),
        gt.hud_text,
    );
    let coord_g = cursor_world.map(|cw| {
        painter.layout_no_wrap(
            format!("X {:.2}  Y {:.2} mm", cw[0], cw[1]),
            FontId::monospace(9.8_f32),
            gt.hud_muted,
        )
    });

    let pad_x = 8.0_f32;
    let pad_y = 4.5_f32;
    let bar_section_w = bar_px.max(zero_g.size().x + lbl_g.size().x + 12.0_f32);
    let coord_w = coord_g.as_ref().map(|g| g.size().x + 12.0_f32).unwrap_or(0.0);
    let avail_bottom_w = (rect.width() - HUD_INSET * 2.0 - br_reserve - 6.0_f32).max(0.0_f32);
    let show_coord = bar_section_w + coord_w + pad_x * 2.0 < avail_bottom_w
        && bar_section_w + coord_w + pad_x * 2.0 + HUD_INSET * 2.0 < rect.width() * 0.44;
    let box_w = bar_section_w + (if show_coord { coord_w } else { 0.0 }) + pad_x * 2.0;
    let box_h = lbl_g.size().y + 10.5_f32 + pad_y * 2.0;

    if box_w > avail_bottom_w || box_h + HUD_INSET * 2.0 >= rect.height() {
        return None;
    }

    let sb_rect = Rect::from_min_size(
        Pos2::new(rect.left() + HUD_INSET, rect.bottom() - HUD_INSET - box_h),
        Vec2::new(box_w, box_h),
    );
    painter.rect(
        sb_rect,
        CornerRadius::same(7),
        gt.hud_bg,
        Stroke::new(0.85_f32, gt.hud_border),
        StrokeKind::Inside,
    );

    let x0 = sb_rect.left() + pad_x;
    let x1 = x0 + bar_px;
    let xm = (x0 + x1) * 0.5;
    let ly = sb_rect.top() + pad_y;
    painter.galley(Pos2::new(x0, ly), zero_g, gt.hud_muted);
    painter.galley(
        Pos2::new((x1 - lbl_g.size().x).max(x0 + 12.0_f32), ly),
        lbl_g,
        gt.hud_text,
    );

    let bt = sb_rect.bottom() - pad_y - 4.5_f32;
    let bb = sb_rect.bottom() - pad_y - 1.5_f32;
    painter.rect_filled(
        Rect::from_min_max(Pos2::new(x0, bt), Pos2::new(xm, bb)),
        CornerRadius::ZERO,
        gt.scale_fill_a,
    );
    painter.rect_filled(
        Rect::from_min_max(Pos2::new(xm, bt), Pos2::new(x1, bb)),
        CornerRadius::ZERO,
        gt.scale_fill_b,
    );
    painter.rect_stroke(
        Rect::from_min_max(Pos2::new(x0, bt), Pos2::new(x1, bb)),
        CornerRadius::ZERO,
        Stroke::new(0.8_f32, gt.hud_text),
        StrokeKind::Outside,
    );
    let tick = Stroke::new(1.0_f32, gt.hud_text);
    painter.line_segment([Pos2::new(x0, bt - 2.5), Pos2::new(x0, bb + 1.5)], tick);
    painter.line_segment(
        [Pos2::new(xm, bt - 1.5), Pos2::new(xm, bb + 0.5)],
        Stroke::new(0.85_f32, gt.hud_muted),
    );
    painter.line_segment([Pos2::new(x1, bt - 2.5), Pos2::new(x1, bb + 1.5)], tick);

    if show_coord {
        if let Some(cg) = coord_g {
            let cx = x0 + bar_section_w + 10.0_f32;
            let cy = sb_rect.center().y - cg.size().y * 0.5;
            painter.galley(Pos2::new(cx, cy), cg, gt.hud_muted);
        }
    }
    Some(sb_rect)
}

fn plural_count(n: usize, singular: &str, plural: &str) -> String {
    if n == 1 {
        format!("1 {singular}")
    } else {
        format!("{n} {plural}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gerber_metric_grid_index_range_rejects_extreme_bounds() {
        let extreme = BBox {
            min: [-1e20, -1e20],
            max: [1e20, 1e20],
            valid: true,
        };
        assert_eq!(metric_grid_index_range(extreme, 1.0), None);
        let normal = BBox {
            min: [0.0, 0.0],
            max: [50.0, 25.0],
            valid: true,
        };
        assert_eq!(
            metric_grid_index_range(normal, 5.0),
            Some(((0, 10), (0, 5)))
        );
    }
}
