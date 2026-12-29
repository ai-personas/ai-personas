//! 2D geometry primitives, KiCad coordinate transforms, curve tessellation,
//! and pure-Rust ear-clipping triangulation.

use super::model::{PcbGraphic, PcbTrack, SchPrim};
use super::sexpr::Sexpr;

const MAX_TRIANGULATE_VERTS: usize = 4096;

/// Axis-aligned 2D bounding box in millimetres.
#[derive(Clone, Copy, Debug, Default)]
pub struct BBox {
    pub min: [f64; 2],
    pub max: [f64; 2],
    pub valid: bool,
}

impl BBox {
    pub fn empty() -> Self {
        Self {
            min: [f64::INFINITY, f64::INFINITY],
            max: [f64::NEG_INFINITY, f64::NEG_INFINITY],
            valid: false,
        }
    }

    pub fn include(&mut self, pt: [f64; 2]) {
        if !pt[0].is_finite() || !pt[1].is_finite() {
            return;
        }
        if !self.valid {
            self.min = pt;
            self.max = pt;
            self.valid = true;
        } else {
            self.min[0] = self.min[0].min(pt[0]);
            self.min[1] = self.min[1].min(pt[1]);
            self.max[0] = self.max[0].max(pt[0]);
            self.max[1] = self.max[1].max(pt[1]);
        }
    }

    pub fn include_bbox(&mut self, other: BBox) {
        if !other.valid {
            return;
        }
        self.include(other.min);
        self.include(other.max);
    }

    pub fn width(&self) -> f64 {
        if !self.valid {
            return 0.0;
        }
        let w = self.max[0] - self.min[0];
        if w.is_finite() {
            w.max(0.0)
        } else {
            f64::MAX
        }
    }

    pub fn height(&self) -> f64 {
        if !self.valid {
            return 0.0;
        }
        let h = self.max[1] - self.min[1];
        if h.is_finite() {
            h.max(0.0)
        } else {
            f64::MAX
        }
    }

    pub fn center(&self) -> [f64; 2] {
        if self.valid {
            let cx = self.min[0] * 0.5 + self.max[0] * 0.5;
            let cy = self.min[1] * 0.5 + self.max[1] * 0.5;
            [
                if cx.is_finite() { cx } else { 0.0 },
                if cy.is_finite() { cy } else { 0.0 },
            ]
        } else {
            [0.0, 0.0]
        }
    }

    pub fn expand(&self, margin: f64) -> BBox {
        if !self.valid || !margin.is_finite() {
            return *self;
        }
        let min0 = self.min[0] - margin;
        let min1 = self.min[1] - margin;
        let max0 = self.max[0] + margin;
        let max1 = self.max[1] + margin;
        if !min0.is_finite() || !min1.is_finite() || !max0.is_finite() || !max1.is_finite() {
            return *self;
        }
        BBox {
            min: [min0, min1],
            max: [max0, max1],
            valid: true,
        }
    }

    pub fn intersects(&self, other: BBox) -> bool {
        self.valid
            && other.valid
            && self.min[0] <= other.max[0]
            && self.max[0] >= other.min[0]
            && self.min[1] <= other.max[1]
            && self.max[1] >= other.min[1]
    }

    pub fn contains(&self, pt: [f64; 2]) -> bool {
        self.valid
            && pt[0] >= self.min[0]
            && pt[0] <= self.max[0]
            && pt[1] >= self.min[1]
            && pt[1] <= self.max[1]
    }
}

/// Transform a point from KiCad `lib_symbols` coordinates (Y-up) into `.kicad_sch`
/// sheet coordinates (Y-down).
pub fn sch_lib_to_sheet(
    pt: [f64; 2],
    at: [f64; 2],
    angle_deg: f64,
    mirror_x: bool,
    mirror_y: bool,
) -> [f64; 2] {
    let (sin, cos) = angle_deg.to_radians().sin_cos();
    let mut rx = pt[0] * cos - pt[1] * sin;
    let mut ry = -(pt[0] * sin + pt[1] * cos);
    if mirror_x {
        ry = -ry;
    }
    if mirror_y {
        rx = -rx;
    }
    [at[0] + rx, at[1] + ry]
}

