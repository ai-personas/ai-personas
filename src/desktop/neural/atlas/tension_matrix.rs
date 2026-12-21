//! Pairwise L1 divergence matrix, bipolar tension tracks, and heatmap panel.
use super::super::{
    design, excerpt, theme, title, Color32, FontId, RichText, Stroke, Ui, TEAL,
};
use super::observatory::{
    ConstellationSeries, ASTROLABE_AMETHYST, ASTROLABE_BRASS, ASTROLABE_CRIMSON,
    ASTROLABE_SAPPHIRE,
};
use crate::desktop::flow::PairFlowEdge;
use eframe::egui;

#[derive(Clone, Copy)]
pub(super) struct TrackBead<'a> {
    pub(super) name: &'a str,
    pub(super) hue: Color32,
    pub(super) value: f64,
}

#[derive(Clone, Copy, Default)]
pub(super) struct PairFlowStats {
    pub(super) ab_total: u32,
    pub(super) ba_total: u32,
    pub(super) problem_count: u32,
}

impl PairFlowStats {
    pub(super) fn from_edges(ab: Option<&PairFlowEdge>, ba: Option<&PairFlowEdge>) -> Self {
        Self {
            ab_total: ab.map_or(0, |e| e.total),
            ba_total: ba.map_or(0, |e| e.total),
            problem_count: ab.map_or(0, |e| e.problem_count) + ba.map_or(0, |e| e.problem_count),
        }
    }

    pub(super) fn total(self) -> u32 {
        self.ab_total + self.ba_total
    }
}

#[derive(Clone)]
pub(super) struct PairTension {
    pub(super) a: usize,
    pub(super) b: usize,
    pub(super) mean_l1: Option<f64>,
    pub(super) common_axes: usize,
    pub(super) total_axes: usize,
    pub(super) opposing_count: usize,
    pub(super) top_axes: Vec<(usize, String, f64, f64, f64)>,
    pub(super) flow: PairFlowStats,
}

pub(super) struct CachedPairMatrix {
    pub(super) report_generation: u64,
    pub(super) flow_generation: u64,
    pub(super) member_sig: Vec<(String, u64)>,
    pub(super) pairs: Vec<PairTension>,
}

fn canonical_pair(a: &str, b: &str) -> (String, String) {
    if a <= b {
        (a.to_owned(), b.to_owned())
    } else {
        (b.to_owned(), a.to_owned())
    }
}

/// Paint `{name} {value:+.2}` cleanly on either side of a bipolar tension track,
/// keeping the tabular monospace value untruncated while ellipsizing long names gracefully.
pub(super) fn paint_gauge_endpoint(
    ui: &Ui,
    rect: egui::Rect,
    name: &str,
    value: f64,
    ink: Color32,
    align_right: bool,
) {
    if rect.width() <= 4.0_f32 {
        return;
    }
    let gap = 4.0_f32;
    let val_rt = design::mono_bold(format!("{value:+.2}"), 11.0_f32).color(ink);
    let val_galley = egui::WidgetText::from(val_rt).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    let val_w = val_galley.size().x;
    let val_h = val_galley.size().y;
    let max_name_w = (rect.width() - val_w - gap).max(0.0_f32);
    let painter = ui.painter_at(rect);
    let cy = rect.center().y;

    if max_name_w < 12.0_f32 {
        let vx = if align_right {
            (rect.right() - val_w).max(rect.left())
        } else {
            rect.left()
        };
        painter.galley(egui::pos2(vx, cy - val_h * 0.5_f32), val_galley, ink);
        return;
    }

    let name_rt = design::semibold(name, 11.5_f32).color(ink);
    let name_galley = egui::WidgetText::from(name_rt).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        max_name_w,
        egui::FontSelection::Default,
    );
    let name_w = name_galley.size().x;
    let name_h = name_galley.size().y;
    let total_w = name_w + gap + val_w;
    let start_x = if align_right {
        (rect.right() - total_w).max(rect.left())
    } else {
        rect.left()
    };
    painter.galley(
        egui::pos2(start_x, cy - name_h * 0.5_f32),
        name_galley,
        ink,
    );
    painter.galley(
        egui::pos2(start_x + name_w + gap, cy - val_h * 0.5_f32),
        val_galley,
        ink,
    );
}

