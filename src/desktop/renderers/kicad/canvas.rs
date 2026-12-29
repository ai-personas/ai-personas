//! Canvas-first interactive KiCad Schematic, PCB, Footprint, and Symbol Library viewport.
//!
//! Renders KiCad IR edge-to-edge with zero permanent vertical toolbar chrome,
//! floating translucent HUD overlays (top-left summary + layers popover,
//! bottom-left surveyor scale bar + cursor coordinates, bottom-center zoom/grid/nets
//! dock, and an on-demand top-right inspector card), frustum-culled vector painting,
//! exact triangulated copper zone meshes, net highlighting, and spatial-grid picking.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use eframe::egui::{
    self, Align, Color32, CornerRadius, CursorIcon, FontId, Margin, Pos2, Rect, RichText, Sense,
    Shape, Stroke, StrokeKind, TextureId, Ui, UiBuilder, Vec2,
};

use super::geom::{
    self, axis_aligned_rect_bbox, bbox_of_pts, graphic_cull_bbox, graphic_layer,
    sch_prim_cull_bbox, track_cull_bbox, BBox,
};
use super::model::{
    HitId, KicadDoc, LabelKind, PadKind, PadShape, PcbDoc, PcbGraphic, PcbPad, PcbTrack, PcbVia,
    PcbZone, SchLabel, SchPrim, SchematicDoc, SpatialGrid, TriangulatedPoly,
};
use super::palette::{self, SchPalette};
use crate::desktop::renderers::{
    MetadataChip, RenderedView, ShellAction, ViewCapabilities, ViewCommand,
};
use crate::desktop::{design, theme};

const MIN_ZOOM: f32 = 0.15;
const MAX_ZOOM: f32 = 64.0;
const UNRELATED_ALPHA: f32 = 0.24;
const LOD_MIN_TEXT_PX: f32 = 5.5;
const HUD_INSET: f32 = 10.0;
const MAX_CANVAS_GALLEYS: usize = 4096;

// ---------------------------------------------------------------------------
// Shared Viewport Transform & Low-Level Vector Primitives (also used by diff.rs)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub(crate) struct ViewportXform {
    pub world_center: [f64; 2],
    pub screen_center: Pos2,
    pub scale: f64,
    pub flip_x: bool,
    pub visible_world: BBox,
}

impl ViewportXform {
    pub(crate) fn compute(
        bounds: BBox,
        canvas_rect: Rect,
        zoom: f32,
        pan: Vec2,
        flip_x: bool,
        pad_px: f64,
    ) -> (Self, f64) {
        let bw = bounds.width().max(1e-3);
        let bh = bounds.height().max(1e-3);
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
            let wx = if flip_x {
                world_center[0] - sx
            } else {
                world_center[0] + sx
            };
            let wy = world_center[1] + sy;
            [wx, wy]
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

        (
            Self {
                world_center,
                screen_center,
                scale,
                flip_x,
                visible_world,
            },
            fit_scale,
        )
    }

    #[inline]
    pub(crate) fn to_screen(self, pt: [f64; 2]) -> Pos2 {
        let dx = if self.flip_x {
            self.world_center[0] - pt[0]
        } else {
            pt[0] - self.world_center[0]
        };
        let dy = pt[1] - self.world_center[1];
        Pos2::new(
            self.screen_center.x + (dx * self.scale) as f32,
            self.screen_center.y + (dy * self.scale) as f32,
        )
    }

    #[inline]
    pub(crate) fn to_world(self, pos: Pos2) -> [f64; 2] {
        let sx = (pos.x - self.screen_center.x) as f64 / self.scale;
        let sy = (pos.y - self.screen_center.y) as f64 / self.scale;
        let wx = if self.flip_x {
            self.world_center[0] - sx
        } else {
            self.world_center[0] + sx
        };
        let wy = self.world_center[1] + sy;
        [wx, wy]
    }

    #[inline]
    pub(crate) fn rect_to_screen(&self, bbox: BBox) -> Rect {
        let a = self.to_screen(bbox.min);
        let b = self.to_screen(bbox.max);
        Rect::from_min_max(
            Pos2::new(a.x.min(b.x), a.y.min(b.y)),
            Pos2::new(a.x.max(b.x), a.y.max(b.y)),
        )
    }

    #[inline]
    pub(crate) fn len_px(&self, mm: f64) -> f32 {
        (mm * self.scale) as f32
    }
}

#[inline]
pub(crate) fn scale_alpha(color: Color32, factor: f32) -> Color32 {
    let a = ((color.a() as f32) * factor.clamp(0.0, 1.0)).round() as u8;
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), a)
}