/// Rotate a vector counter-clockwise by `angle_deg` in KiCad's Y-down board frame.
pub fn rotate_ccw_ydown(pt: [f64; 2], angle_deg: f64) -> [f64; 2] {
    let (sin, cos) = angle_deg.to_radians().sin_cos();
    [pt[0] * cos + pt[1] * sin, -pt[0] * sin + pt[1] * cos]
}

/// Transform a point from footprint-local coordinates into board coordinates (Y-down).
pub fn pcb_fp_to_board(pt: [f64; 2], at: [f64; 2], angle_deg: f64) -> [f64; 2] {
    let [rx, ry] = rotate_ccw_ydown(pt, angle_deg);
    [at[0] + rx, at[1] + ry]
}

/// Tessellate a circular arc passing through `start`, `mid`, and `end`.
/// Falls back to a straight segment when the three points are collinear or degenerate.
pub fn tessellate_arc_3pt(
    start: [f64; 2],
    mid: [f64; 2],
    end: [f64; 2],
    max_segs: usize,
) -> Vec<[f64; 2]> {
    let bx = mid[0] - start[0];
    let by = mid[1] - start[1];
    let cx = end[0] - start[0];
    let cy = end[1] - start[1];
    let det = 2.0 * (bx * cy - by * cx);
    if !det.is_finite() || det.abs() < 1e-10 {
        return vec![start, end];
    }

    let b2 = bx * bx + by * by;
    let c2 = cx * cx + cy * cy;
    let ux = (cy * b2 - by * c2) / det;
    let uy = (bx * c2 - cx * b2) / det;
    let radius = ux.hypot(uy);
    let chord = cx.hypot(cy).max(bx.hypot(by));
    if !radius.is_finite() || radius < 1e-9 || radius > 1e6 * chord.max(1.0) {
        return vec![start, end];
    }

    let ox = start[0] + ux;
    let oy = start[1] + uy;
    let a0 = (start[1] - oy).atan2(start[0] - ox);
    let am = (mid[1] - oy).atan2(mid[0] - ox);
    let a1 = (end[1] - oy).atan2(end[0] - ox);

    let tau = std::f64::consts::TAU;
    let ccw_m = (am - a0).rem_euclid(tau);
    let ccw_1 = (a1 - a0).rem_euclid(tau);
    let sweep = if ccw_m <= ccw_1 { ccw_1 } else { ccw_1 - tau };
    if !sweep.is_finite() || sweep.abs() < 1e-9 {
        return vec![start, end];
    }

    let limit = max_segs.max(1);
    let desired = (sweep.abs() / (std::f64::consts::PI / 16.0)).ceil() as usize;
    let segs = desired.clamp(2.min(limit), limit);

    let mut out = Vec::with_capacity(segs + 1);
    out.push(start);
    for i in 1..segs {
        let angle = a0 + sweep * (i as f64 / segs as f64);
        let (sin, cos) = angle.sin_cos();
        out.push([ox + radius * cos, oy + radius * sin]);
    }
    out.push(end);
    out
}

/// Tessellate a cubic Bezier curve into `steps.max(1)` segments.
pub fn tessellate_cubic_bezier(
    p0: [f64; 2],
    p1: [f64; 2],
    p2: [f64; 2],
    p3: [f64; 2],
    steps: usize,
) -> Vec<[f64; 2]> {
    let n = steps.max(1);
    let mut out = Vec::with_capacity(n + 1);
    out.push(p0);
    for i in 1..n {
        let t = i as f64 / n as f64;
        let u = 1.0 - t;
        let b0 = u * u * u;
        let b1 = 3.0 * u * u * t;
        let b2 = 3.0 * u * t * t;
        let b3 = t * t * t;
        out.push([
            b0 * p0[0] + b1 * p1[0] + b2 * p2[0] + b3 * p3[0],
            b0 * p0[1] + b1 * p1[1] + b2 * p2[1] + b3 * p3[1],
        ]);
    }
    out.push(p3);
    out
}

/// Tessellate a chained sequence of cubic Bezier control points
/// `(p0, p1, p2, p3, p4, ...)` where consecutive segments share endpoints (`idx += 3`).
pub fn tessellate_bezier_chain(raw: &[[f64; 2]], steps: usize) -> Vec<[f64; 2]> {
    if raw.len() < 4 {
        return raw.to_vec();
    }
    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx + 3 < raw.len() {
        let seg =
            tessellate_cubic_bezier(raw[idx], raw[idx + 1], raw[idx + 2], raw[idx + 3], steps);
        for pt in seg {
            let dup = out.last().is_some_and(|p: &[f64; 2]| same_pt(*p, pt));
            if !dup {
                out.push(pt);
            }
        }
        idx += 3;
    }
    out
}

