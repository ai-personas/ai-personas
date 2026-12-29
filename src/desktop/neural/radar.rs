//! Shared 12-axis radar/compass geometry, GPU star-polygon mesh rendering,
//! and canonical persona model evaluation extractors.
use crate::desktop::{design, theme};
use ai_personas::persona_model::{Evaluation, FeatureContract};
use eframe::egui::{self, Color32, Pos2, Rect, RichText, Stroke, Ui, Vec2};
use std::sync::OnceLock;

/// Inner `-1.0` floor radius fraction on the calibrated 12-axis behavioral compass.
pub(super) const RADAR_MIN_RATIO: f32 = 0.14_f32;
/// Radial span fraction from `-1.0` (`RADAR_MIN_RATIO`) to `+1.0` (`1.0`).
pub(super) const RADAR_SPAN_RATIO: f32 = 0.86_f32;
/// Neutral `0.0` equilibrium ring fraction (`RADAR_MIN_RATIO + RADAR_SPAN_RATIO * 0.5`).
pub(super) const RADAR_ZERO_RATIO: f32 = 0.57_f32;

/// Map a signed inclination value in `[-1.0, 1.0]` (non-finite treated as `0.0`)
/// to its calibrated compass radius (`-1.0` at `RADAR_MIN_RATIO`, `0.0` at
/// `RADAR_ZERO_RATIO`, `+1.0` at `1.0`).
pub(super) fn radar_val_radius(radius: f32, norm: f64) -> f32 {
    let clamped = if norm.is_finite() {
        norm.clamp(-1.0_f64, 1.0_f64)
    } else {
        0.0_f64
    };
    let unit = ((clamped + 1.0_f64) * 0.5_f64) as f32;
    radius * (RADAR_MIN_RATIO + RADAR_SPAN_RATIO * unit)
}

/// Precomputed unit direction vectors for the 12 canonical radar spokes
/// starting at 12 o'clock (`-PI / 2`) and sweeping clockwise.
pub(super) fn radar_dirs_12() -> &'static [Vec2; 12] {
    static DIRS: OnceLock<[Vec2; 12]> = OnceLock::new();
    DIRS.get_or_init(|| {
        std::array::from_fn(|i| {
            let angle = std::f32::consts::TAU * (i as f32) / 12.0_f32 - std::f32::consts::FRAC_PI_2;
            let (sin_a, cos_a) = angle.sin_cos();
            egui::vec2(cos_a, sin_a)
        })
    })
}

/// Precomputed unit direction vectors for 36 vernier rim graduation ticks (every 10°),
/// starting at 12 o'clock (`-PI / 2`) and sweeping clockwise.
pub(super) fn vernier_dirs_36() -> &'static [Vec2; 36] {
    static DIRS: OnceLock<[Vec2; 36]> = OnceLock::new();
    DIRS.get_or_init(|| {
        std::array::from_fn(|i| {
            let angle = std::f32::consts::TAU * (i as f32) / 36.0_f32 - std::f32::consts::FRAC_PI_2;
            let (sin_a, cos_a) = angle.sin_cos();
            egui::vec2(cos_a, sin_a)
        })
    })
}

/// Unit direction vector for spoke `index` out of `total`, starting at 12 o'clock
/// (`-PI / 2`) and sweeping clockwise.
pub(super) fn radar_dir(index: usize, total: usize) -> Vec2 {
    match total {
        12 => radar_dirs_12()[index % 12],
        36 => vernier_dirs_36()[index % 36],
        _ => {
            let n = total.max(1) as f32;
            let angle = std::f32::consts::TAU * (index as f32) / n - std::f32::consts::FRAC_PI_2;
            let (sin_a, cos_a) = angle.sin_cos();
            egui::vec2(cos_a, sin_a)
        }
    }
}

