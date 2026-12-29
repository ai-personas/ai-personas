//! Ensemble Constellation Observatory radar canvas, identity chips, and auto-probe badge.
use super::super::radar::{
    layout_radar_perimeter_labels, radar_axis_code, radar_dir, vernier_dirs_36, RADAR_ZERO_RATIO,
};
use super::super::{
    counted, design, theme, widgets, Color32, FeatureContract, FontId, RichText, Stroke, Ui,
};
use super::Values;
use eframe::egui;

pub(super) const ASTROLABE_BRASS: Color32 = Color32::from_rgb(212, 168, 92);
pub(super) const ASTROLABE_AMETHYST: Color32 = Color32::from_rgb(176, 138, 232);
pub(super) const ASTROLABE_SAPPHIRE: Color32 = Color32::from_rgb(106, 158, 236);
pub(super) const ASTROLABE_CRIMSON: Color32 = Color32::from_rgb(224, 96, 108);

#[derive(Clone, Copy)]
pub(super) struct ConstellationShift {
    pub(super) axis_idx: usize,
    pub(super) v1: f64,
    pub(super) vn: f64,
    pub(super) reversed: bool,
}

pub(super) struct ConstellationSeries<'a> {
    pub(super) owner: &'a str,
    pub(super) name: &'a str,
    pub(super) hue: Color32,
    pub(super) epoch: u64,
    pub(super) first_epoch: u64,
    pub(super) evolved: bool,
    pub(super) values: &'a Values,
    pub(super) e1_ghost: Option<&'a Values>,
    pub(super) shifts: Vec<ConstellationShift>,
}

/// Atomic high-contrast pill labelling an auto-selected high-divergence probe
/// directly at the point of reading without altering Situation preset labels.
pub(super) fn paint_auto_probe_badge(ui: &mut Ui, preset_label: &str) {
    let p = theme::palette(ui);
    let tint = p.ink(p.amber);
    let fill = tint.gamma_multiply(0.12_f32);
    let ink = p.ink_on(p.amber, fill);
    let galley = egui::WidgetText::from(
        design::semibold("Auto-selected probe", 12.0_f32).color(ink),
    )
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Small,
    );
    let pad = egui::vec2(6.0_f32, 2.0_f32);
    let size = egui::vec2(
        galley.size().x.ceil() + pad.x * 2.0_f32,
        galley.size().y.ceil() + pad.y * 2.0_f32,
    );
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter().rect(
        rect,
        6.0_f32,
        fill,
        Stroke::new(0.75_f32, tint.gamma_multiply(0.36_f32)),
        egui::StrokeKind::Inside,
    );
    ui.painter().galley(
        egui::pos2(
            rect.left() + pad.x,
            rect.center().y - galley.size().y * 0.5_f32,
        ),
        galley,
        ink,
    );
    resp.on_hover_text(format!(
        "Auto-selected high-divergence probe ({preset_label})\nPicked on open because the All unknown baseline had Δ 0.00 for evolved models.\nClick All unknown in the Situation bar anytime to inspect the baseline."
    ));
}