/// Pure-Rust ear-clipping triangulator for CW/CCW and concave polygons (such as
/// KiCad copper pour `filled_polygon` loops). Caps processed vertices at 4096 so
/// degenerate inputs never hang.
pub fn triangulate_polygon(pts: &[[f64; 2]]) -> Vec<[u32; 3]> {
    if pts.len() < 3 {
        return Vec::new();
    }

    let mut indices: Vec<usize> = Vec::with_capacity(pts.len().min(MAX_TRIANGULATE_VERTS));
    for (idx, pt) in pts.iter().enumerate() {
        if !pt[0].is_finite() || !pt[1].is_finite() {
            continue;
        }
        if let Some(&prev) = indices.last() {
            if same_pt(pts[prev], *pt) {
                continue;
            }
        }
        indices.push(idx);
    }
    while indices.len() >= 2
        && indices
            .last()
            .is_some_and(|&last| same_pt(pts[indices[0]], pts[last]))
    {
        indices.pop();
    }

    if indices.len() > MAX_TRIANGULATE_VERTS {
        let total = indices.len();
        let mut sampled = Vec::with_capacity(MAX_TRIANGULATE_VERTS);
        for k in 0..MAX_TRIANGULATE_VERTS {
            let pick = (k * total) / MAX_TRIANGULATE_VERTS;
            sampled.push(indices[pick]);
        }
        indices = sampled;
    }

    if indices.len() < 3 {
        return Vec::new();
    }
    if indices.len() == 3 {
        return vec![[indices[0] as u32, indices[1] as u32, indices[2] as u32]];
    }

    let mut area2 = 0.0;
    for i in 0..indices.len() {
        let a = pts[indices[i]];
        let b = pts[indices[(i + 1) % indices.len()]];
        area2 += a[0] * b[1] - b[0] * a[1];
    }
    if !area2.is_finite() || area2.abs() < 1e-12 {
        return Vec::new();
    }
    if area2 < 0.0 {
        indices.reverse();
    }

    const MAX_TRIANGULATE_OPS: usize = 500_000;
    let mut tris = Vec::with_capacity(indices.len().saturating_sub(2));
    let mut cursor = 0usize;
    let mut no_progress = 0usize;
    let mut relaxed = false;
    let mut op_budget = MAX_TRIANGULATE_OPS;

    while indices.len() > 3 {
        if op_budget == 0 {
            // Budget exhausted on a huge or pathological copper pour: degrade
            // gracefully to empty triangle list so callers render crisp outlines.
            return Vec::new();
        }
        let n = indices.len();
        if cursor >= n {
            cursor = 0;
        }
        let prev = if cursor == 0 { n - 1 } else { cursor - 1 };
        let next = if cursor + 1 == n { 0 } else { cursor + 1 };

        let ia = indices[prev];
        let ib = indices[cursor];
        let ic = indices[next];

        if is_ear(pts, &indices, prev, cursor, next, relaxed, &mut op_budget) {
            tris.push([ia as u32, ib as u32, ic as u32]);
            indices.remove(cursor);
            no_progress = 0;
            relaxed = false;
            cursor = cursor.saturating_sub(1);
            continue;
        }
        if op_budget == 0 {
            return Vec::new();
        }

        cursor = (cursor + 1) % n;
        no_progress += 1;

        if no_progress >= n {
            // Strip any collinear / zero-area vertex before relaxing ear checks.
            if let Some(pos) = find_collinear_vertex(pts, &indices) {
                indices.remove(pos);
                no_progress = 0;
                cursor = pos.min(indices.len().saturating_sub(1));
                continue;
            }
            if !relaxed {
                relaxed = true;
                no_progress = 0;
                continue;
            }
            // Degenerate or self-intersecting ring: stop safely instead of looping.
            break;
        }
    }

    if indices.len() == 3 {
        let a = pts[indices[0]];
        let b = pts[indices[1]];
        let c = pts[indices[2]];
        if cross2(a, b, c).abs() > 1e-12 {
            tris.push([indices[0] as u32, indices[1] as u32, indices[2] as u32]);
        }
    }

    tris
}