#[inline]
pub(crate) fn with_alpha(color: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

pub(crate) fn nice_scale_bar_mm(px_per_mm: f64) -> Option<(f64, f32)> {
    if !px_per_mm.is_finite() || px_per_mm <= 0.0 {
        return None;
    }
    const STEPS: [f64; 14] = [
        0.05, 0.1, 0.2, 0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 25.0, 50.0, 100.0, 200.0, 500.0,
    ];
    let mut best: Option<(f64, f32)> = None;
    for &mm in &STEPS {
        let px = (mm * px_per_mm) as f32;
        if (56.0_f32..=138.0_f32).contains(&px) {
            best = Some((mm, px));
        }
    }
    if best.is_some() {
        return best;
    }
    STEPS
        .iter()
        .map(|&mm| (mm, (mm * px_per_mm) as f32))
        .filter(|&(_, px)| (28.0_f32..=180.0_f32).contains(&px))
        .min_by(|a, b| (a.1 - 88.0_f32).abs().total_cmp(&(b.1 - 88.0_f32).abs()))
}

pub(crate) fn format_scale_mm(mm: f64) -> String {
    if mm >= 1.0 && (mm - mm.round()).abs() < 1e-6 {
        format!("{:.0} mm", mm)
    } else if mm >= 0.1 {
        format!("{mm:.1} mm")
    } else {
        format!("{mm:.2} mm")
    }
}

#[inline]
fn screen_bbox_of_two(a: Pos2, b: Pos2) -> Rect {
    Rect::from_min_max(
        Pos2::new(a.x.min(b.x), a.y.min(b.y)),
        Pos2::new(a.x.max(b.x), a.y.max(b.y)),
    )
}

pub(crate) fn paint_triangulated_mesh(
    painter: &egui::Painter,
    xf: &ViewportXform,
    verts: &[[f64; 2]],
    tris: &[[u32; 3]],
    color: Color32,
) {
    if verts.len() < 3 || tris.is_empty() || color.a() == 0 {
        return;
    }
    let clip = painter.clip_rect();
    let n = verts.len() as u32;

    if tris.len() <= 64 {
        let mut mesh = egui::Mesh::with_texture(TextureId::default());
        mesh.vertices.reserve(verts.len());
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
            mesh.colored_vertex(sp, color);
        }
        if max_x < clip.min.x || min_x > clip.max.x || max_y < clip.min.y || min_y > clip.max.y {
            return;
        }
        mesh.indices.reserve(tris.len() * 3);
        for tri in tris {
            if tri[0] < n && tri[1] < n && tri[2] < n {
                mesh.add_triangle(tri[0], tri[1], tri[2]);
            }
        }
        if !mesh.indices.is_empty() {
            painter.add(Shape::mesh(mesh));
        }
        return;
    }

    // Large meshes (e.g. board-wide copper pours when zoomed in): transform once,
    // skip off-screen triangles, and compact vertex indices for minimal tessellation work.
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

    let fully_inside = min_x >= clip.min.x
        && max_x <= clip.max.x
        && min_y >= clip.min.y
        && max_y <= clip.max.y;

    let mut mesh = egui::Mesh::with_texture(TextureId::default());
    if fully_inside {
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

pub(crate) fn paint_zone_fill(
    painter: &egui::Painter,
    xf: &ViewportXform,
    zone: &PcbZone,
    fill_color: Color32,
    outline_color: Color32,
) {
    if zone.bbox.valid && !zone.bbox.intersects(xf.visible_world) {
        return;
    }
    if !zone.keepout && !zone.filled_polys.is_empty() {
        for (verts, tris) in &zone.filled_polys {
            paint_triangulated_mesh(painter, xf, verts, tris, fill_color);
        }
    }
    if (zone.keepout || zone.filled_polys.is_empty()) && zone.outline.len() >= 2 {
        let mut pts: Vec<Pos2> = zone.outline.iter().map(|p| xf.to_screen(*p)).collect();
        if pts.len() >= 3 {
            pts.push(pts[0]);
        }
        painter.add(Shape::line(pts, Stroke::new(1.0_f32, outline_color)));
    }
}

fn paint_zone_fill_cached(
    painter: &egui::Painter,
    xf: &ViewportXform,
    zone: &PcbZone,
    poly_bboxes: &[BBox],
    fill_color: Color32,
    outline_color: Color32,
) {
    if zone.bbox.valid && !zone.bbox.intersects(xf.visible_world) {
        return;
    }
    if !zone.keepout && !zone.filled_polys.is_empty() {
        for (pi, (verts, tris)) in zone.filled_polys.iter().enumerate() {
            if let Some(&pbb) = poly_bboxes.get(pi) {
                if pbb.valid && !pbb.intersects(xf.visible_world) {
                    continue;
                }
            }
            paint_triangulated_mesh(painter, xf, verts, tris, fill_color);
        }
    }
    if (zone.keepout || zone.filled_polys.is_empty()) && zone.outline.len() >= 2 {
        let mut pts: Vec<Pos2> = zone.outline.iter().map(|p| xf.to_screen(*p)).collect();
        if pts.len() >= 3 {
            pts.push(pts[0]);
        }
        painter.add(Shape::line(pts, Stroke::new(1.0_f32, outline_color)));
    }
}

pub(crate) fn paint_pcb_track(
    painter: &egui::Painter,
    xf: &ViewportXform,
    track: &PcbTrack,
    color: Color32,
    min_px: f32,
) {
    if track.pts.len() < 2 {
        return;
    }
    let cull_bb = track_cull_bbox(track);
    if cull_bb.valid && !cull_bb.intersects(xf.visible_world) {
        return;
    }
    paint_pcb_track_unchecked(painter, xf, track, color, min_px);
}

fn paint_pcb_track_unchecked(
    painter: &egui::Painter,
    xf: &ViewportXform,
    track: &PcbTrack,
    color: Color32,
    min_px: f32,
) {
    if track.pts.len() < 2 {
        return;
    }
    let w_px = xf.len_px(track.width).max(min_px);
    let stroke = Stroke::new(w_px, color);
    let clip = painter.clip_rect();
    if track.pts.len() == 2 {
        let a = xf.to_screen(track.pts[0]);
        let b = xf.to_screen(track.pts[1]);
        let seg_rect = screen_bbox_of_two(a, b).expand(w_px * 0.5 + 1.0);
        if !clip.intersects(seg_rect) {
            return;
        }
        painter.line_segment([a, b], stroke);
        if w_px >= 2.6 {
            let r = w_px * 0.5;
            let cap_clip = clip.expand(r + 1.0);
            if cap_clip.contains(a) {
                painter.circle_filled(a, r, color);
            }
            if cap_clip.contains(b) {
                painter.circle_filled(b, r, color);
            }
        }
    } else {
        let mut pts = Vec::with_capacity(track.pts.len());
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for p in &track.pts {
            let sp = xf.to_screen(*p);
            min_x = min_x.min(sp.x);
            min_y = min_y.min(sp.y);
            max_x = max_x.max(sp.x);
            max_y = max_y.max(sp.y);
            pts.push(sp);
        }
        let pad = w_px * 0.5 + 1.0;
        if max_x + pad < clip.min.x
            || min_x - pad > clip.max.x
            || max_y + pad < clip.min.y
            || min_y - pad > clip.max.y
        {
            return;
        }
        let cap_r = w_px * 0.5;
        let first = pts[0];
        let last = *pts.last().unwrap_or(&first);
        if w_px >= 2.6 {
            let cap_clip = clip.expand(cap_r + 1.0);
            if cap_clip.contains(first) {
                painter.circle_filled(first, cap_r, color);
            }
            if cap_clip.contains(last) {
                painter.circle_filled(last, cap_r, color);
            }
            if !track.is_arc && w_px >= 3.2 && pts.len() <= 32 {
                for pt in pts.iter().skip(1).take(pts.len().saturating_sub(2)) {
                    if cap_clip.contains(*pt) {
                        painter.circle_filled(*pt, cap_r, color);
                    }
                }
            }
        }
        painter.add(Shape::line(pts, stroke));
    }
}

pub(crate) fn pad_world_polygon(
    center: [f64; 2],
    size: [f64; 2],
    angle_deg: f64,
    shape: PadShape,
) -> Vec<[f64; 2]> {
    let hx = (size[0] * 0.5).max(1e-4);
    let hy = (size[1] * 0.5).max(1e-4);
    let (sin, cos) = angle_deg.to_radians().sin_cos();
    let xform = |p: [f64; 2]| -> [f64; 2] {
        [
            center[0] + p[0] * cos + p[1] * sin,
            center[1] - p[0] * sin + p[1] * cos,
        ]
    };
    match shape {
        PadShape::Circle => {
            let r = hx.max(hy);
            let segs = 16usize;
            let mut pts = Vec::with_capacity(segs);
            for i in 0..segs {
                let a = (i as f64) * std::f64::consts::TAU / (segs as f64);
                let (sa, ca) = a.sin_cos();
                pts.push(xform([r * ca, r * sa]));
            }
            pts
        }
        PadShape::Rect => vec![
            xform([-hx, -hy]),
            xform([hx, -hy]),
            xform([hx, hy]),
            xform([-hx, hy]),
        ],
        PadShape::RoundRect(ratio) => {
            let r = (ratio.clamp(0.0, 0.5) * size[0].min(size[1])).min(hx.min(hy));
            if r <= 1e-4 {
                vec![
                    xform([-hx, -hy]),
                    xform([hx, -hy]),
                    xform([hx, hy]),
                    xform([-hx, hy]),
                ]
            } else {
                let mut pts = Vec::with_capacity(16);
                let corners = [
                    ([hx - r, -hy + r], -std::f64::consts::FRAC_PI_2, 0.0),
                    ([hx - r, hy - r], 0.0, std::f64::consts::FRAC_PI_2),
                    (
                        [-hx + r, hy - r],
                        std::f64::consts::FRAC_PI_2,
                        std::f64::consts::PI,
                    ),
                    (
                        [-hx + r, -hy + r],
                        std::f64::consts::PI,
                        std::f64::consts::PI * 1.5,
                    ),
                ];
                let steps = 3usize;
                for (c, a0, a1) in corners {
                    for s in 0..=steps {
                        let a = a0 + (a1 - a0) * (s as f64 / steps as f64);
                        let (sa, ca) = a.sin_cos();
                        pts.push(xform([c[0] + r * ca, c[1] + r * sa]));
                    }
                }
                pts
            }
        }
        PadShape::Oval => {
            let mut pts = Vec::with_capacity(16);
            let steps = 7usize;
            if hx >= hy {
                let r = hy;
                let off = (hx - r).max(0.0);
                for s in 0..=steps {
                    let a = -std::f64::consts::FRAC_PI_2
                        + std::f64::consts::PI * (s as f64 / steps as f64);
                    let (sa, ca) = a.sin_cos();
                    pts.push(xform([off + r * ca, r * sa]));
                }
                for s in 0..=steps {
                    let a = std::f64::consts::FRAC_PI_2
                        + std::f64::consts::PI * (s as f64 / steps as f64);
                    let (sa, ca) = a.sin_cos();
                    pts.push(xform([-off + r * ca, r * sa]));
                }
            } else {
                let r = hx;
                let off = (hy - r).max(0.0);
                for s in 0..=steps {
                    let a = std::f64::consts::PI * (s as f64 / steps as f64);
                    let (sa, ca) = a.sin_cos();
                    pts.push(xform([r * ca, off + r * sa]));
                }
                for s in 0..=steps {
                    let a = std::f64::consts::PI + std::f64::consts::PI * (s as f64 / steps as f64);
                    let (sa, ca) = a.sin_cos();
                    pts.push(xform([r * ca, -off + r * sa]));
                }
            }
            pts
        }
    }
}

pub(crate) fn paint_pcb_pad(
    painter: &egui::Painter,
    xf: &ViewportXform,
    pad: &PcbPad,
    color: Color32,
    hole_bg: Color32,
    outline: Option<Stroke>,
) {
    let max_r = pad.size[0].max(pad.size[1]) * 0.5;
    let pad_box = BBox {
        min: [pad.at_board[0] - max_r, pad.at_board[1] - max_r],
        max: [pad.at_board[0] + max_r, pad.at_board[1] + max_r],
        valid: true,
    };
    if !pad_box.intersects(xf.visible_world) {
        return;
    }

    let center_px = xf.to_screen(pad.at_board);
    let w_px = xf.len_px(pad.size[0]);
    let h_px = xf.len_px(pad.size[1]);
    let screen_r = w_px.max(h_px) * 0.5 + 2.0;
    if !painter.clip_rect().expand(screen_r).contains(center_px) {
        return;
    }

    if pad.kind != PadKind::NpThruHole {
        if w_px < 1.8 && h_px < 1.8 {
            let r = w_px.max(h_px).max(1.2) * 0.5;
            painter.circle_filled(center_px, r, color);
        } else if matches!(pad.shape, PadShape::Circle) {
            let r = (w_px.max(h_px) * 0.5).max(1.0);
            painter.circle_filled(center_px, r, color);
            if let Some(st) = outline {
                painter.circle_stroke(center_px, r, st);
            }
        } else if matches!(pad.shape, PadShape::Rect) {
            if let Some(bb) = axis_aligned_rect_bbox(pad.at_board, pad.size, pad.abs_angle_deg) {
                let sr = xf.rect_to_screen(bb);
                painter.rect(
                    sr,
                    CornerRadius::ZERO,
                    color,
                    outline.unwrap_or(Stroke::NONE),
                    StrokeKind::Middle,
                );
            } else {
                let mut poly: Vec<Pos2> =
                    pad_world_polygon(pad.at_board, pad.size, pad.abs_angle_deg, pad.shape)
                        .into_iter()
                        .map(|p| xf.to_screen(p))
                        .collect();
                if xf.flip_x {
                    poly.reverse();
                }
                painter.add(Shape::convex_polygon(
                    poly,
                    color,
                    outline.unwrap_or(Stroke::NONE),
                ));
            }
        } else {
            let mut poly: Vec<Pos2> =
                pad_world_polygon(pad.at_board, pad.size, pad.abs_angle_deg, pad.shape)
                    .into_iter()
                    .map(|p| xf.to_screen(p))
                    .collect();
            if xf.flip_x {
                poly.reverse();
            }
            painter.add(Shape::convex_polygon(
                poly,
                color,
                outline.unwrap_or(Stroke::NONE),
            ));
        }
    }

    if let Some([dx, dy]) = pad.drill {
        let dx_px = xf.len_px(dx);
        let dy_px = xf.len_px(dy);
        if dx_px.max(dy_px) >= 1.2 {
            if (dx - dy).abs() < 1e-3 {
                let r = (dx_px * 0.5).max(0.8);
                painter.circle_filled(center_px, r, hole_bg);
                if pad.kind == PadKind::NpThruHole {
                    painter.circle_stroke(
                        center_px,
                        r,
                        Stroke::new(1.1_f32, Color32::from_rgb(186, 200, 214)),
                    );
                }
            } else {
                let mut poly: Vec<Pos2> =
                    pad_world_polygon(pad.at_board, [dx, dy], pad.abs_angle_deg, PadShape::Oval)
                        .into_iter()
                        .map(|p| xf.to_screen(p))
                        .collect();
                if xf.flip_x {
                    poly.reverse();
                }
                let rim = if pad.kind == PadKind::NpThruHole {
                    Stroke::new(1.1_f32, Color32::from_rgb(186, 200, 214))
                } else {
                    Stroke::NONE
                };
                painter.add(Shape::convex_polygon(poly, hole_bg, rim));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_pcb_pad_cached(
    painter: &egui::Painter,
    xf: &ViewportXform,
    pad: &PcbPad,
    entry: &PadIndexEntry,
    color: Color32,
    hole_bg: Color32,
    outline: Option<Stroke>,
) -> bool {
    let center_px = xf.to_screen(pad.at_board);
    let w_px = xf.len_px(pad.size[0]);
    let h_px = xf.len_px(pad.size[1]);
    let screen_r = w_px.max(h_px) * 0.5 + 2.0;
    if !painter.clip_rect().expand(screen_r).contains(center_px) {
        return false;
    }

    if pad.kind != PadKind::NpThruHole {
        if w_px < 1.8 && h_px < 1.8 {
            let r = w_px.max(h_px).max(1.2) * 0.5;
            painter.circle_filled(center_px, r, color);
        } else if matches!(pad.shape, PadShape::Circle) {
            let r = (w_px.max(h_px) * 0.5).max(1.0);
            painter.circle_filled(center_px, r, color);
            if let Some(st) = outline {
                painter.circle_stroke(center_px, r, st);
            }
        } else if let Some(bb) = entry.axis_rect {
            let sr = xf.rect_to_screen(bb);
            painter.rect(
                sr,
                CornerRadius::ZERO,
                color,
                outline.unwrap_or(Stroke::NONE),
                StrokeKind::Middle,
            );
        } else if let Some(wpoly) = &entry.world_poly {
            let mut poly: Vec<Pos2> = wpoly.iter().map(|p| xf.to_screen(*p)).collect();
            if xf.flip_x {
                poly.reverse();
            }
            painter.add(Shape::convex_polygon(
                poly,
                color,
                outline.unwrap_or(Stroke::NONE),
            ));
        }
    }

    if let Some([dx, dy]) = pad.drill {
        let dx_px = xf.len_px(dx);
        let dy_px = xf.len_px(dy);
        if dx_px.max(dy_px) >= 1.2 {
            if let Some(dpoly) = &entry.drill_poly {
                let mut poly: Vec<Pos2> = dpoly.iter().map(|p| xf.to_screen(*p)).collect();
                if xf.flip_x {
                    poly.reverse();
                }
                let rim = if pad.kind == PadKind::NpThruHole {
                    Stroke::new(1.1_f32, Color32::from_rgb(186, 200, 214))
                } else {
                    Stroke::NONE
                };
                painter.add(Shape::convex_polygon(poly, hole_bg, rim));
            } else {
                let r = (dx_px * 0.5).max(0.8);
                painter.circle_filled(center_px, r, hole_bg);
                if pad.kind == PadKind::NpThruHole {
                    painter.circle_stroke(
                        center_px,
                        r,
                        Stroke::new(1.1_f32, Color32::from_rgb(186, 200, 214)),
                    );
                }
            }
        }
    }
    true
}

pub(crate) fn paint_pcb_via(
    painter: &egui::Painter,
    xf: &ViewportXform,
    via: &PcbVia,
    ring_color: Color32,
    hole_bg: Color32,
    min_r_px: f32,
) {
    let r_w = via.size * 0.5;
    let via_box = BBox {
        min: [via.at[0] - r_w, via.at[1] - r_w],
        max: [via.at[0] + r_w, via.at[1] + r_w],
        valid: true,
    };
    if !via_box.intersects(xf.visible_world) {
        return;
    }
    paint_pcb_via_unchecked(painter, xf, via, ring_color, hole_bg, min_r_px);
}

fn paint_pcb_via_unchecked(
    painter: &egui::Painter,
    xf: &ViewportXform,
    via: &PcbVia,
    ring_color: Color32,
    hole_bg: Color32,
    min_r_px: f32,
) {
    let c = xf.to_screen(via.at);
    let outer_r = (xf.len_px(via.size) * 0.5).max(min_r_px);
    if !painter.clip_rect().expand(outer_r + 1.0).contains(c) {
        return;
    }
    painter.circle_filled(c, outer_r, ring_color);
    let drill_r = xf.len_px(via.drill) * 0.5;
    if outer_r >= 2.2 && drill_r >= 0.7 {
        painter.circle_filled(c, drill_r.min(outer_r * 0.72), hole_bg);
    }
}

pub(crate) fn paint_pcb_graphic(
    painter: &egui::Painter,
    xf: &ViewportXform,
    g: &PcbGraphic,
    color: Color32,
    min_stroke_px: f32,
) {
    let cull_bb = graphic_cull_bbox(g);
    if !cull_bb.intersects(xf.visible_world) {
        return;
    }
    paint_pcb_graphic_inner(painter, xf, g, None, color, min_stroke_px);
}

fn paint_pcb_graphic_inner(
    painter: &egui::Painter,
    xf: &ViewportXform,
    g: &PcbGraphic,
    cached_tris: Option<&[[u32; 3]]>,
    color: Color32,
    min_stroke_px: f32,
) {
    let clip = painter.clip_rect();
    match g {
        PcbGraphic::Line { a, b, width, .. } => {
            let sa = xf.to_screen(*a);
            let sb = xf.to_screen(*b);
            let w_px = xf.len_px(*width).max(min_stroke_px);
            if !clip.intersects(screen_bbox_of_two(sa, sb).expand(w_px * 0.5 + 1.0)) {
                return;
            }
            painter.line_segment([sa, sb], Stroke::new(w_px, color));
        }
        PcbGraphic::Rect {
            min,
            max,
            width,
            fill,
            ..
        } => {
            let mut bb = BBox::empty();
            bb.include(*min);
            bb.include(*max);
            let r = xf.rect_to_screen(bb);
            let w_px = xf.len_px(*width).max(min_stroke_px);
            if !clip.intersects(r.expand(w_px * 0.5 + 1.0)) {
                return;
            }
            if *fill {
                painter.rect_filled(r, CornerRadius::ZERO, with_alpha(color, color.a() / 3));
            }
            painter.rect_stroke(
                r,
                CornerRadius::ZERO,
                Stroke::new(w_px, color),
                StrokeKind::Middle,
            );
        }
        PcbGraphic::Circle {
            center,
            radius,
            width,
            fill,
            ..
        } => {
            let c = xf.to_screen(*center);
            let r = xf.len_px(*radius).max(0.75);
            let w_px = xf.len_px(*width).max(min_stroke_px);
            if !clip.expand(r + w_px * 0.5 + 1.0).contains(c) {
                return;
            }
            if *fill {
                painter.circle_filled(c, r, with_alpha(color, color.a() / 3));
            }
            painter.circle_stroke(c, r, Stroke::new(w_px, color));
        }
        PcbGraphic::Poly {
            pts, width, fill, ..
        } => {
            if pts.len() < 2 {
                return;
            }
            let w_px = xf.len_px(*width).max(min_stroke_px);
            if *fill && pts.len() >= 3 {
                let fill_col = with_alpha(color, color.a() / 3);
                if let Some(tris) = cached_tris {
                    paint_triangulated_mesh(painter, xf, pts, tris, fill_col);
                } else {
                    let tris = geom::triangulate_polygon(pts);
                    paint_triangulated_mesh(painter, xf, pts, &tris, fill_col);
                }
            }
            if pts.len() == 2 {
                let sa = xf.to_screen(pts[0]);
                let sb = xf.to_screen(pts[1]);
                if clip.intersects(screen_bbox_of_two(sa, sb).expand(w_px * 0.5 + 1.0)) {
                    painter.line_segment([sa, sb], Stroke::new(w_px, color));
                }
            } else {
                let spts: Vec<Pos2> = pts.iter().map(|p| xf.to_screen(*p)).collect();
                painter.add(Shape::line(spts, Stroke::new(w_px, color)));
            }
        }
    }
}

pub(crate) fn paint_sch_prim(
    painter: &egui::Painter,
    xf: &ViewportXform,
    prim: &SchPrim,
    stroke_color: Color32,
    fill_color: Color32,
    min_stroke_px: f32,
) {
    if !sch_prim_cull_bbox(prim).intersects(xf.visible_world) {
        return;
    }
    paint_sch_prim_inner(painter, xf, prim, None, stroke_color, fill_color, min_stroke_px);
}

fn paint_sch_prim_inner(
    painter: &egui::Painter,
    xf: &ViewportXform,
    prim: &SchPrim,
    cached_tris: Option<&[[u32; 3]]>,
    stroke_color: Color32,
    fill_color: Color32,
    min_stroke_px: f32,
) {
    let clip = painter.clip_rect();
    match prim {
        SchPrim::Rect {
            min,
            max,
            width,
            fill,
        } => {
            let mut bb = BBox::empty();
            bb.include(*min);
            bb.include(*max);
            let r = xf.rect_to_screen(bb);
            let w_px = xf.len_px((*width).max(0.18)).max(min_stroke_px);
            if !clip.intersects(r.expand(w_px * 0.5 + 1.0)) {
                return;
            }
            if *fill {
                painter.rect_filled(r, CornerRadius::ZERO, fill_color);
            }
            painter.rect_stroke(
                r,
                CornerRadius::ZERO,
                Stroke::new(w_px, stroke_color),
                StrokeKind::Middle,
            );
        }
        SchPrim::Circle {
            center,
            radius,
            width,
            fill,
        } => {
            let c = xf.to_screen(*center);
            let r = xf.len_px(*radius).max(0.8);
            let w_px = xf.len_px((*width).max(0.18)).max(min_stroke_px);
            if !clip.expand(r + w_px * 0.5 + 1.0).contains(c) {
                return;
            }
            if *fill {
                painter.circle_filled(c, r, fill_color);
            }
            painter.circle_stroke(c, r, Stroke::new(w_px, stroke_color));
        }
        SchPrim::Polyline { pts, width, fill } => {
            if pts.len() < 2 {
                return;
            }
            let w_px = xf.len_px((*width).max(0.18)).max(min_stroke_px);
            if *fill && pts.len() >= 3 {
                if let Some(tris) = cached_tris {
                    paint_triangulated_mesh(painter, xf, pts, tris, fill_color);
                } else {
                    let tris = geom::triangulate_polygon(pts);
                    paint_triangulated_mesh(painter, xf, pts, &tris, fill_color);
                }
            }
            if pts.len() == 2 {
                let sa = xf.to_screen(pts[0]);
                let sb = xf.to_screen(pts[1]);
                if clip.intersects(screen_bbox_of_two(sa, sb).expand(w_px * 0.5 + 1.0)) {
                    painter.line_segment([sa, sb], Stroke::new(w_px, stroke_color));
                }
            } else {
                let spts: Vec<Pos2> = pts.iter().map(|p| xf.to_screen(*p)).collect();
                painter.add(Shape::line(spts, Stroke::new(w_px, stroke_color)));
            }
        }
    }
}

pub(crate) fn paint_sch_label_flag(
    painter: &egui::Painter,
    xf: &ViewportXform,
    label: &SchLabel,
    color: Color32,
    bg_fill: Color32,
    draw_text: bool,
) {
    paint_sch_label_flag_inner(painter, xf, label, color, bg_fill, draw_text, None);
}

fn paint_sch_label_flag_inner(
    painter: &egui::Painter,
    xf: &ViewportXform,
    label: &SchLabel,
    color: Color32,
    bg_fill: Color32,
    draw_text: bool,
    galleys: Option<&mut CanvasGalleyCache>,
) {
    let pos = xf.to_screen(label.at);
    if !painter.clip_rect().expand(260.0).contains(pos) {
        return;
    }
    let show_text = draw_text && xf.scale >= 1.35;
    let font_px = xf.len_px(2.0).clamp(7.5, 14.0);
    let pad_h = xf.len_px(0.85).clamp(2.5, 9.0);
    let tip_len = xf.len_px(0.95).clamp(2.5, 9.5);

    let (sin, cos) = label.angle_deg.to_radians().sin_cos();
    let dir_x = cos as f32;
    let dir_y = -(sin as f32);
    let perp_x = -dir_y;
    let perp_y = dir_x;

    let make_galley = |cache: Option<&mut CanvasGalleyCache>| {
        if let Some(gc) = cache {
            gc.layout_no_wrap(painter, &label.text, true, font_px)
        } else {
            painter.layout_no_wrap(label.text.clone(), FontId::monospace(font_px), color)
        }
    };

    match label.kind {
        LabelKind::Local => {
            painter.circle_filled(pos, (xf.len_px(0.28)).clamp(1.2, 3.0), color);
            if show_text {
                let galley = make_galley(galleys);
                let anchor = Pos2::new(pos.x + 3.0, pos.y - galley.size().y - 1.5);
                painter.galley(anchor, galley, color);
            }
        }
        LabelKind::Global | LabelKind::Hierarchical => {
            let text_galley = if show_text {
                Some(make_galley(galleys))
            } else {
                None
            };
            let body_w = text_galley
                .as_ref()
                .map(|g| g.size().x + 8.0)
                .unwrap_or_else(|| xf.len_px(3.2).clamp(6.0, 26.0));
            let hh = text_galley
                .as_ref()
                .map(|g| (g.size().y * 0.5 + 2.0).max(pad_h))
                .unwrap_or(pad_h);

            let pt = |u: f32, v: f32| -> Pos2 {
                Pos2::new(
                    pos.x + dir_x * u + perp_x * v,
                    pos.y + dir_y * u + perp_y * v,
                )
            };

            let poly = match label.shape.as_str() {
                "output" => vec![
                    pt(0.0, -hh),
                    pt(body_w, -hh),
                    pt(body_w + tip_len, 0.0),
                    pt(body_w, hh),
                    pt(0.0, hh),
                ],
                "bidirectional" | "tri_state" => vec![
                    pt(0.0, 0.0),
                    pt(tip_len, -hh),
                    pt(tip_len + body_w, -hh),
                    pt(tip_len * 2.0 + body_w, 0.0),
                    pt(tip_len + body_w, hh),
                    pt(tip_len, hh),
                ],
                _ => vec![
                    // "input" / default arrow pointing to anchor
                    pt(0.0, 0.0),
                    pt(tip_len, -hh),
                    pt(tip_len + body_w, -hh),
                    pt(tip_len + body_w, hh),
                    pt(tip_len, hh),
                ],
            };
            painter.add(Shape::convex_polygon(
                poly,
                bg_fill,
                Stroke::new(1.1_f32, color),
            ));
            if let Some(galley) = text_galley {
                let text_center = pt(tip_len + body_w * 0.5, 0.0);
                let top_left = Pos2::new(
                    text_center.x - galley.size().x * 0.5,
                    text_center.y - galley.size().y * 0.5,
                );
                painter.galley(top_left, galley, color);
            }
        }
    }
}

/// Try to chain `Edge.Cuts` line segments into closed board-outline polygons for substrate fill.
pub(crate) fn extract_edge_cuts_loops(doc: &PcbDoc) -> Vec<Vec<[f64; 2]>> {
    let mut loops = Vec::new();
    let mut segs: Vec<([f64; 2], [f64; 2])> = Vec::new();

    for g in &doc.graphics {
        match g {
            PcbGraphic::Line { a, b, layer, .. } if layer == "Edge.Cuts" => {
                segs.push((*a, *b));
            }
            PcbGraphic::Rect {
                min, max, layer, ..
            } if layer == "Edge.Cuts" => {
                loops.push(vec![
                    *min,
                    [max[0], min[1]],
                    *max,
                    [min[0], max[1]],
                ]);
            }
            PcbGraphic::Poly { pts, layer, .. } if layer == "Edge.Cuts" && pts.len() >= 3 => {
                loops.push(pts.clone());
            }
            _ => {}
        }
    }

    if segs.len() >= 3 && segs.len() <= 2048 {
        let mut used = vec![false; segs.len()];
        let eps = 0.08_f64;
        let near = |p: [f64; 2], q: [f64; 2]| (p[0] - q[0]).hypot(p[1] - q[1]) <= eps;

        for start_i in 0..segs.len() {
            if used[start_i] {
                continue;
            }
            used[start_i] = true;
            let mut chain = vec![segs[start_i].0, segs[start_i].1];
            while let Some(&tail) = chain.last() {
                if chain.len() >= 4 && near(tail, chain[0]) {
                    chain.pop();
                    loops.push(chain);
                    break;
                }
                let mut found = None;
                for j in 0..segs.len() {
                    if used[j] {
                        continue;
                    }
                    if near(tail, segs[j].0) {
                        found = Some((j, segs[j].1));
                        break;
                    } else if near(tail, segs[j].1) {
                        found = Some((j, segs[j].0));
                        break;
                    }
                }
                if let Some((j, next_pt)) = found {
                    used[j] = true;
                    chain.push(next_pt);
                } else {
                    break;
                }
            }
        }
    }

    loops
}

// ---------------------------------------------------------------------------
// Interactive KicadCanvasView
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct FindMatch {
    hit: HitId,
    label: String,
    bbox: BBox,
}

#[derive(Clone, Debug)]
struct LayerEntry {
    name: String,
    short_label: &'static str,
    color: Color32,
    z_order: u8,
    visible: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LayerPreset {
    All,
    Top,
    Bottom,
    Copper,
    Edge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CameraMode {
    FitAll,
    FitWidth,
    Free,
}

#[derive(Default)]
struct CanvasGalleyCache {
    ppp_bits: u32,
    scale_bits: u64,
    by_font: HashMap<(bool, u32), HashMap<String, Arc<egui::Galley>>>,
    total_entries: usize,
}

impl CanvasGalleyCache {
    fn begin_frame(&mut self, ppp_bits: u32, scale_bits: u64) {
        if self.ppp_bits != ppp_bits || self.scale_bits != scale_bits {
            self.by_font.clear();
            self.total_entries = 0;
            self.ppp_bits = ppp_bits;
            self.scale_bits = scale_bits;
        }
    }

    fn layout_no_wrap(
        &mut self,
        painter: &egui::Painter,
        text: &str,
        mono: bool,
        font_px: f32,
    ) -> Arc<egui::Galley> {
        let font_key = (mono, font_px.to_bits());
        if let Some(cached) = self.by_font.get(&font_key).and_then(|m| m.get(text)) {
            return Arc::clone(cached);
        }
        if self.total_entries >= MAX_CANVAS_GALLEYS {
            self.by_font.clear();
            self.total_entries = 0;
        }
        let font_id = if mono {
            FontId::monospace(font_px)
        } else {
            FontId::proportional(font_px)
        };
        let galley = painter.layout_no_wrap(text.to_owned(), font_id, Color32::PLACEHOLDER);
        self.by_font
            .entry(font_key)
            .or_default()
            .insert(text.to_owned(), Arc::clone(&galley));
        self.total_entries += 1;
        galley
    }
}

struct TrackIndexEntry {
    idx: usize,
    cull_bbox: BBox,
    net_id: i32,
}

struct ZoneIndexEntry {
    idx: usize,
    poly_bboxes: Vec<BBox>,
}

struct GraphicIndexEntry {
    idx: usize,
    cull_bbox: BBox,
    filled_tris: Vec<[u32; 3]>,
}

struct FpGraphicEntry {
    fp_idx: usize,
    g_idx: usize,
    cull_bbox: BBox,
    filled_tris: Vec<[u32; 3]>,
}

struct PadIndexEntry {
    fp_idx: usize,
    pad_idx: usize,
    cull_bbox: BBox,
    net_id: i32,
    base_color: Color32,
    axis_rect: Option<BBox>,
    world_poly: Option<Vec<[f64; 2]>>,
    drill_poly: Option<Vec<[f64; 2]>>,
}

struct ViaIndexEntry {
    idx: usize,
    cull_bbox: BBox,
    net_id: i32,
}

struct RefDesEntry {
    fp_idx: usize,
    anchor: [f64; 2],
    cull_bbox: BBox,
}

struct PcbRenderCache {
    edge_loop_bboxes: Vec<BBox>,
    zones_by_layer: HashMap<String, Vec<ZoneIndexEntry>>,
    tracks_by_layer: HashMap<String, Vec<TrackIndexEntry>>,
    board_graphics_by_layer: HashMap<String, Vec<GraphicIndexEntry>>,
    fp_graphics_by_layer: HashMap<String, Vec<FpGraphicEntry>>,
    smd_pads_by_layer: HashMap<String, Vec<PadIndexEntry>>,
    tht_pads: Vec<PadIndexEntry>,
    vias: Vec<ViaIndexEntry>,
    top_refdes: Vec<RefDesEntry>,
    bot_refdes: Vec<RefDesEntry>,
}

struct SchPrimCache {
    cull_bbox: BBox,
    filled_tris: Vec<[u32; 3]>,
}

struct SchSymbolCache {
    cull_bbox: BBox,
    prims: Vec<SchPrimCache>,
}

struct SchWireCache {
    cull_bbox: BBox,
}

struct SchRenderCache {
    symbols: Vec<SchSymbolCache>,
    wires: Vec<SchWireCache>,
}

enum DocRenderCache {
    Pcb(Box<PcbRenderCache>),
    Sch(SchRenderCache),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct HoverPickKey {
    hx_bits: u32,
    hy_bits: u32,
    scale_bits: u64,
    scx_bits: u32,
    scy_bits: u32,
    flip_x: bool,
    layers_rev: u64,
}

pub struct KicadCanvasView {
    doc: KicadDoc,
    grid: SpatialGrid,
    edge_loops: Vec<TriangulatedPoly>,
    render_cache: DocRenderCache,
    galley_cache: CanvasGalleyCache,
    top_left_badge: String,
    layers: Vec<LayerEntry>,
    visible_layers: HashSet<String>,
    draw_layers_normal: Vec<usize>,
    draw_layers_flipped: Vec<usize>,
    layers_rev: u64,
    flip_bottom: bool,

    // Camera state
    camera_mode: CameraMode,
    zoom: f32,
    pan: Vec2,
    pending_focus_bbox: Option<BBox>,

    // Display toggles
    show_grid: bool,
    show_nets: bool,

    // Interactive selection & net highlight
    selected: Option<HitId>,
    hovered: Option<HitId>,
    last_hover_pick: Option<HoverPickKey>,
    active_pcb_net: Option<i32>,
    active_sch_net: Option<u32>,
    cursor_world: Option<[f64; 2]>,

    // Search state
    find_query: String,
    find_matches: Vec<FindMatch>,
    find_cursor: usize,
    find_matches_capped: bool,

    // HUD exclusion rects from previous frame
    prev_hud_rects: Vec<Rect>,
    id_salt: egui::Id,
}

impl KicadCanvasView {
    pub fn new(doc: KicadDoc) -> Self {
        let grid = build_spatial_grid(&doc);
        let top_left_badge = build_top_left_badge_text(&doc);
        let (edge_loops, layers, visible_layers, render_cache) = match &doc {
            KicadDoc::Pcb(pcb) => {
                let loops = triangulate_edge_loops(pcb);
                let (entries, vis) = collect_pcb_layers(pcb, false);
                let cache = DocRenderCache::Pcb(Box::new(build_pcb_render_cache(pcb, &loops)));
                (loops, entries, vis, cache)
            }
            KicadDoc::Footprint(pcb) => {
                let loops = triangulate_edge_loops(pcb);
                let (entries, vis) = collect_pcb_layers(pcb, true);
                let cache = DocRenderCache::Pcb(Box::new(build_pcb_render_cache(pcb, &loops)));
                (loops, entries, vis, cache)
            }
            KicadDoc::Schematic(sch) | KicadDoc::SymbolLib(sch) => {
                let cache = DocRenderCache::Sch(build_sch_render_cache(sch));
                (Vec::new(), Vec::new(), HashSet::new(), cache)
            }
        };
        let (draw_layers_normal, draw_layers_flipped) = compute_draw_layer_order(&layers);

        let show_grid = matches!(doc, KicadDoc::Footprint(_) | KicadDoc::SymbolLib(_));
        let camera_mode = if doc_is_tall_schematic(&doc) {
            CameraMode::FitWidth
        } else {
            CameraMode::FitAll
        };
        let id_salt = egui::Id::new(("kicad-canvas", doc.kind_label(), doc.bounds().min[0].to_bits()));

        Self {
            doc,
            grid,
            edge_loops,
            render_cache,
            galley_cache: CanvasGalleyCache::default(),
            top_left_badge,
            layers,
            visible_layers,
            draw_layers_normal,
            draw_layers_flipped,
            layers_rev: 0,
            flip_bottom: false,
            camera_mode,
            zoom: 1.0,
            pan: Vec2::ZERO,
            pending_focus_bbox: None,
            show_grid,
            show_nets: true,
            selected: None,
            hovered: None,
            last_hover_pick: None,
            active_pcb_net: None,
            active_sch_net: None,
            cursor_world: None,
            find_query: String::new(),
            find_matches: Vec::new(),
            find_cursor: 0,
            find_matches_capped: false,
            prev_hud_rects: Vec::new(),
            id_salt,
        }
    }

    fn is_tall_schematic(&self) -> bool {
        doc_is_tall_schematic(&self.doc)
    }

    fn sync_camera_for_mode(&mut self, bounds: BBox, rect: Rect) {
        match self.camera_mode {
            CameraMode::FitAll => {
                self.zoom = 1.0;
                self.pan = Vec2::ZERO;
            }
            CameraMode::FitWidth => {
                let (w_zoom, w_pan) = compute_fit_width_camera(bounds, rect);
                self.zoom = w_zoom;
                self.pan = w_pan;
            }
            CameraMode::Free => {}
        }
    }

    fn step_zoom(&mut self, factor: f32) {
        let prev = self.zoom.max(1e-4_f32);
        let next = (prev * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        let ratio = next / prev;
        self.camera_mode = CameraMode::Free;
        self.zoom = next;
        self.pan *= ratio;
    }

    fn reset_view(&mut self) {
        if self.is_tall_schematic() {
            self.camera_mode = match self.camera_mode {
                CameraMode::FitWidth => CameraMode::FitAll,
                CameraMode::FitAll | CameraMode::Free => CameraMode::FitWidth,
            };
        } else {
            self.camera_mode = CameraMode::FitAll;
        }
        if self.camera_mode == CameraMode::FitAll {
            self.zoom = 1.0;
            self.pan = Vec2::ZERO;
        }
        self.pending_focus_bbox = None;
    }

    fn clear_selection(&mut self) {
        self.selected = None;
        self.active_pcb_net = None;
        self.active_sch_net = None;
    }

    fn is_pcb(&self) -> bool {
        matches!(self.doc, KicadDoc::Pcb(_) | KicadDoc::Footprint(_))
    }

    fn effective_bounds(&self) -> BBox {
        doc_effective_bounds(&self.doc)
    }

    fn apply_layer_preset(&mut self, preset: LayerPreset) {
        self.visible_layers.clear();
        for entry in &mut self.layers {
            let show = match preset {
                LayerPreset::All => true,
                LayerPreset::Top => {
                    entry.name.starts_with("F.")
                        || entry.name == "Edge.Cuts"
                        || entry.name == "*.Cu"
                }
                LayerPreset::Bottom => {
                    entry.name.starts_with("B.")
                        || entry.name == "Edge.Cuts"
                        || entry.name == "*.Cu"
                }
                LayerPreset::Copper => entry.name.ends_with(".Cu") || entry.name == "Edge.Cuts",
                LayerPreset::Edge => entry.name == "Edge.Cuts",
            };
            entry.visible = show;
            if show {
                self.visible_layers.insert(entry.name.clone());
            }
        }
        let (normal, flipped) = compute_draw_layer_order(&self.layers);
        self.draw_layers_normal = normal;
        self.draw_layers_flipped = flipped;
        self.layers_rev = self.layers_rev.wrapping_add(1);
    }

    fn sync_visible_set(&mut self) {
        self.visible_layers.clear();
        for entry in &self.layers {
            if entry.visible {
                self.visible_layers.insert(entry.name.clone());
            }
        }
        let (normal, flipped) = compute_draw_layer_order(&self.layers);
        self.draw_layers_normal = normal;
        self.draw_layers_flipped = flipped;
        self.layers_rev = self.layers_rev.wrapping_add(1);
    }

    fn is_layer_visible(&self, layer: &str) -> bool {
        if layer == "*.Cu" {
            return self.any_copper_visible();
        }
        if layer == "*.Mask" {
            return self.visible_layers.contains("F.Mask")
                || self.visible_layers.contains("B.Mask")
                || self.visible_layers.contains("*.Mask");
        }
        if layer == "F.Silkscreen" {
            return self.visible_layers.contains("F.SilkS")
                || self.visible_layers.contains("F.Silkscreen");
        }
        if layer == "B.Silkscreen" {
            return self.visible_layers.contains("B.SilkS")
                || self.visible_layers.contains("B.Silkscreen");
        }
        self.visible_layers.contains(layer)
    }

    fn any_copper_visible(&self) -> bool {
        self.visible_layers
            .iter()
            .any(|l| l.ends_with(".Cu") || l == "*.Cu")
    }

    fn pad_visible(&self, pad: &PcbPad, fp_layer: &str) -> bool {
        match pad.kind {
            PadKind::ThruHole | PadKind::NpThruHole => self.any_copper_visible(),
            PadKind::Smd | PadKind::Connect => {
                if pad.layers.is_empty() {
                    self.is_layer_visible(fp_layer)
                } else {
                    pad.layers.iter().any(|l| {
                        (l.ends_with(".Cu") || l == "*.Cu") && self.is_layer_visible(l)
                    })
                }
            }
        }
    }

    fn active_net_label(&self) -> Option<String> {
        match &self.doc {
            KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb) => self.active_pcb_net.map(|nid| {
                pcb.nets
                    .get(&nid)
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .unwrap_or_else(|| format!("Net #{nid}"))
            }),
            KicadDoc::Schematic(sch) | KicadDoc::SymbolLib(sch) => {
                self.active_sch_net.map(|nid| {
                    sch.net_names
                        .get(nid as usize)
                        .filter(|s| !s.is_empty())
                        .cloned()
                        .unwrap_or_else(|| format!("Net #{nid}"))
                })
            }
        }
    }

    fn apply_find(&mut self, query: String) {
        let trimmed = query.trim().to_owned();
        if trimmed.is_empty() {
            self.find_query.clear();
            self.find_matches.clear();
            self.find_cursor = 0;
            self.find_matches_capped = false;
            return;
        }
        if trimmed.eq_ignore_ascii_case(&self.find_query) && !self.find_matches.is_empty() {
            self.cycle_find(1);
            return;
        }

        let needle = trimmed.to_ascii_lowercase();
        let mut matches = Vec::new();
        let mut matches_capped = false;
        match &self.doc {
            KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb) => {
                for (i, fp) in pcb.footprints.iter().enumerate() {
                    if fp.reference.to_ascii_lowercase().contains(&needle)
                        || fp.value.to_ascii_lowercase().contains(&needle)
                        || fp.lib_id.to_ascii_lowercase().contains(&needle)
                    {
                        let mut bb = fp.bbox;
                        if !bb.valid {
                            bb.include(fp.at);
                        }
                        matches.push(FindMatch {
                            hit: HitId::PcbFootprint(i),
                            label: format!("{} ({})", fp.reference, fp.value),
                            bbox: bb.expand(1.5),
                        });
                    }
                    for (pi, pad) in fp.pads.iter().enumerate() {
                        if !pad.net_name.is_empty()
                            && pad.net_name.to_ascii_lowercase().contains(&needle)
                        {
                            let mut bb = BBox::empty();
                            bb.include(pad.at_board);
                            matches.push(FindMatch {
                                hit: HitId::PcbPad(i, pi),
                                label: format!("{}.{} [{}]", fp.reference, pad.number, pad.net_name),
                                bbox: bb.expand(pad.size[0].max(pad.size[1]).max(1.0)),
                            });
                        }
                    }
                }
                for (i, tr) in pcb.tracks.iter().enumerate() {
                    if let Some(net) = pcb.nets.get(&tr.net_id) {
                        if !net.is_empty() && net.to_ascii_lowercase().contains(&needle) {
                            if matches.len() >= 120 {
                                matches_capped = true;
                                break;
                            }
                            matches.push(FindMatch {
                                hit: HitId::PcbTrack(i),
                                label: format!("Track [{net}]"),
                                bbox: tr.bbox.expand(1.0),
                            });
                        }
                    }
                }
            }
            KicadDoc::Schematic(sch) | KicadDoc::SymbolLib(sch) => {
                for (i, sym) in sch.symbols.iter().enumerate() {
                    if sym.reference.to_ascii_lowercase().contains(&needle)
                        || sym.value.to_ascii_lowercase().contains(&needle)
                        || sym.lib_id.to_ascii_lowercase().contains(&needle)
                        || sym.footprint.to_ascii_lowercase().contains(&needle)
                    {
                        let mut bb = sym.bbox;
                        if !bb.valid {
                            bb.include(sym.at);
                        }
                        matches.push(FindMatch {
                            hit: HitId::SchSymbol(i),
                            label: format!("{} ({})", sym.reference, sym.value),
                            bbox: bb.expand(2.5),
                        });
                    }
                }
                for (i, lbl) in sch.labels.iter().enumerate() {
                    if lbl.text.to_ascii_lowercase().contains(&needle) {
                        let mut bb = BBox::empty();
                        bb.include(lbl.at);
                        matches.push(FindMatch {
                            hit: HitId::SchLabel(i),
                            label: format!("Label {}", lbl.text),
                            bbox: bb.expand(4.0),
                        });
                    }
                }
                for (i, sh) in sch.sheets.iter().enumerate() {
                    if sh.name.to_ascii_lowercase().contains(&needle)
                        || sh.file.to_ascii_lowercase().contains(&needle)
                    {
                        let mut bb = BBox::empty();
                        bb.include(sh.at);
                        bb.include([sh.at[0] + sh.size[0], sh.at[1] + sh.size[1]]);
                        matches.push(FindMatch {
                            hit: HitId::SchSheet(i),
                            label: format!("Sheet {}", sh.name),
                            bbox: bb.expand(3.0),
                        });
                    }
                }
            }
        }

        self.find_query = trimmed;
        self.find_matches = matches;
        self.find_cursor = 0;
        self.find_matches_capped = matches_capped;
        if let Some(first) = self.find_matches.first() {
            self.pending_focus_bbox = Some(first.bbox);
        }
    }

    fn cycle_find(&mut self, step: isize) {
        if self.find_matches.is_empty() {
            return;
        }
        let len = self.find_matches.len() as isize;
        let next = ((self.find_cursor as isize + step).rem_euclid(len)) as usize;
        self.find_cursor = next;
        if let Some(m) = self.find_matches.get(next) {
            self.pending_focus_bbox = Some(m.bbox);
        }
    }

    fn focus_bbox_now(&mut self, target: BBox, canvas_rect: Rect) {
        if !target.valid {
            return;
        }
        let bounds = self.effective_bounds();
        let (_, fit_scale) =
            ViewportXform::compute(bounds, canvas_rect, 1.0, Vec2::ZERO, self.flip_bottom, 24.0);
        let tw = target.width().max(4.0);
        let th = target.height().max(4.0);
        let desired_scale = ((canvas_rect.width() as f64 * 0.45) / tw)
            .min((canvas_rect.height() as f64 * 0.45) / th);
        let next_zoom = (desired_scale / fit_scale.max(1e-4))
            .clamp(MIN_ZOOM as f64, MAX_ZOOM as f64) as f32;
        self.camera_mode = CameraMode::Free;
        self.zoom = next_zoom.max(1.0);
        let actual_scale = fit_scale * (self.zoom as f64);
        let wc = bounds.center();
        let tc = target.center();
        let dx = if self.flip_bottom {
            wc[0] - tc[0]
        } else {
            tc[0] - wc[0]
        };
        let dy = tc[1] - wc[1];
        self.pan = Vec2::new(-(dx * actual_scale) as f32, -(dy * actual_scale) as f32);
    }

    fn copy_summary(&self) -> String {
        if let Some(hit) = self.selected {
            match (&self.doc, hit) {
                (KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb), HitId::PcbFootprint(i)) => {
                    if let Some(fp) = pcb.footprints.get(i) {
                        return format!(
                            "{} | {} | {} | Layer {} | ({:.2}, {:.2} mm, {:.1}°) | {} pads",
                            fp.reference,
                            fp.value,
                            fp.lib_id,
                            fp.layer,
                            fp.at[0],
                            fp.at[1],
                            fp.angle_deg,
                            fp.pads.len()
                        );
                    }
                }
                (KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb), HitId::PcbPad(fi, pi)) => {
                    if let Some(fp) = pcb.footprints.get(fi) {
                        if let Some(pad) = fp.pads.get(pi) {
                            return format!(
                                "{}.{} | Net: {} | {:.2}×{:.2} mm | ({:.2}, {:.2} mm)",
                                fp.reference,
                                pad.number,
                                if pad.net_name.is_empty() {
                                    "<unconnected>"
                                } else {
                                    &pad.net_name
                                },
                                pad.size[0],
                                pad.size[1],
                                pad.at_board[0],
                                pad.at_board[1]
                            );
                        }
                    }
                }
                (KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb), HitId::PcbTrack(i)) => {
                    if let Some(tr) = pcb.tracks.get(i) {
                        let net = pcb.nets.get(&tr.net_id).map(String::as_str).unwrap_or("—");
                        return format!(
                            "Track | Net: {net} | Layer {} | Width {:.3} mm",
                            tr.layer, tr.width
                        );
                    }
                }
                (KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb), HitId::PcbVia(i)) => {
                    if let Some(v) = pcb.vias.get(i) {
                        let net = pcb.nets.get(&v.net_id).map(String::as_str).unwrap_or("—");
                        return format!(
                            "Via | Net: {net} | Size {:.3} mm / Drill {:.3} mm | ({:.2}, {:.2} mm)",
                            v.size, v.drill, v.at[0], v.at[1]
                        );
                    }
                }
                (KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb), HitId::PcbZone(i)) => {
                    if let Some(z) = pcb.zones.get(i) {
                        return format!(
                            "Zone | Net: {} | Layer {} | {}",
                            if z.net_name.is_empty() {
                                "—"
                            } else {
                                &z.net_name
                            },
                            z.layer,
                            if z.keepout { "Keepout" } else { "Copper Pour" }
                        );
                    }
                }
                (KicadDoc::Schematic(sch) | KicadDoc::SymbolLib(sch), HitId::SchSymbol(i)) => {
                    if let Some(sym) = sch.symbols.get(i) {
                        return format!(
                            "{} | {} | {} | Footprint: {} | ({:.2}, {:.2} mm, {:.0}°) | {} pins",
                            sym.reference,
                            sym.value,
                            sym.lib_id,
                            if sym.footprint.is_empty() {
                                "—"
                            } else {
                                &sym.footprint
                            },
                            sym.at[0],
                            sym.at[1],
                            sym.angle_deg,
                            sym.pins.len()
                        );
                    }
                }
                (KicadDoc::Schematic(sch) | KicadDoc::SymbolLib(sch), HitId::SchLabel(i)) => {
                    if let Some(lbl) = sch.labels.get(i) {
                        return format!(
                            "Label {} ({:?}) at ({:.2}, {:.2} mm)",
                            lbl.text, lbl.kind, lbl.at[0], lbl.at[1]
                        );
                    }
                }
                (KicadDoc::Schematic(sch) | KicadDoc::SymbolLib(sch), HitId::SchWire(i)) => {
                    if let Some(w) = sch.wires.get(i) {
                        let net = w
                            .net_id
                            .and_then(|id| sch.net_names.get(id as usize))
                            .map(String::as_str)
                            .unwrap_or("—");
                        return format!(
                            "{} | Net: {net} | {} pts",
                            if w.is_bus { "Bus" } else { "Wire" },
                            w.pts.len()
                        );
                    }
                }
                (KicadDoc::Schematic(sch) | KicadDoc::SymbolLib(sch), HitId::SchSheet(i)) => {
                    if let Some(sh) = sch.sheets.get(i) {
                        return format!("Sheet {} ({})", sh.name, sh.file);
                    }
                }
                _ => {}
            }
        }
        if let Some(net) = self.active_net_label() {
            return format!("{} · Net: {net}", self.doc.kind_label());
        }
        let counts: Vec<String> = self
            .doc
            .summary_counts()
            .into_iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect();
        format!("{} · {}", self.doc.kind_label(), counts.join(" · "))
    }

    fn pick_at_world(&self, wp: [f64; 2], pick_r: f64) -> Option<HitId> {
        let candidates = self.grid.query_point(wp, pick_r);
        if candidates.is_empty() {
            return None;
        }
        match &self.doc {
            KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb) => {
                let mut best: Option<(u8, f64, HitId)> = None;
                let mut consider = |prio: u8, dist: f64, id: HitId| {
                    let better = match best {
                        None => true,
                        Some((bp, bd, _)) => prio < bp || (prio == bp && dist < bd),
                    };
                    if better {
                        best = Some((prio, dist, id));
                    }
                };

                for hit in candidates {
                    match hit {
                        HitId::PcbPad(fi, pi) => {
                            if let Some(fp) = pcb.footprints.get(fi) {
                                if let Some(pad) = fp.pads.get(pi) {
                                    if !self.pad_visible(pad, &fp.layer) {
                                        continue;
                                    }
                                    let d = point_to_pad_dist(wp, pad);
                                    if d <= pick_r {
                                        consider(0, d, hit);
                                    }
                                }
                            }
                        }
                        HitId::PcbVia(vi) if self.any_copper_visible() => {
                            if let Some(v) = pcb.vias.get(vi) {
                                let d = ((wp[0] - v.at[0]).hypot(wp[1] - v.at[1]) - v.size * 0.5)
                                    .max(0.0);
                                if d <= pick_r {
                                    consider(1, d, hit);
                                }
                            }
                        }
                        HitId::PcbTrack(ti) => {
                            if let Some(tr) = pcb.tracks.get(ti) {
                                if !self.is_layer_visible(&tr.layer) {
                                    continue;
                                }
                                let mut min_d = f64::INFINITY;
                                for seg in tr.pts.windows(2) {
                                    let d = geom::dist_point_to_segment(wp, seg[0], seg[1]);
                                    if d < min_d {
                                        min_d = d;
                                    }
                                }
                                let eff = (min_d - tr.width * 0.5).max(0.0);
                                if eff <= pick_r {
                                    consider(2, eff, hit);
                                }
                            }
                        }
                        HitId::PcbFootprint(fi) => {
                            if let Some(fp) = pcb.footprints.get(fi) {
                                if fp.bbox.expand(pick_r * 0.5).contains(wp) {
                                    let c = fp.bbox.center();
                                    let d = (wp[0] - c[0]).hypot(wp[1] - c[1]);
                                    consider(3, d, hit);
                                }
                            }
                        }
                        HitId::PcbZone(zi) => {
                            if let Some(z) = pcb.zones.get(zi) {
                                if self.is_layer_visible(&z.layer)
                                    && z.bbox.contains(wp)
                                    && point_in_zone(wp, z)
                                {
                                    consider(4, 0.0, hit);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                best.map(|(_, _, id)| id)
            }
            KicadDoc::Schematic(sch) | KicadDoc::SymbolLib(sch) => {
                let mut best: Option<(u8, f64, HitId)> = None;
                let mut consider = |prio: u8, dist: f64, id: HitId| {
                    let better = match best {
                        None => true,
                        Some((bp, bd, _)) => prio < bp || (prio == bp && dist < bd),
                    };
                    if better {
                        best = Some((prio, dist, id));
                    }
                };

                for hit in candidates {
                    match hit {
                        HitId::SchLabel(li) => {
                            if let Some(lbl) = sch.labels.get(li) {
                                let d = (wp[0] - lbl.at[0]).hypot(wp[1] - lbl.at[1]);
                                if d <= pick_r.max(2.6) {
                                    consider(0, d, hit);
                                }
                            }
                        }
                        HitId::SchWire(wi) => {
                            if let Some(w) = sch.wires.get(wi) {
                                let mut min_d = f64::INFINITY;
                                for seg in w.pts.windows(2) {
                                    let d = geom::dist_point_to_segment(wp, seg[0], seg[1]);
                                    if d < min_d {
                                        min_d = d;
                                    }
                                }
                                if min_d <= pick_r.max(0.8) {
                                    consider(1, min_d, hit);
                                }
                            }
                        }
                        HitId::SchSymbol(si) => {
                            if let Some(sym) = sch.symbols.get(si) {
                                if sym.bbox.expand(pick_r).contains(wp) {
                                    let c = sym.bbox.center();
                                    let d = (wp[0] - c[0]).hypot(wp[1] - c[1]);
                                    consider(2, d, hit);
                                }
                            }
                        }
                        HitId::SchSheet(si) => {
                            if let Some(sh) = sch.sheets.get(si) {
                                let bb = BBox {
                                    min: sh.at,
                                    max: [sh.at[0] + sh.size[0], sh.at[1] + sh.size[1]],
                                    valid: true,
                                };
                                if bb.contains(wp) {
                                    consider(3, 0.0, hit);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                best.map(|(_, _, id)| id)
            }
        }
    }

    fn apply_click_hit(&mut self, hit: Option<HitId>, click_world: [f64; 2], pick_r: f64) {
        self.selected = hit;
        let Some(hit) = hit else {
            self.active_pcb_net = None;
            self.active_sch_net = None;
            return;
        };
        match (&self.doc, hit) {
            (KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb), HitId::PcbPad(fi, pi)) => {
                let net_id = pcb
                    .footprints
                    .get(fi)
                    .and_then(|f| f.pads.get(pi))
                    .map(|p| p.net_id)
                    .filter(|&id| id > 0);
                self.active_pcb_net = net_id;
            }
            (KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb), HitId::PcbVia(vi)) => {
                self.active_pcb_net = pcb.vias.get(vi).map(|v| v.net_id).filter(|&id| id > 0);
            }
            (KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb), HitId::PcbTrack(ti)) => {
                self.active_pcb_net = pcb.tracks.get(ti).map(|t| t.net_id).filter(|&id| id > 0);
            }
            (KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb), HitId::PcbZone(zi)) => {
                self.active_pcb_net = pcb.zones.get(zi).map(|z| z.net_id).filter(|&id| id > 0);
            }
            (KicadDoc::Pcb(_) | KicadDoc::Footprint(_), HitId::PcbFootprint(_)) => {
                self.active_pcb_net = None;
            }
            (KicadDoc::Schematic(sch) | KicadDoc::SymbolLib(sch), HitId::SchWire(wi)) => {
                self.active_sch_net = sch.wires.get(wi).and_then(|w| w.net_id);
            }
            (KicadDoc::Schematic(sch) | KicadDoc::SymbolLib(sch), HitId::SchLabel(li)) => {
                self.active_sch_net = sch.labels.get(li).and_then(|l| l.net_id);
            }
            (KicadDoc::Schematic(sch) | KicadDoc::SymbolLib(sch), HitId::SchSymbol(si)) => {
                // If click landed directly on a symbol pin stem/tip, highlight that pin's net too!
                let pin_net = sch.symbols.get(si).and_then(|sym| {
                    sym.pins
                        .iter()
                        .filter(|p| !p.hidden)
                        .find_map(|p| {
                            let d = geom::dist_point_to_segment(click_world, p.tip, p.body);
                            (d <= pick_r.max(1.2)).then_some(p.net_id).flatten()
                        })
                });
                self.active_sch_net = pin_net;
            }
            (KicadDoc::Schematic(_) | KicadDoc::SymbolLib(_), HitId::SchSheet(_)) => {
                self.active_sch_net = None;
            }
            _ => {}
        }
    }

    // -----------------------------------------------------------------------
    // Painting: PCB / Footprint
    // -----------------------------------------------------------------------

    fn paint_pcb(
        &self,
        painter: &egui::Painter,
        rect: Rect,
        xf: &ViewportXform,
        pcb: &PcbDoc,
        cache: &PcbRenderCache,
        galleys: &mut CanvasGalleyCache,
    ) {
        painter.rect_filled(rect, CornerRadius::ZERO, palette::PCB_BG);

        if self.show_grid {
            paint_metric_grid(
                painter,
                rect,
                xf,
                &[0.1, 0.25, 0.5, 1.0, 2.0, 2.5, 5.0, 10.0, 25.0, 50.0, 100.0],
                Color32::from_rgba_unmultiplied(120, 156, 174, 22),
                Color32::from_rgba_unmultiplied(120, 156, 174, 42),
            );
        }

        // Board substrate fill under copper
        if self.is_layer_visible("Edge.Cuts") {
            if !self.edge_loops.is_empty() {
                for (idx, (verts, tris)) in self.edge_loops.iter().enumerate() {
                    if let Some(&bb) = cache.edge_loop_bboxes.get(idx) {
                        if bb.valid && !bb.intersects(xf.visible_world) {
                            continue;
                        }
                    }
                    paint_triangulated_mesh(painter, xf, verts, tris, palette::PCB_SUBSTRATE);
                }
            } else if pcb.edge_cuts_bbox.valid && pcb.edge_cuts_bbox.intersects(xf.visible_world) {
                let sr = xf.rect_to_screen(pcb.edge_cuts_bbox);
                painter.rect_filled(sr, CornerRadius::same(2), palette::PCB_SUBSTRATE);
            }
        }

        // Pre-sorted visible draw layer indices (bottom-to-top, or reversed when flipped)
        let draw_order: &[usize] = if self.flip_bottom {
            &self.draw_layers_flipped
        } else {
            &self.draw_layers_normal
        };

        let active_net = self.active_pcb_net;
        let dim_for_net = |net_id: i32| -> f32 {
            match active_net {
                Some(target) if net_id != target => UNRELATED_ALPHA,
                _ => 1.0,
            }
        };

        // 1. Copper zones (pre-bucketed by layer, culled per zone AND per copper pour island)
        for &li in draw_order {
            let layer = &self.layers[li];
            if !layer.name.ends_with(".Cu") {
                continue;
            }
            if let Some(zones) = cache.zones_by_layer.get(&layer.name) {
                for entry in zones {
                    let zone = &pcb.zones[entry.idx];
                    if zone.bbox.valid && !zone.bbox.intersects(xf.visible_world) {
                        continue;
                    }
                    let f = dim_for_net(zone.net_id);
                    let fill_alpha = if active_net == Some(zone.net_id) {
                        108u8
                    } else {
                        (66.0 * f).round() as u8
                    };
                    let fill_col = with_alpha(layer.color, fill_alpha);
                    let outline_col = scale_alpha(layer.color, 0.55 * f);
                    paint_zone_fill_cached(
                        painter,
                        xf,
                        zone,
                        &entry.poly_bboxes,
                        fill_col,
                        outline_col,
                    );
                }
            }
        }

        // 2. Non-copper technical layers behind copper (Fab, Courtyard, User drawings)
        for &li in draw_order {
            let layer = &self.layers[li];
            if layer.name.ends_with(".Cu")
                || layer.name == "Edge.Cuts"
                || layer.name.contains("Silk")
            {
                continue;
            }
            let base_alpha = if active_net.is_some() {
                UNRELATED_ALPHA
            } else {
                0.72
            };
            let col = scale_alpha(layer.color, base_alpha);
            if let Some(board_gs) = cache.board_graphics_by_layer.get(&layer.name) {
                for entry in board_gs {
                    if !entry.cull_bbox.intersects(xf.visible_world) {
                        continue;
                    }
                    let tris = (!entry.filled_tris.is_empty()).then_some(entry.filled_tris.as_slice());
                    paint_pcb_graphic_inner(painter, xf, &pcb.graphics[entry.idx], tris, col, 0.8);
                }
            }
            if let Some(fp_gs) = cache.fp_graphics_by_layer.get(&layer.name) {
                for entry in fp_gs {
                    if !entry.cull_bbox.intersects(xf.visible_world) {
                        continue;
                    }
                    let tris = (!entry.filled_tris.is_empty()).then_some(entry.filled_tris.as_slice());
                    paint_pcb_graphic_inner(
                        painter,
                        xf,
                        &pcb.footprints[entry.fp_idx].graphics[entry.g_idx],
                        tris,
                        col,
                        0.8,
                    );
                }
            }
        }

        // 3. Copper tracks per layer (pre-bucketed + compact cull entries)
        for &li in draw_order {
            let layer = &self.layers[li];
            if !layer.name.ends_with(".Cu") {
                continue;
            }
            if let Some(tracks) = cache.tracks_by_layer.get(&layer.name) {
                let hi_col = brighten(layer.color, 0.25);
                let dim_col = scale_alpha(layer.color, UNRELATED_ALPHA);
                for entry in tracks {
                    if entry.cull_bbox.valid && !entry.cull_bbox.intersects(xf.visible_world) {
                        continue;
                    }
                    let col = match active_net {
                        Some(target) if entry.net_id == target => hi_col,
                        Some(_) => dim_col,
                        None => layer.color,
                    };
                    paint_pcb_track_unchecked(painter, xf, &pcb.tracks[entry.idx], col, 1.25);
                }
            }
        }

        // 4. SMD pads per copper layer (pre-bucketed + cached polygons + off-screen net LOD culling)
        for &li in draw_order {
            let layer = &self.layers[li];
            if !layer.name.ends_with(".Cu") {
                continue;
            }
            if let Some(pads) = cache.smd_pads_by_layer.get(&layer.name) {
                for entry in pads {
                    if !entry.cull_bbox.intersects(xf.visible_world) {
                        continue;
                    }
                    let is_active = active_net == Some(entry.net_id);
                    let col = if is_active {
                        brighten(entry.base_color, 0.28)
                    } else if active_net.is_some() {
                        scale_alpha(entry.base_color, UNRELATED_ALPHA)
                    } else {
                        entry.base_color
                    };
                    let outline = if is_active {
                        Some(Stroke::new(1.1_f32, Color32::WHITE))
                    } else {
                        None
                    };
                    let pad = &pcb.footprints[entry.fp_idx].pads[entry.pad_idx];
                    if paint_pcb_pad_cached(painter, xf, pad, entry, col, palette::PCB_BG, outline)
                        && self.show_nets
                        && active_net.is_none_or(|n| n == entry.net_id)
                    {
                        paint_pad_net_lod(painter, xf, pad, galleys);
                    }
                }
            }
        }

        // Through-hole & NPTH pads
        if self.any_copper_visible() {
            for entry in &cache.tht_pads {
                if !entry.cull_bbox.intersects(xf.visible_world) {
                    continue;
                }
                let pad = &pcb.footprints[entry.fp_idx].pads[entry.pad_idx];
                let is_npth = pad.kind == PadKind::NpThruHole;
                let is_active = !is_npth && active_net == Some(entry.net_id);
                let col = if is_active {
                    brighten(entry.base_color, 0.28)
                } else if active_net.is_some() {
                    scale_alpha(entry.base_color, UNRELATED_ALPHA)
                } else {
                    entry.base_color
                };
                let outline = if is_active {
                    Some(Stroke::new(1.1_f32, Color32::WHITE))
                } else {
                    None
                };
                if paint_pcb_pad_cached(painter, xf, pad, entry, col, palette::PCB_BG, outline)
                    && self.show_nets
                    && !is_npth
                    && active_net.is_none_or(|n| n == entry.net_id)
                {
                    paint_pad_net_lod(painter, xf, pad, galleys);
                }
            }
        }

        // 5. Vias
        if self.any_copper_visible() {
            let base_via = Color32::from_rgb(206, 214, 222);
            let dim_via = scale_alpha(base_via, UNRELATED_ALPHA);
            let hi_via = Color32::from_rgb(255, 240, 168);
            for entry in &cache.vias {
                if !entry.cull_bbox.intersects(xf.visible_world) {
                    continue;
                }
                let col = match active_net {
                    Some(target) if entry.net_id == target => hi_via,
                    Some(_) => dim_via,
                    None => base_via,
                };
                paint_pcb_via_unchecked(painter, xf, &pcb.vias[entry.idx], col, palette::PCB_BG, 1.5);
            }
        }

        // 6. Silkscreen graphics + Footprint RefDes labels (LOD >= 5.5 px, frustum culled + galley cached)
        for &li in draw_order {
            let layer = &self.layers[li];
            if !layer.name.contains("Silk") {
                continue;
            }
            let silk_alpha = if active_net.is_some() {
                UNRELATED_ALPHA
            } else {
                0.92
            };
            let col = scale_alpha(layer.color, silk_alpha);
            if let Some(board_gs) = cache.board_graphics_by_layer.get(&layer.name) {
                for entry in board_gs {
                    if !entry.cull_bbox.intersects(xf.visible_world) {
                        continue;
                    }
                    let tris = (!entry.filled_tris.is_empty()).then_some(entry.filled_tris.as_slice());
                    paint_pcb_graphic_inner(painter, xf, &pcb.graphics[entry.idx], tris, col, 1.0);
                }
            }
            if let Some(fp_gs) = cache.fp_graphics_by_layer.get(&layer.name) {
                for entry in fp_gs {
                    if !entry.cull_bbox.intersects(xf.visible_world) {
                        continue;
                    }
                    let tris = (!entry.filled_tris.is_empty()).then_some(entry.filled_tris.as_slice());
                    paint_pcb_graphic_inner(
                        painter,
                        xf,
                        &pcb.footprints[entry.fp_idx].graphics[entry.g_idx],
                        tris,
                        col,
                        1.0,
                    );
                }
            }
            let text_px = xf.len_px(1.05).min(14.5);
            if text_px >= LOD_MIN_TEXT_PX {
                let refdes_list = if layer.name.starts_with("F.") {
                    &cache.top_refdes
                } else {
                    &cache.bot_refdes
                };
                let pill_bg = with_alpha(palette::PCB_BG, (170.0 * silk_alpha).round() as u8);
                let label_clip = rect.expand(48.0);
                for entry in refdes_list {
                    if !entry.cull_bbox.intersects(xf.visible_world) {
                        continue;
                    }
                    let center = xf.to_screen(entry.anchor);
                    if !label_clip.contains(center) {
                        continue;
                    }
                    let fp = &pcb.footprints[entry.fp_idx];
                    let galley = galleys.layout_no_wrap(painter, &fp.reference, true, text_px);
                    let pos = Pos2::new(
                        center.x - galley.size().x * 0.5,
                        center.y - galley.size().y * 0.5,
                    );
                    let pill = Rect::from_min_size(pos, galley.size()).expand2(Vec2::new(2.0, 0.5));
                    painter.rect_filled(pill, CornerRadius::same(2), pill_bg);
                    painter.galley(pos, galley, col);
                }
            }
        }

        // 7. Edge.Cuts crisp outline on top
        if self.is_layer_visible("Edge.Cuts") {
            let edge_col = palette::pcb_layer_style("Edge.Cuts").color;
            if let Some(board_gs) = cache.board_graphics_by_layer.get("Edge.Cuts") {
                for entry in board_gs {
                    if !entry.cull_bbox.intersects(xf.visible_world) {
                        continue;
                    }
                    let tris = (!entry.filled_tris.is_empty()).then_some(entry.filled_tris.as_slice());
                    paint_pcb_graphic_inner(painter, xf, &pcb.graphics[entry.idx], tris, edge_col, 1.6);
                }
            }
            if let Some(fp_gs) = cache.fp_graphics_by_layer.get("Edge.Cuts") {
                for entry in fp_gs {
                    if !entry.cull_bbox.intersects(xf.visible_world) {
                        continue;
                    }
                    let tris = (!entry.filled_tris.is_empty()).then_some(entry.filled_tris.as_slice());
                    paint_pcb_graphic_inner(
                        painter,
                        xf,
                        &pcb.footprints[entry.fp_idx].graphics[entry.g_idx],
                        tris,
                        edge_col,
                        1.4,
                    );
                }
            }
        }

        // 8. Find match amber halos & selection/hover highlight
        self.paint_find_halos(painter, xf);
        if let Some(hov) = self.hovered {
            if Some(hov) != self.selected {
                paint_pcb_hit_halo(
                    painter,
                    xf,
                    pcb,
                    hov,
                    Color32::from_rgba_unmultiplied(255, 255, 255, 130),
                    1.3,
                );
            }
        }
        if let Some(sel) = self.selected {
            paint_pcb_hit_halo(painter, xf, pcb, sel, Color32::WHITE, 2.0);
        }
    }

    // -----------------------------------------------------------------------
    // Painting: Schematic / SymbolLib
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn paint_schematic(
        &self,
        painter: &egui::Painter,
        rect: Rect,
        xf: &ViewportXform,
        sch: &SchematicDoc,
        cache: &SchRenderCache,
        galleys: &mut CanvasGalleyCache,
        dark: bool,
    ) {
        let pal = SchPalette::for_theme(dark);
        painter.rect_filled(rect, CornerRadius::ZERO, pal.bg);

        if self.show_grid {
            paint_metric_grid(
                painter,
                rect,
                xf,
                &[1.27, 2.54, 5.08, 10.16, 25.4, 50.8],
                pal.grid,
                scale_alpha(pal.paper_border, 0.35),
            );
        }

        // Sheet border & subtle title block corner
        if let Some([pw, ph]) = sch.paper_size {
            let outer = xf.rect_to_screen(BBox {
                min: [0.0, 0.0],
                max: [pw, ph],
                valid: true,
            });
            painter.rect_stroke(
                outer,
                CornerRadius::ZERO,
                Stroke::new(1.1_f32, pal.paper_border),
                StrokeKind::Inside,
            );
            let inset_mm = 5.0_f64.min(pw * 0.05).min(ph * 0.05);
            let inner = xf.rect_to_screen(BBox {
                min: [inset_mm, inset_mm],
                max: [pw - inset_mm, ph - inset_mm],
                valid: true,
            });
            painter.rect_stroke(
                inner,
                CornerRadius::ZERO,
                Stroke::new(0.75_f32, scale_alpha(pal.paper_border, 0.65)),
                StrokeKind::Inside,
            );

            // Title block box in bottom-right corner
            let tb_w = 100.0_f64.min(pw * 0.36);
            let tb_h = 26.0_f64.min(ph * 0.16);
            let tb = xf.rect_to_screen(BBox {
                min: [pw - inset_mm - tb_w, ph - inset_mm - tb_h],
                max: [pw - inset_mm, ph - inset_mm],
                valid: true,
            });
            if tb.intersects(rect) {
                painter.rect_stroke(
                    tb,
                    CornerRadius::ZERO,
                    Stroke::new(0.85_f32, scale_alpha(pal.paper_border, 0.8)),
                    StrokeKind::Inside,
                );
                let title_px = xf.len_px(3.2).clamp(4.0, 12.0);
                if title_px >= LOD_MIN_TEXT_PX && !sch.title.is_empty() && tb.width() > 36.0 {
                    let g = painter.layout(
                        sch.title.clone(),
                        FontId::proportional(title_px),
                        pal.note_text,
                        (tb.width() - 8.0).max(16.0),
                    );
                    painter.galley(Pos2::new(tb.left() + 4.0, tb.top() + 3.0), g, pal.note_text);
                }
            }
        }

        let active_net = self.active_sch_net;
        let net_dim = |net_id: Option<u32>| -> f32 {
            match active_net {
                Some(target) if net_id != Some(target) => UNRELATED_ALPHA,
                _ => 1.0,
            }
        };

        // 1. Hierarchical sub-sheet boxes
        for sheet in &sch.sheets {
            let bb = BBox {
                min: sheet.at,
                max: [sheet.at[0] + sheet.size[0], sheet.at[1] + sheet.size[1]],
                valid: true,
            };
            if !bb.expand(4.0).intersects(xf.visible_world) {
                continue;
            }
            let f = if active_net.is_some() {
                UNRELATED_ALPHA
            } else {
                1.0
            };
            let sr = xf.rect_to_screen(bb);
            painter.rect_filled(sr, CornerRadius::same(2), scale_alpha(pal.sheet_fill, f));
            painter.rect_stroke(
                sr,
                CornerRadius::same(2),
                Stroke::new(xf.len_px(0.25).max(1.3), scale_alpha(pal.sheet_stroke, f)),
                StrokeKind::Middle,
            );

            let label_px = xf.len_px(1.5).clamp(4.0, 13.0);
            if label_px >= LOD_MIN_TEXT_PX {
                let sheet_col = scale_alpha(pal.sheet_stroke, f);
                let name_g = galleys.layout_no_wrap(painter, &sheet.name, false, label_px);
                painter.galley(
                    Pos2::new(sr.left() + 2.0, sr.top() - name_g.size().y - 2.0),
                    name_g,
                    sheet_col,
                );
                if !sheet.file.is_empty() {
                    let note_col = scale_alpha(pal.note_text, f);
                    let file_g = galleys.layout_no_wrap(
                        painter,
                        &sheet.file,
                        true,
                        (label_px * 0.82).max(LOD_MIN_TEXT_PX),
                    );
                    painter.galley(
                        Pos2::new(sr.left() + 2.0, sr.bottom() + 2.0),
                        file_g,
                        note_col,
                    );
                }
            }
            let pin_px = xf.len_px(1.15).clamp(4.0, 11.0);
            let pin_world_clip = xf.visible_world.expand(12.0);
            let hier_col = scale_alpha(pal.label_hier, f);
            for (pname, pat) in &sheet.pins {
                if !pin_world_clip.contains(*pat) {
                    continue;
                }
                let p = xf.to_screen(*pat);
                painter.circle_filled(p, 2.4, hier_col);
                if pin_px >= LOD_MIN_TEXT_PX {
                    let g = galleys.layout_no_wrap(painter, pname, true, pin_px);
                    let on_right = (pat[0] - sheet.at[0]) > sheet.size[0] * 0.5;
                    let tx = if on_right {
                        p.x - g.size().x - 4.0
                    } else {
                        p.x + 4.0
                    };
                    painter.galley(Pos2::new(tx, p.y - g.size().y * 0.5), g, hier_col);
                }
            }
        }

        // 2. Symbols (bodies, pins, refdes, values — culled per symbol, per prim, and per pin)
        let is_symbol_lib = matches!(self.doc, KicadDoc::SymbolLib(_));
        let show_ref_text = xf.scale >= 1.35;
        let ref_px = xf.len_px(2.1).clamp(8.0, 13.5);
        let val_px = (ref_px * 0.88).clamp(7.0, 12.5);
        let show_pin_text = xf.scale >= 2.6;
        let pin_text_px = xf.len_px(1.7).clamp(6.0, 11.5);
        let pin_num_px = (pin_text_px * 0.92).max(LOD_MIN_TEXT_PX);
        let pin_cull_pad = if show_pin_text { 8.0 } else { 0.8 };
        let label_clip = rect.expand(48.0);
        for (si, sym) in sch.symbols.iter().enumerate() {
            let sym_cache = cache.symbols.get(si);
            let sym_cull = sym_cache
                .map(|sc| sc.cull_bbox)
                .unwrap_or_else(|| sym.bbox.expand(6.0));
            if sym_cull.valid && !sym_cull.intersects(xf.visible_world) {
                continue;
            }
            let sym_touches_net = active_net.is_some_and(|target| {
                sym.pins.iter().any(|p| p.net_id == Some(target))
            });
            let body_alpha = match active_net {
                Some(_) if !sym_touches_net => UNRELATED_ALPHA,
                _ => 1.0,
            };
            let s_stroke = scale_alpha(pal.symbol_stroke, body_alpha);
            let s_fill = scale_alpha(pal.symbol_fill, body_alpha);

            for (pi, prim) in sym.prims.iter().enumerate() {
                if let Some(pc) = sym_cache.and_then(|sc| sc.prims.get(pi)) {
                    if pc.cull_bbox.valid && !pc.cull_bbox.intersects(xf.visible_world) {
                        continue;
                    }
                    let tris = (!pc.filled_tris.is_empty()).then_some(pc.filled_tris.as_slice());
                    paint_sch_prim_inner(painter, xf, prim, tris, s_stroke, s_fill, 1.15);
                } else {
                    paint_sch_prim(painter, xf, prim, s_stroke, s_fill, 1.15);
                }
            }

            let is_selected = self.selected == Some(HitId::SchSymbol(si));
            let stem_w = xf.len_px(0.18).max(1.2);
            let tip_r = xf.len_px(0.32).clamp(1.3, 3.2);
            for pin in &sym.pins {
                if pin.hidden && !is_selected {
                    continue;
                }
                let pin_bb = BBox {
                    min: [
                        pin.tip[0].min(pin.body[0]) - pin_cull_pad,
                        pin.tip[1].min(pin.body[1]) - pin_cull_pad,
                    ],
                    max: [
                        pin.tip[0].max(pin.body[0]) + pin_cull_pad,
                        pin.tip[1].max(pin.body[1]) + pin_cull_pad,
                    ],
                    valid: true,
                };
                if !pin_bb.intersects(xf.visible_world) {
                    continue;
                }
                let pf = net_dim(pin.net_id);
                let pin_col = if active_net.is_some() && pin.net_id == active_net {
                    brighten(pal.wire, 0.25)
                } else {
                    scale_alpha(pal.pin, pf)
                };
                let tip_s = xf.to_screen(pin.tip);
                let body_s = xf.to_screen(pin.body);
                painter.line_segment([tip_s, body_s], Stroke::new(stem_w, pin_col));
                if xf.scale >= 1.8 && rect.expand(tip_r + 1.0).contains(tip_s) {
                    painter.circle_stroke(tip_s, tip_r, Stroke::new(0.9_f32, pin_col));
                }
                if show_pin_text {
                    if !pin.number.is_empty() {
                        let mid = Pos2::new((tip_s.x + body_s.x) * 0.5, (tip_s.y + body_s.y) * 0.5);
                        if label_clip.contains(mid) {
                            let num_col = scale_alpha(pal.pin, pf);
                            let g = galleys.layout_no_wrap(painter, &pin.number, true, pin_num_px);
                            painter.galley(
                                Pos2::new(mid.x - g.size().x * 0.5, mid.y - g.size().y - 1.0),
                                g,
                                num_col,
                            );
                        }
                    }
                    if !pin.name.is_empty() && pin.name != "~" && label_clip.contains(body_s) {
                        let dx = body_s.x - tip_s.x;
                        let dy = body_s.y - tip_s.y;
                        let len = dx.hypot(dy).max(1.0);
                        let ux = dx / len;
                        let uy = dy / len;
                        let name_col = scale_alpha(pal.refdes, pf);
                        let g = galleys.layout_no_wrap(painter, &pin.name, true, pin_text_px);
                        let anchor = if ux.abs() >= uy.abs() {
                            if ux >= 0.0 {
                                Pos2::new(body_s.x + 3.0, body_s.y - g.size().y * 0.5)
                            } else {
                                Pos2::new(body_s.x - g.size().x - 3.0, body_s.y - g.size().y * 0.5)
                            }
                        } else if uy >= 0.0 {
                            Pos2::new(body_s.x - g.size().x * 0.5, body_s.y + 2.0)
                        } else {
                            Pos2::new(body_s.x - g.size().x * 0.5, body_s.y - g.size().y - 2.0)
                        };
                        painter.galley(anchor, g, name_col);
                    }
                }
            }

            if sym.dnp && sym.bbox.valid {
                let sr = xf.rect_to_screen(sym.bbox);
                let dnp_col = scale_alpha(palette::DIFF_REMOVED, body_alpha * 0.75);
                painter.line_segment(
                    [sr.left_top(), sr.right_bottom()],
                    Stroke::new(1.2_f32, dnp_col),
                );
                painter.line_segment(
                    [sr.right_top(), sr.left_bottom()],
                    Stroke::new(1.2_f32, dnp_col),
                );
            }

            if show_ref_text {
                let sr = if sym.bbox.valid {
                    xf.rect_to_screen(sym.bbox)
                } else {
                    let c = xf.to_screen(sym.at);
                    Rect::from_center_size(c, Vec2::splat(6.0))
                };
                if sr.expand(48.0).intersects(rect) {
                    if !sym.reference.is_empty() && !sym.reference.starts_with('#') {
                        let ref_col = scale_alpha(pal.refdes, body_alpha);
                        let g = galleys.layout_no_wrap(painter, &sym.reference, true, ref_px);
                        painter.galley(
                            Pos2::new(sr.center().x - g.size().x * 0.5, sr.top() - g.size().y - 2.0),
                            g,
                            ref_col,
                        );
                    }
                    if !sym.value.is_empty() {
                        let val_text: Cow<'_, str> = if is_symbol_lib {
                            let max_chars = (((sr.width() + xf.len_px(11.0)) / (val_px * 0.58))
                                .floor() as usize)
                                .max(6);
                            truncate_chars_cow(&sym.value, max_chars)
                        } else if xf.scale < 2.5 {
                            truncate_chars_cow(&sym.value, 18)
                        } else {
                            Cow::Borrowed(sym.value.as_str())
                        };
                        let val_col = scale_alpha(pal.value, body_alpha);
                        let g = galleys.layout_no_wrap(painter, &val_text, false, val_px);
                        painter.galley(
                            Pos2::new(sr.center().x - g.size().x * 0.5, sr.bottom() + 2.0),
                            g,
                            val_col,
                        );
                    }
                }
            }
        }

        // 3. Wires & Buses (frustum culled + zero-alloc line_segment for 2-pt wires)
        for (wi, wire) in sch.wires.iter().enumerate() {
            if wire.pts.len() < 2 {
                continue;
            }
            let cull_bb = cache
                .wires
                .get(wi)
                .map(|wc| wc.cull_bbox)
                .unwrap_or_else(|| wire.bbox.expand(1.0));
            if cull_bb.valid && !cull_bb.intersects(xf.visible_world) {
                continue;
            }
            let f = net_dim(wire.net_id);
            let base = if wire.is_bus { pal.bus } else { pal.wire };
            let is_hi = active_net.is_some() && wire.net_id == active_net;
            let col = if is_hi {
                brighten(base, 0.25)
            } else {
                scale_alpha(base, f)
            };
            let w_px = if wire.is_bus {
                xf.len_px(wire.width.max(0.35)).max(2.5)
            } else {
                let base_w = xf.len_px(wire.width.max(0.16)).max(1.3);
                if is_hi {
                    (base_w * 1.45).max(2.4)
                } else {
                    base_w
                }
            };
            if wire.pts.len() == 2 {
                let a = xf.to_screen(wire.pts[0]);
                let b = xf.to_screen(wire.pts[1]);
                if rect.intersects(screen_bbox_of_two(a, b).expand(w_px * 0.5 + 1.0)) {
                    painter.line_segment([a, b], Stroke::new(w_px, col));
                }
            } else {
                let pts: Vec<Pos2> = wire.pts.iter().map(|p| xf.to_screen(*p)).collect();
                painter.add(Shape::line(pts, Stroke::new(w_px, col)));
            }
        }

        // 4. Junctions
        let j_rad = xf.len_px(0.46).clamp(2.2, 6.5);
        for j in &sch.junctions {
            if !xf.visible_world.contains(j.at) {
                continue;
            }
            let f = net_dim(j.net_id);
            painter.circle_filled(xf.to_screen(j.at), j_rad, scale_alpha(pal.junction, f));
        }

        // 5. No-connect crosses
        let nc_r = xf.len_px(0.55).clamp(2.5, 7.5);
        let nc_col = scale_alpha(
            pal.no_connect,
            if active_net.is_some() {
                UNRELATED_ALPHA
            } else {
                1.0
            },
        );
        for nc in &sch.no_connects {
            if !xf.visible_world.contains(nc.at) {
                continue;
            }
            let c = xf.to_screen(nc.at);
            let st = Stroke::new(1.25_f32, nc_col);
            painter.line_segment(
                [Pos2::new(c.x - nc_r, c.y - nc_r), Pos2::new(c.x + nc_r, c.y + nc_r)],
                st,
            );
            painter.line_segment(
                [Pos2::new(c.x - nc_r, c.y + nc_r), Pos2::new(c.x + nc_r, c.y - nc_r)],
                st,
            );
        }

        // 6. Labels (Local, Global, Hierarchical — frustum culled + galley cached)
        let flag_bg = if dark {
            Color32::from_rgba_unmultiplied(28, 36, 44, 215)
        } else {
            Color32::from_rgba_unmultiplied(253, 250, 238, 230)
        };
        for lbl in &sch.labels {
            let lbox = BBox {
                min: [lbl.at[0] - 24.0, lbl.at[1] - 8.0],
                max: [lbl.at[0] + 24.0, lbl.at[1] + 8.0],
                valid: true,
            };
            if !lbox.intersects(xf.visible_world) {
                continue;
            }
            let f = net_dim(lbl.net_id);
            let base = match lbl.kind {
                LabelKind::Local => pal.label_local,
                LabelKind::Global => pal.label_global,
                LabelKind::Hierarchical => pal.label_hier,
            };
            let is_hi = active_net.is_some() && lbl.net_id == active_net;
            let col = if is_hi {
                brighten(base, 0.25)
            } else {
                scale_alpha(base, f)
            };
            paint_sch_label_flag_inner(
                painter,
                xf,
                lbl,
                col,
                scale_alpha(flag_bg, f),
                self.show_nets || is_hi,
                Some(galleys),
            );
        }

        // 7. Free text notes
        let note_alpha = if active_net.is_some() {
            UNRELATED_ALPHA
        } else {
            0.9
        };
        let note_col = scale_alpha(pal.note_text, note_alpha);
        let note_clip = rect.expand(120.0);
        for t in &sch.texts {
            let sz = xf.len_px(t.size.max(1.27) * 1.45).clamp(4.0, 15.0);
            if sz < LOD_MIN_TEXT_PX || t.text.is_empty() {
                continue;
            }
            let pos = xf.to_screen(t.at);
            if !note_clip.contains(pos) {
                continue;
            }
            let g = galleys.layout_no_wrap(painter, &t.text, false, sz);
            painter.galley(pos, g, note_col);
        }

        // 8. Find halos + Selection / Hover halo
        self.paint_find_halos(painter, xf);
        let sel_col = if dark {
            Color32::WHITE
        } else {
            Color32::from_rgb(24, 96, 198)
        };
        if let Some(hov) = self.hovered {
            if Some(hov) != self.selected {
                paint_sch_hit_halo(painter, xf, sch, hov, scale_alpha(sel_col, 0.55), 1.3);
            }
        }
        if let Some(sel) = self.selected {
            paint_sch_hit_halo(painter, xf, sch, sel, sel_col, 2.0);
        }
    }

    fn paint_find_halos(&self, painter: &egui::Painter, xf: &ViewportXform) {
        if self.find_matches.is_empty() {
            return;
        }
        let amber = palette::DIFF_MODIFIED;
        for (idx, m) in self.find_matches.iter().enumerate() {
            if !m.bbox.valid || !m.bbox.intersects(xf.visible_world) {
                continue;
            }
            let sr = xf.rect_to_screen(m.bbox).expand(4.0);
            let active = idx == self.find_cursor;
            painter.rect_filled(
                sr,
                CornerRadius::same(5),
                with_alpha(amber, if active { 46 } else { 22 }),
            );
            painter.rect_stroke(
                sr,
                CornerRadius::same(5),
                Stroke::new(
                    if active { 2.2_f32 } else { 1.3_f32 },
                    with_alpha(amber, if active { 245 } else { 175 }),
                ),
                StrokeKind::Outside,
            );
            if active {
                painter.rect_stroke(
                    sr.expand(3.5),
                    CornerRadius::same(7),
                    Stroke::new(1.0_f32, with_alpha(amber, 120)),
                    StrokeKind::Outside,
                );
            }
        }
    }

    // -----------------------------------------------------------------------
    // Floating HUD Overlays (0px reserved vertical height!)
    // -----------------------------------------------------------------------

    fn paint_hud_overlays(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        xf: &ViewportXform,
        p: theme::Palette,
        dark: bool,
        hud_rects: &mut Vec<Rect>,
    ) {
        let on_dark_canvas = self.is_pcb() || dark;
        let hud_bg = if on_dark_canvas {
            Color32::from_rgba_unmultiplied(18, 25, 31, 224)
        } else {
            Color32::from_rgba_unmultiplied(252, 250, 244, 232)
        };
        let hud_border = if on_dark_canvas {
            Color32::from_rgba_unmultiplied(84, 108, 124, 155)
        } else {
            Color32::from_rgba_unmultiplied(166, 158, 144, 185)
        };
        let hud_text = if on_dark_canvas {
            Color32::from_rgb(232, 240, 246)
        } else {
            Color32::from_rgb(30, 34, 38)
        };
        let hud_muted = if on_dark_canvas {
            Color32::from_rgb(148, 170, 184)
        } else {
            Color32::from_rgb(94, 98, 96)
        };

        // 1. Top-left compact badge + Layers popover (PCB)
        let tl_max = Rect::from_min_max(
            Pos2::new(rect.left() + HUD_INSET, rect.top() + HUD_INSET),
            Pos2::new(
                (rect.right() - HUD_INSET).max(rect.left() + 140.0),
                (rect.top() + HUD_INSET + 34.0).min(rect.bottom()),
            ),
        );
        let is_pcb = self.is_pcb();
        let tl_resp = ui.scope_builder(
            UiBuilder::new()
                .id_salt((self.id_salt, "tl-hud"))
                .max_rect(tl_max)
                .layout(egui::Layout::left_to_right(Align::Center)),
            |ui| {
                egui::Frame::new()
                    .fill(hud_bg)
                    .stroke(Stroke::new(0.9_f32, hud_border))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(8, 3))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.label(
                            design::mono_bold(self.top_left_badge.as_str(), 11.0_f32)
                                .color(hud_text),
                        );
                        if is_pcb {
                            let visible_cnt =
                                self.layers.iter().filter(|l| l.visible).count();
                            let layers_btn = ui.add(
                                egui::Button::new(
                                    design::medium(format!("Layers ({visible_cnt}) ▾"), 11.0_f32)
                                        .color(if on_dark_canvas {
                                            Color32::from_rgb(142, 212, 196)
                                        } else {
                                            p.accent
                                        }),
                                )
                                .fill(Color32::TRANSPARENT)
                                .stroke(Stroke::new(0.75_f32, hud_border))
                                .corner_radius(CornerRadius::same(4))
                                .min_size(Vec2::new(0.0, 20.0)),
                            );
                            let pop_w = 236.0_f32
                                .min((ui.ctx().content_rect().width() - 24.0).max(160.0));
                            egui::Popup::from_toggle_button_response(&layers_btn)
                                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                                .width(pop_w)
                                .show(|ui| {
                                    self.show_layers_popover(ui, p);
                                });
                        }
                    })
                    .response
                    .rect
            },
        );
        hud_rects.push(tl_resp.inner);

        if let Some(warn) = self.doc.parse_warning_summary() {
            let warn_top = tl_resp.inner.bottom() + 6.0;
            if warn_top + 22.0 < rect.bottom() - HUD_INSET {
                let shell_active =
                    crate::desktop::renderers::shell::shell_truncation_banner_active(ui.ctx());
                let warn_max = Rect::from_min_max(
                    Pos2::new(rect.left() + HUD_INSET, warn_top),
                    Pos2::new(
                        (rect.right() - HUD_INSET).max(rect.left() + 140.0),
                        (warn_top + 48.0).min(rect.bottom() - HUD_INSET),
                    ),
                );
                let warn_bg = if on_dark_canvas {
                    Color32::from_rgba_unmultiplied(64, 46, 14, 236)
                } else {
                    Color32::from_rgba_unmultiplied(255, 246, 224, 240)
                };
                let warn_border =
                    p.amber.gamma_multiply(if on_dark_canvas { 0.72 } else { 0.85 });
                let warn_ink = if on_dark_canvas {
                    Color32::from_rgb(252, 212, 114)
                } else {
                    Color32::from_rgb(138, 82, 0)
                };
                let warn_text = if shell_active {
                    "Partial render".to_owned()
                } else {
                    warn.clone()
                };
                let warn_resp = ui.scope_builder(
                    UiBuilder::new()
                        .id_salt((self.id_salt, "tl-warn-hud"))
                        .max_rect(warn_max)
                        .layout(egui::Layout::left_to_right(Align::Center)),
                    |ui| {
                        egui::Frame::new()
                            .fill(warn_bg)
                            .stroke(Stroke::new(0.9_f32, warn_border))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::symmetric(8, 3))
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.x = 5.0;
                                ui.label(design::semibold("!", 11.0_f32).color(warn_ink));
                                ui.add(
                                    egui::Label::new(
                                        design::medium(&warn_text, 10.5_f32).color(warn_ink),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(&warn);
                            })
                            .response
                            .rect
                    },
                );
                hud_rects.push(warn_resp.inner);
            }
        }

        // 2. Bottom-left surveyor scale bar + live cursor coordinates
        let painter = ui.painter().with_clip_rect(rect);
        let mut scale_bar_right = rect.left() + HUD_INSET;
        if let Some((step_mm, bar_px)) = nice_scale_bar_mm(xf.scale) {
            let label = format_scale_mm(step_mm);
            let zero_g =
                painter.layout_no_wrap("0".to_owned(), FontId::monospace(9.5_f32), hud_muted);
            let lbl_g = painter.layout_no_wrap(
                label,
                FontId::new(10.0_f32, theme::font_mono_bold()),
                hud_text,
            );
            let coord_g = self.cursor_world.map(|cw| {
                painter.layout_no_wrap(
                    format!("X {:.2}  Y {:.2} mm", cw[0], cw[1]),
                    FontId::monospace(9.8_f32),
                    hud_muted,
                )
            });

            let pad_x = 8.0_f32;
            let pad_y = 4.5_f32;
            let bar_section_w = bar_px.max(zero_g.size().x + lbl_g.size().x + 12.0_f32);
            let coord_w = coord_g.as_ref().map(|g| g.size().x + 12.0_f32).unwrap_or(0.0);
            let show_coord =
                bar_section_w + coord_w + pad_x * 2.0 + HUD_INSET * 2.0 < rect.width() * 0.48;
            let box_w = bar_section_w + (if show_coord { coord_w } else { 0.0 }) + pad_x * 2.0;
            let box_h = lbl_g.size().y + 10.5_f32 + pad_y * 2.0;

            if box_w + HUD_INSET * 2.0 < rect.width() && box_h + HUD_INSET * 2.0 < rect.height() {
                let sb_rect = Rect::from_min_size(
                    Pos2::new(rect.left() + HUD_INSET, rect.bottom() - HUD_INSET - box_h),
                    Vec2::new(box_w, box_h),
                );
                painter.rect(
                    sb_rect,
                    CornerRadius::same(5),
                    hud_bg,
                    Stroke::new(0.85_f32, hud_border),
                    StrokeKind::Inside,
                );
                let x0 = sb_rect.left() + pad_x;
                let x1 = x0 + bar_px;
                let xm = (x0 + x1) * 0.5;
                let ly = sb_rect.top() + pad_y;
                painter.galley(Pos2::new(x0, ly), zero_g, hud_muted);
                painter.galley(
                    Pos2::new((x1 - lbl_g.size().x).max(x0 + 12.0), ly),
                    lbl_g,
                    hud_text,
                );
                let bt = sb_rect.bottom() - pad_y - 4.5;
                let bb = sb_rect.bottom() - pad_y - 1.5;
                painter.rect_filled(
                    Rect::from_min_max(Pos2::new(x0, bt), Pos2::new(xm, bb)),
                    CornerRadius::ZERO,
                    if on_dark_canvas {
                        Color32::from_rgb(142, 212, 190)
                    } else {
                        Color32::from_rgb(56, 124, 96)
                    },
                );
                painter.rect_filled(
                    Rect::from_min_max(Pos2::new(xm, bt), Pos2::new(x1, bb)),
                    CornerRadius::ZERO,
                    if on_dark_canvas {
                        Color32::from_rgb(54, 84, 94)
                    } else {
                        Color32::from_rgb(186, 180, 168)
                    },
                );
                painter.rect_stroke(
                    Rect::from_min_max(Pos2::new(x0, bt), Pos2::new(x1, bb)),
                    CornerRadius::ZERO,
                    Stroke::new(0.8_f32, hud_text),
                    StrokeKind::Outside,
                );
                let tick = Stroke::new(1.0_f32, hud_text);
                painter.line_segment([Pos2::new(x0, bt - 2.5), Pos2::new(x0, bb + 1.5)], tick);
                painter.line_segment(
                    [Pos2::new(xm, bt - 1.5), Pos2::new(xm, bb + 0.5)],
                    Stroke::new(0.85_f32, hud_muted),
                );
                painter.line_segment([Pos2::new(x1, bt - 2.5), Pos2::new(x1, bb + 1.5)], tick);

                if show_coord {
                    if let Some(cg) = coord_g {
                        let sep_x = x0 + bar_section_w + 5.0;
                        painter.line_segment(
                            [
                                Pos2::new(sep_x, sb_rect.top() + 5.0),
                                Pos2::new(sep_x, sb_rect.bottom() - 5.0),
                            ],
                            Stroke::new(0.8_f32, hud_border),
                        );
                        painter.galley(
                            Pos2::new(sep_x + 7.0, sb_rect.center().y - cg.size().y * 0.5),
                            cg,
                            hud_muted,
                        );
                    }
                }
                scale_bar_right = sb_rect.right();
                hud_rects.push(sb_rect);
            }
        }

        // 3. Bottom-center translucent floating control dock (26px tall)
        // Respects ViewerShell's bottom-right info micro-pill safe-zone width.
        let safe = super::super::shell::hud_safe_zones(ui.ctx());
        let br_reserve = if safe.bottom_right_width > 0.0_f32 {
            safe.bottom_right_width + 8.0_f32
        } else {
            0.0_f32
        };
        if rect.width() >= 220.0 && rect.height() >= 84.0 {
            let dock_h = 26.0_f32;
            let active_net = self.active_net_label();
            let has_find = !self.find_matches.is_empty();
            let is_tall = self.is_tall_schematic();
            let est_w = 224.0_f32
                + if is_tall { 52.0 } else { 0.0 }
                + if active_net.is_some() { 136.0 } else { 0.0 }
                + if has_find { 84.0 } else { 0.0 }
                + if self.flip_bottom { 56.0 } else { 0.0 };
            let right_limit =
                (rect.right() - HUD_INSET - br_reserve).max(rect.left() + HUD_INSET + 120.0);
            let max_avail_w = (right_limit - (rect.left() + HUD_INSET)).max(120.0);
            let dock_w = est_w.min(max_avail_w);
            let ideal_left = rect.center().x - dock_w * 0.5;
            // Nudge right gently if scale bar would overlap on narrow viewports,
            // while staying strictly left of ViewerShell's bottom-right info micro-pill.
            let left = ideal_left
                .max(scale_bar_right + 8.0)
                .min((right_limit - dock_w).max(rect.left() + HUD_INSET));
            let dock_rect = Rect::from_min_size(
                Pos2::new(left, rect.bottom() - HUD_INSET - dock_h),
                Vec2::new((right_limit - left).max(120.0), dock_h),
            );
            let pct = (self.zoom * 100.0).round().max(1.0) as u32;
            let dock_resp = ui.scope_builder(
                UiBuilder::new()
                    .id_salt((self.id_salt, "bc-dock"))
                    .max_rect(dock_rect)
                    .layout(egui::Layout::left_to_right(Align::Center)),
                |ui| {
                    egui::Frame::new()
                        .fill(hud_bg)
                        .stroke(Stroke::new(0.9_f32, hud_border))
                        .corner_radius(CornerRadius::same(13))
                        .inner_margin(Margin::symmetric(8, 2))
                        .show(ui, |ui| {
                            ui.set_height((dock_h - 4.0).max(18.0));
                            ui.spacing_mut().item_spacing.x = 4.0;

                            if dock_btn(ui, "−", hud_text, false).on_hover_text("Zoom out (-)").clicked() {
                                self.step_zoom(1.0 / 1.25);
                                ui.ctx().request_repaint();
                            }
                            let zoom_lbl = format!("{pct}%");
                            let zoom_tip = if is_tall {
                                "Click to cycle Fit Width / Fit All (0)"
                            } else {
                                "Click to fit view (0)"
                            };
                            if dock_btn(
                                ui,
                                &zoom_lbl,
                                if self.camera_mode != CameraMode::Free {
                                    hud_text
                                } else if on_dark_canvas {
                                    Color32::from_rgb(245, 196, 108)
                                } else {
                                    p.accent
                                },
                                false,
                            )
                            .on_hover_text(zoom_tip)
                            .clicked()
                            {
                                self.reset_view();
                                let bounds = self.effective_bounds();
                                self.sync_camera_for_mode(bounds, rect);
                                ui.ctx().request_repaint();
                            }
                            if dock_btn(ui, "+", hud_text, false).on_hover_text("Zoom in (+)").clicked() {
                                self.step_zoom(1.25);
                                ui.ctx().request_repaint();
                            }

                            if is_tall {
                                let fit_w_active = self.camera_mode == CameraMode::FitWidth;
                                let width_col = if fit_w_active {
                                    if on_dark_canvas {
                                        Color32::from_rgb(138, 214, 186)
                                    } else {
                                        p.accent
                                    }
                                } else {
                                    hud_muted
                                };
                                let width_tip = if fit_w_active {
                                    "Fit Width active — click for Fit All (0)"
                                } else {
                                    "Fit schematic width (0)"
                                };
                                if dock_btn(ui, "Width", width_col, fit_w_active)
                                    .on_hover_text(width_tip)
                                    .clicked()
                                {
                                    self.camera_mode = if fit_w_active {
                                        CameraMode::FitAll
                                    } else {
                                        CameraMode::FitWidth
                                    };
                                    self.pending_focus_bbox = None;
                                    let bounds = self.effective_bounds();
                                    self.sync_camera_for_mode(bounds, rect);
                                    ui.ctx().request_repaint();
                                }
                            }

                            dock_sep(ui, hud_muted);

                            if dock_btn(
                                ui,
                                "Grid",
                                if self.show_grid {
                                    if on_dark_canvas {
                                        Color32::from_rgb(138, 214, 186)
                                    } else {
                                        p.accent
                                    }
                                } else {
                                    hud_muted
                                },
                                self.show_grid,
                            )
                            .on_hover_text("Toggle coordinate grid (G)")
                            .clicked()
                            {
                                self.show_grid = !self.show_grid;
                            }

                            if dock_btn(
                                ui,
                                "Nets",
                                if self.show_nets {
                                    if on_dark_canvas {
                                        Color32::from_rgb(138, 214, 186)
                                    } else {
                                        p.accent
                                    }
                                } else {
                                    hud_muted
                                },
                                self.show_nets,
                            )
                            .on_hover_text("Toggle pad/label net overlays")
                            .clicked()
                            {
                                self.show_nets = !self.show_nets;
                            }

                            if self.flip_bottom {
                                dock_sep(ui, hud_muted);
                                if dock_btn(
                                    ui,
                                    "Flip B",
                                    Color32::from_rgb(108, 206, 232),
                                    true,
                                )
                                .on_hover_text("Viewing from bottom side (F to unflip)")
                                .clicked()
                                {
                                    self.flip_bottom = false;
                                }
                            }

                            if let Some(net_name) = active_net {
                                dock_sep(ui, hud_muted);
                                let short_net = truncate_chars(&net_name, 16);
                                ui.label(
                                    design::mono_bold(format!("Net: {short_net}"), 10.5_f32)
                                        .color(if on_dark_canvas {
                                            Color32::from_rgb(248, 214, 114)
                                        } else {
                                            p.accent
                                        }),
                                );
                                if dock_btn(ui, "×", hud_text, false)
                                    .on_hover_text("Clear net highlight (Esc)")
                                    .clicked()
                                {
                                    self.active_pcb_net = None;
                                    self.active_sch_net = None;
                                }
                            }

                            if has_find {
                                dock_sep(ui, hud_muted);
                                let find_ink = p.ink_on(palette::DIFF_MODIFIED, hud_bg);
                                if dock_btn(ui, "◂", find_ink, false)
                                    .on_hover_text("Previous match")
                                    .clicked()
                                {
                                    self.cycle_find(-1);
                                }
                                let cur_match = self.find_matches.get(self.find_cursor).cloned();
                                let cap_suffix = if self.find_matches_capped { "+" } else { "" };
                                let match_txt = format!(
                                    "{}/{}{}",
                                    self.find_cursor + 1,
                                    self.find_matches.len(),
                                    cap_suffix,
                                );
                                let hover_lbl = cur_match
                                    .as_ref()
                                    .map(|m| format!("Inspect {}", m.label))
                                    .unwrap_or_else(|| "Inspect match".to_owned());
                                if dock_btn(ui, &match_txt, find_ink, false)
                                    .on_hover_text(hover_lbl)
                                    .clicked()
                                {
                                    if let Some(m) = cur_match {
                                        self.selected = Some(m.hit);
                                        self.pending_focus_bbox = Some(m.bbox);
                                    }
                                }
                                if dock_btn(ui, "▸", find_ink, false)
                                    .on_hover_text("Next match")
                                    .clicked()
                                {
                                    self.cycle_find(1);
                                }
                            }
                        })
                        .response
                        .rect
                },
            );
            hud_rects.push(dock_resp.inner);
        }

        // 4. Top-right floating inspector card (ONLY when an entity is selected;
        // offsets cleanly underneath ViewerShell's top-right Find overlay when open).
        if let Some(sel) = self.selected {
            let top_y = rect.top() + HUD_INSET + safe.top_right_inset;
            let cw = 264.0_f32.min((rect.width() - HUD_INSET * 2.0).max(160.0));
            let avail_h = (rect.bottom() - top_y - HUD_INSET - 38.0).max(110.0);
            let ch = 290.0_f32.min(avail_h);
            let card_rect = Rect::from_min_size(
                Pos2::new(rect.right() - cw - HUD_INSET, top_y),
                Vec2::new(cw, ch),
            );
            let actual = self.show_inspector_card(
                ui,
                card_rect,
                sel,
                hud_bg,
                hud_border,
                hud_text,
                hud_muted,
                p,
                on_dark_canvas,
            );
            hud_rects.push(actual);
        }
    }

    fn show_layers_popover(&mut self, ui: &mut Ui, p: theme::Palette) {
        ui.vertical(|ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                for (label, preset) in [
                    ("All", LayerPreset::All),
                    ("Top", LayerPreset::Top),
                    ("Bottom", LayerPreset::Bottom),
                    ("Copper", LayerPreset::Copper),
                    ("Edge", LayerPreset::Edge),
                ] {
                    if ui
                        .add(egui::Button::new(design::medium(label, 11.0_f32)).small())
                        .clicked()
                    {
                        self.apply_layer_preset(preset);
                    }
                }
            });
            ui.add_space(4.0);
            let flip_resp = ui.checkbox(&mut self.flip_bottom, "Flip B (mirror bottom view)");
            if flip_resp.changed() {
                ui.ctx().request_repaint();
            }
            ui.separator();

            let mut changed = false;
            egui::ScrollArea::vertical()
                .id_salt((self.id_salt, "layers-scroll"))
                .max_height(220.0_f32)
                .show(ui, |ui| {
                    for entry in &mut self.layers {
                        ui.horizontal(|ui| {
                            let is_visible = entry.visible;
                            let (sw_rect, _) =
                                ui.allocate_exact_size(Vec2::splat(10.0_f32), Sense::hover());
                            ui.painter().rect_filled(
                                sw_rect,
                                CornerRadius::same(2),
                                if is_visible {
                                    entry.color
                                } else {
                                    scale_alpha(entry.color, 0.25)
                                },
                            );
                            let layer_rt = if is_visible {
                                design::mono_bold(&entry.name, 11.5_f32).color(p.text)
                            } else {
                                RichText::new(&entry.name)
                                    .monospace()
                                    .size(11.5_f32)
                                    .color(p.muted)
                            };
                            if ui.checkbox(&mut entry.visible, layer_rt).changed() {
                                changed = true;
                            }
                            ui.label(
                                RichText::new(entry.short_label)
                                    .size(10.5_f32)
                                    .color(p.muted),
                            );
                        });
                    }
                });
            if changed {
                self.sync_visible_set();
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn show_inspector_card(
        &mut self,
        ui: &mut Ui,
        card_rect: Rect,
        sel: HitId,
        hud_bg: Color32,
        hud_border: Color32,
        hud_text: Color32,
        hud_muted: Color32,
        p: theme::Palette,
        on_dark_canvas: bool,
    ) -> Rect {
        let mut close_requested = false;
        let mut set_pcb_net: Option<i32> = None;
        let mut set_sch_net: Option<u32> = None;
        let accent = if on_dark_canvas {
            Color32::from_rgb(245, 196, 108)
        } else {
            p.accent
        };

        let resp = ui.scope_builder(
            UiBuilder::new()
                .id_salt((self.id_salt, "inspector-card"))
                .max_rect(card_rect)
                .layout(egui::Layout::top_down(Align::Min)),
            |ui| {
                egui::Frame::new()
                    .fill(hud_bg)
                    .stroke(Stroke::new(1.0_f32, hud_border))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        let inner_w = (card_rect.width() - 22.0).max(120.0);
                        ui.set_width(inner_w);

                        // Header row using egui::Sides with explicit .height(...)
                        let title = inspector_title(&self.doc, sel);
                        egui::Sides::new().height(20.0_f32).show(
                            ui,
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        design::semibold(title, 13.0_f32).color(hud_text),
                                    )
                                    .truncate(),
                                );
                            },
                            |ui| {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("×").size(12.5_f32).color(hud_muted),
                                        )
                                        .fill(Color32::TRANSPARENT)
                                        .stroke(Stroke::NONE)
                                        .min_size(Vec2::splat(18.0)),
                                    )
                                    .on_hover_text("Dismiss inspector (Esc)")
                                    .clicked()
                                {
                                    close_requested = true;
                                }
                            },
                        );

                        ui.add_space(4.0);

                        egui::ScrollArea::vertical()
                            .id_salt((self.id_salt, "inspector-scroll"))
                            .max_height((card_rect.height() - 48.0).max(60.0))
                            .show(ui, |ui| match (&self.doc, sel) {
                                (
                                    KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb),
                                    HitId::PcbFootprint(fi),
                                ) => {
                                    if let Some(fp) = pcb.footprints.get(fi) {
                                        inspector_kv(ui, "Value", &fp.value, hud_muted, hud_text);
                                        inspector_kv(ui, "Footprint", &fp.lib_id, hud_muted, hud_text);
                                        inspector_kv(ui, "Layer", &fp.layer, hud_muted, accent);
                                        inspector_kv(
                                            ui,
                                            "Position",
                                            &format!(
                                                "({:.2}, {:.2} mm, {:.1}°)",
                                                fp.at[0], fp.at[1], fp.angle_deg
                                            ),
                                            hud_muted,
                                            hud_text,
                                        );
                                        if fp.dnp {
                                            inspector_kv(
                                                ui,
                                                "Status",
                                                "DNP (Do Not Populate)",
                                                hud_muted,
                                                p.ink_on(palette::DIFF_REMOVED, hud_bg),
                                            );
                                        }
                                        if !fp.pads.is_empty() {
                                            ui.add_space(5.0);
                                            ui.label(
                                                design::semibold(
                                                    format!("Pads ({})", fp.pads.len()),
                                                    11.0_f32,
                                                )
                                                .color(hud_muted),
                                            );
                                            for pad in fp.pads.iter().take(48) {
                                                let net_txt = if pad.net_name.is_empty() {
                                                    "—"
                                                } else {
                                                    &pad.net_name
                                                };
                                                let active = self.active_pcb_net
                                                    == Some(pad.net_id)
                                                    && pad.net_id > 0;
                                                let row_lbl =
                                                    format!("#{:<3}  {}", pad.number, net_txt);
                                                let row_rt = if active {
                                                    design::mono_bold(row_lbl, 10.5_f32)
                                                        .color(accent)
                                                } else {
                                                    RichText::new(row_lbl)
                                                        .monospace()
                                                        .size(10.5_f32)
                                                        .color(hud_text)
                                                };
                                                let resp = ui.add(
                                                    egui::Button::new(row_rt)
                                                    .fill(if active {
                                                        scale_alpha(accent, 0.16)
                                                    } else {
                                                        Color32::TRANSPARENT
                                                    })
                                                    .stroke(Stroke::NONE)
                                                    .min_size(Vec2::new(inner_w - 8.0, 17.0)),
                                                );
                                                if resp.clicked() && pad.net_id > 0 {
                                                    set_pcb_net = Some(pad.net_id);
                                                }
                                            }
                                            if fp.pads.len() > 48 {
                                                let extra = fp.pads.len() - 48;
                                                ui.label(
                                                    RichText::new(format!("+{extra} more pads"))
                                                        .size(10.5_f32)
                                                        .color(hud_muted),
                                                );
                                            }
                                        }
                                    }
                                }
                                (
                                    KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb),
                                    HitId::PcbPad(fi, pi),
                                ) => {
                                    if let Some(fp) = pcb.footprints.get(fi) {
                                        if let Some(pad) = fp.pads.get(pi) {
                                            inspector_kv(
                                                ui,
                                                "RefDes",
                                                &fp.reference,
                                                hud_muted,
                                                hud_text,
                                            );
                                            inspector_kv(
                                                ui,
                                                "Value",
                                                &fp.value,
                                                hud_muted,
                                                hud_text,
                                            );
                                            inspector_kv(
                                                ui,
                                                "Footprint",
                                                &fp.lib_id,
                                                hud_muted,
                                                hud_text,
                                            );
                                            inspector_kv(
                                                ui,
                                                "Net",
                                                if pad.net_name.is_empty() {
                                                    "<unconnected>"
                                                } else {
                                                    &pad.net_name
                                                },
                                                hud_muted,
                                                accent,
                                            );
                                            inspector_kv(
                                                ui,
                                                "Type",
                                                &format!("{:?} · {:?}", pad.kind, pad.shape),
                                                hud_muted,
                                                hud_text,
                                            );
                                            inspector_kv(
                                                ui,
                                                "Size",
                                                &format!(
                                                    "{:.2} × {:.2} mm",
                                                    pad.size[0], pad.size[1]
                                                ),
                                                hud_muted,
                                                hud_text,
                                            );
                                            if let Some([dx, dy]) = pad.drill {
                                                inspector_kv(
                                                    ui,
                                                    "Drill",
                                                    &format!("{dx:.2} × {dy:.2} mm"),
                                                    hud_muted,
                                                    hud_text,
                                                );
                                            }
                                            inspector_kv(
                                                ui,
                                                "Position",
                                                &format!(
                                                    "({:.2}, {:.2} mm, {:.1}°)",
                                                    pad.at_board[0],
                                                    pad.at_board[1],
                                                    pad.abs_angle_deg
                                                ),
                                                hud_muted,
                                                hud_text,
                                            );
                                            if !pad.layers.is_empty() {
                                                inspector_kv(
                                                    ui,
                                                    "Layers",
                                                    &pad.layers.join(", "),
                                                    hud_muted,
                                                    hud_text,
                                                );
                                            }
                                        }
                                    }
                                }
                                (
                                    KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb),
                                    HitId::PcbTrack(ti),
                                ) => {
                                    if let Some(tr) = pcb.tracks.get(ti) {
                                        let net = pcb
                                            .nets
                                            .get(&tr.net_id)
                                            .map(String::as_str)
                                            .unwrap_or("<unconnected>");
                                        inspector_kv(ui, "Net", net, hud_muted, accent);
                                        inspector_kv(ui, "Layer", &tr.layer, hud_muted, hud_text);
                                        inspector_kv(
                                            ui,
                                            "Width",
                                            &format!("{:.3} mm", tr.width),
                                            hud_muted,
                                            hud_text,
                                        );
                                        let len_mm: f64 = tr
                                            .pts
                                            .windows(2)
                                            .map(|w| (w[1][0] - w[0][0]).hypot(w[1][1] - w[0][1]))
                                            .sum();
                                        inspector_kv(
                                            ui,
                                            "Length",
                                            &format!("{len_mm:.2} mm"),
                                            hud_muted,
                                            hud_text,
                                        );
                                    }
                                }
                                (
                                    KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb),
                                    HitId::PcbVia(vi),
                                ) => {
                                    if let Some(v) = pcb.vias.get(vi) {
                                        let net = pcb
                                            .nets
                                            .get(&v.net_id)
                                            .map(String::as_str)
                                            .unwrap_or("<unconnected>");
                                        inspector_kv(ui, "Net", net, hud_muted, accent);
                                        inspector_kv(
                                            ui,
                                            "Layers",
                                            &format!("{} ↔ {}", v.layers.0, v.layers.1),
                                            hud_muted,
                                            hud_text,
                                        );
                                        inspector_kv(
                                            ui,
                                            "Diameter",
                                            &format!("{:.3} mm (drill {:.3} mm)", v.size, v.drill),
                                            hud_muted,
                                            hud_text,
                                        );
                                        inspector_kv(
                                            ui,
                                            "Position",
                                            &format!("({:.2}, {:.2} mm)", v.at[0], v.at[1]),
                                            hud_muted,
                                            hud_text,
                                        );
                                    }
                                }
                                (
                                    KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb),
                                    HitId::PcbZone(zi),
                                ) => {
                                    if let Some(z) = pcb.zones.get(zi) {
                                        inspector_kv(
                                            ui,
                                            "Net",
                                            if z.net_name.is_empty() {
                                                "—"
                                            } else {
                                                &z.net_name
                                            },
                                            hud_muted,
                                            accent,
                                        );
                                        inspector_kv(ui, "Layer", &z.layer, hud_muted, hud_text);
                                        inspector_kv(
                                            ui,
                                            "Kind",
                                            if z.keepout { "Keepout" } else { "Copper Pour" },
                                            hud_muted,
                                            hud_text,
                                        );
                                        inspector_kv(
                                            ui,
                                            "Polygons",
                                            &z.filled_polys.len().to_string(),
                                            hud_muted,
                                            hud_text,
                                        );
                                    }
                                }
                                (
                                    KicadDoc::Schematic(sch) | KicadDoc::SymbolLib(sch),
                                    HitId::SchSymbol(si),
                                ) => {
                                    if let Some(sym) = sch.symbols.get(si) {
                                        inspector_kv(ui, "Value", &sym.value, hud_muted, hud_text);
                                        inspector_kv(ui, "Library", &sym.lib_id, hud_muted, hud_text);
                                        if !sym.footprint.is_empty() {
                                            inspector_kv(
                                                ui,
                                                "Footprint",
                                                &sym.footprint,
                                                hud_muted,
                                                hud_text,
                                            );
                                        }
                                        inspector_kv(
                                            ui,
                                            "Position",
                                            &format!(
                                                "({:.2}, {:.2} mm, {:.0}°)",
                                                sym.at[0], sym.at[1], sym.angle_deg
                                            ),
                                            hud_muted,
                                            hud_text,
                                        );
                                        if sym.dnp {
                                            inspector_kv(
                                                ui,
                                                "Status",
                                                "DNP",
                                                hud_muted,
                                                p.ink_on(palette::DIFF_REMOVED, hud_bg),
                                            );
                                        }
                                        if !sym.pins.is_empty() {
                                            ui.add_space(5.0);
                                            ui.label(
                                                design::semibold(
                                                    format!("Pins ({})", sym.pins.len()),
                                                    11.0_f32,
                                                )
                                                .color(hud_muted),
                                            );
                                            for pin in sym.pins.iter().take(48) {
                                                let net_txt = pin
                                                    .net_id
                                                    .and_then(|id| sch.net_names.get(id as usize))
                                                    .map(String::as_str)
                                                    .unwrap_or("—");
                                                let active = self.active_sch_net.is_some()
                                                    && self.active_sch_net == pin.net_id;
                                                let pname = if pin.name.is_empty() || pin.name == "~"
                                                {
                                                    &pin.elec_type
                                                } else {
                                                    &pin.name
                                                };
                                                let row_lbl = format!(
                                                    "#{:<3} {}  [{}]",
                                                    pin.number, pname, net_txt
                                                );
                                                let row_rt = if active {
                                                    design::mono_bold(row_lbl, 10.5_f32)
                                                        .color(accent)
                                                } else {
                                                    RichText::new(row_lbl)
                                                        .monospace()
                                                        .size(10.5_f32)
                                                        .color(hud_text)
                                                };
                                                let resp = ui.add(
                                                    egui::Button::new(row_rt)
                                                    .fill(if active {
                                                        scale_alpha(accent, 0.16)
                                                    } else {
                                                        Color32::TRANSPARENT
                                                    })
                                                    .stroke(Stroke::NONE)
                                                    .min_size(Vec2::new(inner_w - 8.0, 17.0)),
                                                );
                                                if resp.clicked() {
                                                    if let Some(nid) = pin.net_id {
                                                        set_sch_net = Some(nid);
                                                    }
                                                }
                                            }
                                            if sym.pins.len() > 48 {
                                                let extra = sym.pins.len() - 48;
                                                ui.label(
                                                    RichText::new(format!("+{extra} more pins"))
                                                        .size(10.5_f32)
                                                        .color(hud_muted),
                                                );
                                            }
                                        }
                                    }
                                }
                                (
                                    KicadDoc::Schematic(sch) | KicadDoc::SymbolLib(sch),
                                    HitId::SchWire(wi),
                                ) => {
                                    if let Some(w) = sch.wires.get(wi) {
                                        let net = w
                                            .net_id
                                            .and_then(|id| sch.net_names.get(id as usize))
                                            .map(String::as_str)
                                            .unwrap_or("<unnamed>");
                                        inspector_kv(ui, "Net", net, hud_muted, accent);
                                        inspector_kv(
                                            ui,
                                            "Kind",
                                            if w.is_bus { "Bus" } else { "Wire" },
                                            hud_muted,
                                            hud_text,
                                        );
                                        inspector_kv(
                                            ui,
                                            "Vertices",
                                            &w.pts.len().to_string(),
                                            hud_muted,
                                            hud_text,
                                        );
                                    }
                                }
                                (
                                    KicadDoc::Schematic(sch) | KicadDoc::SymbolLib(sch),
                                    HitId::SchLabel(li),
                                ) => {
                                    if let Some(l) = sch.labels.get(li) {
                                        let net = l
                                            .net_id
                                            .and_then(|id| sch.net_names.get(id as usize))
                                            .map(String::as_str)
                                            .unwrap_or(&l.text);
                                        inspector_kv(ui, "Net", net, hud_muted, accent);
                                        inspector_kv(
                                            ui,
                                            "Scope",
                                            &format!("{:?}", l.kind),
                                            hud_muted,
                                            hud_text,
                                        );
                                        if !l.shape.is_empty() {
                                            inspector_kv(
                                                ui,
                                                "Direction",
                                                &l.shape,
                                                hud_muted,
                                                hud_text,
                                            );
                                        }
                                        inspector_kv(
                                            ui,
                                            "Position",
                                            &format!(
                                                "({:.2}, {:.2} mm, {:.0}°)",
                                                l.at[0], l.at[1], l.angle_deg
                                            ),
                                            hud_muted,
                                            hud_text,
                                        );
                                    }
                                }
                                (
                                    KicadDoc::Schematic(sch) | KicadDoc::SymbolLib(sch),
                                    HitId::SchSheet(si),
                                ) => {
                                    if let Some(sh) = sch.sheets.get(si) {
                                        inspector_kv(ui, "File", &sh.file, hud_muted, accent);
                                        inspector_kv(
                                            ui,
                                            "Size",
                                            &format!("{:.1} × {:.1} mm", sh.size[0], sh.size[1]),
                                            hud_muted,
                                            hud_text,
                                        );
                                        inspector_kv(
                                            ui,
                                            "Pins",
                                            &sh.pins.len().to_string(),
                                            hud_muted,
                                            hud_text,
                                        );
                                    }
                                }
                                _ => {}
                            });
                    })
                    .response
                    .rect
            },
        );

        if close_requested {
            self.selected = None;
        }
        if let Some(nid) = set_pcb_net {
            self.active_pcb_net = Some(nid);
        }
        if let Some(nid) = set_sch_net {
            self.active_sch_net = Some(nid);
        }

        resp.inner
    }
}