/// Painted Observatory Identity Chip showing each persona's constellation sigil,
/// epoch state, and polarity-reversal count with zero fabrication.
pub(super) fn paint_observatory_identity_chip(
    ui: &mut Ui,
    s: &ConstellationSeries<'_>,
    pair_member: Option<bool>,
) -> bool {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let dimmed = pair_member == Some(false);
    let highlighted = pair_member == Some(true);
    let raw_ink = p.ink(s.hue);
    let rev_count = s.shifts.iter().filter(|sh| sh.reversed).count();
    let has_ghost = s.e1_ghost.is_some();

    let fill = p.panel.lerp_to_gamma(
        raw_ink,
        if highlighted {
            if dark { 0.16_f32 } else { 0.10_f32 }
        } else if dimmed {
            0.03_f32
        } else if dark {
            0.11_f32
        } else {
            0.065_f32
        },
    );
    let ink = if dimmed {
        p.ink_on(p.muted, fill)
    } else {
        p.ink_on(s.hue, fill)
    };
    let tag_ink = p.ink_on(p.muted, fill);
    let rev_ink = if dimmed {
        p.ink_on(p.muted, fill)
    } else {
        p.ink_on(p.amber, fill)
    };
    let edge = if highlighted {
        raw_ink.gamma_multiply(if dark { 0.80_f32 } else { 0.70_f32 })
    } else if dimmed {
        p.border.gamma_multiply(0.55_f32)
    } else {
        raw_ink.gamma_multiply(if dark { 0.46_f32 } else { 0.38_f32 })
    };

    let hover = if has_ghost {
        if s.shifts.is_empty() {
            format!(
                "{} · E{} → E{}\nDistinct package from E1 · no output shift on this situation",
                s.name, s.first_epoch, s.epoch
            )
        } else if rev_count > 0 {
            format!(
                "{} · E{} → E{}\n{} shifted · {} reversed sign · dashed contour shows E{}",
                s.name,
                s.first_epoch,
                s.epoch,
                counted(s.shifts.len() as u64, "axis", "axes"),
                counted(rev_count as u64, "axis", "axes"),
                s.first_epoch
            )
        } else {
            format!(
                "{} · E{} → E{}\n{} shifted · dashed contour shows E{}",
                s.name,
                s.first_epoch,
                s.epoch,
                counted(s.shifts.len() as u64, "axis", "axes"),
                s.first_epoch
            )
        }
    } else if s.evolved {
        format!(
            "{} · Epoch {}\nSame package as E{} (rolled back)",
            s.name, s.epoch, s.first_epoch
        )
    } else {
        format!("{} · Epoch {}\nOrigin model", s.name, s.epoch)
    };

    let resp = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.95_f32, edge))
        .corner_radius(10)
        .inner_margin(egui::Margin::symmetric(7, 2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0_f32;
                let (swatch_rect, _) =
                    ui.allocate_exact_size(egui::vec2(12.0_f32, 12.0_f32), egui::Sense::hover());
                let painter = ui.painter();
                let c = swatch_rect.center();
                if has_ghost {
                    widgets::paint_dashed_circle(
                        painter,
                        c,
                        5.1_f32,
                        Stroke::new(0.95_f32, ink.gamma_multiply(0.72_f32)),
                        8,
                    );
                    painter.circle_filled(c, 3.3_f32, ink.gamma_multiply(0.24_f32));
                    painter.circle_filled(c, 2.3_f32, ink);
                } else {
                    painter.circle_stroke(
                        c,
                        4.8_f32,
                        Stroke::new(0.95_f32, ink.gamma_multiply(0.55_f32)),
                    );
                    painter.circle_filled(c, 2.6_f32, ink);
                }
                ui.add(
                    egui::Label::new(design::semibold(s.name, 11.5_f32).color(ink))
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .selectable(false),
                );
                let epoch_tag = if has_ghost {
                    format!("E{}→E{}", s.first_epoch, s.epoch)
                } else {
                    format!("E{}", s.epoch)
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(epoch_tag)
                            .monospace()
                            .size(10.0_f32)
                            .color(tag_ink),
                    )
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .selectable(false),
                );
                if rev_count > 0 {
                    ui.add(
                        egui::Label::new(
                            design::mono_bold(format!("↔{rev_count}"), 10.0_f32).color(rev_ink),
                        )
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .selectable(false),
                    );
                }
            });
        })
        .response
        .on_hover_text(hover);
    ui.rect_contains_pointer(resp.rect)
}