/// Perimeter text anchor matching a spoke's unit direction `(cos_a, sin_a)` so
/// labels project cleanly outward without clipping against card edges.
pub(super) fn radar_label_align(cos_a: f32, sin_a: f32) -> egui::Align2 {
    if cos_a.abs() < 0.2_f32 {
        if sin_a < 0.0_f32 {
            egui::Align2::CENTER_BOTTOM
        } else {
            egui::Align2::CENTER_TOP
        }
    } else if cos_a > 0.0_f32 {
        if sin_a < -0.75_f32 {
            egui::Align2::LEFT_BOTTOM
        } else if sin_a > 0.75_f32 {
            egui::Align2::LEFT_TOP
        } else {
            egui::Align2::LEFT_CENTER
        }
    } else if sin_a < -0.75_f32 {
        egui::Align2::RIGHT_BOTTOM
    } else if sin_a > 0.75_f32 {
        egui::Align2::RIGHT_TOP
    } else {
        egui::Align2::RIGHT_CENTER
    }
}

/// Shared singleton standard `FeatureContract`, avoiding repeated heap allocation
/// per frame or per card.
pub(super) fn standard_contract() -> &'static FeatureContract {
    static CONTRACT: OnceLock<FeatureContract> = OnceLock::new();
    CONTRACT.get_or_init(FeatureContract::standard)
}

/// Extract the 12 canonical behavioral inclination axes from an evaluation,
/// each clamped to `[-1.0, 1.0]`. Returns `None` if no canonical axis is finite.
pub(super) fn eval_axes(eval: &Evaluation) -> Option<[f32; 12]> {
    let mut out = [0.0_f32; 12];
    let mut count = 0usize;
    for (slot, axis) in out.iter_mut().zip(design::CANONICAL_AXES.iter()) {
        if let Some(val) = eval
            .outputs
            .get(*axis)
            .map(|o| o.value)
            .filter(|v| v.is_finite())
        {
            *slot = (val as f32).clamp(-1.0_f32, 1.0_f32);
            count += 1;
        }
    }
    (count > 0).then_some(out)
}

/// Extract per-channel `[valence, arousal, dominance]` appraisal values from an evaluation,
/// each clamped to `[-1.0, 1.0]`. Preserves partial 1–2 channel appraisals (`Some(v)` vs `None`)
/// and returns `None` only when all three channels are missing or non-finite.
pub(super) fn eval_vad_partial(eval: &Evaluation) -> Option<[Option<f32>; 3]> {
    let read = |key: &str| {
        eval.appraisal
            .features
            .get(key)
            .and_then(|f| f.value)
            .filter(|v| v.is_finite())
            .map(|v| (v as f32).clamp(-1.0_f32, 1.0_f32))
    };
    let channels = [read("valence"), read("arousal"), read("dominance")];
    channels.iter().any(Option::is_some).then_some(channels)
}

/// Extract the `[valence, arousal, dominance]` appraisal triad from an evaluation,
/// each clamped to `[-1.0, 1.0]`. Supports partial 1–2 channel appraisals by filling
/// unobserved channels with `0.0`; returns `None` only when all three channels are missing
/// or non-finite.
pub(super) fn eval_vad(eval: &Evaluation) -> Option<[f32; 3]> {
    let [v, a, d] = eval_vad_partial(eval)?;
    Some([v.unwrap_or(0.0_f32), a.unwrap_or(0.0_f32), d.unwrap_or(0.0_f32)])
}

/// Paint a single-draw-call GPU triangle-fan radar polygon mesh centered at `center`.
///
/// Each item in `spokes` represents one radial spoke in cyclic order:
/// `Some((pos, rim_color))` emits a rim vertex; `None` leaves an honest gap
/// so no wedge bridges missing axes.
pub(super) fn paint_radar_polygon_mesh(
    painter: &egui::Painter,
    center: Pos2,
    center_color: Color32,
    spokes: impl IntoIterator<Item = Option<(Pos2, Color32)>>,
) {
    let iter = spokes.into_iter();
    let hint = iter.size_hint().0;
    let mut mesh = egui::Mesh::default();
    if hint >= 2 {
        mesh.reserve_vertices(hint + 1);
        mesh.reserve_triangles(hint);
    }
    mesh.colored_vertex(center, center_color);
    let mut first_vertex: Option<u32> = None;
    let mut prev_vertex: Option<u32> = None;
    let mut total = 0usize;
    for (i, spoke) in iter.enumerate() {
        total = i + 1;
        if let Some((pos, rim_color)) = spoke {
            let idx = mesh.vertices.len() as u32;
            mesh.colored_vertex(pos, rim_color);
            if i == 0 {
                first_vertex = Some(idx);
            }
            if let Some(prev) = prev_vertex {
                mesh.add_triangle(0, prev, idx);
            }
            prev_vertex = Some(idx);
        } else {
            prev_vertex = None;
        }
    }
    if total >= 3 {
        if let (Some(last), Some(first)) = (prev_vertex, first_vertex) {
            mesh.add_triangle(0, last, first);
        }
    }
    if !mesh.indices.is_empty() {
        painter.add(mesh);
    }
}