impl RenderedView for KicadCanvasView {
    fn renderer_id(&self) -> &str {
        "builtin.kicad_canvas"
    }

    fn label(&self) -> &str {
        match self.doc {
            KicadDoc::Schematic(_) => "Schematic",
            KicadDoc::Pcb(_) => "PCB Layout",
            KicadDoc::Footprint(_) => "Footprint",
            KicadDoc::SymbolLib(_) => "Symbol Lib",
        }
    }

    fn capabilities(&self) -> ViewCapabilities {
        ViewCapabilities {
            searchable: true,
            copyable: true,
            zoomable: false,
            wrappable: false,
        }
    }

    fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
        match cmd {
            ViewCommand::ResetZoom => self.reset_view(),
            ViewCommand::Find(query) => self.apply_find(query),
            ViewCommand::Copy => ctx.copy_text(self.copy_summary()),
            ViewCommand::ToggleWrap => {}
        }
    }

    fn find_next(&mut self) {
        self.cycle_find(1);
    }

    fn find_prev(&mut self) {
        self.cycle_find(-1);
    }

    fn find_status(&self) -> Option<(usize, usize)> {
        if self.find_query.is_empty() {
            None
        } else if self.find_matches.is_empty() {
            Some((0, 0))
        } else {
            Some((self.find_cursor + 1, self.find_matches.len()))
        }
    }

    fn find_matches_capped(&self) -> bool {
        self.find_matches_capped
    }

    fn truncation_notice(&self) -> Option<String> {
        self.doc.parse_warning_summary()
    }

    fn metadata_chips(&self) -> Vec<MetadataChip> {
        let mut chips = Vec::new();
        match &self.doc {
            KicadDoc::Pcb(pcb) => {
                let bb = if pcb.edge_cuts_bbox.valid {
                    pcb.edge_cuts_bbox
                } else {
                    pcb.bounds
                };
                if bb.valid {
                    chips.push(MetadataChip::plain(format!(
                        "{:.1} × {:.1} mm",
                        bb.width(),
                        bb.height()
                    )));
                }
                chips.push(MetadataChip::tinted(
                    format!("{}L Cu", count_copper_layers(pcb)),
                    Color32::from_rgb(245, 148, 96),
                ));
                chips.push(MetadataChip::plain(format!(
                    "{} footprints",
                    pcb.footprints.len()
                )));
                chips.push(MetadataChip::plain(format!("{} tracks", pcb.tracks.len())));
                if !pcb.vias.is_empty() {
                    chips.push(MetadataChip::plain(format!("{} vias", pcb.vias.len())));
                }
                if !pcb.nets.is_empty() {
                    chips.push(MetadataChip::plain(format!("{} nets", pcb.nets.len())));
                }
            }
            KicadDoc::Footprint(pcb) => {
                let pads: usize = pcb.footprints.iter().map(|f| f.pads.len()).sum();
                chips.push(MetadataChip::tinted(
                    format!("{pads} pads"),
                    Color32::from_rgb(245, 148, 96),
                ));
                if pcb.bounds.valid {
                    chips.push(MetadataChip::plain(format!(
                        "{:.2} × {:.2} mm",
                        pcb.bounds.width(),
                        pcb.bounds.height()
                    )));
                }
            }
            KicadDoc::Schematic(sch) => {
                chips.push(MetadataChip::tinted(
                    format!("{} parts", sch.symbols.len()),
                    Color32::from_rgb(92, 204, 134),
                ));
                chips.push(MetadataChip::plain(format!("{} wires", sch.wires.len())));
                if !sch.net_names.is_empty() {
                    chips.push(MetadataChip::plain(format!("{} nets", sch.net_names.len())));
                }
                if !sch.sheets.is_empty() {
                    chips.push(MetadataChip::plain(format!("{} sheets", sch.sheets.len())));
                }
            }
            KicadDoc::SymbolLib(sch) => {
                let pins: usize = sch.symbols.iter().map(|s| s.pins.len()).sum();
                chips.push(MetadataChip::tinted(
                    format!("{} symbols", sch.symbols.len()),
                    Color32::from_rgb(232, 122, 108),
                ));
                chips.push(MetadataChip::plain(format!("{pins} pins")));
            }
        }
        if self.doc.parse_warning_summary().is_some() {
            let chip_label = match &self.doc {
                KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb)
                    if pcb.omitted_zone_polys > 0
                        && !pcb.had_unclosed_lists
                        && !pcb.depth_capped =>
                {
                    format!("{} zone polys omitted", pcb.omitted_zone_polys)
                }
                _ => "Partial parse".to_owned(),
            };
            chips.push(MetadataChip::tinted(
                chip_label,
                crate::desktop::renderers::chrome_kit::AMBER_TONE,
            ));
        }
        chips
    }

    fn ui(&mut self, ui: &mut Ui, _actions: &mut Vec<ShellAction>) {
        let dark = ui.visuals().dark_mode;
        let p = theme::palette(ui);

        // Edge-to-edge canvas rect (ZERO permanent top toolbar!)
        let avail = ui.available_rect_before_wrap();
        let rect = Rect::from_min_size(
            avail.min,
            Vec2::new(avail.width().max(48.0), avail.height().max(48.0)),
        );

        let bounds = self.effective_bounds();
        // Sync camera before input so FitWidth/FitAll transitions smoothly into drag/zoom
        self.sync_camera_for_mode(bounds, rect);

        // Apply deferred find/zoom focus once we know canvas dimensions
        if let Some(target) = self.pending_focus_bbox.take() {
            self.focus_bbox_now(target, rect);
        }

        // Keyboard shortcuts when canvas is active and no input/popup holds focus
        if !ui.ctx().wants_keyboard_input() && !egui::Popup::is_any_open(ui.ctx()) {
            let zoom_in = ui.input_mut(|i| {
                i.consume_key(egui::Modifiers::NONE, egui::Key::Plus)
                    || i.consume_key(egui::Modifiers::SHIFT, egui::Key::Plus)
                    || i.consume_key(egui::Modifiers::NONE, egui::Key::Equals)
            });
            let zoom_out =
                ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Minus));
            let fit_key = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Num0));
            let grid_key = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::G));
            let flip_key = self.is_pcb()
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::F));
            let esc_key = (self.selected.is_some()
                || self.active_pcb_net.is_some()
                || self.active_sch_net.is_some())
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));

            if fit_key {
                self.reset_view();
            } else if zoom_in {
                self.step_zoom(1.25);
            } else if zoom_out {
                self.step_zoom(1.0 / 1.25);
            }
            if grid_key {
                self.show_grid = !self.show_grid;
            }
            if flip_key {
                self.flip_bottom = !self.flip_bottom;
            }
            if esc_key {
                self.clear_selection();
            }
        }

        let mut response = ui.allocate_rect(rect, Sense::click_and_drag());
        let safe_zones = super::super::shell::hud_safe_zones(ui.ctx());
        let inspector_card_rect = self.selected.map(|_| {
            let top_y = rect.top() + HUD_INSET + safe_zones.top_right_inset;
            let cw = 264.0_f32.min((rect.width() - HUD_INSET * 2.0).max(160.0));
            let avail_h = (rect.bottom() - top_y - HUD_INSET - 38.0).max(110.0);
            let ch = 290.0_f32.min(avail_h);
            Rect::from_min_size(
                Pos2::new(rect.right() - cw - HUD_INSET, top_y),
                Vec2::new(cw, ch),
            )
        });
        let pointer_pos = ui.input(|i| i.pointer.hover_pos());
        let press_origin = ui.input(|i| i.pointer.press_origin());
        let interact_pos = response.interact_pointer_pos();
        let popup_open = egui::Popup::is_any_open(ui.ctx());
        let in_hud = |pos: Pos2| {
            self.prev_hud_rects.iter().any(|r| r.contains(pos))
                || inspector_card_rect.is_some_and(|cr| cr.contains(pos))
        };
        let pointer_in_hud = popup_open || pointer_pos.is_some_and(in_hud);
        let press_in_hud =
            popup_open || press_origin.is_some_and(in_hud) || interact_pos.is_some_and(in_hud);

        // Drag pan (excluded over HUD)
        if response.dragged() && !press_in_hud {
            self.camera_mode = CameraMode::Free;
            self.pan += ui.input(|i| i.pointer.delta());
            response = response.on_hover_cursor(CursorIcon::Grabbing);
        }

        // Pointer-anchored scroll & pinch zoom (excluded over HUD)
        if response.hovered() && !pointer_in_hud {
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
                    let anchor = cursor - rect.center();
                    let ratio = next / prev.max(1e-4_f32);
                    self.pan = anchor * (1.0_f32 - ratio) + self.pan * ratio;
                }
                self.camera_mode = CameraMode::Free;
                self.zoom = next;
            }
        }

        if response.double_clicked() && !press_in_hud {
            self.reset_view();
        }

        // Apply any FitAll/FitWidth mode change immediately on this frame
        self.sync_camera_for_mode(bounds, rect);

        // Compute current camera transform and gently clamp pan in free mode
        let (mut xf, _) = ViewportXform::compute(
            bounds,
            rect,
            self.zoom,
            self.pan,
            self.flip_bottom,
            24.0,
        );
        if self.camera_mode == CameraMode::Free {
            let max_pan_x = ((bounds.width() * xf.scale) as f32 * 0.72 + rect.width() * 0.42)
                .max(120.0);
            let max_pan_y = ((bounds.height() * xf.scale) as f32 * 0.72 + rect.height() * 0.42)
                .max(120.0);
            let clamped = Vec2::new(
                self.pan.x.clamp(-max_pan_x, max_pan_x),
                self.pan.y.clamp(-max_pan_y, max_pan_y),
            );
            if clamped != self.pan {
                self.pan = clamped;
                let (recomputed, _) = ViewportXform::compute(
                    bounds,
                    rect,
                    self.zoom,
                    self.pan,
                    self.flip_bottom,
                    24.0,
                );
                xf = recomputed;
            }
        }

        // Hover picking & cursor coordinate readout (skipped while dragging; cached when stationary)
        let pick_r = (7.5 / xf.scale).max(0.25);
        if !pointer_in_hud {
            if let Some(hp) = response.hover_pos() {
                let wp = xf.to_world(hp);
                self.cursor_world = Some(wp);
                if response.dragged() {
                    self.hovered = None;
                    self.last_hover_pick = None;
                } else {
                    let pick_key = HoverPickKey {
                        hx_bits: hp.x.to_bits(),
                        hy_bits: hp.y.to_bits(),
                        scale_bits: xf.scale.to_bits(),
                        scx_bits: xf.screen_center.x.to_bits(),
                        scy_bits: xf.screen_center.y.to_bits(),
                        flip_x: xf.flip_x,
                        layers_rev: self.layers_rev,
                    };
                    if self.last_hover_pick != Some(pick_key) {
                        self.hovered = self.pick_at_world(wp, pick_r);
                        self.last_hover_pick = Some(pick_key);
                    }
                    if self.hovered.is_some() {
                        response = response.on_hover_cursor(CursorIcon::PointingHand);
                    }
                }
            } else {
                self.cursor_world = None;
                self.hovered = None;
                self.last_hover_pick = None;
            }
        } else {
            self.hovered = None;
            self.last_hover_pick = None;
        }

        // Click picking & net highlight
        if response.clicked() && !press_in_hud {
            if let Some(click_pos) = response.interact_pointer_pos() {
                let wp = xf.to_world(click_pos);
                let hit = self.pick_at_world(wp, pick_r);
                self.apply_click_hit(hit, wp, pick_r);
            }
        }

        // Paint vector scene clipped strictly to canvas rect
        let painter = ui.painter().with_clip_rect(rect);
        let mut galleys = std::mem::take(&mut self.galley_cache);
        galleys.begin_frame(ui.ctx().pixels_per_point().to_bits(), xf.scale.to_bits());
        match (&self.doc, &self.render_cache) {
            (KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb), DocRenderCache::Pcb(cache)) => {
                self.paint_pcb(&painter, rect, &xf, pcb, cache, &mut galleys);
            }
            (KicadDoc::Schematic(sch) | KicadDoc::SymbolLib(sch), DocRenderCache::Sch(cache)) => {
                self.paint_schematic(&painter, rect, &xf, sch, cache, &mut galleys, dark);
            }
            _ => {}
        }
        self.galley_cache = galleys;

        // Paint translucent floating HUD overlays inside canvas rect
        let mut next_hud_rects = Vec::with_capacity(6);
        self.paint_hud_overlays(ui, rect, &xf, p, dark, &mut next_hud_rects);
        self.prev_hud_rects = next_hud_rects;
    }
}