fn is_ear(
    pts: &[[f64; 2]],
    indices: &[usize],
    prev: usize,
    curr: usize,
    next: usize,
    relaxed: bool,
    op_budget: &mut usize,
) -> bool {
    let a = pts[indices[prev]];
    let b = pts[indices[curr]];
    let c = pts[indices[next]];
    let area = cross2(a, b, c);
    if area <= 1e-12 {
        *op_budget = op_budget.saturating_sub(1);
        return false;
    }

    let min_x = a[0].min(b[0]).min(c[0]);
    let max_x = a[0].max(b[0]).max(c[0]);
    let min_y = a[1].min(b[1]).min(c[1]);
    let max_y = a[1].max(b[1]).max(c[1]);
    let eps = if relaxed { 1e-9 } else { -1e-12 };

    for (k, &idx) in indices.iter().enumerate() {
        if *op_budget == 0 {
            return false;
        }
        *op_budget -= 1;
        if k == prev || k == curr || k == next {
            continue;
        }
        let p = pts[idx];
        if p[0] < min_x || p[0] > max_x || p[1] < min_y || p[1] > max_y {
            continue;
        }
        if same_pt(p, a) || same_pt(p, b) || same_pt(p, c) {
            continue;
        }
        let c1 = cross2(a, b, p);
        let c2 = cross2(b, c, p);
        let c3 = cross2(c, a, p);
        if relaxed {
            if c1 > eps && c2 > eps && c3 > eps {
                return false;
            }
        } else if c1 >= eps && c2 >= eps && c3 >= eps {
            return false;
        }
    }
    true
}

fn find_collinear_vertex(pts: &[[f64; 2]], indices: &[usize]) -> Option<usize> {
    let n = indices.len();
    for i in 0..n {
        let prev = if i == 0 { n - 1 } else { i - 1 };
        let next = if i + 1 == n { 0 } else { i + 1 };
        if cross2(pts[indices[prev]], pts[indices[i]], pts[indices[next]]).abs() <= 1e-10 {
            return Some(i);
        }
    }
    None
}

fn cross2(a: [f64; 2], b: [f64; 2], c: [f64; 2]) -> f64 {
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
}

fn same_pt(a: [f64; 2], b: [f64; 2]) -> bool {
    (a[0] - b[0]).abs() <= 1e-9 && (a[1] - b[1]).abs() <= 1e-9
}

/// Shortest Euclidean distance from point `p` to line segment `a`-`b`.
pub fn dist_point_to_segment(p: [f64; 2], a: [f64; 2], b: [f64; 2]) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let len2 = dx * dx + dy * dy;
    if len2 <= 1e-18 {
        return (p[0] - a[0]).hypot(p[1] - a[1]);
    }
    let t = (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / len2).clamp(0.0, 1.0);
    let proj_x = a[0] + t * dx;
    let proj_y = a[1] + t * dy;
    (p[0] - proj_x).hypot(p[1] - proj_y)
}

/// Quantize a millimetre coordinate to integer micrometres.
pub fn quantize_um(v: f64) -> i64 {
    (v * 1000.0).round() as i64
}

/// Compute the tight axis-aligned bounding box of a point slice.
#[inline]
pub fn bbox_of_pts(pts: &[[f64; 2]]) -> BBox {
    let mut bb = BBox::empty();
    for pt in pts {
        bb.include(*pt);
    }
    bb
}

/// Return `true` when `deg` is within `1e-4` degrees of a multiple of 90°.
#[inline]
pub fn is_right_angle(deg: f64) -> bool {
    let rem = deg.rem_euclid(90.0);
    rem.min(90.0 - rem) < 1e-4
}

/// If a rectangle centered at `center` with `size` rotated by `angle_deg` is
/// axis-aligned (0°, 90°, 180°, 270°), return its tight world [`BBox`].
#[inline]
pub fn axis_aligned_rect_bbox(center: [f64; 2], size: [f64; 2], angle_deg: f64) -> Option<BBox> {
    let a = angle_deg.rem_euclid(360.0);
    let (hx, hy) = if a < 1e-4 || (a - 360.0).abs() < 1e-4 || (a - 180.0).abs() < 1e-4 {
        ((size[0] * 0.5).max(1e-4), (size[1] * 0.5).max(1e-4))
    } else if (a - 90.0).abs() < 1e-4 || (a - 270.0).abs() < 1e-4 {
        ((size[1] * 0.5).max(1e-4), (size[0] * 0.5).max(1e-4))
    } else {
        return None;
    };
    Some(BBox {
        min: [center[0] - hx, center[1] - hy],
        max: [center[0] + hx, center[1] + hy],
        valid: true,
    })
}