/// Canonical concise axis code for 12-spoke radar perimeters so spoke labels
/// never collide or clip across compact and spacious panels.
pub(super) fn radar_axis_code(id: &str) -> &str {
    match id {
        "exploration" => "Expl",
        "initiative" => "Init",
        "persistence" => "Pers",
        "verification" => "Verif",
        "clarification" => "Clar",
        "challenge" => "Chal",
        "collaboration" => "Coll",
        "warmth" => "Warm",
        "assertiveness" => "Asst",
        "detail" => "Det",
        "revision" => "Rev",
        "integration" => "Intg",
        other => other,
    }
}

/// Compute non-overlapping, rim-clear, bounds-clamped rectangles for radar
/// perimeter labels. Each item is `(unit_dir, radial_pad, measured_size)`.
pub(super) fn layout_radar_perimeter_labels(
    center: Pos2,
    radius: f32,
    safe_bounds: Rect,
    items: &[(Vec2, f32, Vec2)],
) -> Vec<Rect> {
    let clamp_rect = |r: Rect| -> Rect {
        let w = r.width();
        let h = r.height();
        let min_x = safe_bounds.left();
        let max_x = (safe_bounds.right() - w).max(min_x);
        let min_y = safe_bounds.top();
        let max_y = (safe_bounds.bottom() - h).max(min_y);
        Rect::from_min_size(
            egui::pos2(r.min.x.clamp(min_x, max_x), r.min.y.clamp(min_y, max_y)),
            egui::vec2(w, h),
        )
    };
    let min_r = radius + 4.5_f32;
    let push_outside_circle = |r: Rect, dir: Vec2| -> Rect {
        let closest = egui::pos2(
            center.x.clamp(r.left(), r.right()),
            center.y.clamp(r.top(), r.bottom()),
        );
        let delta = closest - center;
        let dist = delta.length();
        if dist < min_r {
            let push_dir = if dist > 1e-3_f32 {
                delta / dist
            } else if dir.length_sq() > 1e-4_f32 {
                dir.normalized()
            } else {
                egui::vec2(0.0_f32, -1.0_f32)
            };
            clamp_rect(r.translate(push_dir * (min_r - dist)))
        } else {
            r
        }
    };

    let mut rects: Vec<Rect> = items
        .iter()
        .map(|&(dir, pad, gsz)| {
            let anchor = center + dir * (radius + pad);
            let align = radar_label_align(dir.x, dir.y);
            let raw = align.anchor_size(anchor, gsz);
            push_outside_circle(clamp_rect(raw), dir)
        })
        .collect();

    let gap_x = 3.5_f32;
    let gap_y = 2.0_f32;
    for _ in 0..8 {
        let mut moved = false;
        for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                let ri = rects[i];
                let rj = rects[j];
                let ox = (ri.right() + gap_x - rj.left()).min(rj.right() + gap_x - ri.left());
                let oy = (ri.bottom() + gap_y - rj.top()).min(rj.bottom() + gap_y - ri.top());
                if ox > 0.0_f32 && oy > 0.0_f32 {
                    let di = items[i].0;
                    let dj = items[j].0;
                    if ox < oy * 1.15_f32 {
                        let wi = di.x.abs() + 0.15_f32;
                        let wj = dj.x.abs() + 0.15_f32;
                        let sum = wi + wj;
                        let sign = if ri.center().x <= rj.center().x {
                            -1.0_f32
                        } else {
                            1.0_f32
                        };
                        rects[i] = push_outside_circle(
                            clamp_rect(ri.translate(egui::vec2(sign * ox * (wi / sum), 0.0_f32))),
                            di,
                        );
                        rects[j] = push_outside_circle(
                            clamp_rect(rj.translate(egui::vec2(-sign * ox * (wj / sum), 0.0_f32))),
                            dj,
                        );
                    } else {
                        let wi = di.y.abs() + 0.15_f32;
                        let wj = dj.y.abs() + 0.15_f32;
                        let sum = wi + wj;
                        let sign = if ri.center().y <= rj.center().y {
                            -1.0_f32
                        } else {
                            1.0_f32
                        };
                        rects[i] = push_outside_circle(
                            clamp_rect(ri.translate(egui::vec2(0.0_f32, sign * oy * (wi / sum)))),
                            di,
                        );
                        rects[j] = push_outside_circle(
                            clamp_rect(rj.translate(egui::vec2(0.0_f32, -sign * oy * (wj / sum)))),
                            dj,
                        );
                    }
                    moved = true;
                }
            }
        }
        if !moved {
            break;
        }
    }
    rects
}