// ---------------------------------------------------------------------------
// Internal Helpers
// ---------------------------------------------------------------------------

fn doc_effective_bounds(doc: &KicadDoc) -> BBox {
    match doc {
        KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb) => {
            if pcb.bounds.valid {
                pcb.bounds
            } else if pcb.edge_cuts_bbox.valid {
                pcb.edge_cuts_bbox
            } else {
                BBox {
                    min: [-10.0, -10.0],
                    max: [10.0, 10.0],
                    valid: true,
                }
            }
        }
        KicadDoc::Schematic(sch) | KicadDoc::SymbolLib(sch) => {
            if sch.bounds.valid {
                sch.bounds
            } else if let Some([pw, ph]) = sch.paper_size {
                BBox {
                    min: [0.0, 0.0],
                    max: [pw, ph],
                    valid: true,
                }
            } else {
                BBox {
                    min: [0.0, 0.0],
                    max: [297.0, 210.0],
                    valid: true,
                }
            }
        }
    }
}

fn doc_is_tall_schematic(doc: &KicadDoc) -> bool {
    if !matches!(doc, KicadDoc::Schematic(_)) {
        return false;
    }
    let bounds = doc_effective_bounds(doc);
    bounds.valid && (bounds.height() / bounds.width().max(1.0)) > 2.2
}