/// 8-Layer Ensemble Constellation Observatory painted with vector instrumentation
/// and GPU `egui::Mesh` radial-gradient faceted polygons with honest missing-axis gaps.
#[allow(clippy::too_many_arguments)]
pub(super) fn paint_constellation_observatory(
    painter: &egui::Painter,
    rect: egui::Rect,
    center: egui::Pos2,
    radius: f32,
    contract: &FeatureContract,
    constellation: &[ConstellationSeries<'_>],
    reversed_axes: &[bool],
    active_pair: Option<(usize, usize)>,
    hovered_persona: Option<usize>,
    opposition_axis_idx: Option<usize>,
    focus: usize,
    hover_axis: Option<usize>,
    p: theme::Palette,
    dark: bool,
) {
    let n = contract.outputs.len();
    if n == 0
        || !(rect.width() > 12.0_f32
            && rect.height() > 12.0_f32
            && radius.is_finite()
            && radius > 0.0_f32
            && center.x.is_finite()
            && center.y.is_finite())
    {
        return;
    }
    let focus_idx = focus.min(n.saturating_sub(1));
    let accent_ink = p.ink(theme::ACCENT);
    let brass_ink = p.ink(ASTROLABE_BRASS);
    let amethyst_ink = p.ink(ASTROLABE_AMETHYST);
    let sapphire_ink = p.ink(ASTROLABE_SAPPHIRE);
    let rev_ink = brass_ink;

    // ── Layer 1: Nocturnal Atelier observatory plate + recessed sapphire/brass astrolabe well ──
    let plate_fill = if dark { p.field } else { p.canvas };
    let dial_well = p.plinth;
    let plate_border = if dark {
        p.border.lerp_to_gamma(amethyst_ink, 0.16_f32)
    } else {
        p.border.lerp_to_gamma(p.muted, 0.60_f32)
    };
    painter.rect_filled(rect, 8.0_f32, plate_fill);
    painter.rect_stroke(
        rect,
        8.0_f32,
        Stroke::new(1.0_f32, plate_border),
        egui::StrokeKind::Inside,
    );
    design::specimen_card_chrome(painter, rect, 8.0_f32, None, p, dark);
    painter.circle_filled(center, radius + 3.5_f32, dial_well);
    // Subtle sapphire inner meridian tint separates negative (−1..0) from positive (0..+1) field
    painter.circle_filled(
        center,
        radius * RADAR_ZERO_RATIO,
        sapphire_ink.gamma_multiply(if dark { 0.055_f32 } else { 0.04_f32 }),
    );
    // Outer antique-brass astrolabe bezel ring
    painter.circle_stroke(
        center,
        radius + 3.2_f32,
        Stroke::new(
            0.85_f32,
            brass_ink.gamma_multiply(if dark { 0.34_f32 } else { 0.72_f32 }),
        ),
    );

    let dir_for = |i: usize| -> egui::Vec2 { radar_dir(i, n) };
    let norm_for = |val: f64| -> f32 {
        let clamped = if val.is_finite() {
            (val as f32).clamp(-1.0_f32, 1.0_f32)
        } else {
            0.0_f32
        };
        (clamped + 1.0_f32) * 0.5_f32
    };
    let point_for = |i: usize, val: f64| -> egui::Pos2 {
        let r = radius * (0.14_f32 + 0.86_f32 * norm_for(val));
        center + dir_for(i) * r
    };

    // ── Layer 2: 5 calibrated rings + sapphire dashed 0.0 meridian + brass vernier ticks ──
    let spoke_stroke = Stroke::new(
        0.65_f32,
        sapphire_ink.gamma_multiply(if dark { 0.22_f32 } else { 0.70_f32 }),
    );
    for i in 0..n {
        let dir = dir_for(i);
        painter.line_segment(
            [center + dir * (radius * 0.14_f32), center + dir * radius],
            spoke_stroke,
        );
    }

    let ring_stroke = Stroke::new(
        0.65_f32,
        sapphire_ink.gamma_multiply(if dark { 0.20_f32 } else { 0.70_f32 }),
    );
    let rim_stroke = Stroke::new(
        1.15_f32,
        brass_ink.gamma_multiply(if dark { 0.54_f32 } else { 0.72_f32 }),
    );
    for ratio in [0.14_f32, 0.355_f32, 0.785_f32] {
        painter.circle_stroke(center, radius * ratio, ring_stroke);
    }
    painter.circle_stroke(center, radius, rim_stroke);

    let zero_ring_stroke = Stroke::new(
        1.1_f32,
        sapphire_ink.gamma_multiply(if dark { 0.64_f32 } else { 0.76_f32 }),
    );
    widgets::paint_dashed_circle(
        painter,
        center,
        radius * RADAR_ZERO_RATIO,
        zero_ring_stroke,
        36,
    );

    // 36 calibrated vernier rim ticks (every 10°; every 3rd aligns with an axis spoke)
    let major_tick = Stroke::new(
        1.05_f32,
        brass_ink.gamma_multiply(if dark { 0.76_f32 } else { 0.72_f32 }),
    );
    let minor_tick = Stroke::new(
        0.7_f32,
        sapphire_ink.gamma_multiply(if dark { 0.34_f32 } else { 0.70_f32 }),
    );
    for (t, &dir) in vernier_dirs_36().iter().enumerate() {
        if t % 3 == 0 {
            painter.line_segment(
                [center + dir * radius, center + dir * (radius + 4.0_f32)],
                major_tick,
            );
        } else {
            painter.line_segment(
                [
                    center + dir * (radius - 1.5_f32),
                    center + dir * (radius + 1.8_f32),
                ],
                minor_tick,
            );
        }
    }

    // Precompute chosen coordinates strictly over finite axes (zero synthetic 0.0 substitution).
    type ObservatorySeriesPts = (Color32, Vec<Option<f64>>, Vec<Option<egui::Pos2>>);
    let series_pts: Vec<ObservatorySeriesPts> = constellation
        .iter()
        .map(|s| {
            let ink = p.ink(s.hue);
            let vals: Vec<Option<f64>> = contract
                .outputs
                .iter()
                .map(|a| s.values.get(&a.id).copied().filter(|v| v.is_finite()))
                .collect();
            let pts: Vec<Option<egui::Pos2>> = vals
                .iter()
                .enumerate()
                .map(|(i, v)| v.map(|val| point_for(i, val)))
                .collect();
            (ink, vals, pts)
        })
        .collect();

    // Smoothly cap dense Observatory overlays when >8 personas exist: keep spotlighted
    // personas or the top-K most distinctive (plus focus extremes) vivid, fading the rest.
    const DENSE_CAP_THRESHOLD: usize = 8;
    const TOP_K_VIVID: usize = 6;
    let dense_cap_active =
        constellation.len() > DENSE_CAP_THRESHOLD && hovered_persona.is_none() && active_pair.is_none();
    let vivid_mask: Vec<bool> = if dense_cap_active {
        let mut mask = vec![false; constellation.len()];
        let mut selected_count = 0usize;
        // Ensure extreme holders on the focused spotlight spoke stay vivid
        let mut focus_min: Option<(usize, f64)> = None;
        let mut focus_max: Option<(usize, f64)> = None;
        for (si, (_, vals, _)) in series_pts.iter().enumerate() {
            if let Some(Some(v)) = vals.get(focus_idx) {
                if focus_min.is_none_or(|(_, mv)| *v < mv) {
                    focus_min = Some((si, *v));
                }
                if focus_max.is_none_or(|(_, mv)| *v > mv) {
                    focus_max = Some((si, *v));
                }
            }
        }
        for ext in [focus_max, focus_min].into_iter().flatten() {
            if !mask[ext.0] && selected_count < TOP_K_VIVID {
                mask[ext.0] = true;
                selected_count += 1;
            }
        }
        let mut ranked: Vec<(usize, bool, f64)> = constellation
            .iter()
            .enumerate()
            .map(|(si, s)| {
                let shift_score: f64 = s.shifts.iter().map(|sh| (sh.vn - sh.v1).abs()).sum();
                let amp_score: f64 = series_pts[si]
                    .1
                    .iter()
                    .flatten()
                    .map(|v| v.abs())
                    .sum();
                (si, s.e1_ghost.is_some() && !s.shifts.is_empty(), shift_score * 2.0 + amp_score)
            })
            .collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.total_cmp(&a.2)));
        for (si, _, _) in ranked {
            if selected_count >= TOP_K_VIVID {
                break;
            }
            if !mask[si] {
                mask[si] = true;
                selected_count += 1;
            }
        }
        mask
    } else {
        vec![true; constellation.len()]
    };

    // ── Layer 3: Epoch 1 Dashed Ghost Contours (ONLY when E > E1 && distinct package) ──
    let is_dimmed = |si: usize| -> bool {
        if let Some(hi) = hovered_persona {
            si != hi
        } else if let Some((a, b)) = active_pair {
            si != a && si != b
        } else if dense_cap_active {
            !vivid_mask.get(si).copied().unwrap_or(false)
        } else {
            false
        }
    };
    for (si, s) in constellation.iter().enumerate() {
        let Some(ghost) = s.e1_ghost else {
            continue;
        };
        let dim_mult = if is_dimmed(si) { 0.28_f32 } else { 1.0_f32 };
        let (ink, cur_vals, _) = &series_pts[si];
        let e1_vals: Vec<Option<f64>> = contract
            .outputs
            .iter()
            .map(|a| ghost.get(&a.id).copied().filter(|v| v.is_finite()))
            .collect();
        let e1_pts: Vec<Option<egui::Pos2>> = e1_vals
            .iter()
            .enumerate()
            .map(|(i, v)| v.map(|val| point_for(i, val)))
            .collect();
        if e1_pts.iter().filter(|p| p.is_some()).count() >= 2 {
            let ghost_stroke = Stroke::new(
                1.15_f32,
                ink.gamma_multiply((if dark { 0.56_f32 } else { 0.72_f32 }) * dim_mult),
            );
            for i in 0..n {
                let next = (i + 1) % n;
                if let (Some(pa), Some(pb)) = (e1_pts[i], e1_pts[next]) {
                    painter.extend(egui::Shape::dashed_line(&[pa, pb], ghost_stroke, 3.5_f32, 2.5_f32));
                }
            }
            for i in 0..n {
                if let (Some(pt), Some(v1), Some(vn)) = (e1_pts[i], e1_vals[i], cur_vals[i]) {
                    if (vn - v1).abs() >= 1e-4_f64 {
                        painter.circle_filled(pt, 1.8_f32, dial_well);
                        painter.circle_stroke(
                            pt,
                            1.8_f32,
                            Stroke::new(
                                0.95_f32,
                                ink.gamma_multiply(
                                    (if dark { 0.62_f32 } else { 0.74_f32 }) * dim_mult,
                                ),
                            ),
                        );
                    }
                }
            }
        }
    }

    // ── Layer 4: GPU egui::Mesh radial-gradient polygons + contour with honest dashed gaps ──
    let vivid_count = (0..constellation.len()).filter(|&si| !is_dimmed(si)).count();
    let density = (2.0_f32 / (vivid_count.max(2) as f32)).sqrt();
    let draw_order: Vec<usize> = (0..series_pts.len())
        .filter(|&si| is_dimmed(si))
        .chain((0..series_pts.len()).filter(|&si| !is_dimmed(si)))
        .collect();
    for &si in &draw_order {
        let (ink, vals, pts) = &series_pts[si];
        let dimmed = is_dimmed(si);
        let single_focus = hovered_persona == Some(si);
        let mesh_mult = if dimmed {
            if dense_cap_active { 0.14_f32 } else { 0.20_f32 }
        } else if single_focus {
            1.28_f32
        } else {
            1.0_f32
        };
        let line_mult = if dimmed {
            if dense_cap_active { 0.20_f32 } else { 0.24_f32 }
        } else {
            1.0_f32
        };
        let line_w = if single_focus {
            2.35_f32
        } else if active_pair.is_some() && !dimmed {
            2.15_f32
        } else if dimmed {
            1.05_f32
        } else {
            1.85_f32
        };
        let valid_indices: Vec<usize> = pts
            .iter()
            .enumerate()
            .filter_map(|(i, pt)| pt.map(|_| i))
            .collect();
        if valid_indices.len() >= 2 {
            let mut mesh = egui::Mesh::default();
            let center_alpha = if dark { 0.045_f32 } else { 0.035_f32 } * density * mesh_mult;
            mesh.colored_vertex(center, ink.gamma_multiply(center_alpha));
            let mut vmap = vec![0u32; n];
            for &idx in &valid_indices {
                if let (Some(pt), Some(val)) = (pts[idx], vals[idx]) {
                    let norm = norm_for(val);
                    let rim_alpha = if dark {
                        0.13_f32 + 0.14_f32 * norm
                    } else {
                        0.095_f32 + 0.115_f32 * norm
                    } * density
                        * mesh_mult;
                    vmap[idx] = mesh.vertices.len() as u32;
                    mesh.colored_vertex(pt, ink.gamma_multiply(rim_alpha));
                }
            }
            for i in 0..n {
                let next = (i + 1) % n;
                if pts[i].is_some() && pts[next].is_some() {
                    mesh.add_triangle(0, vmap[i], vmap[next]);
                }
            }
            if !mesh.indices.is_empty() {
                painter.add(mesh);
            }

            let halo_stroke = Stroke::new(
                if single_focus { 4.2_f32 } else { 3.0_f32 },
                ink.gamma_multiply(if single_focus {
                    if dark { 0.24_f32 } else { 0.16_f32 }
                } else if dark {
                    0.15_f32
                } else {
                    0.10_f32
                }),
            );
            let core_stroke = Stroke::new(line_w, ink.gamma_multiply(line_mult));
            let gap_stroke = Stroke::new(1.0_f32, ink.gamma_multiply(0.32_f32 * line_mult));
            for k in 0..valid_indices.len() {
                let i0 = valid_indices[k];
                let i1 = valid_indices[(k + 1) % valid_indices.len()];
                let (Some(p0), Some(p1)) = (pts[i0], pts[i1]) else {
                    continue;
                };
                if (i0 + 1) % n == i1 {
                    if !dimmed {
                        painter.line_segment([p0, p1], halo_stroke);
                    }
                    painter.line_segment([p0, p1], core_stroke);
                } else {
                    painter.extend(egui::Shape::dashed_line(&[p0, p1], gap_stroke, 2.5_f32, 3.2_f32));
                }
            }
        }
    }

    // ── Layer 4.5: Dashed Opposition Chord + Crisp `≠` Clash Diamond on Peak Divergence Axis ──
    if hovered_persona.is_none() {
        if let (Some((ia, ib)), Some(op_ax)) = (active_pair, opposition_axis_idx) {
            if ia < series_pts.len() && ib < series_pts.len() && op_ax < n {
                if let (Some(pa), Some(pb)) = (series_pts[ia].2[op_ax], series_pts[ib].2[op_ax]) {
                    let chord_len = pa.distance(pb);
                    if chord_len >= 4.0_f32 {
                        painter.line_segment(
                            [pa, pb],
                            Stroke::new(
                                4.4_f32,
                                brass_ink.gamma_multiply(if dark { 0.26_f32 } else { 0.18_f32 }),
                            ),
                        );
                        painter.extend(egui::Shape::dashed_line(
                            &[pa, pb],
                            Stroke::new(1.8_f32, brass_ink),
                            4.0_f32,
                            2.5_f32,
                        ));
                        for end in [pa, pb] {
                            let r = 3.5_f32;
                            painter.add(egui::Shape::convex_polygon(
                                vec![
                                    egui::pos2(end.x, end.y - r),
                                    egui::pos2(end.x + r, end.y),
                                    egui::pos2(end.x, end.y + r),
                                    egui::pos2(end.x - r, end.y),
                                ],
                                dial_well,
                                Stroke::new(1.3_f32, brass_ink),
                            ));
                        }
                        if chord_len >= 18.0_f32 {
                            let mid = pa.lerp(pb, 0.5_f32);
                            let dr = 7.4_f32;
                            painter.add(egui::Shape::convex_polygon(
                                vec![
                                    egui::pos2(mid.x, mid.y - dr - 1.5_f32),
                                    egui::pos2(mid.x + dr + 1.5_f32, mid.y),
                                    egui::pos2(mid.x, mid.y + dr + 1.5_f32),
                                    egui::pos2(mid.x - dr - 1.5_f32, mid.y),
                                ],
                                amethyst_ink.gamma_multiply(if dark { 0.24_f32 } else { 0.16_f32 }),
                                Stroke::NONE,
                            ));
                            painter.add(egui::Shape::convex_polygon(
                                vec![
                                    egui::pos2(mid.x, mid.y - dr),
                                    egui::pos2(mid.x + dr, mid.y),
                                    egui::pos2(mid.x, mid.y + dr),
                                    egui::pos2(mid.x - dr, mid.y),
                                ],
                                dial_well,
                                Stroke::new(1.25_f32, brass_ink),
                            ));
                            painter.text(
                                mid,
                                egui::Align2::CENTER_CENTER,
                                "≠",
                                FontId::monospace(9.5_f32),
                                brass_ink,
                            );
                        }
                    }
                }
            }
        }
    }

    // ── Layer 5: Curved Bezier E1 → Current Trajectory Arrows on top 2–4 highest-|Δ| axes ──
    let max_traj = if hovered_persona.is_some() {
        4usize
    } else if active_pair.is_some() {
        3usize
    } else {
        2usize
    };
    for (si, s) in constellation.iter().enumerate() {
        if s.e1_ghost.is_none() || s.epoch <= s.first_epoch || is_dimmed(si) {
            continue;
        }
        let series_ink = p.ink(s.hue);
        let mut ranked_shifts: Vec<ConstellationShift> = s
            .shifts
            .iter()
            .copied()
            .filter(|sh| sh.axis_idx < n && sh.v1.is_finite() && sh.vn.is_finite())
            .collect();
        ranked_shifts.sort_by(|a, b| {
            b.reversed
                .cmp(&a.reversed)
                .then_with(|| (b.vn - b.v1).abs().total_cmp(&(a.vn - a.v1).abs()))
        });
        for sh in ranked_shifts.into_iter().take(max_traj) {
            let from = point_for(sh.axis_idx, sh.v1);
            let to = point_for(sh.axis_idx, sh.vn);
            let is_rev = sh.reversed || (sh.v1 * sh.vn < 0.0_f64);
            let arrow_col = if is_rev { rev_ink } else { series_ink };

            // Hollow origin halo at E1 coordinate
            painter.circle_filled(from, 3.4_f32, arrow_col.gamma_multiply(0.22_f32));
            painter.circle_filled(from, 2.0_f32, dial_well);
            painter.circle_stroke(from, 2.0_f32, Stroke::new(1.2_f32, arrow_col));

            if is_rev {
                // Polarity-reversal halo on destination + 0.0 meridian crossing marker
                let zero_pt = center + dir_for(sh.axis_idx) * (radius * RADAR_ZERO_RATIO);
                painter.circle_filled(zero_pt, 1.8_f32, rev_ink);
                painter.circle_filled(
                    to,
                    6.4_f32,
                    rev_ink.gamma_multiply(if dark { 0.24_f32 } else { 0.16_f32 }),
                );
                painter.circle_stroke(to, 4.4_f32, Stroke::new(1.25_f32, rev_ink));
            }

            let delta_vec = to - from;
            let len = delta_vec.length();
            if len >= 5.0_f32 {
                let spoke_dir = dir_for(sh.axis_idx);
                let perp = egui::vec2(-spoke_dir.y, spoke_dir.x);
                let side = if sh.vn >= sh.v1 { 1.0_f32 } else { -1.0_f32 };
                let bow = (len * 0.36_f32).clamp(7.0_f32, 18.0_f32) * side;
                let c1 = from + delta_vec * 0.33_f32 + perp * bow;
                let c2 = from + delta_vec * 0.67_f32 + perp * bow;

                const STEPS: usize = 14;
                let mut curve_pts = Vec::with_capacity(STEPS + 1);
                for st in 0..=STEPS {
                    let t = st as f32 / STEPS as f32;
                    let u = 1.0_f32 - t;
                    let x = u * u * u * from.x
                        + 3.0_f32 * u * u * t * c1.x
                        + 3.0_f32 * u * t * t * c2.x
                        + t * t * t * to.x;
                    let y = u * u * u * from.y
                        + 3.0_f32 * u * u * t * c1.y
                        + 3.0_f32 * u * t * t * c2.y
                        + t * t * t * to.y;
                    curve_pts.push(egui::pos2(x, y));
                }
                painter.add(egui::Shape::line(
                    curve_pts.clone(),
                    Stroke::new(2.8_f32, dial_well.gamma_multiply(0.72_f32)),
                ));
                let traj_w = if hovered_persona == Some(si) {
                    if is_rev { 2.0_f32 } else { 1.75_f32 }
                } else if is_rev {
                    1.6_f32
                } else {
                    1.35_f32
                };
                painter.add(egui::Shape::line(curve_pts, Stroke::new(traj_w, arrow_col)));

                // Tangent-aligned arrowhead arriving at `to`
                let end_tang = to - c2;
                let tlen = end_tang.length();
                if tlen > 1e-4_f32 {
                    let tdir = end_tang / tlen;
                    let tperp = egui::vec2(-tdir.y, tdir.x);
                    let tip = to - tdir * 2.4_f32;
                    let head_len = 5.4_f32.min(len * 0.44_f32);
                    let head_w = 2.8_f32;
                    let wing_l = tip - tdir * head_len + tperp * head_w;
                    let wing_r = tip - tdir * head_len - tperp * head_w;
                    painter.add(egui::Shape::convex_polygon(
                        vec![tip, wing_l, wing_r],
                        arrow_col,
                        Stroke::NONE,
                    ));
                }
            }
        }
    }

    // ── Layer 6: Glowing constellation vertex beads ──
    let glint_col = if dark {
        Color32::from_rgba_unmultiplied(255, 252, 246, 195)
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 190)
    };
    for &si in &draw_order {
        let (ink, _, pts) = &series_pts[si];
        let dimmed = is_dimmed(si);
        for (i, pt_opt) in pts.iter().enumerate() {
            let Some(&pt) = pt_opt.as_ref() else {
                continue;
            };
            if dimmed {
                painter.circle_filled(pt, 1.6_f32, ink.gamma_multiply(0.30_f32));
                continue;
            }
            let is_focus = i == focus_idx;
            let halo_r = if is_focus { 5.0_f32 } else { 3.6_f32 };
            let cut_r = if is_focus { 3.5_f32 } else { 2.7_f32 };
            let core_r = if is_focus { 2.8_f32 } else { 2.1_f32 };
            painter.circle_filled(
                pt,
                halo_r,
                ink.gamma_multiply(if dark { 0.28_f32 } else { 0.20_f32 }),
            );
            painter.circle_filled(pt, cut_r, dial_well);
            painter.circle_filled(pt, core_r, *ink);
            painter.circle_filled(
                pt + egui::vec2(-0.55_f32, -0.55_f32),
                0.75_f32,
                glint_col,
            );
        }
    }

    // ── Layer 7: Synchronized spotlight spoke + hover preview spoke + center pivot ──
    if let Some(h_idx) = hover_axis.filter(|&i| i != focus_idx && i < n) {
        let h_dir = dir_for(h_idx);
        let h_rim = center + h_dir * radius;
        painter.line_segment(
            [center, center + h_dir * (radius + 3.5_f32)],
            Stroke::new(1.1_f32, p.muted.gamma_multiply(0.70_f32)),
        );
        painter.circle_stroke(h_rim, 2.5_f32, Stroke::new(1.0_f32, p.muted));
    }

    let focus_dir = dir_for(focus_idx);
    let focus_rim = center + focus_dir * radius;
    let focus_tip = center + focus_dir * (radius + 4.5_f32);
    painter.line_segment(
        [center, focus_tip],
        Stroke::new(3.6_f32, accent_ink.gamma_multiply(0.18_f32)),
    );
    painter.line_segment([center, focus_tip], Stroke::new(1.55_f32, accent_ink));
    painter.circle_filled(focus_rim, 2.5_f32, dial_well);
    painter.circle_stroke(focus_rim, 2.8_f32, Stroke::new(1.35_f32, accent_ink));
    for (si, (_, _, pts)) in series_pts.iter().enumerate() {
        if is_dimmed(si) {
            continue;
        }
        if let Some(Some(pt)) = pts.get(focus_idx) {
            painter.circle_stroke(
                *pt,
                4.8_f32,
                Stroke::new(1.15_f32, accent_ink.gamma_multiply(0.85_f32)),
            );
        }
    }
    painter.circle_filled(center, 3.0_f32, dial_well);
    painter.circle_stroke(
        center,
        3.0_f32,
        Stroke::new(1.1_f32, brass_ink.gamma_multiply(0.85_f32)),
    );
    painter.circle_filled(center, 1.45_f32, amethyst_ink);

    // ── Layer 7.5: Quiet off-spoke "0" and "+1" scale pills in opposite lower diagonal quadrants ──
    // Opposite lower diagonal quadrants (135° vs 45°) guarantee "0" and "+1" never collide
    // at any radius and stay clear of both the 12 o'clock spotlight spoke and rim labels.
    let paint_meridian_tag = |angle_deg: f32, r_pos: f32, text: &str| {
        let (sin_a, cos_a) = angle_deg.to_radians().sin_cos();
        let pos = center + egui::vec2(cos_a, sin_a) * r_pos;
        let tag_col = p.ink_on(p.muted, dial_well);
        let g = painter.layout_no_wrap(text.to_owned(), FontId::monospace(8.5_f32), tag_col);
        let sz = g.size();
        let pill = egui::Rect::from_center_size(pos, sz + egui::vec2(5.0_f32, 2.0_f32));
        painter.rect(
            pill,
            3.5_f32,
            Color32::from_rgba_unmultiplied(dial_well.r(), dial_well.g(), dial_well.b(), 236),
            Stroke::new(
                0.65_f32,
                if dark {
                    p.border.gamma_multiply(0.55_f32)
                } else {
                    p.border.lerp_to_gamma(p.muted, 0.64_f32)
                },
            ),
            egui::StrokeKind::Inside,
        );
        painter.galley(
            egui::pos2(pos.x - sz.x * 0.5_f32, pos.y - sz.y * 0.5_f32),
            g,
            tag_col,
        );
    };
    paint_meridian_tag(135.0_f32, radius * RADAR_ZERO_RATIO, "0");
    paint_meridian_tag(45.0_f32, radius - 7.5_f32, "+1");

    // ── Layer 8: 12 calibrated rim axis-code labels with guaranteed clearance over ticks & clash diamonds ──
    let safe_bounds = rect.shrink2(egui::vec2(6.0_f32, 4.0_f32));
    let mut prepared_labels = Vec::with_capacity(n);
    let mut layout_items = Vec::with_capacity(n);
    let clash_rim_r = radius + 4.8_f32;
    let exclusion_r = radius + 3.5_f32;
    for (i, axis) in contract.outputs.iter().enumerate() {
        let dir = dir_for(i);
        let is_focus = i == focus_idx;
        let is_hover = hover_axis == Some(i);
        let is_reversed = reversed_axes.get(i).copied().unwrap_or(false);
        let is_clash = active_pair.is_some() && opposition_axis_idx == Some(i);

        if is_clash || is_reversed {
            let pip_c = center + dir * clash_rim_r;
            let r = if is_clash { 3.1_f32 } else { 2.6_f32 };
            let rim_stroke = if is_clash {
                Stroke::new(1.05_f32, amethyst_ink)
            } else {
                Stroke::new(0.75_f32, dial_well)
            };
            painter.add(egui::Shape::convex_polygon(
                vec![
                    egui::pos2(pip_c.x, pip_c.y - r),
                    egui::pos2(pip_c.x + r, pip_c.y),
                    egui::pos2(pip_c.x, pip_c.y + r),
                    egui::pos2(pip_c.x - r, pip_c.y),
                ],
                brass_ink,
                rim_stroke,
            ));
        }

        let label_pad = if dir.x.abs() < 0.22_f32 {
            8.0_f32
        } else {
            8.5_f32
        };
        let label_color = if is_focus {
            accent_ink
        } else if is_clash || is_reversed {
            brass_ink
        } else if is_hover {
            p.text
        } else {
            p.muted
        };
        let label = radar_axis_code(&axis.id);
        let font = FontId::monospace(if is_focus { 10.5_f32 } else { 10.0_f32 });
        let galley = painter.layout_no_wrap(label.to_owned(), font, label_color);
        layout_items.push((dir, label_pad, galley.size()));
        prepared_labels.push((galley, label_color, is_focus));
    }
    let placed_rects =
        layout_radar_perimeter_labels(center, exclusion_r, safe_bounds, &layout_items);
    for ((galley, label_color, is_focus), text_rect) in
        prepared_labels.into_iter().zip(placed_rects)
    {
        painter.galley(text_rect.min, galley, label_color);
        if is_focus {
            painter.line_segment(
                [
                    egui::pos2(text_rect.left(), text_rect.bottom() + 1.0_f32),
                    egui::pos2(text_rect.right(), text_rect.bottom() + 1.0_f32),
                ],
                Stroke::new(1.3_f32, accent_ink),
            );
        }
    }
}
