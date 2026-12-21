use super::super::radar::{
    layout_radar_perimeter_labels, radar_axis_code, radar_dir, radar_val_radius, vernier_dirs_36,
    RADAR_MIN_RATIO, RADAR_ZERO_RATIO,
};
use super::super::*;
use super::GHOST_BRONZE;
use ai_personas::persona_model::{Appraisal, Evaluation};

/// Precomputed unit direction vectors for the canonical 12-axis compass
/// (clockwise starting from 12 o'clock = `-90°`, step `30°`), eliminating
/// per-frame `sin`/`cos` trig calls on every repaint.
const SPOKE_DIRS_12: [(f32, f32); 12] = [
    (0.0_f32, -1.0_f32),
    (0.5_f32, -0.866_025_4_f32),
    (0.866_025_4_f32, -0.5_f32),
    (1.0_f32, 0.0_f32),
    (0.866_025_4_f32, 0.5_f32),
    (0.5_f32, 0.866_025_4_f32),
    (0.0_f32, 1.0_f32),
    (-0.5_f32, 0.866_025_4_f32),
    (-0.866_025_4_f32, 0.5_f32),
    (-1.0_f32, 0.0_f32),
    (-0.866_025_4_f32, -0.5_f32),
    (-0.5_f32, -0.866_025_4_f32),
];

/// Unit vector for the single non-spoke `-105°` diagonal scale rail (midway
/// between the 11 o'clock `-120°` and 12 o'clock `-90°` spokes).
const SCALE_RAIL_DIR: (f32, f32) = (-0.258_819_04_f32, -0.965_925_8_f32);

#[derive(Clone)]
struct CachedHeroE1Eval {
    model_key: String,
    appraisal: Appraisal,
    eval: Option<Evaluation>,
    same_appraisal: bool,
}