/// Frame an ultra-tall schematic so its width fills ~62% of the viewport width,
/// anchored cleanly near the top below the top-left HUD.
fn compute_fit_width_camera(bounds: BBox, canvas_rect: Rect) -> (f32, Vec2) {
    let (_, fit_scale) =
        ViewportXform::compute(bounds, canvas_rect, 1.0, Vec2::ZERO, false, 24.0);
    let bw = bounds.width().max(1.0);
    let bh = bounds.height().max(1.0);
    let target_w_px = ((canvas_rect.width() as f64) * 0.62)
        .min((canvas_rect.width() as f64 - 24.0).max(8.0));
    let desired_scale = target_w_px / bw;
    let zoom = (desired_scale / fit_scale.max(1e-4)).clamp(1.0_f64, MAX_ZOOM as f64) as f32;
    let actual_scale = fit_scale * (zoom as f64);

    let top_margin_px = (HUD_INSET + 42.0_f32).min(canvas_rect.height() * 0.25);
    let rendered_h = (bh * actual_scale) as f32;
    let pan_y = if rendered_h > canvas_rect.height() - top_margin_px - 24.0 {
        rendered_h * 0.5 - canvas_rect.height() * 0.5 + top_margin_px
    } else {
        0.0
    };
    (zoom, Vec2::new(0.0, pan_y))
}