fn axis_legend_columns(inner_w: f32) -> usize {
    if inner_w >= 500.0_f32 {
        4
    } else if inner_w >= 378.0_f32 {
        3
    } else if inner_w >= 230.0_f32 {
        2
    } else {
        1
    }
}

/// Estimated vertical height of [`paint_axis_code_legend`] for layout budgeting.
#[allow(dead_code)]
pub(super) fn estimate_axis_code_legend_height(
    width: f32,
    axis_count: usize,
    include_vad: bool,
) -> f32 {
    if axis_count == 0 {
        return 0.0_f32;
    }
    let cols = axis_legend_columns((width - 16.0_f32).max(120.0_f32));
    let rows = axis_count.div_ceil(cols);
    let vad_h = if include_vad { 20.0_f32 } else { 0.0_f32 };
    14.0_f32 + rows as f32 * 16.5_f32 + vad_h
}

/// Clean, compact, non-overlapping axis-code legend placed outside a radar well,
/// mapping concise spoke codes (`Expl`..`Intg`) and optional `V`/`A`/`D` affect
/// codes to their full names. Clicking an axis returns its canonical axis ID.
pub(super) fn paint_axis_code_legend(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash,
    contract: &FeatureContract,
    selected_axis: Option<&str>,
    include_vad: bool,
    p: theme::Palette,
) -> Option<String> {
    if contract.outputs.is_empty() {
        return None;
    }
    let mut clicked: Option<String> = None;
    let accent_ink = p.ink(theme::ACCENT);
    let avail_w = ui.available_width().max(180.0_f32);
    let inner_w = (avail_w - 16.0_f32).max(140.0_f32);
    let cols = axis_legend_columns(inner_w);
    let rows = contract.outputs.len().div_ceil(cols);
    let col_gap = 8.0_f32;
    let col_w = ((inner_w - col_gap * (cols.saturating_sub(1) as f32)) / cols as f32)
        .floor()
        .max(84.0_f32);
    let row_h = 14.5_f32;
    let base_id = ui.make_persistent_id(id_salt);

    egui::Frame::new()
        .fill(p.field)
        .stroke(Stroke::new(0.8_f32, p.hairline))
        .corner_radius(6)
        .inner_margin(egui::Margin::symmetric(8, 5))
        .show(ui, |ui| {
            ui.set_min_width(inner_w);
            ui.spacing_mut().item_spacing = egui::vec2(4.0_f32, 2.0_f32);
            for row in 0..rows {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = col_gap;
                    for col in 0..cols {
                        let idx = row + col * rows;
                        let (_, cell_rect) = ui.allocate_space(egui::vec2(col_w, row_h));
                        if let Some(axis) = contract.outputs.get(idx) {
                            let code = radar_axis_code(&axis.id);
                            let full_name = super::title(&axis.id);
                            let is_sel = selected_axis == Some(axis.id.as_str());
                            let code_col = if is_sel { accent_ink } else { p.text };
                            let name_col = if is_sel { accent_ink } else { p.muted };
                            let mut cell_ui = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(cell_rect)
                                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                            );
                            cell_ui.set_clip_rect(ui.clip_rect().intersect(cell_rect));
                            cell_ui.spacing_mut().item_spacing.x = 4.0_f32;
                            cell_ui.add(
                                egui::Label::new(design::mono_bold(code, 9.5_f32).color(code_col))
                                    .selectable(false),
                            );
                            cell_ui.add(
                                egui::Label::new(
                                    RichText::new(full_name.as_str())
                                        .size(9.5_f32)
                                        .color(name_col),
                                )
                                .truncate()
                                .selectable(false),
                            );
                            let hit = ui
                                .interact(
                                    cell_rect,
                                    base_id.with(("radar-legend-axis", idx)),
                                    egui::Sense::click(),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(format!("{code} — {full_name}\n{}", axis.meaning));
                            if hit.clicked() {
                                clicked = Some(axis.id.clone());
                            }
                        }
                    }
                });
            }
            if include_vad {
                ui.add_space(2.0_f32);
                design::divider_h(ui);
                ui.add_space(2.0_f32);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 1.0_f32);
                    for (i, (code, name, tip)) in [
                        ("V", "Valence", "Valence — unpleasant (−1) to pleasant (+1)"),
                        ("A", "Arousal", "Arousal — low activation (−1) to high activation (+1)"),
                        ("D", "Dominance", "Dominance — low control (−1) to high control (+1)"),
                    ]
                    .iter()
                    .enumerate()
                    {
                        if i > 0 {
                            ui.label(RichText::new("·").size(9.5_f32).color(p.muted_subtle()));
                        }
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 3.0_f32;
                            ui.label(design::mono_bold(*code, 9.5_f32).color(p.text));
                            ui.label(RichText::new(*name).size(9.5_f32).color(p.muted));
                        })
                        .response
                        .on_hover_text(*tip);
                    }
                });
            }
        });
    clicked
}