/// Full-span Bipolar Divergence Tension Track:
/// recessed trough + `0.0` meridian diamond + horizontal `egui::Mesh` gradient tension span
/// (`lo_ink → hi_ink`) + all-persona haloed beads with per-bead hover hit-testing.
/// Returns the index in `beads` of the nearest hovered bead (if pointer is over the track).
#[allow(clippy::too_many_arguments)]
pub(super) fn paint_bipolar_tension_track(
    painter: &egui::Painter,
    rect: egui::Rect,
    row_fill: Color32,
    lo_v: f64,
    lo_ink: Color32,
    hi_v: f64,
    hi_ink: Color32,
    beads: &[TrackBead<'_>],
    hover_pos: Option<egui::Pos2>,
    p: theme::Palette,
    dark: bool,
) -> Option<usize> {
    if rect.width() <= 14.0_f32 || rect.height() <= 6.0_f32 {
        return None;
    }
    let pad_x = 6.0_f32;
    let x0 = rect.left() + pad_x;
    let x1 = (rect.right() - pad_x).max(x0 + 1.0_f32);
    let cy = rect.center().y;
    let x_for = |v: f64| -> f32 {
        let clamped = if v.is_finite() {
            (v as f32).clamp(-1.0_f32, 1.0_f32)
        } else {
            0.0_f32
        };
        let t = (clamped + 1.0_f32) * 0.5_f32;
        egui::lerp(x0..=x1, t)
    };
    let x_zero = x_for(0.0_f64);

    // Per-bead hit test when pointer hovers the tension track
    let hovered_bead = hover_pos
        .filter(|pos| rect.expand2(egui::vec2(5.0_f32, 4.0_f32)).contains(*pos))
        .and_then(|pos| {
            let mut best: Option<(usize, f32)> = None;
            for (idx, bead) in beads.iter().enumerate() {
                if !bead.value.is_finite() {
                    continue;
                }
                let dx = (pos.x - x_for(bead.value)).abs();
                if dx <= 10.5_f32 && best.is_none_or(|(_, bd)| dx < bd) {
                    best = Some((idx, dx));
                }
            }
            best.map(|(idx, _)| idx)
        });

    // 1. Recessed instrument trough + subtle calibrated quarter ticks
    let trough = egui::Rect::from_min_max(
        egui::pos2(x0, cy - 3.0_f32),
        egui::pos2(x1, cy + 3.0_f32),
    );
    let trough_fill = p.plinth;
    let trough_edge = if dark {
        p.border.gamma_multiply(0.85_f32)
    } else {
        p.border.lerp_to_gamma(p.muted, 0.62_f32)
    };
    painter.rect_filled(trough, 3.0_f32, trough_fill);
    painter.rect_stroke(
        trough,
        3.0_f32,
        Stroke::new(0.8_f32, trough_edge),
        egui::StrokeKind::Inside,
    );

    let tick_col = if dark {
        p.border.gamma_multiply(0.72_f32)
    } else {
        p.border.lerp_to_gamma(p.muted, 0.62_f32)
    };
    for &(tick_v, half_h) in &[
        (-1.0_f64, 4.2_f32),
        (-0.5_f64, 2.4_f32),
        (0.5_f64, 2.4_f32),
        (1.0_f64, 4.2_f32),
    ] {
        let tx = x_for(tick_v);
        painter.line_segment(
            [egui::pos2(tx, cy - half_h), egui::pos2(tx, cy + half_h)],
            Stroke::new(0.8_f32, tick_col),
        );
    }

    // 2. 0.0 equilibrium meridian hairline + diamond
    let zero_col = p.muted.gamma_multiply(if dark { 0.68_f32 } else { 0.78_f32 });
    painter.line_segment(
        [egui::pos2(x_zero, cy - 6.2_f32), egui::pos2(x_zero, cy + 6.2_f32)],
        Stroke::new(0.9_f32, zero_col),
    );
    let dr = 3.2_f32;
    painter.add(egui::Shape::convex_polygon(
        vec![
            egui::pos2(x_zero, cy - dr),
            egui::pos2(x_zero + dr, cy),
            egui::pos2(x_zero, cy + dr),
            egui::pos2(x_zero - dr, cy),
        ],
        row_fill,
        Stroke::new(1.0_f32, zero_col),
    ));

    // 3. Horizontal egui::Mesh gradient tension span (lo_ink → hi_ink)
    let x_lo = x_for(lo_v);
    let x_hi = x_for(hi_v);
    if x_hi - x_lo >= 1.5_f32 {
        let mut glow = egui::Mesh::default();
        let glow_alpha = if dark { 0.20_f32 } else { 0.13_f32 };
        let g_lo = lo_ink.gamma_multiply(glow_alpha);
        let g_hi = hi_ink.gamma_multiply(glow_alpha);
        glow.colored_vertex(egui::pos2(x_lo, cy - 4.2_f32), g_lo);
        glow.colored_vertex(egui::pos2(x_hi, cy - 4.2_f32), g_hi);
        glow.colored_vertex(egui::pos2(x_hi, cy + 4.2_f32), g_hi);
        glow.colored_vertex(egui::pos2(x_lo, cy + 4.2_f32), g_lo);
        glow.add_triangle(0, 1, 2);
        glow.add_triangle(0, 2, 3);
        painter.add(glow);

        let mut bar = egui::Mesh::default();
        let bar_alpha = if dark { 0.88_f32 } else { 0.80_f32 };
        let c_lo = lo_ink.gamma_multiply(bar_alpha);
        let c_hi = hi_ink.gamma_multiply(bar_alpha);
        bar.colored_vertex(egui::pos2(x_lo, cy - 2.1_f32), c_lo);
        bar.colored_vertex(egui::pos2(x_hi, cy - 2.1_f32), c_hi);
        bar.colored_vertex(egui::pos2(x_hi, cy + 2.1_f32), c_hi);
        bar.colored_vertex(egui::pos2(x_lo, cy + 2.1_f32), c_lo);
        bar.add_triangle(0, 1, 2);
        bar.add_triangle(0, 2, 3);
        painter.add(bar);

        if lo_v * hi_v < 0.0_f64 {
            painter.line_segment(
                [egui::pos2(x_zero, cy - 2.5_f32), egui::pos2(x_zero, cy + 2.5_f32)],
                Stroke::new(1.1_f32, row_fill.gamma_multiply(0.85_f32)),
            );
        }
    }

    // 4. All-persona haloed beads (interior personas first, endpoints + hovered crisp on top)
    let glint_col = if dark {
        Color32::from_rgba_unmultiplied(255, 252, 246, 200)
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 195)
    };
    let count = beads.len();
    let paint_bead = |idx: usize, bead: &TrackBead<'_>, is_hovered: bool| {
        if !bead.value.is_finite() {
            return;
        }
        let bead_ink = p.ink(bead.hue);
        let pos = egui::pos2(x_for(bead.value), cy);
        let is_endpoint = idx + 2 >= count;
        let core_r = if is_hovered {
            4.1_f32
        } else if is_endpoint {
            3.5_f32
        } else {
            2.7_f32
        };
        painter.circle_filled(
            pos,
            core_r + 2.2_f32,
            bead_ink.gamma_multiply(if is_hovered {
                0.36_f32
            } else if dark {
                0.24_f32
            } else {
                0.16_f32
            }),
        );
        painter.circle_filled(pos, core_r + 1.1_f32, row_fill);
        painter.circle_filled(pos, core_r, bead_ink);
        if is_endpoint || is_hovered {
            painter.circle_filled(
                pos + egui::vec2(-0.8_f32, -0.8_f32),
                0.85_f32,
                glint_col,
            );
        }
        if is_hovered {
            painter.circle_stroke(pos, core_r + 2.1_f32, Stroke::new(1.25_f32, bead_ink));
        }
    };
    for (idx, bead) in beads.iter().enumerate() {
        if hovered_bead != Some(idx) {
            paint_bead(idx, bead, false);
        }
    }
    if let Some(hi) = hovered_bead {
        if let Some(bead) = beads.get(hi) {
            paint_bead(hi, bead, true);
        }
    }
    hovered_bead
}