pub(super) fn resolve_hero_e1_eval(
    ui: &Ui,
    cache_id: egui::Id,
    character: &data::Character,
    contract: &FeatureContract,
    evaluation: &Evaluation,
    contextual: bool,
) -> Option<(Evaluation, bool)> {
    let e1_model = character.epoch1.as_ref()?;
    if !contextual {
        if let Some(base) = &character.epoch1_baseline {
            return Some((base.clone(), false));
        }
        let eval = e1_model.evaluate(contract, &Appraisal::default()).ok()?;
        return Some((eval, false));
    }
    if let Some(cached) = ui.data(|d| d.get_temp::<CachedHeroE1Eval>(cache_id)) {
        if cached.model_key == character.numerical && cached.appraisal == evaluation.appraisal {
            return cached.eval.map(|ev| (ev, cached.same_appraisal));
        }
    }
    let (eval, same_appraisal) = match e1_model.evaluate(contract, &evaluation.appraisal) {
        Ok(ev) => (Some(ev), true),
        Err(_) => (character.epoch1_baseline.clone(), false),
    };
    ui.data_mut(|d| {
        d.insert_temp(
            cache_id,
            CachedHeroE1Eval {
                model_key: character.numerical.clone(),
                appraisal: evaluation.appraisal.clone(),
                eval: eval.clone(),
                same_appraisal,
            },
        );
    });
    eval.map(|ev| (ev, same_appraisal))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_hero_compass(
    ui: &mut Ui,
    contract: &FeatureContract,
    evaluation: &Evaluation,
    baseline: &Evaluation,
    contextual: bool,
    e1_overlay: Option<(&Evaluation, bool)>,
    selected_axis: Option<&str>,
    summary: Option<&str>,
    max_well_h: Option<f32>,
    compact: bool,
    hue: Color32,
    p: theme::Palette,
) -> Option<String> {
    let n = contract.outputs.len();
    if n < 3 {
        return None;
    }
    let dark = p.dark;
    let active_ink = p.ink(hue);
    let accent_ink = p.ink(theme::ACCENT);
    let ghost_ink = p.ink(GHOST_BRONZE);
    let amber_ink = p.ink(p.amber);

    let (min_r, max_r, pad_h, min_well_h) = if compact {
        (58.0_f32, 86.0_f32, 52.0_f32, 224.0_f32)
    } else {
        (66.0_f32, 88.0_f32, 56.0_f32, 228.0_f32)
    };
    let well_w = ui.available_width().max(220.0_f32);
    let width_radius = ((well_w * 0.5_f32) - 48.0_f32).clamp(min_r, max_r);
    let radius = match max_well_h {
        Some(budget_h) => {
            let height_radius = ((budget_h - pad_h) * 0.5_f32).clamp(min_r, max_r);
            width_radius.min(height_radius)
        }
        None => width_radius,
    };
    let well_h = (radius * 2.0_f32 + pad_h).max(min_well_h);
    let (well_rect, well_resp) =
        ui.allocate_exact_size(egui::vec2(well_w, well_h), egui::Sense::click());
    let painter = ui.painter_at(well_rect);
    let center = well_rect.center();

    struct HeroSpoke<'a> {
        id: &'a str,
        meaning: &'a str,
        cos_a: f32,
        sin_a: f32,
        active_val: Option<f64>,
        base_val: Option<f64>,
        e1_val: Option<f64>,
        pt_active: Option<egui::Pos2>,
        pt_base: Option<egui::Pos2>,
        pt_e1: Option<egui::Pos2>,
    }

    let mut spokes = Vec::with_capacity(n);
    for (i, axis) in contract.outputs.iter().enumerate() {
        let dir = if n == 12 {
            let (x, y) = SPOKE_DIRS_12[i];
            egui::vec2(x, y)
        } else {
            radar_dir(i, n)
        };
        let (cos_a, sin_a) = (dir.x, dir.y);
        let active_val = evaluation
            .outputs
            .get(&axis.id)
            .map(|o| o.value)
            .filter(|v| v.is_finite());
        let base_val = baseline
            .outputs
            .get(&axis.id)
            .map(|o| o.value)
            .filter(|v| v.is_finite());
        let e1_val = e1_overlay
            .and_then(|(ev, _)| ev.outputs.get(&axis.id))
            .map(|o| o.value)
            .filter(|v| v.is_finite());
        spokes.push(HeroSpoke {
            id: axis.id.as_str(),
            meaning: axis.meaning.as_str(),
            cos_a,
            sin_a,
            active_val,
            base_val,
            e1_val,
            pt_active: active_val.map(|v| center + dir * radar_val_radius(radius, v)),
            pt_base: base_val.map(|v| center + dir * radar_val_radius(radius, v)),
            pt_e1: e1_val.map(|v| center + dir * radar_val_radius(radius, v)),
        });
    }

    let spoke_at = |ptr: egui::Pos2| -> Option<usize> {
        let delta = ptr - center;
        let dist = delta.length();
        if dist > radius + 36.0_f32 {
            return None;
        }
        if dist < 6.0_f32 {
            return spokes
                .iter()
                .enumerate()
                .filter_map(|(idx, s)| s.pt_active.map(|pt| (idx, pt.distance_sq(ptr))))
                .min_by(|(_, a), (_, b)| a.total_cmp(b))
                .map(|(idx, _)| idx);
        }
        let mut a = delta.y.atan2(delta.x) + std::f32::consts::FRAC_PI_2;
        if a < 0.0_f32 {
            a += std::f32::consts::TAU;
        }
        let sector = std::f32::consts::TAU / n as f32;
        Some(((a / sector).round() as usize) % n)
    };

    let hovered_spoke = well_resp.hover_pos().and_then(&spoke_at);
    let clicked_axis = if well_resp.clicked() {
        well_resp
            .interact_pointer_pos()
            .and_then(&spoke_at)
            .or(hovered_spoke)
            .and_then(|idx| spokes.get(idx))
            .map(|sp| sp.id.to_owned())
    } else {
        None
    };
    let selected_spoke = selected_axis.and_then(|id| spokes.iter().position(|sp| sp.id == id));

    // 1. Recessed optical instrument well & calibrated dial plate
    let well_fill = if dark { p.plinth } else { p.field };
    painter.rect(
        well_rect,
        9,
        well_fill,
        Stroke::new(1.0_f32, p.border),
        egui::StrokeKind::Inside,
    );
    painter.line_segment(
        [
            egui::pos2(well_rect.left() + 8.0_f32, well_rect.top() + 1.0_f32),
            egui::pos2(well_rect.right() - 8.0_f32, well_rect.top() + 1.0_f32),
        ],
        Stroke::new(1.0_f32, p.specular),
    );
    let dial_bg = p
        .field
        .lerp_to_gamma(p.canvas, if dark { 0.52_f32 } else { 0.36_f32 });
    painter.circle_filled(center, radius, dial_bg);
    painter.circle_filled(
        center,
        radius * RADAR_ZERO_RATIO,
        p.muted.gamma_multiply(if dark { 0.04_f32 } else { 0.045_f32 }),
    );

    // 2. Five calibrated concentric rings (-1.0, -0.5, dashed 0.0 meridian, +0.5, +1.0 rim)
    let floor_ring = Stroke::new(
        0.70_f32,
        if dark {
            p.border.gamma_multiply(0.65_f32)
        } else {
            p.border.lerp_to_gamma(p.muted, 0.58_f32)
        },
    );
    let mid_ring = Stroke::new(
        0.55_f32,
        if dark {
            p.hairline.gamma_multiply(0.85_f32)
        } else {
            p.border.lerp_to_gamma(p.muted, 0.55_f32)
        },
    );
    painter.circle_stroke(center, radius * RADAR_MIN_RATIO, floor_ring);
    painter.circle_stroke(center, radius * 0.355_f32, mid_ring);
    widgets::paint_dashed_circle(
        &painter,
        center,
        radius * RADAR_ZERO_RATIO,
        Stroke::new(
            1.05_f32,
            p.muted.gamma_multiply(if dark { 0.58_f32 } else { 0.70_f32 }),
        ),
        28,
    );
    painter.circle_stroke(center, radius * 0.785_f32, mid_ring);
    let rim_color = p
        .border
        .lerp_to_gamma(p.muted, if dark { 0.24_f32 } else { 0.62_f32 });
    painter.circle_stroke(center, radius, Stroke::new(1.05_f32, rim_color));

    // 3. Thirty-six vernier graduation ticks around the +1.0 rim (12 major + 24 minor)
    let major_tick = Stroke::new(
        0.95_f32,
        p.muted.gamma_multiply(if dark { 0.64_f32 } else { 0.70_f32 }),
    );
    let minor_tick = Stroke::new(
        0.65_f32,
        if dark {
            p.border
                .lerp_to_gamma(p.muted, 0.28_f32)
                .gamma_multiply(0.80_f32)
        } else {
            p.border.lerp_to_gamma(p.muted, 0.56_f32)
        },
    );
    for (tick, &dir) in vernier_dirs_36().iter().enumerate() {
        if tick % 3 == 0 {
            painter.line_segment(
                [
                    center + dir * (radius - 3.0_f32),
                    center + dir * (radius + 2.0_f32),
                ],
                major_tick,
            );
        } else {
            painter.line_segment(
                [center + dir * (radius - 2.1_f32), center + dir * radius],
                minor_tick,
            );
        }
    }

    // 4. Twelve radial spokes + active/hovered spoke highlight rays
    let spoke_stroke = Stroke::new(
        0.65_f32,
        if dark {
            p.hairline.gamma_multiply(0.80_f32)
        } else {
            p.border.lerp_to_gamma(p.muted, 0.55_f32)
        },
    );
    for sp in &spokes {
        let dir = egui::vec2(sp.cos_a, sp.sin_a);
        painter.line_segment(
            [center + dir * (radius * RADAR_MIN_RATIO), center + dir * radius],
            spoke_stroke,
        );
    }
    if let Some(sel) = selected_spoke {
        if let Some(sp) = spokes.get(sel) {
            let dir = egui::vec2(sp.cos_a, sp.sin_a);
            painter.line_segment(
                [center + dir * (radius * RADAR_MIN_RATIO), center + dir * radius],
                Stroke::new(3.2_f32, accent_ink.gamma_multiply(0.18_f32)),
            );
            painter.line_segment(
                [center + dir * (radius * RADAR_MIN_RATIO), center + dir * radius],
                Stroke::new(1.5_f32, accent_ink.gamma_multiply(0.85_f32)),
            );
            // Crisp outward focus tick clear of vertex orbs and rim labels (no colliding circle!)
            painter.line_segment(
                [
                    center + dir * (radius + 1.5_f32),
                    center + dir * (radius + 5.0_f32),
                ],
                Stroke::new(1.8_f32, accent_ink),
            );
        }
    }
    if let Some(hi) = hovered_spoke.filter(|&i| Some(i) != selected_spoke) {
        if let Some(sp) = spokes.get(hi) {
            let dir = egui::vec2(sp.cos_a, sp.sin_a);
            painter.line_segment(
                [center + dir * (radius * RADAR_MIN_RATIO), center + dir * radius],
                Stroke::new(
                    2.2_f32,
                    active_ink.gamma_multiply(if dark { 0.42_f32 } else { 0.30_f32 }),
                ),
            );
        }
    }
    painter.circle_filled(
        center,
        1.4_f32,
        p.muted.gamma_multiply(if dark { 0.52_f32 } else { 0.58_f32 }),
    );

    // 5. Unknown-input baseline reference outline when viewing contextual state (honest gaps if missing)
    if contextual {
        let valid_base: Vec<usize> = spokes
            .iter()
            .enumerate()
            .filter_map(|(i, sp)| sp.pt_base.map(|_| i))
            .collect();
        if valid_base.len() >= 2 {
            let mut base_mesh = egui::Mesh::default();
            let base_fill = p.muted.gamma_multiply(if dark { 0.04_f32 } else { 0.05_f32 });
            base_mesh.colored_vertex(center, base_fill);
            let mut vmap = vec![0u32; n];
            for &idx in &valid_base {
                if let Some(pt) = spokes[idx].pt_base {
                    vmap[idx] = base_mesh.vertices.len() as u32;
                    base_mesh.colored_vertex(pt, base_fill);
                }
            }
            for i in 0..n {
                let next = (i + 1) % n;
                if spokes[i].pt_base.is_some() && spokes[next].pt_base.is_some() {
                    base_mesh.add_triangle(0, vmap[i], vmap[next]);
                }
            }
            if !base_mesh.indices.is_empty() {
                painter.add(base_mesh);
            }
            let base_stroke = Stroke::new(
                1.15_f32,
                p.muted.gamma_multiply(if dark { 0.56_f32 } else { 0.64_f32 }),
            );
            let base_gap = Stroke::new(0.85_f32, p.muted.gamma_multiply(0.28_f32));
            for k in 0..valid_base.len() {
                let i0 = valid_base[k];
                let i1 = valid_base[(k + 1) % valid_base.len()];
                if let (Some(p0), Some(p1)) = (spokes[i0].pt_base, spokes[i1].pt_base) {
                    if (i0 + 1) % n == i1 {
                        painter.line_segment([p0, p1], base_stroke);
                    } else {
                        painter.extend(egui::Shape::dashed_line(&[p0, p1], base_gap, 2.5_f32, 3.0_f32));
                    }
                }
            }
        }
    }

    // 6. Optional Ghost Epoch 1 dashed bronze overlay + radial drift stems
    if e1_overlay.is_some() && spokes.iter().filter(|sp| sp.pt_e1.is_some()).count() >= 2 {
        let mut e1_mesh = egui::Mesh::default();
        e1_mesh.colored_vertex(center, ghost_ink.gamma_multiply(0.02_f32));
        let e1_rim = ghost_ink.gamma_multiply(if dark { 0.10_f32 } else { 0.08_f32 });
        let mut vmap = vec![0u32; n];
        for (i, sp) in spokes.iter().enumerate() {
            if let Some(pt) = sp.pt_e1 {
                vmap[i] = e1_mesh.vertices.len() as u32;
                e1_mesh.colored_vertex(pt, e1_rim);
            }
        }
        for i in 0..n {
            let next = (i + 1) % n;
            if spokes[i].pt_e1.is_some() && spokes[next].pt_e1.is_some() {
                e1_mesh.add_triangle(0, vmap[i], vmap[next]);
            }
        }
        if !e1_mesh.indices.is_empty() {
            painter.add(e1_mesh);
        }
        let e1_stroke = Stroke::new(1.5_f32, ghost_ink);
        for i in 0..n {
            let next = (i + 1) % n;
            if let (Some(p0), Some(p1)) = (spokes[i].pt_e1, spokes[next].pt_e1) {
                painter.extend(egui::Shape::dashed_line(&[p0, p1], e1_stroke, 5.0_f32, 3.0_f32));
            }
        }

        // Radial drift stems from E1 -> active along each spoke
        for sp in &spokes {
            let (Some(e1_val), Some(pt_e1), Some(act_val), Some(pt_act)) =
                (sp.e1_val, sp.pt_e1, sp.active_val, sp.pt_active)
            else {
                continue;
            };
            let drift = act_val - e1_val;
            if drift.abs() >= 0.03_f64 {
                let reversed = (e1_val * act_val) < 0.0_f64;
                if reversed {
                    painter.line_segment(
                        [pt_e1, pt_act],
                        Stroke::new(
                            4.2_f32,
                            amber_ink.gamma_multiply(if dark { 0.22_f32 } else { 0.14_f32 }),
                        ),
                    );
                    painter.line_segment([pt_e1, pt_act], Stroke::new(1.85_f32, amber_ink));
                    let zero_pt =
                        center + egui::vec2(sp.cos_a, sp.sin_a) * (radius * RADAR_ZERO_RATIO);
                    painter.circle_filled(zero_pt, 3.1_f32, dial_bg);
                    painter.circle_stroke(zero_pt, 3.1_f32, Stroke::new(1.3_f32, amber_ink));
                } else {
                    let stem_col = ghost_ink
                        .lerp_to_gamma(active_ink, 0.45_f32)
                        .gamma_multiply(if dark { 0.85_f32 } else { 0.80_f32 });
                    painter.line_segment([pt_e1, pt_act], Stroke::new(1.35_f32, stem_col));
                }
            }
            painter.circle_filled(pt_e1, 2.5_f32, dial_bg);
            painter.circle_stroke(pt_e1, 2.5_f32, Stroke::new(1.35_f32, ghost_ink));
        }
    }

    // 7. GPU egui::Mesh radial-gradient active polygon + honest dashed bridges across missing axes
    let valid_active: Vec<usize> = spokes
        .iter()
        .enumerate()
        .filter_map(|(i, sp)| sp.pt_active.map(|_| i))
        .collect();
    if valid_active.len() >= 2 {
        let mut active_mesh = egui::Mesh::default();
        active_mesh.colored_vertex(
            center,
            active_ink.gamma_multiply(if dark { 0.05_f32 } else { 0.04_f32 }),
        );
        let mut vmap = vec![0u32; n];
        for &idx in &valid_active {
            if let (Some(val), Some(pt)) = (spokes[idx].active_val, spokes[idx].pt_active) {
                let mag = val.abs().clamp(0.0_f64, 1.0_f64) as f32;
                let rim_alpha = (if dark { 0.20_f32 } else { 0.14_f32 }) + 0.14_f32 * mag;
                vmap[idx] = active_mesh.vertices.len() as u32;
                active_mesh.colored_vertex(pt, active_ink.gamma_multiply(rim_alpha));
            }
        }
        for i in 0..n {
            let next = (i + 1) % n;
            if spokes[i].pt_active.is_some() && spokes[next].pt_active.is_some() {
                active_mesh.add_triangle(0, vmap[i], vmap[next]);
            }
        }
        if !active_mesh.indices.is_empty() {
            painter.add(active_mesh);
        }
        let aura_stroke = Stroke::new(
            3.8_f32,
            active_ink.gamma_multiply(if dark { 0.16_f32 } else { 0.09_f32 }),
        );
        let rim_stroke = Stroke::new(2.0_f32, active_ink);
        let gap_stroke = Stroke::new(1.0_f32, active_ink.gamma_multiply(0.32_f32));
        for k in 0..valid_active.len() {
            let i0 = valid_active[k];
            let i1 = valid_active[(k + 1) % valid_active.len()];
            if let (Some(p0), Some(p1)) = (spokes[i0].pt_active, spokes[i1].pt_active) {
                if (i0 + 1) % n == i1 {
                    painter.line_segment([p0, p1], aura_stroke);
                    painter.line_segment([p0, p1], rim_stroke);
                } else {
                    painter.extend(egui::Shape::dashed_line(&[p0, p1], gap_stroke, 3.0_f32, 3.2_f32));
                }
            }
        }
    }

    // Place "-1", "0", and "+1" scale labels along ONE non-spoke diagonal rail (-105°)
    // with subtle dial-bg pills so polygon edges and radial rays never collide with numerals.
    let rail_dir = egui::vec2(SCALE_RAIL_DIR.0, SCALE_RAIL_DIR.1);
    let paint_scale_tag = |r_pos: f32, text: &str| {
        let pos = center + rail_dir * r_pos;
        let tag_col = p.ink_on(p.muted, dial_bg);
        let g = painter.layout_no_wrap(text.to_owned(), FontId::monospace(9.0_f32), tag_col);
        let sz = g.size();
        let pill = egui::Rect::from_center_size(pos, sz + egui::vec2(4.0_f32, 1.5_f32));
        painter.rect_filled(
            pill,
            3.0_f32,
            Color32::from_rgba_unmultiplied(dial_bg.r(), dial_bg.g(), dial_bg.b(), 232),
        );
        painter.galley(
            egui::pos2(pos.x - sz.x * 0.5_f32, pos.y - sz.y * 0.5_f32),
            g,
            tag_col,
        );
    };
    paint_scale_tag((radius * RADAR_MIN_RATIO).max(11.0_f32), "−1");
    paint_scale_tag(radius * RADAR_ZERO_RATIO, "0");
    paint_scale_tag(radius - 7.5_f32, "+1");

    // 8. Glowing magnitude-scaled vertices (strictly finite axes only)
    let pinpoint_col = if dark {
        Color32::from_rgb(252, 249, 242)
    } else {
        p.panel
    };
    for (i, sp) in spokes.iter().enumerate() {
        let (Some(act_val), Some(pt_act)) = (sp.active_val, sp.pt_active) else {
            continue;
        };
        let mag = act_val.abs().clamp(0.0_f64, 1.0_f64) as f32;
        let is_hi = hovered_spoke == Some(i);
        let is_sel = selected_spoke == Some(i);
        let core_r = 2.3_f32 + 1.8_f32 * mag + if is_hi || is_sel { 0.8_f32 } else { 0.0_f32 };
        let halo_r = core_r * if is_hi || is_sel { 2.25_f32 } else { 1.85_f32 };
        painter.circle_filled(
            pt_act,
            halo_r,
            active_ink.gamma_multiply(if is_hi {
                0.34_f32
            } else if is_sel {
                0.28_f32
            } else if dark {
                0.22_f32
            } else {
                0.14_f32
            }),
        );
        painter.circle_filled(pt_act, core_r, active_ink);
        painter.circle_filled(pt_act, (core_r * 0.36_f32).max(0.9_f32), pinpoint_col);
        if is_sel {
            painter.circle_stroke(
                pt_act,
                core_r + 2.5_f32,
                Stroke::new(1.3_f32, accent_ink),
            );
        } else if is_hi {
            painter.circle_stroke(
                pt_act,
                core_r + 2.4_f32,
                Stroke::new(1.15_f32, active_ink),
            );
        }
    }

    // 9. Calibrated perimeter axis-code labels with 2D collision separation
    let safe_bounds = well_rect.shrink2(egui::vec2(6.0_f32, 4.0_f32));
    let mut prepared_labels = Vec::with_capacity(spokes.len());
    let mut layout_items = Vec::with_capacity(spokes.len());
    for (i, sp) in spokes.iter().enumerate() {
        let is_hi = hovered_spoke == Some(i);
        let is_sel = selected_spoke == Some(i);
        let label_col = if is_sel {
            accent_ink
        } else if is_hi {
            active_ink
        } else if sp.active_val.is_some_and(|v| v >= 0.40_f64) {
            p.text
        } else {
            p.muted
        };
        let font = FontId::monospace(if is_sel || is_hi { 10.5_f32 } else { 10.0_f32 });
        let galley = painter.layout_no_wrap(
            radar_axis_code(sp.id).to_owned(),
            font,
            label_col,
        );
        let pad = if sp.cos_a.abs() < 0.22_f32 {
            10.0_f32
        } else {
            11.0_f32
        };
        layout_items.push((egui::vec2(sp.cos_a, sp.sin_a), pad, galley.size()));
        prepared_labels.push((galley, label_col, is_sel));
    }
    let placed_rects = layout_radar_perimeter_labels(center, radius, safe_bounds, &layout_items);
    for ((galley, label_col, is_sel), text_rect) in
        prepared_labels.into_iter().zip(placed_rects)
    {
        painter.galley(text_rect.min, galley, label_col);
        if is_sel {
            painter.line_segment(
                [
                    egui::pos2(text_rect.left(), text_rect.bottom() + 1.0_f32),
                    egui::pos2(text_rect.right(), text_rect.bottom() + 1.0_f32),
                ],
                Stroke::new(1.3_f32, accent_ink),
            );
        }
    }

    // 10. Interactive spoke hover tooltip
    if let Some(hi) = hovered_spoke {
        if let Some(sp) = spokes.get(hi) {
            let val_hdr = sp
                .active_val
                .map(|v| format!("{v:+.3}"))
                .unwrap_or_else(|| "—".to_owned());
            let mut lines = vec![format!("{}   {val_hdr}", title(sp.id))];
            lines.push(sp.meaning.to_owned());
            if let Some(out) = evaluation.outputs.get(sp.id) {
                lines.push(format!(
                    "Bias {:+.3} · direct {:+.3} · interaction {:+.3}",
                    out.bias, out.direct, out.interaction
                ));
            }
            if contextual {
                if let (Some(act), Some(base)) = (sp.active_val, sp.base_val) {
                    let d_base = act - base;
                    let rev = if (base * act) < 0.0_f64 {
                        " · ↔ sign reversed"
                    } else {
                        ""
                    };
                    lines.push(format!("Baseline: {base:+.3}  (Δ {d_base:+.3}{rev})"));
                }
            }
            if let (Some(act), Some(e1_val), Some((_, same_app))) =
                (sp.active_val, sp.e1_val, e1_overlay)
            {
                let drift = act - e1_val;
                let rev = if (e1_val * act) < 0.0_f64 {
                    " · ↔ sign reversed from E1"
                } else {
                    ""
                };
                let mode = if same_app {
                    "same appraisal"
                } else {
                    "baseline"
                };
                lines.push(format!(
                    "Epoch 1 ({mode}): {e1_val:+.3}  (drift {drift:+.3}{rev})"
                ));
            }
            lines.push("Click spoke to inspect in Active Pathway Decomposition".to_owned());
            well_resp
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(lines.join("\n"));
        }
    } else if let Some(sum) = summary {
        well_resp.on_hover_text(sum);
    }
    clicked_axis
}