fn build_spatial_grid(doc: &KicadDoc) -> SpatialGrid {
    match doc {
        KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb) => {
            let mut items = Vec::with_capacity(
                pcb.footprints.len() * 4 + pcb.tracks.len() + pcb.vias.len() + pcb.zones.len(),
            );
            for (fi, fp) in pcb.footprints.iter().enumerate() {
                if fp.bbox.valid {
                    items.push((HitId::PcbFootprint(fi), fp.bbox));
                }
                for (pi, pad) in fp.pads.iter().enumerate() {
                    let r = pad.size[0].max(pad.size[1]) * 0.5;
                    items.push((
                        HitId::PcbPad(fi, pi),
                        BBox {
                            min: [pad.at_board[0] - r, pad.at_board[1] - r],
                            max: [pad.at_board[0] + r, pad.at_board[1] + r],
                            valid: true,
                        },
                    ));
                }
            }
            for (ti, tr) in pcb.tracks.iter().enumerate() {
                if tr.bbox.valid {
                    items.push((HitId::PcbTrack(ti), tr.bbox.expand(tr.width * 0.5)));
                }
            }
            for (vi, v) in pcb.vias.iter().enumerate() {
                let r = v.size * 0.5;
                items.push((
                    HitId::PcbVia(vi),
                    BBox {
                        min: [v.at[0] - r, v.at[1] - r],
                        max: [v.at[0] + r, v.at[1] + r],
                        valid: true,
                    },
                ));
            }
            for (zi, z) in pcb.zones.iter().enumerate() {
                if z.bbox.valid {
                    items.push((HitId::PcbZone(zi), z.bbox));
                }
            }
            SpatialGrid::build(pcb.bounds, items.into_iter())
        }
        KicadDoc::Schematic(sch) | KicadDoc::SymbolLib(sch) => {
            let mut items = Vec::with_capacity(
                sch.symbols.len() + sch.wires.len() + sch.labels.len() + sch.sheets.len(),
            );
            for (si, sym) in sch.symbols.iter().enumerate() {
                if sym.bbox.valid {
                    items.push((HitId::SchSymbol(si), sym.bbox.expand(1.0)));
                }
            }
            for (wi, w) in sch.wires.iter().enumerate() {
                if w.bbox.valid {
                    items.push((HitId::SchWire(wi), w.bbox.expand(0.6)));
                }
            }
            for (li, l) in sch.labels.iter().enumerate() {
                items.push((
                    HitId::SchLabel(li),
                    BBox {
                        min: [l.at[0] - 4.0, l.at[1] - 2.5],
                        max: [l.at[0] + 12.0, l.at[1] + 2.5],
                        valid: true,
                    },
                ));
            }
            for (si, sh) in sch.sheets.iter().enumerate() {
                items.push((
                    HitId::SchSheet(si),
                    BBox {
                        min: sh.at,
                        max: [sh.at[0] + sh.size[0], sh.at[1] + sh.size[1]],
                        valid: true,
                    },
                ));
            }
            SpatialGrid::build(sch.bounds, items.into_iter())
        }
    }
}