#[cfg(test)]
mod tests {
    use super::*;
    use ai_personas::persona_model::{Appraisal, FeatureValue};
    use std::collections::BTreeMap;

    fn make_eval(features: &[(&str, Option<f64>)]) -> Evaluation {
        let map: BTreeMap<String, FeatureValue> = features
            .iter()
            .map(|(k, v)| {
                (
                    (*k).to_owned(),
                    FeatureValue {
                        value: *v,
                        evidence: Vec::new(),
                        interpretation: String::new(),
                    },
                )
            })
            .collect();
        Evaluation {
            model: "test-model".to_owned(),
            contract: "test-contract".to_owned(),
            appraisal: Appraisal {
                features: map,
                reconsideration: None,
            },
            hidden: Vec::new(),
            outputs: BTreeMap::new(),
        }
    }

    #[test]
    fn eval_vad_partial_preserves_one_and_two_channel_appraisals() {
        let one = make_eval(&[("valence", Some(0.65))]);
        assert_eq!(eval_vad_partial(&one), Some([Some(0.65_f32), None, None]));
        assert_eq!(eval_vad(&one), Some([0.65_f32, 0.0_f32, 0.0_f32]));

        let two = make_eval(&[("valence", Some(-0.4)), ("dominance", Some(0.8))]);
        assert_eq!(
            eval_vad_partial(&two),
            Some([Some(-0.4_f32), None, Some(0.8_f32)])
        );
        assert_eq!(eval_vad(&two), Some([-0.4_f32, 0.0_f32, 0.8_f32]));

        let checked_neutral = make_eval(&[("valence", Some(0.0)), ("arousal", Some(0.0))]);
        assert_eq!(
            eval_vad_partial(&checked_neutral),
            Some([Some(0.0_f32), Some(0.0_f32), None])
        );

        let empty = make_eval(&[("valence", None), ("arousal", Some(f64::NAN))]);
        assert_eq!(eval_vad_partial(&empty), None);
        assert_eq!(eval_vad(&empty), None);
    }
}