fn tension_heat_colors(
    mean_l1: f64,
    dial_well: Color32,
    p: theme::Palette,
    dark: bool,
) -> (Color32, Color32, Color32) {
    let t = (mean_l1 / 1.0_f64).clamp(0.0_f64, 1.0_f64) as f32;
    let low_col = p.ink(ASTROLABE_SAPPHIRE);
    let mid_col = p.ink(ASTROLABE_BRASS);
    let high_col = p.ink(ASTROLABE_CRIMSON);
    let heat_hue = if t < 0.40_f32 {
        let u = t / 0.40_f32;
        low_col.lerp_to_gamma(mid_col, u)
    } else {
        let u = (t - 0.40_f32) / 0.60_f32;
        mid_col.lerp_to_gamma(high_col, u)
    };
    let fill_alpha = if dark {
        0.14_f32 + 0.30_f32 * t
    } else {
        0.12_f32 + 0.24_f32 * t
    };
    let fill = dial_well.lerp_to_gamma(heat_hue, fill_alpha);
    let border = p.border.lerp_to_gamma(
        heat_hue,
        if dark {
            0.34_f32 + 0.42_f32 * t
        } else {
            0.52_f32 + 0.40_f32 * t
        },
    );
    let text = p.ink_on(p.text, fill);
    (fill, border, text)
}

fn paint_tension_scale_legend(ui: &mut Ui, p: theme::Palette, dark: bool) {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(86.0_f32, 15.0_f32), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    let cy = rect.center().y;
    painter.text(
        egui::pos2(rect.left(), cy),
        egui::Align2::LEFT_CENTER,
        "0",
        FontId::monospace(10.0_f32),
        p.muted,
    );
    painter.text(
        egui::pos2(rect.right(), cy),
        egui::Align2::RIGHT_CENTER,
        "1+",
        FontId::monospace(10.0_f32),
        p.muted,
    );
    let bar = egui::Rect::from_min_max(
        egui::pos2(rect.left() + 12.0_f32, cy - 3.0_f32),
        egui::pos2(rect.right() - 18.0_f32, cy + 3.0_f32),
    );
    if bar.width() > 6.0_f32 {
        let mid_x = bar.center().x;
        let alpha = if dark { 0.80_f32 } else { 0.86_f32 };
        let c0 = p.ink(ASTROLABE_SAPPHIRE).gamma_multiply(alpha * 0.80_f32);
        let c1 = p.ink(ASTROLABE_BRASS).gamma_multiply(alpha);
        let c2 = p.ink(ASTROLABE_CRIMSON).gamma_multiply(alpha);
        let mut mesh = egui::Mesh::default();
        mesh.colored_vertex(egui::pos2(bar.left(), bar.top()), c0);
        mesh.colored_vertex(egui::pos2(mid_x, bar.top()), c1);
        mesh.colored_vertex(egui::pos2(bar.right(), bar.top()), c2);
        mesh.colored_vertex(egui::pos2(bar.left(), bar.bottom()), c0);
        mesh.colored_vertex(egui::pos2(mid_x, bar.bottom()), c1);
        mesh.colored_vertex(egui::pos2(bar.right(), bar.bottom()), c2);
        mesh.add_triangle(0, 1, 4);
        mesh.add_triangle(0, 4, 3);
        mesh.add_triangle(1, 2, 5);
        mesh.add_triangle(1, 5, 4);
        painter.add(mesh);
        painter.rect_stroke(
            bar,
            2.0_f32,
            Stroke::new(0.7_f32, p.border.gamma_multiply(0.75_f32)),
            egui::StrokeKind::Inside,
        );
    }
    resp.on_hover_text("Mean pairwise L1 inclination divergence per axis (0.0 = identical, 1.0+ = strong opposition)");
}