fn triangulate_edge_loops(pcb: &PcbDoc) -> Vec<TriangulatedPoly> {
    extract_edge_cuts_loops(pcb)
        .into_iter()
        .filter_map(|pts| {
            let tris = geom::triangulate_polygon(&pts);
            (!tris.is_empty()).then_some((pts, tris))
        })
        .collect()
}

fn collect_pcb_layers(pcb: &PcbDoc, is_footprint: bool) -> (Vec<LayerEntry>, HashSet<String>) {
    let mut names: BTreeMap<String, ()> = BTreeMap::new();
    for l in &pcb.layers {
        names.insert(canonical_layer(&l.name).to_owned(), ());
    }
    for tr in &pcb.tracks {
        names.insert(canonical_layer(&tr.layer).to_owned(), ());
    }
    for z in &pcb.zones {
        names.insert(canonical_layer(&z.layer).to_owned(), ());
    }
    for g in &pcb.graphics {
        names.insert(canonical_layer(graphic_layer(g)).to_owned(), ());
    }
    for fp in &pcb.footprints {
        names.insert(canonical_layer(&fp.layer).to_owned(), ());
        for g in &fp.graphics {
            names.insert(canonical_layer(graphic_layer(g)).to_owned(), ());
        }
        for pad in &fp.pads {
            for l in &pad.layers {
                if !l.starts_with('*') {
                    names.insert(canonical_layer(l).to_owned(), ());
                }
            }
        }
    }
    if names.is_empty() {
        for fallback in ["F.Cu", "B.Cu", "F.SilkS", "Edge.Cuts"] {
            names.insert(fallback.to_owned(), ());
        }
    }

    let mut entries: Vec<LayerEntry> = names
        .into_keys()
        .map(|name| {
            let st = palette::pcb_layer_style(&name);
            let default_vis = st.default_visible
                || (is_footprint && matches!(name.as_str(), "F.Fab" | "F.CrtYd"));
            LayerEntry {
                name,
                short_label: st.short_label,
                color: st.color,
                z_order: st.z_order,
                visible: default_vis,
            }
        })
        .collect();

    entries.sort_by(|a, b| b.z_order.cmp(&a.z_order).then_with(|| a.name.cmp(&b.name)));
    let vis: HashSet<String> = entries
        .iter()
        .filter(|e| e.visible)
        .map(|e| e.name.clone())
        .collect();
    (entries, vis)
}

fn canonical_layer(layer: &str) -> &str {
    match layer {
        "F.Silkscreen" => "F.SilkS",
        "B.Silkscreen" => "B.SilkS",
        other => other,
    }
}

fn compute_draw_layer_order(layers: &[LayerEntry]) -> (Vec<usize>, Vec<usize>) {
    let mut normal: Vec<usize> = layers
        .iter()
        .enumerate()
        .filter_map(|(idx, l)| l.visible.then_some(idx))
        .collect();
    normal.sort_by(|&a, &b| {
        let la = &layers[a];
        let lb = &layers[b];
        let a_edge = la.name == "Edge.Cuts";
        let b_edge = lb.name == "Edge.Cuts";
        a_edge
            .cmp(&b_edge)
            .then_with(|| la.z_order.cmp(&lb.z_order))
            .then_with(|| la.name.cmp(&lb.name))
    });
    let mut flipped = normal.clone();
    flipped.sort_by(|&a, &b| {
        let la = &layers[a];
        let lb = &layers[b];
        let a_edge = la.name == "Edge.Cuts";
        let b_edge = lb.name == "Edge.Cuts";
        a_edge
            .cmp(&b_edge)
            .then_with(|| lb.z_order.cmp(&la.z_order))
            .then_with(|| la.name.cmp(&lb.name))
    });
    (normal, flipped)
}

fn compute_pad_color(pad: &PcbPad, fp_layer: &str) -> Color32 {
    match pad.kind {
        PadKind::ThruHole => Color32::from_rgb(228, 194, 102),
        PadKind::NpThruHole => Color32::from_rgb(168, 184, 198),
        PadKind::Smd | PadKind::Connect => {
            let cu = pad
                .layers
                .iter()
                .find(|l| l.ends_with(".Cu"))
                .map(String::as_str)
                .unwrap_or(fp_layer);
            palette::pcb_layer_style(cu).color
        }
    }
}