/// Return the canonical layer name of a [`PcbGraphic`].
#[inline]
pub fn graphic_layer(g: &PcbGraphic) -> &str {
    match g {
        PcbGraphic::Line { layer, .. }
        | PcbGraphic::Rect { layer, .. }
        | PcbGraphic::Circle { layer, .. }
        | PcbGraphic::Poly { layer, .. } => layer.as_str(),
    }
}

/// Conservative frustum-culling bounding box for a [`PcbGraphic`], padded by stroke width.
#[inline]
pub fn graphic_cull_bbox(g: &PcbGraphic) -> BBox {
    match g {
        PcbGraphic::Line { a, b, width, .. } => {
            let mut bb = BBox::empty();
            bb.include(*a);
            bb.include(*b);
            bb.expand(*width)
        }
        PcbGraphic::Rect {
            min, max, width, ..
        } => {
            let mut bb = BBox::empty();
            bb.include(*min);
            bb.include(*max);
            bb.expand(*width)
        }
        PcbGraphic::Circle {
            center,
            radius,
            width,
            ..
        } => {
            let bb = BBox {
                min: [center[0] - radius, center[1] - radius],
                max: [center[0] + radius, center[1] + radius],
                valid: true,
            };
            bb.expand(*width)
        }
        PcbGraphic::Poly { pts, width, .. } => bbox_of_pts(pts).expand(*width),
    }
}

/// Conservative frustum-culling bounding box for a [`PcbTrack`], padded by track width.
#[inline]
pub fn track_cull_bbox(track: &PcbTrack) -> BBox {
    let bb = if track.bbox.valid {
        track.bbox
    } else {
        bbox_of_pts(&track.pts)
    };
    bb.expand(track.width.max(0.2))
}

/// Conservative frustum-culling bounding box for a [`SchPrim`], padded by stroke width.
#[inline]
pub fn sch_prim_cull_bbox(prim: &SchPrim) -> BBox {
    match prim {
        SchPrim::Rect {
            min, max, width, ..
        } => {
            let mut bb = BBox::empty();
            bb.include(*min);
            bb.include(*max);
            bb.expand((*width).max(0.25))
        }
        SchPrim::Circle {
            center,
            radius,
            width,
            ..
        } => {
            let pad = (*width).max(0.25);
            BBox {
                min: [center[0] - radius - pad, center[1] - radius - pad],
                max: [center[0] + radius + pad, center[1] + radius + pad],
                valid: true,
            }
        }
        SchPrim::Polyline { pts, width, .. } => bbox_of_pts(pts).expand((*width).max(0.25)),
    }
}

/// Extract a positive stroke width from a KiCad S-expression `(stroke (width ...))`
/// or legacy `(width ...)`, falling back to `default_w`.
pub fn extract_stroke_width(node: &Sexpr<'_>, default_w: f64) -> f64 {
    node.child_by_tag("stroke")
        .and_then(|s| s.child_f64("width"))
        .or_else(|| node.child_f64("width"))
        .filter(|&w| w > 0.0)
        .unwrap_or(default_w)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bbox_extreme_coords_never_produce_inf_or_nan() {
        let mut bb = BBox::empty();
        bb.include([-1e308, -1e308]);
        bb.include([1e308, 1e308]);
        assert!(bb.valid);
        assert!(bb.width().is_finite());
        assert!(bb.height().is_finite());
        let c = bb.center();
        assert!(c[0].is_finite() && c[1].is_finite());
        let expanded = bb.expand(1e308);
        assert!(expanded.min[0].is_finite() && expanded.max[0].is_finite());

        let mut high = BBox::empty();
        high.include([1e308, 1e308]);
        high.include([1.5e308, 1.5e308]);
        let hc = high.center();
        assert!(hc[0].is_finite() && hc[1].is_finite());
    }
}