/// Compact painted Ensemble Temperament Tension Matrix: symmetric pairwise L1
/// divergence heatmap across active personas, with transient hover cross-highlighting
/// and `FlowLedger` inter-persona exchange pips. Returns hovered pair owner IDs.
#[allow(clippy::too_many_arguments)]
pub(super) fn paint_tension_matrix_panel(
    ui: &mut Ui,
    constellation: &[ConstellationSeries<'_>],
    pairs: &[PairTension],
    peak_pair_idx: Option<usize>,
    active_pair_indices: Option<(usize, usize)>,
    caption: &str,
    focus: &mut usize,
    next_pair_action: &mut Option<Option<(String, String)>>,
    p: theme::Palette,
    dark: bool,
) -> Option<(String, String)> {
    if constellation.len() < 2 || pairs.is_empty() {
        return None;
    }
    let brass_ink = p.ink(ASTROLABE_BRASS);
    let amethyst_ink = p.ink(ASTROLABE_AMETHYST);
    let mut hovered_pair_owners: Option<(String, String)> = None;

    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 3.0_f32;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0_f32, 2.0_f32);
            ui.label(design::semibold("Tension matrix", 15.0_f32).color(p.text));
            paint_tension_scale_legend(ui, p, dark);
            if active_pair_indices.is_some()
                && ui
                    .small_button("Clear ×")
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Clear pair spotlight")
                    .clicked()
            {
                *next_pair_action = Some(None);
            }
        });

        // Select up to 6 personas to keep heatmap cells crisp & legible at 1440×900.
        let mut matrix_indices: Vec<usize> = if constellation.len() <= 6 {
            (0..constellation.len()).collect()
        } else {
            let mut max_div: Vec<(usize, f64)> = (0..constellation.len())
                .map(|i| {
                    let peak = pairs
                        .iter()
                        .filter(|pt| pt.a == i || pt.b == i)
                        .filter_map(|pt| pt.mean_l1)
                        .fold(0.0_f64, f64::max);
                    (i, peak)
                })
                .collect();
            max_div.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let mut picked: Vec<usize> = Vec::with_capacity(6);
            if let Some((ia, ib)) = active_pair_indices {
                if ia < constellation.len() {
                    picked.push(ia);
                }
                if ib < constellation.len() && ib != ia {
                    picked.push(ib);
                }
            }
            for (idx, _) in max_div {
                if picked.len() >= 6 {
                    break;
                }
                if !picked.contains(&idx) {
                    picked.push(idx);
                }
            }
            picked.sort_unstable();
            picked.dedup();
            picked
        };
        if matrix_indices.len() < 2 {
            matrix_indices = (0..constellation.len().min(2)).collect();
        }
        let m = matrix_indices.len();

        let plate_fill = if dark { p.field } else { p.canvas };
        let dial_well = p.plinth;
        let plate_border = if dark {
            p.border.gamma_multiply(0.88_f32)
        } else {
            p.border.lerp_to_gamma(p.muted, 0.60_f32)
        };

        let find_pair = |idx_a: usize, idx_b: usize| -> Option<&PairTension> {
            let (lo, hi) = if idx_a < idx_b {
                (idx_a, idx_b)
            } else {
                (idx_b, idx_a)
            };
            pairs
                .binary_search_by_key(&(lo, hi), |pt| (pt.a, pt.b))
                .ok()
                .map(|idx| &pairs[idx])
        };

        let col_hdr_h = 17.0_f32;
        let cell_gap = if m <= 4 { 3.0_f32 } else { 2.0_f32 };
        let cell_h = match m {
            2 => 38.0_f32,
            3 => 36.0_f32,
            4 => 30.0_f32,
            5 => 24.0_f32,
            _ => 21.0_f32,
        };
        let grid_h = col_hdr_h
            + (m as f32) * cell_h
            + (m.saturating_sub(1) as f32) * cell_gap
            + 2.0_f32;

        egui::Frame::new()
            .fill(plate_fill)
            .stroke(Stroke::new(1.0_f32, plate_border))
            .corner_radius(8)
            .inner_margin(egui::Margin::symmetric(7, 5))
            .show(ui, |ui| {
                let inner_w = (ui.available_width() - 2.0_f32).max(120.0_f32);
                let (rect, resp) = ui.allocate_exact_size(
                    egui::vec2(inner_w, grid_h),
                    egui::Sense::click(),
                );
                let painter = ui.painter_at(rect);

                let row_lbl_w = if m <= 3 {
                    52.0_f32.min(inner_w * 0.24_f32)
                } else if m == 4 {
                    48.0_f32.min(inner_w * 0.24_f32)
                } else {
                    44.0_f32.min(inner_w * 0.22_f32)
                };
                let grid_x0 = rect.left() + row_lbl_w + 4.0_f32;
                let grid_y0 = rect.top() + col_hdr_h;
                let avail_grid_w = (rect.right() - grid_x0).max(40.0_f32);
                let cell_w = ((avail_grid_w - cell_gap * (m.saturating_sub(1) as f32))
                    / (m as f32))
                    .max(18.0_f32);

                let cell_rect = |r: usize, c: usize| -> egui::Rect {
                    let x = grid_x0 + (c as f32) * (cell_w + cell_gap);
                    let y = grid_y0 + (r as f32) * (cell_h + cell_gap);
                    egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(cell_w, cell_h))
                };

                // Detect hovered or clicked cell (both off-diagonal pairs and diagonal self-cells).
                #[derive(Clone, Copy)]
                enum MatrixHit {
                    Pair(usize, usize),
                    SelfCell(usize),
                }
                let hit_cell = |pos: egui::Pos2| -> Option<MatrixHit> {
                    for r in 0..m {
                        for c in 0..m {
                            if cell_rect(r, c).contains(pos) {
                                let ia = matrix_indices[r];
                                let ib = matrix_indices[c];
                                return Some(if r == c {
                                    MatrixHit::SelfCell(ia)
                                } else if ia < ib {
                                    MatrixHit::Pair(ia, ib)
                                } else {
                                    MatrixHit::Pair(ib, ia)
                                });
                            }
                        }
                    }
                    None
                };
                let hovered_hit = resp.hover_pos().and_then(hit_cell);
                let hovered_pair = match hovered_hit {
                    Some(MatrixHit::Pair(ia, ib)) => Some((ia, ib)),
                    _ => None,
                };
                let hovered_diag = match hovered_hit {
                    Some(MatrixHit::SelfCell(ri)) => Some(ri),
                    _ => None,
                };
                if let Some((ia, ib)) = hovered_pair {
                    hovered_pair_owners = Some(canonical_pair(
                        constellation[ia].owner,
                        constellation[ib].owner,
                    ));
                }
                if let Some(MatrixHit::Pair(ia, ib)) = resp
                    .interact_pointer_pos()
                    .filter(|_| resp.clicked())
                    .and_then(hit_cell)
                {
                    if active_pair_indices == Some((ia, ib)) {
                        *next_pair_action = Some(None);
                    } else {
                        *next_pair_action = Some(Some(canonical_pair(
                            constellation[ia].owner,
                            constellation[ib].owner,
                        )));
                        if let Some(pt) = find_pair(ia, ib) {
                            if let Some((top_ax_idx, _, _, _, _)) = pt.top_axes.first() {
                                *focus = *top_ax_idx;
                            }
                        }
                    }
                }

                // Corner subtle L1 axis stamp
                painter.text(
                    egui::pos2(rect.left() + 2.0_f32, rect.top() + col_hdr_h * 0.5_f32),
                    egui::Align2::LEFT_CENTER,
                    "L1",
                    FontId::monospace(10.0_f32),
                    p.ink_on(p.muted, plate_fill),
                );

                let max_col_chars = if cell_w >= 76.0_f32 {
                    10
                } else if cell_w >= 48.0_f32 {
                    8
                } else if cell_w >= 36.0_f32 {
                    6
                } else {
                    4
                };
                let max_row_chars = if row_lbl_w >= 44.0_f32 { 8 } else { 6 };

                // Column headers
                for (c, &ci) in matrix_indices.iter().enumerate() {
                    let s = &constellation[ci];
                    let ink = p.ink_on(s.hue, plate_fill);
                    let cx = grid_x0 + (c as f32) * (cell_w + cell_gap) + cell_w * 0.5_f32;
                    let cy = rect.top() + col_hdr_h * 0.5_f32;
                    let is_pair_col = active_pair_indices.is_some_and(|(a, b)| ci == a || ci == b);
                    let label = excerpt(s.name, max_col_chars);
                    painter.text(
                        egui::pos2(cx, cy),
                        egui::Align2::CENTER_CENTER,
                        label,
                        FontId::proportional(if is_pair_col { 10.5_f32 } else { 10.0_f32 }),
                        ink,
                    );
                }

                // Rows & Cells
                for (r, &ri) in matrix_indices.iter().enumerate() {
                    let sr = &constellation[ri];
                    let row_ink = p.ink_on(sr.hue, plate_fill);
                    let ry = grid_y0 + (r as f32) * (cell_h + cell_gap) + cell_h * 0.5_f32;
                    painter.text(
                        egui::pos2(grid_x0 - 5.0_f32, ry),
                        egui::Align2::RIGHT_CENTER,
                        excerpt(sr.name, max_row_chars),
                        FontId::proportional(10.0_f32),
                        row_ink,
                    );

                    for (c, &ci) in matrix_indices.iter().enumerate() {
                        let cr = cell_rect(r, c);
                        if r == c {
                            let diag_hov = hovered_diag == Some(ri);
                            let diag_ink = p.ink_on(sr.hue, dial_well);
                            painter.rect_filled(cr, 4.0_f32, dial_well);
                            painter.rect_stroke(
                                cr,
                                4.0_f32,
                                Stroke::new(
                                    if diag_hov { 1.15_f32 } else { 0.75_f32 },
                                    if diag_hov {
                                        diag_ink.gamma_multiply(0.75_f32)
                                    } else if dark {
                                        p.border.gamma_multiply(0.55_f32)
                                    } else {
                                        p.border.lerp_to_gamma(p.muted, 0.62_f32)
                                    },
                                ),
                                egui::StrokeKind::Inside,
                            );
                            if cr.width() >= 42.0_f32 {
                                let ep_text = format!("E{}", sr.epoch);
                                let ep_g = painter.layout_no_wrap(
                                    ep_text,
                                    FontId::monospace(10.0_f32),
                                    p.ink_on(p.muted, dial_well),
                                );
                                let ep_sz = ep_g.size();
                                let dot_r = 2.4_f32;
                                let gap = 4.0_f32;
                                let total_w = dot_r * 2.0_f32 + gap + ep_sz.x;
                                let x0 = cr.center().x - total_w * 0.5_f32;
                                painter.circle_filled(
                                    egui::pos2(x0 + dot_r, cr.center().y),
                                    dot_r,
                                    diag_ink,
                                );
                                painter.galley(
                                    egui::pos2(
                                        x0 + dot_r * 2.0_f32 + gap,
                                        cr.center().y - ep_sz.y * 0.5_f32,
                                    ),
                                    ep_g,
                                    p.ink_on(p.muted, dial_well),
                                );
                            } else {
                                painter.circle_filled(cr.center(), 2.6_f32, diag_ink);
                            }
                            continue;
                        }

                        let key_pair = if ri < ci { (ri, ci) } else { (ci, ri) };
                        let Some(pt) = find_pair(ri, ci) else {
                            continue;
                        };
                        let (fill, border, text_col, cell_label) = match pt.mean_l1 {
                            Some(l1) => {
                                let (f, b, t) = tension_heat_colors(l1, dial_well, p, dark);
                                (f, b, t, format!("{l1:.2}"))
                            }
                            None => (
                                dial_well,
                                if dark {
                                    p.border
                                } else {
                                    p.border.lerp_to_gamma(p.muted, 0.62_f32)
                                },
                                p.ink_on(p.muted, dial_well),
                                "—".to_owned(),
                            ),
                        };
                        let is_selected = active_pair_indices == Some(key_pair);
                        let is_hovered = hovered_pair == Some(key_pair);

                        painter.rect_filled(cr, 4.0_f32, fill);
                        let stroke = if is_selected {
                            Stroke::new(1.7_f32, brass_ink)
                        } else if is_hovered {
                            Stroke::new(1.4_f32, amethyst_ink)
                        } else {
                            Stroke::new(0.85_f32, border)
                        };
                        painter.rect_stroke(cr, 4.0_f32, stroke, egui::StrokeKind::Inside);

                        let val_font = if m <= 4 { 11.0_f32 } else { 10.0_f32 };
                        let show_opp_label = pt.opposing_count > 0
                            && cr.width() >= 66.0_f32
                            && cr.height() >= 32.0_f32;
                        let val_pos = if show_opp_label {
                            egui::pos2(cr.center().x, cr.top() + cr.height() * 0.36_f32)
                        } else {
                            cr.center()
                        };
                        painter.text(
                            val_pos,
                            egui::Align2::CENTER_CENTER,
                            cell_label,
                            FontId::monospace(val_font),
                            text_col,
                        );
                        if pt.opposing_count > 0 {
                            let opp_ink = p.ink_on(ASTROLABE_BRASS, fill);
                            if show_opp_label {
                                painter.text(
                                    egui::pos2(cr.right() - 5.0_f32, cr.bottom() - 3.5_f32),
                                    egui::Align2::RIGHT_BOTTOM,
                                    format!("≠{}", pt.opposing_count),
                                    FontId::monospace(9.0_f32),
                                    opp_ink,
                                );
                            } else {
                                // Crisp faceted brass clash diamond pip when cell is compact
                                let dc = egui::pos2(cr.right() - 5.8_f32, cr.bottom() - 5.8_f32);
                                let dr = 2.8_f32;
                                painter.add(egui::Shape::convex_polygon(
                                    vec![
                                        egui::pos2(dc.x, dc.y - dr),
                                        egui::pos2(dc.x + dr, dc.y),
                                        egui::pos2(dc.x, dc.y + dr),
                                        egui::pos2(dc.x - dr, dc.y),
                                    ],
                                    opp_ink,
                                    Stroke::new(0.75_f32, dial_well),
                                ));
                            }
                        }

                        // Cached Flow-Tension Fusion traffic pip (0 String allocs/frame!)
                        let flow_total = pt.flow.total();
                        if flow_total > 0 {
                            let pip_col = if pt.flow.problem_count > 0 {
                                p.ink_on(ASTROLABE_BRASS, fill)
                            } else {
                                p.ink_on(ASTROLABE_SAPPHIRE, fill)
                            };
                            let pc = egui::pos2(cr.left() + 5.0_f32, cr.bottom() - 5.0_f32);
                            if flow_total >= 4 {
                                painter.circle_filled(pc, 3.3_f32, pip_col.gamma_multiply(0.28_f32));
                            }
                            painter.circle_filled(pc, 2.0_f32, pip_col);
                        }
                    }
                }

                if let Some((ia, ib)) = hovered_pair {
                    if let Some(pt) = find_pair(ia, ib) {
                        let sa = &constellation[ia];
                        let sb = &constellation[ib];
                        let mut lines = vec![format!(
                            "{} (E{}) ↔ {} (E{})",
                            sa.name, sa.epoch, sb.name, sb.epoch
                        )];
                        if let Some(l1) = pt.mean_l1 {
                            let cov = if pt.common_axes < pt.total_axes {
                                format!(" · {}/{} common axes", pt.common_axes, pt.total_axes)
                            } else {
                                String::new()
                            };
                            lines.push(format!(
                                "Mean L1 divergence: {l1:.3}/axis · {} opposing axes{cov}",
                                pt.opposing_count
                            ));
                        } else {
                            lines.push(format!(
                                "No common finite output axes (0/{})",
                                pt.total_axes
                            ));
                        }
                        let ab_n = pt.flow.ab_total;
                        let ba_n = pt.flow.ba_total;
                        if ab_n + ba_n > 0 {
                            let probs = pt.flow.problem_count;
                            let prob_str = if probs > 0 {
                                format!(" · ⚠ {probs} problem(s)")
                            } else {
                                String::new()
                            };
                            lines.push(format!(
                                "Recorded flow: {}→{} ({ab_n}) · {}→{} ({ba_n}){prob_str}",
                                sa.name, sb.name, sb.name, sa.name
                            ));
                        }
                        for (_, ax_id, va, vb, diff) in &pt.top_axes {
                            lines.push(format!(
                                "· {}: {} {:+.2} vs {} {:+.2} (Δ {:.2})",
                                title(ax_id),
                                sa.name,
                                va,
                                sb.name,
                                vb,
                                diff
                            ));
                        }
                        lines.push(if active_pair_indices == Some((ia, ib)) {
                            "Click to clear pair spotlight".to_owned()
                        } else {
                            "Click to spotlight this pair across radar & portraits".to_owned()
                        });
                        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(lines.join("\n"));
                    }
                } else if let Some(ri) = hovered_diag {
                    let sr = &constellation[ri];
                    let epoch_note = if sr.e1_ghost.is_some() && sr.epoch > sr.first_epoch {
                        format!("Epoch {} (evolved from E{})", sr.epoch, sr.first_epoch)
                    } else {
                        format!("Epoch {} (origin model)", sr.epoch)
                    };
                    resp.on_hover_text(format!(
                        "{} · {epoch_note}\nSelf-comparison (L1 = 0.00)\nDiagonal cells mark each persona's active model epoch.\nClick any off-diagonal cell to spotlight a pair.",
                        sr.name
                    ));
                }
            });

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0_f32, 2.0_f32);
            ui.label(
                RichText::new("≠ / ◆ opposing axes")
                    .monospace()
                    .size(9.5_f32)
                    .color(brass_ink),
            )
            .on_hover_text("Bottom-right cell mark: number of axes where the pair leans in opposite signs (or faceted brass diamond pip in compact cells).");
            ui.label(
                RichText::new("● flow traffic (brass = issues)")
                    .monospace()
                    .size(9.5_f32)
                    .color(p.ink(ASTROLABE_SAPPHIRE)),
            )
            .on_hover_text("Bottom-left cell dot: recorded inter-persona FlowLedger messages (sapphire = clean, brass = with problems).");
        });

        if !caption.is_empty() {
            ui.add(
                egui::Label::new(
                    RichText::new(caption)
                        .size(11.0_f32)
                        .color(p.muted),
                )
                .wrap(),
            )
            .on_hover_text(caption);
        }

        // Bottom Peak / Active Pair Readout Card (fits inside Observatory vertical height!)
        let display_pair = active_pair_indices
            .and_then(|(ia, ib)| find_pair(ia, ib))
            .or_else(|| peak_pair_idx.and_then(|idx| pairs.get(idx)));
        if let Some(pt) = display_pair {
            let sa = &constellation[pt.a];
            let sb = &constellation[pt.b];
            let is_active = active_pair_indices == Some((pt.a, pt.b));
            let card_edge = if is_active {
                brass_ink.gamma_multiply(0.65_f32)
            } else {
                p.border.gamma_multiply(0.70_f32)
            };
            let card_fill = if is_active {
                p.panel
                    .lerp_to_gamma(brass_ink, if dark { 0.08_f32 } else { 0.055_f32 })
            } else {
                p.field
            };
            let card_gold = p.ink_on(ASTROLABE_BRASS, card_fill);
            let card_teal = p.ink_on(TEAL, card_fill);
            let card_accent = p.ink_on(theme::ACCENT, card_fill);
            let card_text = p.ink_on(p.text, card_fill);
            let card_muted = p.ink_on(p.muted, card_fill);
            egui::Frame::new()
                .fill(card_fill)
                .stroke(Stroke::new(1.0_f32, card_edge))
                .corner_radius(6)
                .inner_margin(egui::Margin::symmetric(8, 4))
                .show(ui, |ui| {
                    ui.set_min_width((ui.available_width() - 2.0_f32).max(0.0_f32));
                    ui.spacing_mut().item_spacing.y = 2.0_f32;
                    let hdr = ui
                        .horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 2.0_f32);
                            ui.add(
                                egui::Label::new(
                                    design::mono_bold(
                                        if is_active { "SPOTLIGHT" } else { "PEAK" },
                                        10.0_f32,
                                    )
                                    .color(if is_active { card_gold } else { card_muted }),
                                )
                                .wrap_mode(egui::TextWrapMode::Extend)
                                .selectable(false),
                            );
                            ui.add(
                                egui::Label::new(
                                    design::semibold(excerpt(sa.name, 12), 11.0_f32)
                                        .color(p.ink_on(sa.hue, card_fill)),
                                )
                                .wrap_mode(egui::TextWrapMode::Extend)
                                .selectable(false),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new("↔").size(10.5_f32).color(card_muted),
                                )
                                .wrap_mode(egui::TextWrapMode::Extend)
                                .selectable(false),
                            );
                            ui.add(
                                egui::Label::new(
                                    design::semibold(excerpt(sb.name, 12), 11.0_f32)
                                        .color(p.ink_on(sb.hue, card_fill)),
                                )
                                .wrap_mode(egui::TextWrapMode::Extend)
                                .selectable(false),
                            );
                            let l1_badge = match pt.mean_l1 {
                                Some(l1) => format!("L1 {l1:.2}"),
                                None => "L1 —".to_owned(),
                            };
                            ui.add(
                                egui::Label::new(
                                    design::mono_bold(l1_badge, 10.5_f32).color(if is_active {
                                        card_gold
                                    } else if pt.mean_l1.is_some() {
                                        card_teal
                                    } else {
                                        card_muted
                                    }),
                                )
                                .wrap_mode(egui::TextWrapMode::Extend)
                                .selectable(false),
                            );
                        })
                        .response;
                    let hdr_hit = ui
                        .interact(
                            hdr.rect,
                            ui.id().with(("tension-peak-hdr", pt.a, pt.b)),
                            egui::Sense::click(),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(if is_active {
                            "Click to clear pair spotlight"
                        } else {
                            "Click to spotlight this pair across radar & portraits"
                        });
                    if hdr_hit.clicked() {
                        if is_active {
                            *next_pair_action = Some(None);
                        } else {
                            *next_pair_action = Some(Some(canonical_pair(sa.owner, sb.owner)));
                            if let Some((top_ax_idx, _, _, _, _)) = pt.top_axes.first() {
                                *focus = *top_ax_idx;
                            }
                        }
                    }

                    let shown_axes = if m <= 3 { 2 } else { 1 };
                    for (ax_idx, ax_id, va, vb, diff) in pt.top_axes.iter().take(shown_axes) {
                        let ax_idx = *ax_idx;
                        let va = *va;
                        let vb = *vb;
                        let diff = *diff;
                        let is_ax_focus = *focus == ax_idx;
                        let ax_row = ui
                            .horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0_f32;
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(title(ax_id))
                                            .size(10.5_f32)
                                            .color(if is_ax_focus {
                                                card_accent
                                            } else {
                                                card_text
                                            }),
                                    )
                                    .truncate()
                                    .selectable(false),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0_f32;
                                        ui.add(
                                            egui::Label::new(
                                                design::mono_bold(format!("Δ{diff:.2}"), 10.0_f32)
                                                    .color(if va * vb < 0.0_f64 {
                                                        card_gold
                                                    } else {
                                                        card_teal
                                                    }),
                                            )
                                            .wrap_mode(egui::TextWrapMode::Extend)
                                            .selectable(false),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(format!("{va:+.2} / {vb:+.2}"))
                                                    .monospace()
                                                    .size(10.0_f32)
                                                    .color(card_muted),
                                            )
                                            .wrap_mode(egui::TextWrapMode::Extend)
                                            .selectable(false),
                                        );
                                    },
                                );
                            })
                            .response;
                        if ui
                            .interact(
                                ax_row.rect,
                                ui.id().with(("tension-pair-axis", ax_idx)),
                                egui::Sense::click(),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(format!(
                                "{}: {} {:+.3} vs {} {:+.3} (Δ {:.3})\nClick to spotlight axis",
                                title(ax_id),
                                sa.name,
                                va,
                                sb.name,
                                vb,
                                diff
                            ))
                            .clicked()
                        {
                            *focus = ax_idx;
                        }
                    }
                });
        }
    });
    hovered_pair_owners
}