fn build_top_left_badge_text(doc: &KicadDoc) -> String {
    match doc {
        KicadDoc::Pcb(pcb) => {
            let bb = if pcb.edge_cuts_bbox.valid {
                pcb.edge_cuts_bbox
            } else {
                pcb.bounds
            };
            let cu_count = count_copper_layers(pcb);
            if bb.valid {
                format!(
                    "PCB · {:.1} × {:.1} mm · {}L Cu",
                    bb.width(),
                    bb.height(),
                    cu_count
                )
            } else {
                format!("PCB · {} parts · {}L Cu", pcb.footprints.len(), cu_count)
            }
        }
        KicadDoc::Footprint(pcb) => {
            let pads: usize = pcb.footprints.iter().map(|f| f.pads.len()).sum();
            let name = pcb
                .footprints
                .first()
                .map(|f| f.lib_id.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("Footprint");
            if pcb.bounds.valid {
                format!(
                    "FOOTPRINT · {name} · {:.2} × {:.2} mm · {pads} pads",
                    pcb.bounds.width(),
                    pcb.bounds.height()
                )
            } else {
                format!("FOOTPRINT · {name} · {pads} pads")
            }
        }
        KicadDoc::Schematic(sch) => {
            let nets = sch.net_names.len();
            if nets > 0 {
                format!("SCHEMATIC · {} parts · {} nets", sch.symbols.len(), nets)
            } else {
                format!(
                    "SCHEMATIC · {} parts · {} wires",
                    sch.symbols.len(),
                    sch.wires.len()
                )
            }
        }
        KicadDoc::SymbolLib(sch) => {
            let pins: usize = sch.symbols.iter().map(|s| s.pins.len()).sum();
            format!("SYMBOL LIB · {} symbols · {} pins", sch.symbols.len(), pins)
        }
    }
}

fn build_pcb_render_cache(
    pcb: &PcbDoc,
    edge_loops: &[TriangulatedPoly],
) -> PcbRenderCache {
    let edge_loop_bboxes: Vec<BBox> = edge_loops
        .iter()
        .map(|(verts, _)| bbox_of_pts(verts))
        .collect();

    let mut zones_by_layer: HashMap<String, Vec<ZoneIndexEntry>> = HashMap::new();
    for (idx, zone) in pcb.zones.iter().enumerate() {
        let poly_bboxes: Vec<BBox> = zone
            .filled_polys
            .iter()
            .map(|(verts, _)| bbox_of_pts(verts))
            .collect();
        zones_by_layer
            .entry(zone.layer.clone())
            .or_default()
            .push(ZoneIndexEntry { idx, poly_bboxes });
    }

    let mut tracks_by_layer: HashMap<String, Vec<TrackIndexEntry>> = HashMap::new();
    for (idx, tr) in pcb.tracks.iter().enumerate() {
        if tr.pts.len() < 2 {
            continue;
        }
        tracks_by_layer
            .entry(tr.layer.clone())
            .or_default()
            .push(TrackIndexEntry {
                idx,
                cull_bbox: track_cull_bbox(tr),
                net_id: tr.net_id,
            });
    }

    let mut board_graphics_by_layer: HashMap<String, Vec<GraphicIndexEntry>> = HashMap::new();
    for (idx, g) in pcb.graphics.iter().enumerate() {
        let filled_tris = match g {
            PcbGraphic::Poly {
                pts, fill: true, ..
            } if pts.len() >= 3 => geom::triangulate_polygon(pts),
            _ => Vec::new(),
        };
        board_graphics_by_layer
            .entry(canonical_layer(graphic_layer(g)).to_owned())
            .or_default()
            .push(GraphicIndexEntry {
                idx,
                cull_bbox: graphic_cull_bbox(g),
                filled_tris,
            });
    }

    let mut fp_graphics_by_layer: HashMap<String, Vec<FpGraphicEntry>> = HashMap::new();
    let mut smd_pads_by_layer: HashMap<String, Vec<PadIndexEntry>> = HashMap::new();
    let mut tht_pads: Vec<PadIndexEntry> = Vec::new();
    let mut top_refdes: Vec<RefDesEntry> = Vec::new();
    let mut bot_refdes: Vec<RefDesEntry> = Vec::new();

    for (fp_idx, fp) in pcb.footprints.iter().enumerate() {
        for (g_idx, g) in fp.graphics.iter().enumerate() {
            let filled_tris = match g {
                PcbGraphic::Poly {
                    pts, fill: true, ..
                } if pts.len() >= 3 => geom::triangulate_polygon(pts),
                _ => Vec::new(),
            };
            fp_graphics_by_layer
                .entry(canonical_layer(graphic_layer(g)).to_owned())
                .or_default()
                .push(FpGraphicEntry {
                    fp_idx,
                    g_idx,
                    cull_bbox: graphic_cull_bbox(g),
                    filled_tris,
                });
        }

        for (pad_idx, pad) in fp.pads.iter().enumerate() {
            let max_r = pad.size[0].max(pad.size[1]) * 0.5;
            let cull_bbox = BBox {
                min: [pad.at_board[0] - max_r, pad.at_board[1] - max_r],
                max: [pad.at_board[0] + max_r, pad.at_board[1] + max_r],
                valid: true,
            };
            let axis_rect = if pad.kind != PadKind::NpThruHole && matches!(pad.shape, PadShape::Rect)
            {
                axis_aligned_rect_bbox(pad.at_board, pad.size, pad.abs_angle_deg)
            } else {
                None
            };
            let world_poly = if pad.kind != PadKind::NpThruHole
                && !matches!(pad.shape, PadShape::Circle)
                && axis_rect.is_none()
            {
                Some(pad_world_polygon(
                    pad.at_board,
                    pad.size,
                    pad.abs_angle_deg,
                    pad.shape,
                ))
            } else {
                None
            };
            let drill_poly = pad.drill.and_then(|[dx, dy]| {
                ((dx - dy).abs() >= 1e-3).then(|| {
                    pad_world_polygon(pad.at_board, [dx, dy], pad.abs_angle_deg, PadShape::Oval)
                })
            });
            let entry = PadIndexEntry {
                fp_idx,
                pad_idx,
                cull_bbox,
                net_id: pad.net_id,
                base_color: compute_pad_color(pad, &fp.layer),
                axis_rect,
                world_poly,
                drill_poly,
            };
            match pad.kind {
                PadKind::Smd | PadKind::Connect => {
                    let primary = pad
                        .layers
                        .iter()
                        .find(|l| l.ends_with(".Cu"))
                        .map(String::as_str)
                        .unwrap_or(&fp.layer);
                    smd_pads_by_layer
                        .entry(primary.to_owned())
                        .or_default()
                        .push(entry);
                }
                PadKind::ThruHole | PadKind::NpThruHole => {
                    tht_pads.push(entry);
                }
            }
        }

        if !fp.reference.is_empty() {
            let anchor = if fp.bbox.valid {
                fp.bbox.center()
            } else {
                fp.at
            };
            let cull_bbox = if fp.bbox.valid {
                fp.bbox.expand(2.0)
            } else {
                BBox {
                    min: [fp.at[0] - 2.0, fp.at[1] - 2.0],
                    max: [fp.at[0] + 2.0, fp.at[1] + 2.0],
                    valid: true,
                }
            };
            let rd = RefDesEntry {
                fp_idx,
                anchor,
                cull_bbox,
            };
            if !fp.layer.starts_with("B.") {
                top_refdes.push(rd);
            } else {
                bot_refdes.push(rd);
            }
        }
    }

    let vias: Vec<ViaIndexEntry> = pcb
        .vias
        .iter()
        .enumerate()
        .map(|(idx, via)| {
            let r_w = via.size * 0.5;
            ViaIndexEntry {
                idx,
                cull_bbox: BBox {
                    min: [via.at[0] - r_w, via.at[1] - r_w],
                    max: [via.at[0] + r_w, via.at[1] + r_w],
                    valid: true,
                },
                net_id: via.net_id,
            }
        })
        .collect();

    PcbRenderCache {
        edge_loop_bboxes,
        zones_by_layer,
        tracks_by_layer,
        board_graphics_by_layer,
        fp_graphics_by_layer,
        smd_pads_by_layer,
        tht_pads,
        vias,
        top_refdes,
        bot_refdes,
    }
}

fn build_sch_render_cache(sch: &SchematicDoc) -> SchRenderCache {
    let symbols: Vec<SchSymbolCache> = sch
        .symbols
        .iter()
        .map(|sym| {
            let prims: Vec<SchPrimCache> = sym
                .prims
                .iter()
                .map(|prim| {
                    let filled_tris = match prim {
                        SchPrim::Polyline {
                            pts, fill: true, ..
                        } if pts.len() >= 3 => geom::triangulate_polygon(pts),
                        _ => Vec::new(),
                    };
                    SchPrimCache {
                        cull_bbox: sch_prim_cull_bbox(prim),
                        filled_tris,
                    }
                })
                .collect();
            let cull_bbox = if sym.bbox.valid {
                sym.bbox.expand(6.0)
            } else {
                let mut bb = BBox::empty();
                bb.include(sym.at);
                for pc in &prims {
                    bb.include_bbox(pc.cull_bbox);
                }
                for pin in &sym.pins {
                    bb.include(pin.tip);
                    bb.include(pin.body);
                }
                bb.expand(6.0)
            };
            SchSymbolCache { cull_bbox, prims }
        })
        .collect();

    let wires: Vec<SchWireCache> = sch
        .wires
        .iter()
        .map(|w| {
            let bb = if w.bbox.valid {
                w.bbox
            } else {
                bbox_of_pts(&w.pts)
            };
            SchWireCache {
                cull_bbox: bb.expand(1.0),
            }
        })
        .collect();

    SchRenderCache { symbols, wires }
}

fn count_copper_layers(pcb: &PcbDoc) -> usize {
    let mut cu: HashSet<&str> = HashSet::new();
    for l in &pcb.layers {
        if l.name.ends_with(".Cu") && !l.name.starts_with('*') {
            cu.insert(l.name.as_str());
        }
    }
    if cu.is_empty() {
        for tr in &pcb.tracks {
            if tr.layer.ends_with(".Cu") {
                cu.insert(tr.layer.as_str());
            }
        }
    }
    cu.len().max(2)
}

fn brighten(c: Color32, amount: f32) -> Color32 {
    let k = amount.clamp(0.0, 1.0);
    let mix = |v: u8| -> u8 { (v as f32 + (255.0 - v as f32) * k).round().min(255.0) as u8 };
    Color32::from_rgba_unmultiplied(mix(c.r()), mix(c.g()), mix(c.b()), c.a())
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

fn paint_metric_grid(
    painter: &egui::Painter,
    rect: Rect,
    xf: &ViewportXform,
    steps_mm: &[f64],
    minor_col: Color32,
    major_col: Color32,
) {
    let Some(&step) = steps_mm.iter().find(|&&s| s * xf.scale >= 18.0) else {
        return;
    };
    let Some(((x0, x1), (y0, y1))) = metric_grid_index_range(xf.visible_world, step) else {
        return;
    };

    for ix in x0..=x1 {
        let wx = (ix as f64) * step;
        let sx = xf.to_screen([wx, 0.0]).x;
        let col = if ix % 5 == 0 { major_col } else { minor_col };
        painter.line_segment(
            [Pos2::new(sx, rect.top()), Pos2::new(sx, rect.bottom())],
            Stroke::new(0.7_f32, col),
        );
    }
    for iy in y0..=y1 {
        let wy = (iy as f64) * step;
        let sy = xf.to_screen([0.0, wy]).y;
        let col = if iy % 5 == 0 { major_col } else { minor_col };
        painter.line_segment(
            [Pos2::new(rect.left(), sy), Pos2::new(rect.right(), sy)],
            Stroke::new(0.7_f32, col),
        );
    }
}

fn paint_pad_net_lod(
    painter: &egui::Painter,
    xf: &ViewportXform,
    pad: &PcbPad,
    galleys: &mut CanvasGalleyCache,
) {
    let w_px = xf.len_px(pad.size[0]);
    let h_px = xf.len_px(pad.size[1]);
    let min_dim = w_px.min(h_px);
    if min_dim < 14.0 {
        return;
    }
    let text: Cow<'_, str> = if !pad.net_name.is_empty() && min_dim >= 22.0 {
        truncate_chars_cow(&pad.net_name, 8)
    } else if !pad.number.is_empty() {
        Cow::Borrowed(pad.number.as_str())
    } else {
        return;
    };
    let font_sz = (min_dim * 0.34).clamp(6.5, 11.0);
    let g = galleys.layout_no_wrap(painter, &text, true, font_sz);
    if g.size().x <= w_px.max(h_px) * 0.92 {
        let c = xf.to_screen(pad.at_board);
        painter.galley(
            Pos2::new(c.x - g.size().x * 0.5, c.y - g.size().y * 0.5),
            g,
            Color32::from_rgb(16, 22, 26),
        );
    }
}

fn paint_pcb_hit_halo(
    painter: &egui::Painter,
    xf: &ViewportXform,
    pcb: &PcbDoc,
    hit: HitId,
    color: Color32,
    width: f32,
) {
    match hit {
        HitId::PcbFootprint(fi) => {
            if let Some(fp) = pcb.footprints.get(fi) {
                if fp.bbox.valid {
                    let sr = xf.rect_to_screen(fp.bbox).expand(3.0);
                    painter.rect_stroke(
                        sr,
                        CornerRadius::same(4),
                        Stroke::new(width, color),
                        StrokeKind::Outside,
                    );
                }
            }
        }
        HitId::PcbPad(fi, pi) => {
            if let Some(pad) = pcb.footprints.get(fi).and_then(|f| f.pads.get(pi)) {
                let c = xf.to_screen(pad.at_board);
                let r = (xf.len_px(pad.size[0].max(pad.size[1])) * 0.5 + 3.0).max(5.0);
                painter.circle_stroke(c, r, Stroke::new(width, color));
            }
        }
        HitId::PcbTrack(ti) => {
            if let Some(tr) = pcb.tracks.get(ti) {
                paint_pcb_track(painter, xf, tr, color, (xf.len_px(tr.width) + width).max(3.0));
            }
        }
        HitId::PcbVia(vi) => {
            if let Some(v) = pcb.vias.get(vi) {
                let c = xf.to_screen(v.at);
                let r = (xf.len_px(v.size) * 0.5 + 3.0).max(5.0);
                painter.circle_stroke(c, r, Stroke::new(width, color));
            }
        }
        HitId::PcbZone(zi) => {
            if let Some(z) = pcb.zones.get(zi) {
                if z.outline.len() >= 2 {
                    let mut pts: Vec<Pos2> = z.outline.iter().map(|p| xf.to_screen(*p)).collect();
                    if pts.len() >= 3 {
                        pts.push(pts[0]);
                    }
                    painter.add(Shape::line(pts, Stroke::new(width, color)));
                }
            }
        }
        _ => {}
    }
}

fn paint_sch_hit_halo(
    painter: &egui::Painter,
    xf: &ViewportXform,
    sch: &SchematicDoc,
    hit: HitId,
    color: Color32,
    width: f32,
) {
    match hit {
        HitId::SchSymbol(si) => {
            if let Some(sym) = sch.symbols.get(si) {
                if sym.bbox.valid {
                    let sr = xf.rect_to_screen(sym.bbox).expand(4.0);
                    painter.rect_stroke(
                        sr,
                        CornerRadius::same(4),
                        Stroke::new(width, color),
                        StrokeKind::Outside,
                    );
                }
            }
        }
        HitId::SchWire(wi) => {
            if let Some(w) = sch.wires.get(wi) {
                if w.pts.len() >= 2 {
                    let pts: Vec<Pos2> = w.pts.iter().map(|p| xf.to_screen(*p)).collect();
                    painter.add(Shape::line(pts, Stroke::new(width + 1.5, color)));
                }
            }
        }
        HitId::SchLabel(li) => {
            if let Some(l) = sch.labels.get(li) {
                let c = xf.to_screen(l.at);
                painter.circle_stroke(c, 7.0, Stroke::new(width, color));
            }
        }
        HitId::SchSheet(si) => {
            if let Some(sh) = sch.sheets.get(si) {
                let bb = BBox {
                    min: sh.at,
                    max: [sh.at[0] + sh.size[0], sh.at[1] + sh.size[1]],
                    valid: true,
                };
                let sr = xf.rect_to_screen(bb).expand(3.0);
                painter.rect_stroke(
                    sr,
                    CornerRadius::same(4),
                    Stroke::new(width, color),
                    StrokeKind::Outside,
                );
            }
        }
        _ => {}
    }
}

fn point_to_pad_dist(wp: [f64; 2], pad: &PcbPad) -> f64 {
    let rel = [wp[0] - pad.at_board[0], wp[1] - pad.at_board[1]];
    let local = geom::rotate_ccw_ydown(rel, -pad.abs_angle_deg);
    let hx = pad.size[0] * 0.5;
    let hy = pad.size[1] * 0.5;
    match pad.shape {
        PadShape::Circle => (local[0].hypot(local[1]) - hx.max(hy)).max(0.0),
        _ => {
            let dx = (local[0].abs() - hx).max(0.0);
            let dy = (local[1].abs() - hy).max(0.0);
            dx.hypot(dy)
        }
    }
}

fn point_in_zone(wp: [f64; 2], zone: &PcbZone) -> bool {
    if !zone.filled_polys.is_empty() {
        for (verts, _) in &zone.filled_polys {
            if point_in_poly(wp, verts) {
                return true;
            }
        }
        false
    } else if zone.outline.len() >= 3 {
        point_in_poly(wp, &zone.outline)
    } else {
        false
    }
}

fn point_in_poly(p: [f64; 2], poly: &[[f64; 2]]) -> bool {
    let n = poly.len();
    if n < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = n.saturating_sub(1);
    for i in 0..n {
        let pi = poly[i];
        let pj = poly[j];
        let intersects = ((pi[1] > p[1]) != (pj[1] > p[1]))
            && (p[0] < (pj[0] - pi[0]) * (p[1] - pi[1]) / (pj[1] - pi[1] + 1e-18) + pi[0]);
        if intersects {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn inspector_title(doc: &KicadDoc, hit: HitId) -> String {
    match (doc, hit) {
        (KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb), HitId::PcbFootprint(fi)) => pcb
            .footprints
            .get(fi)
            .map(|f| {
                if f.reference.is_empty() {
                    f.lib_id.clone()
                } else {
                    f.reference.clone()
                }
            })
            .unwrap_or_else(|| "Footprint".to_owned()),
        (KicadDoc::Pcb(pcb) | KicadDoc::Footprint(pcb), HitId::PcbPad(fi, pi)) => pcb
            .footprints
            .get(fi)
            .and_then(|f| {
                f.pads
                    .get(pi)
                    .map(|p| format!("{} · Pad {}", f.reference, p.number))
            })
            .unwrap_or_else(|| "Pad".to_owned()),
        (KicadDoc::Pcb(_) | KicadDoc::Footprint(_), HitId::PcbTrack(_)) => "Copper Track".to_owned(),
        (KicadDoc::Pcb(_) | KicadDoc::Footprint(_), HitId::PcbVia(_)) => "Via".to_owned(),
        (KicadDoc::Pcb(_) | KicadDoc::Footprint(_), HitId::PcbZone(_)) => "Copper Zone".to_owned(),
        (KicadDoc::Schematic(sch) | KicadDoc::SymbolLib(sch), HitId::SchSymbol(si)) => sch
            .symbols
            .get(si)
            .map(|s| {
                if s.reference.is_empty() {
                    s.lib_id.clone()
                } else {
                    s.reference.clone()
                }
            })
            .unwrap_or_else(|| "Symbol".to_owned()),
        (KicadDoc::Schematic(_) | KicadDoc::SymbolLib(_), HitId::SchWire(_)) => {
            "Wire / Bus".to_owned()
        }
        (KicadDoc::Schematic(sch) | KicadDoc::SymbolLib(sch), HitId::SchLabel(li)) => sch
            .labels
            .get(li)
            .map(|l| format!("Label · {}", l.text))
            .unwrap_or_else(|| "Label".to_owned()),
        (KicadDoc::Schematic(sch) | KicadDoc::SymbolLib(sch), HitId::SchSheet(si)) => sch
            .sheets
            .get(si)
            .map(|s| format!("Sheet · {}", s.name))
            .unwrap_or_else(|| "Sub-sheet".to_owned()),
        _ => "Entity".to_owned(),
    }
}

fn inspector_kv(ui: &mut Ui, key: &str, val: &str, key_col: Color32, val_col: Color32) {
    if val.is_empty() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label(RichText::new(key).size(10.5_f32).color(key_col));
        ui.label(RichText::new(val).monospace().size(11.0_f32).color(val_col));
    });
}

fn dock_btn(ui: &mut Ui, label: &str, color: Color32, active: bool) -> egui::Response {
    let rt = if active {
        design::mono_bold(label, 11.0_f32).color(color)
    } else {
        RichText::new(label).monospace().size(11.0_f32).color(color)
    };
    ui.add(
        egui::Button::new(rt)
            .fill(if active {
                scale_alpha(color, 0.16)
            } else {
                Color32::TRANSPARENT
            })
            .stroke(Stroke::NONE)
            .corner_radius(CornerRadius::same(4))
            .min_size(Vec2::new(18.0, 20.0)),
    )
}

fn dock_sep(ui: &mut Ui, muted: Color32) {
    ui.label(RichText::new("·").size(11.0_f32).color(scale_alpha(muted, 0.6)));
}

fn truncate_chars_cow(s: &str, max_chars: usize) -> Cow<'_, str> {
    if s.chars().nth(max_chars).is_none() {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(truncate_chars(s, max_chars))
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metric_grid_index_range_rejects_extreme_and_invalid_bounds() {
        let extreme = BBox {
            min: [-1e20, -1e20],
            max: [1e20, 1e20],
            valid: true,
        };
        assert_eq!(metric_grid_index_range(extreme, 1.0), None);
        assert_eq!(metric_grid_index_range(BBox::empty(), 1.0), None);
        let nan_box = BBox {
            min: [f64::NAN, 0.0],
            max: [10.0, 10.0],
            valid: true,
        };
        assert_eq!(metric_grid_index_range(nan_box, 1.0), None);
        let normal = BBox {
            min: [-10.0, -5.0],
            max: [10.0, 5.0],
            valid: true,
        };
        assert_eq!(
            metric_grid_index_range(normal, 1.0),
            Some(((-10, 10), (-5, 5)))
        );
    }
}
