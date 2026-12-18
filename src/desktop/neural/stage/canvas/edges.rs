//! Stage Canvas Bézier graph edge renderer: self-iteration loops, peer arcs,
//! persona-work & work-delivery strands, and junction anchor dots.
use super::super::super::{widgets, TEAL};
use super::super::{
    model::{clip, NowState, PersonaNow, StageModel},
    Action, Actions, Focus, View,
};
use super::{persona_card::format_handoff_tooltip, tooltips_allowed, LayoutMetrics, LitSet};
use crate::desktop::{
    design,
    flow::{HottestHandoff, RelayTarget},
    neural::geom::{cubic_bezier_point, sample_bezier_into},
    theme,
};
use eframe::egui::{
    self, pos2, vec2, Color32, CornerRadius, CursorIcon, Pos2, Rect, Sense, Shape, Stroke,
    StrokeKind, TextStyle, TextWrapMode, Ui, WidgetText,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::Arc,
};

const PEER_PILL_MIN_DY: f32 = 20.0_f32;
const MAX_PEER_PILLS: usize = 6;
const PEER_GUTTER_LEFT_PAD: f32 = 10.0_f32;
const PEER_GUTTER_CARD_PAD: f32 = 10.0_f32;
const SLIM_RAIL_MIN_GUTTER_FOR_PILLS: f32 = 54.0_f32;

/// Compute the left gutter width needed before Column 1 so peer collaboration arcs
/// and their apex count pills (`L→K ×10`, etc.) sit cleanly between
/// `canvas_rect.left() + 10.0` and `col1.left() - 6.0` with zero clipping or card overlap.
pub(super) fn required_left_gutter_width(
    ui: &Ui,
    view: &View,
    scoped_personas: &[&PersonaNow],
) -> f32 {
    if scoped_personas.is_empty() {
        return 12.0_f32;
    }
    let visible_ids: HashSet<&str> = scoped_personas.iter().map(|p| p.id.as_str()).collect();
    let mut has_peer_arc = false;
    let mut max_count: u32 = 0;

    if scoped_personas.len() >= 2 {
        for &person in scoped_personas {
            for link in &person.peers {
                if link.count > 0
                    && link.peer.as_str() != person.id.as_str()
                    && visible_ids.contains(link.peer.as_str())
                {
                    has_peer_arc = true;
                    if link.count > max_count {
                        max_count = link.count;
                    }
                }
            }
        }
        if let Some(h) = view.flow.hottest_peer_handoff_for(view.scope_work) {
            if h.from != h.to
                && visible_ids.contains(h.from.as_str())
                && visible_ids.contains(h.to.as_str())
            {
                has_peer_arc = true;
                if max_count == 0 {
                    max_count = 1;
                }
            }
        }
    }

    if has_peer_arc {
        let sample = format!("W→W ×{}", max_count.max(1));
        let max_pill_text_w = WidgetText::from(design::mono_bold(&sample, 9.0_f32))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
            .size()
            .x
            .ceil();
        // Pill interior width (`text + 9.0`) + `10.0px` left clearance + `14.0px` right clearance
        // so pills and their 2px hover halos stay cleanly clear of `x=0` and `col1.left()`.
        let max_pill_w_needed = max_pill_text_w + 9.0_f32;
        return (PEER_GUTTER_LEFT_PAD + max_pill_w_needed + 14.0_f32).clamp(78.0_f32, 96.0_f32);
    }

    let has_self_loop = scoped_personas.iter().any(|person| {
        let eff_work = view.scope_work.or(person.work.as_deref());
        view.flow.persona_for_scope(&person.id, eff_work).is_some_and(|fp| {
            fp.self_iteration_streak >= 2
                || fp
                    .last_passed_to
                    .as_ref()
                    .is_some_and(|t| matches!(t, RelayTarget::SelfLoop { .. }))
        })
    });
    if has_self_loop {
        24.0_f32
    } else {
        14.0_f32
    }
}

fn layout_is_slim_rail(layout: &LayoutMetrics) -> bool {
    (layout.col2 == Rect::NOTHING && layout.col3 == Rect::NOTHING)
        || (layout.col1.left() - layout.gutter_x0) < SLIM_RAIL_MIN_GUTTER_FOR_PILLS
}

#[allow(clippy::too_many_arguments)]
fn place_peer_pill_rect(
    ctrl: [Pos2; 4],
    pill_w: f32,
    pill_h: f32,
    min_x: f32,
    max_x: f32,
    body_clip: Rect,
    placed_pills: &[Rect],
) -> Option<Rect> {
    let y_pad = 4.0_f32;
    if body_clip.height() < pill_h + y_pad * 2.0_f32 {
        return None;
    }
    let min_y = body_clip.top() + y_pad;
    let max_y = (body_clip.bottom() - pill_h - y_pad).max(min_y);

    let collides = |cand: Rect| -> bool {
        placed_pills.iter().any(|r| {
            (r.center().y - cand.center().y).abs() < PEER_PILL_MIN_DY
                || r.expand(2.0_f32).intersects(cand)
        })
    };

    // Pass A: sample from curve apex outward, clamping strictly inside the gutter & viewport
    for t in [0.50_f32, 0.40_f32, 0.60_f32, 0.30_f32, 0.70_f32, 0.22_f32, 0.78_f32] {
        let pt = cubic_bezier_point(ctrl, t);
        let x = (pt.x - pill_w * 0.5_f32).clamp(min_x, max_x);
        let y = (pt.y - pill_h * 0.5_f32).clamp(min_y, max_y);
        let cand = Rect::from_min_size(pos2(x, y), vec2(pill_w, pill_h));
        if !collides(cand) {
            return Some(cand);
        }
    }

    // Pass B: gentle vertical stagger around apex Y when two arcs share a midpoint Y
    let apex = cubic_bezier_point(ctrl, 0.50_f32);
    let base_x = (apex.x - pill_w * 0.5_f32).clamp(min_x, max_x);
    let raw_lo = (ctrl[0].y.min(ctrl[3].y) - 8.0_f32).clamp(min_y, max_y);
    let raw_hi = (ctrl[0].y.max(ctrl[3].y) + 8.0_f32 - pill_h).clamp(min_y, max_y);
    let arc_lo_y = raw_lo.min(raw_hi);
    let arc_hi_y = raw_lo.max(raw_hi);
    for step in [
        PEER_PILL_MIN_DY,
        -PEER_PILL_MIN_DY,
        PEER_PILL_MIN_DY * 1.85_f32,
        -PEER_PILL_MIN_DY * 1.85_f32,
        PEER_PILL_MIN_DY * 2.7_f32,
        -PEER_PILL_MIN_DY * 2.7_f32,
    ] {
        let y = (apex.y - pill_h * 0.5_f32 + step)
            .clamp(arc_lo_y, arc_hi_y)
            .clamp(min_y, max_y);
        let cand = Rect::from_min_size(pos2(base_x, y), vec2(pill_w, pill_h));
        if !collides(cand) {
            return Some(cand);
        }
    }

    None
}

fn place_slim_arc_hit(
    ctrl: [Pos2; 4],
    gutter_x0: f32,
    col1_left: f32,
    body_clip: Rect,
    placed: &[Rect],
) -> Option<Rect> {
    let hit_w = 24.0_f32;
    let hit_h = 22.0_f32;
    let min_x = gutter_x0 + 2.0_f32;
    let max_x = (col1_left - hit_w - 2.0_f32).max(min_x);
    if body_clip.height() < hit_h + 4.0_f32 {
        return None;
    }
    let min_y = body_clip.top() + 2.0_f32;
    let max_y = (body_clip.bottom() - hit_h - 2.0_f32).max(min_y);
    for t in [0.50_f32, 0.38_f32, 0.62_f32, 0.28_f32, 0.72_f32, 0.20_f32, 0.80_f32] {
        let pt = cubic_bezier_point(ctrl, t);
        let cx = (pt.x - hit_w * 0.5_f32).clamp(min_x, max_x);
        let cy = (pt.y - hit_h * 0.5_f32).clamp(min_y, max_y);
        let cand = Rect::from_min_size(pos2(cx, cy), vec2(hit_w, hit_h));
        if !placed.iter().any(|r| r.intersects(cand)) {
            return Some(cand);
        }
    }
    None
}

struct PeerArc<'a> {
    idx_a: usize,
    idx_b: usize,
    id_a: &'a str,
    id_b: &'a str,
    rect_a: Rect,
    rect_b: Rect,
    count: u32,
    last_seq: i64,
    snippet: Option<&'a str>,
    dir_a_to_b: bool,
}

fn peer_initial(model: &StageModel, id: &str) -> char {
    model
        .label(id)
        .trim()
        .chars()
        .find(|c| c.is_alphanumeric())
        .and_then(|c| c.to_uppercase().next())
        .unwrap_or('?')
}

fn shape_peer_pill(
    ui: &Ui,
    from_init: char,
    to_init: char,
    count: u32,
    max_w: f32,
    pad_x: f32,
) -> Arc<egui::Galley> {
    let full = format!("{from_init}→{to_init} ×{count}");
    let g_full = WidgetText::from(design::mono_bold(&full, 9.0_f32)).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    if g_full.size().x + pad_x <= max_w {
        return g_full;
    }
    let tight = format!("{from_init}→{to_init}×{count}");
    let g_tight = WidgetText::from(design::mono_bold(&tight, 8.6_f32)).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    if g_tight.size().x + pad_x <= max_w {
        return g_tight;
    }
    WidgetText::from(design::mono_bold(&tight, 8.6_f32)).into_galley(
        ui,
        Some(TextWrapMode::Truncate),
        (max_w - pad_x).max(12.0_f32),
        TextStyle::Small,
    )
}

pub(super) fn paint_right_arrowhead(
    painter: &egui::Painter,
    tip: Pos2,
    length: f32,
    half_height: f32,
    color: Color32,
) {
    let pts = vec![
        tip,
        pos2(tip.x - length, tip.y - half_height),
        pos2(tip.x - length, tip.y + half_height),
    ];
    painter.add(Shape::convex_polygon(pts, color, Stroke::NONE));
}

#[allow(clippy::too_many_arguments)]
fn paint_self_iteration_loops(
    painter: &egui::Painter,
    view: &View,
    layout: &LayoutMetrics,
    scoped_by_id: &BTreeMap<&str, &PersonaNow>,
    persona_order: &[(&str, Rect)],
    active_lit: &LitSet,
    time: f64,
    animating: bool,
    p: theme::Palette,
    dark: bool,
) {
    for &(pid, rect) in persona_order {
        let person = scoped_by_id.get(pid).copied();
        let eff_work = view
            .scope_work
            .or_else(|| person.and_then(|pr| pr.work.as_deref()));
        let flow_p = view.flow.persona_for_scope(pid, eff_work);
        let streak = flow_p.map_or(0, |fp| fp.self_iteration_streak);
        let is_self_loop = flow_p
            .and_then(|fp| fp.last_passed_to.as_ref())
            .is_some_and(|t| matches!(t, RelayTarget::SelfLoop { .. }));
        if !(streak >= 2 || is_self_loop) {
            continue;
        }

        let cy = rect.center().y;
        let x = rect.left();
        // Tuck cleanly left of `card.left()` inside the wider left-gutter peer arcs.
        let max_depth = if layout_is_slim_rail(layout) {
            11.5_f32
        } else {
            15.0_f32
        };
        let loop_depth = max_depth.min((x - layout.gutter_x0 - 4.0_f32).max(8.0_f32));
        let ctrl_dx = loop_depth * 1.333_f32;
        let p0 = pos2(x, cy - 9.0_f32);
        let p3 = pos2(x, cy + 9.0_f32);
        let ctrl = [
            p0,
            pos2(x - ctrl_dx, cy - 11.5_f32),
            pos2(x - ctrl_dx, cy + 11.5_f32),
            p3,
        ];

        let is_live = person.is_some_and(|pr| pr.state.is_live());
        let is_lit = active_lit.is_empty() || active_lit.has_persona(pid);
        let base_col = if is_live {
            p.amber.lerp_to_gamma(p.ink(TEAL), 0.35_f32)
        } else {
            p.amber
        };
        let alpha = if !is_lit {
            if dark { 0.16_f32 } else { 0.24_f32 }
        } else if is_live {
            0.90_f32
        } else if dark {
            0.74_f32
        } else {
            0.82_f32
        };
        let loop_col = p.ink(base_col).gamma_multiply(alpha);

        if is_live && is_lit {
            paint_bezier_solid(
                painter,
                ctrl,
                Stroke::new(3.6_f32, loop_col.gamma_multiply(0.18_f32)),
            );
        }
        paint_bezier_solid(painter, ctrl, Stroke::new(1.35_f32, loop_col));
        painter.circle_filled(p0, 1.8_f32, loop_col);
        paint_right_arrowhead(
            painter,
            pos2(p3.x - 0.5_f32, p3.y),
            4.5_f32,
            2.1_f32,
            loop_col,
        );

        // Orbiting dot ONLY when `animating && is_live`; completely static at 0.0 Hz idle!
        if animating && is_live && is_lit {
            let t = ((time * 0.65_f64 + phase_for(pid)) % 1.0_f64) as f32;
            let pt = cubic_bezier_point(ctrl, t);
            let orb_col = p.ink(base_col);
            painter.circle_filled(pt, 4.0_f32, orb_col.gamma_multiply(0.22_f32));
            painter.circle_filled(pt, 2.0_f32, orb_col.gamma_multiply(0.95_f32));
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_peer_arcs(
    ui: &mut Ui,
    painter: &egui::Painter,
    view: &View,
    layout: &LayoutMetrics,
    scoped_personas: &[&PersonaNow],
    persona_order: &[(&str, Rect)],
    active_lit: &LitSet,
    time: f64,
    animating: bool,
    focus: &mut Focus,
    actions: &mut Actions,
    p: theme::Palette,
    dark: bool,
) {
    let scoped_by_id: BTreeMap<&str, &PersonaNow> = scoped_personas
        .iter()
        .map(|&pr| (pr.id.as_str(), pr))
        .collect();
    if persona_order.len() < 2 {
        paint_self_iteration_loops(
            painter,
            view,
            layout,
            &scoped_by_id,
            persona_order,
            active_lit,
            time,
            animating,
            p,
            dark,
        );
        return;
    }
    let model = view.model;
    let visible_idx: BTreeMap<&str, (usize, Rect)> = persona_order
        .iter()
        .enumerate()
        .map(|(i, &(id, rect))| (id, (i, rect)))
        .collect();
    let mut arcs: Vec<PeerArc<'_>> = Vec::new();
    for (i, &(id_a, rect_a)) in persona_order.iter().enumerate() {
        let Some(&person_a) = scoped_by_id.get(id_a) else {
            continue;
        };
        for link in &person_a.peers {
            if link.count == 0 {
                continue;
            }
            let Some(&(j, rect_b)) = visible_idx.get(link.peer.as_str()) else {
                continue;
            };
            if j <= i {
                continue;
            }
            let id_b = persona_order[j].0;
            let dir_a_to_b = match model.entry(link.last_seq) {
                Some(e) if e.actor == id_b && e.target == id_a => false,
                Some(e) if e.actor == id_a && e.target == id_b => true,
                _ => link.sent_count >= link.recv_count,
            };
            arcs.push(PeerArc {
                idx_a: i,
                idx_b: j,
                id_a,
                id_b,
                rect_a,
                rect_b,
                count: link.count,
                last_seq: link.last_seq,
                snippet: link.last_snippet.as_deref(),
                dir_a_to_b,
            });
        }
    }

    // Use the dedicated peer-to-peer handoff tracker so broadcast/user messages
    // never wipe out the active inter-persona relay arc.
    let flow_hottest = view.flow.hottest_peer_handoff_for(view.scope_work);
    if let Some(h) = flow_hottest {
        if h.from != h.to {
            if let (Some(&(i_from, r_from)), Some(&(i_to, r_to))) = (
                visible_idx.get(h.from.as_str()),
                visible_idx.get(h.to.as_str()),
            ) {
                let (idx_a, idx_b, id_a, id_b, rect_a, rect_b) = if i_from < i_to {
                    (i_from, i_to, persona_order[i_from].0, persona_order[i_to].0, r_from, r_to)
                } else {
                    (i_to, i_from, persona_order[i_to].0, persona_order[i_from].0, r_to, r_from)
                };
                if !arcs.iter().any(|a| a.idx_a == idx_a && a.idx_b == idx_b) {
                    arcs.push(PeerArc {
                        idx_a,
                        idx_b,
                        id_a,
                        id_b,
                        rect_a,
                        rect_b,
                        count: 1,
                        last_seq: h.seq.unwrap_or(0),
                        snippet: (!h.snippet.trim().is_empty()).then_some(h.snippet.as_str()),
                        dir_a_to_b: i_from < i_to,
                    });
                }
            }
        }
    }

    if arcs.is_empty() {
        paint_self_iteration_loops(
            painter,
            view,
            layout,
            &scoped_by_id,
            persona_order,
            active_lit,
            time,
            animating,
            p,
            dark,
        );
        return;
    }

    let hottest_match: Option<(usize, &HottestHandoff, bool)> = flow_hottest.and_then(|h| {
        arcs.iter().enumerate().find_map(|(idx, arc)| {
            if h.from == arc.id_a && h.to == arc.id_b {
                Some((idx, h, true))
            } else if h.from == arc.id_b && h.to == arc.id_a {
                Some((idx, h, false))
            } else {
                None
            }
        })
    });
    let hottest_arc_idx = hottest_match.map(|(idx, _, _)| idx);

    // Identify top 6 strongest pairs for apex count pills
    let mut ranked: Vec<usize> = (0..arcs.len()).collect();
    ranked.sort_by(|&a, &b| arcs[b].count.cmp(&arcs[a].count));
    let top_pill_indices: BTreeSet<usize> = ranked.iter().copied().take(MAX_PEER_PILLS).collect();

    // Paint weaker arcs first, strongest later, and the illuminated hottest handoff arc LAST on top
    let mut draw_order: Vec<usize> = (0..arcs.len()).collect();
    draw_order.sort_by(|&a, &b| {
        let a_hot = hottest_arc_idx == Some(a);
        let b_hot = hottest_arc_idx == Some(b);
        a_hot.cmp(&b_hot).then_with(|| arcs[a].count.cmp(&arcs[b].count))
    });

    let is_slim_rail = layout_is_slim_rail(layout);
    let mut placed_pills: Vec<Rect> = Vec::new();
    let mut pill_specs: Vec<(usize, [Pos2; 4], Color32, bool)> = Vec::new();
    let mut hottest_pill_spec: Option<(usize, [Pos2; 4], &HottestHandoff, bool, Color32, Color32, bool, f32)> = None;
    let mut hottest_spark: Option<([Pos2; 4], Color32, bool, bool)> = None;

    for idx in draw_order {
        let arc = &arcs[idx];
        let p0 = pos2(arc.rect_a.left(), arc.rect_a.center().y);
        let p3 = pos2(arc.rect_b.left(), arc.rect_b.center().y);
        let anchor_x = p0.x.min(p3.x);
        // For a symmetric horizontal-tangent cubic Bézier, apex X at t=0.5 is `anchor_x - 0.75 * depth`.
        // Bound the apex strictly inside the gutter so curves never clip off the left edge.
        let max_excursion = if is_slim_rail {
            18.0_f32.min((anchor_x - (layout.gutter_x0 + 5.0_f32)).max(8.0_f32))
        } else {
            (anchor_x - (layout.gutter_x0 + PEER_GUTTER_LEFT_PAD)).max(14.0_f32)
        };
        let frac = if persona_order.len() == 2 {
            0.85_f32
        } else {
            let span = arc.idx_b.saturating_sub(arc.idx_a) as f32;
            let stagger = ((arc.idx_a % 3) as f32) * 0.05_f32;
            (0.48_f32 + 0.17_f32 * (span - 1.0_f32).min(3.0_f32) + stagger).clamp(0.48_f32, 0.96_f32)
        };
        let depth = (max_excursion * frac) / 0.75_f32;
        let ctrl = [p0, pos2(p0.x - depth, p0.y), pos2(p3.x - depth, p3.y), p3];

        let col_a = p.ink(view.color(arc.id_a));
        let col_b = p.ink(view.color(arc.id_b));
        let blended = col_a.lerp_to_gamma(col_b, 0.5_f32);

        let a_lit = active_lit.has_persona(arc.id_a);
        let b_lit = active_lit.has_persona(arc.id_b);
        let endpoint_lit = !active_lit.is_empty() && (a_lit || b_lit);
        let dimmed = !active_lit.is_empty() && !endpoint_lit;
        let stroke_w = if is_slim_rail {
            0.95_f32 + (arc.count as f32).ln().clamp(0.0_f32, 1.15_f32)
        } else {
            1.2_f32 + (arc.count as f32).ln().clamp(0.0_f32, 2.2_f32)
        };

        if let Some((hot_idx, h, forward)) = hottest_match {
            if hot_idx == idx {
                let from_base = view.color(&h.from);
                let from_col = p.ink(from_base);
                let handoff_col = from_col.lerp_to_gamma(p.ink(TEAL), 0.35_f32);
                let inner_alpha = if endpoint_lit {
                    0.94_f32
                } else if dimmed {
                    if dark { 0.22_f32 } else { 0.30_f32 }
                } else if dark {
                    0.82_f32
                } else {
                    0.88_f32
                };
                let bloom_alpha = if dimmed { 0.06_f32 } else { 0.16_f32 };

                // Optical bloom + crisp inner directional stroke
                paint_bezier_solid(
                    painter,
                    ctrl,
                    Stroke::new(stroke_w + 3.4_f32, handoff_col.gamma_multiply(bloom_alpha)),
                );
                paint_bezier_solid(
                    painter,
                    ctrl,
                    Stroke::new((stroke_w + 0.35_f32).max(1.8_f32), handoff_col.gamma_multiply(inner_alpha)),
                );

                // Origin dot at sender port + crisp 6×5px filled directional arrowhead at recipient port (`to`)
                let (from_pt, to_pt) = if forward { (p0, p3) } else { (p3, p0) };
                painter.circle_filled(
                    from_pt,
                    2.5_f32,
                    handoff_col.gamma_multiply(inner_alpha.max(0.35_f32)),
                );
                paint_right_arrowhead(
                    painter,
                    pos2(to_pt.x - 0.5_f32, to_pt.y),
                    6.0_f32,
                    2.5_f32,
                    handoff_col.gamma_multiply(if dimmed { 0.38_f32 } else { 0.96_f32 }),
                );

                if !dimmed {
                    hottest_spark = Some((ctrl, handoff_col, forward, true));
                }
                hottest_pill_spec = Some((idx, ctrl, h, forward, from_base, handoff_col, endpoint_lit, stroke_w));
                continue;
            }
        }

        let legacy_hottest_dir = if flow_hottest.is_none() && view.scope_work.is_none() {
            model.hottest_peer_edge.as_ref().and_then(|(from, to, _ts)| {
                if from.as_str() == arc.id_a && to.as_str() == arc.id_b {
                    Some(true)
                } else if from.as_str() == arc.id_b && to.as_str() == arc.id_a {
                    Some(false)
                } else {
                    None
                }
            })
        } else {
            None
        };

        let alpha = if endpoint_lit {
            0.85_f32
        } else if dimmed {
            if dark { 0.10_f32 } else { 0.18_f32 }
        } else if legacy_hottest_dir.is_some() {
            if dark { 0.52_f32 } else { 0.60_f32 }
        } else if dark {
            0.28_f32
        } else {
            0.40_f32
        };
        let stroke = Stroke::new(stroke_w, blended.gamma_multiply(alpha));

        paint_bezier_solid(painter, ctrl, stroke);
        painter.circle_filled(p0, 2.2_f32, blended.gamma_multiply(alpha.max(0.25_f32)));
        painter.circle_filled(p3, 2.2_f32, blended.gamma_multiply(alpha.max(0.25_f32)));
        // Directional chevron along standard peer arcs so collaboration direction reads clearly
        let chev_col = blended.gamma_multiply((alpha * 1.25_f32).clamp(0.28_f32, 0.92_f32));
        if let Some(forward) = legacy_hottest_dir {
            let target = if forward { p3 } else { p0 };
            paint_right_arrowhead(painter, pos2(target.x - 0.5_f32, target.y), 4.8_f32, 2.1_f32, chev_col);
        } else {
            paint_right_arrowhead(painter, pos2(p0.x - 0.5_f32, p0.y), 4.0_f32, 1.8_f32, chev_col);
            paint_right_arrowhead(painter, pos2(p3.x - 0.5_f32, p3.y), 4.0_f32, 1.8_f32, chev_col);
        }

        if let Some(forward) = legacy_hottest_dir {
            if !dimmed {
                let spark_col = if forward { col_a } else { col_b }.lerp_to_gamma(p.ink(TEAL), 0.35_f32);
                hottest_spark = Some((ctrl, spark_col, forward, false));
            }
        }

        if is_slim_rail || top_pill_indices.contains(&idx) {
            pill_specs.push((idx, ctrl, blended, endpoint_lit));
        }
    }

    // Tucked left-gutter `↻` self-iteration loops cleanly inside peer arcs
    paint_self_iteration_loops(
        painter,
        view,
        layout,
        &scoped_by_id,
        persona_order,
        active_lit,
        time,
        animating,
        p,
        dark,
    );

    // Live directional conversation spark along the hottest peer arc (kinetic ONLY when animating; 0.0 Hz idle!)
    if let Some((ctrl, spark_col, forward, has_flow_arrow)) = hottest_spark {
        if animating {
            let u = ((time * 0.36_f64) % 1.0_f64) as f32;
            let t = if forward { u } else { 1.0_f32 - u };
            let env = (u / 0.10_f32).min(1.0_f32) * ((1.0_f32 - u) / 0.10_f32).min(1.0_f32);
            let trail_u = (u - 0.055_f32).rem_euclid(1.0_f32);
            let trail_t = if forward { trail_u } else { 1.0_f32 - trail_u };
            let trail_env =
                (trail_u / 0.10_f32).min(1.0_f32) * ((1.0_f32 - trail_u) / 0.10_f32).min(1.0_f32);
            let trail_pt = cubic_bezier_point(ctrl, trail_t);
            painter.circle_filled(
                trail_pt,
                3.6_f32,
                spark_col.gamma_multiply(0.14_f32 * trail_env),
            );
            painter.circle_filled(
                trail_pt,
                1.8_f32,
                spark_col.gamma_multiply(0.55_f32 * trail_env),
            );
            let pt = cubic_bezier_point(ctrl, t);
            painter.circle_filled(pt, 5.8_f32, spark_col.gamma_multiply(0.22_f32 * env));
            painter.circle_filled(pt, 2.9_f32, spark_col.gamma_multiply(0.95_f32 * env));
            painter.circle_filled(
                pt,
                1.2_f32,
                Color32::from_rgba_unmultiplied(255, 255, 255, (215.0_f32 * env) as u8),
            );
        } else if !has_flow_arrow {
            // Calm static marker when workspace is completely idle (0.0 Hz) and no flow arrow is shown
            let pt = cubic_bezier_point(ctrl, if forward { 0.56_f32 } else { 0.44_f32 });
            painter.circle_filled(pt, 4.2_f32, spark_col.gamma_multiply(0.18_f32));
            painter.circle_filled(pt, 2.1_f32, spark_col.gamma_multiply(0.75_f32));
        }
    }

    if is_slim_rail {
        // Slim Delta Rail mode (`CHANGES` view): suppress text pills so crushed/truncated `L…`
        // labels never paint over persona card borders; keep thin curves inside the narrow gutter
        // with crisp apex hover tooltips (`Lyra → Kestrel ×10`) and click-to-inspect.
        let mut placed_hits: Vec<Rect> = Vec::new();
        if let Some((idx, ctrl, h, forward, _from_base, handoff_col, _endpoint_lit, stroke_w)) =
            hottest_pill_spec
        {
            let arc = &arcs[idx];
            if let Some(hit_rect) = place_slim_arc_hit(
                ctrl,
                layout.gutter_x0,
                layout.col1.left(),
                layout.body_clip,
                &placed_hits,
            ) {
                placed_hits.push(hit_rect);
                let resp = ui
                    .interact(
                        hit_rect,
                        ui.id().with(("peer-hottest-rail-arc", h.relay_id)),
                        Sense::click(),
                    )
                    .on_hover_cursor(CursorIcon::PointingHand);
                let hovered = resp.hovered();
                let resp = if hovered {
                    paint_bezier_solid(
                        painter,
                        ctrl,
                        Stroke::new(stroke_w + 3.0_f32, handoff_col.gamma_multiply(0.24_f32)),
                    );
                    paint_bezier_solid(
                        painter,
                        ctrl,
                        Stroke::new(
                            (stroke_w + 0.6_f32).max(1.8_f32),
                            handoff_col.gamma_multiply(0.96_f32),
                        ),
                    );
                    let to_pt = if forward { ctrl[3] } else { ctrl[0] };
                    paint_right_arrowhead(
                        painter,
                        pos2(to_pt.x - 0.5_f32, to_pt.y),
                        5.2_f32,
                        2.2_f32,
                        handoff_col,
                    );
                    painter.circle_filled(hit_rect.center(), 3.2_f32, handoff_col);
                    if tooltips_allowed(ui, view) {
                        let from_name = model.label(&h.from);
                        let to_name = model.label(&h.to);
                        let snip = h.snippet.trim();
                        let tip = if !snip.is_empty() {
                            format!(
                                "{from_name} → {to_name} ×{}\n{}\nClick to inspect in Flow & Outputs",
                                arc.count,
                                clip(snip, 140),
                            )
                        } else {
                            format!(
                                "{from_name} → {to_name} ×{}\nClick to inspect in Flow & Outputs",
                                arc.count,
                            )
                        };
                        resp.on_hover_text(tip)
                    } else {
                        resp
                    }
                } else {
                    resp
                };
                if resp.clicked() {
                    actions.push(Action::InspectFlowRelay {
                        relay_id: h.relay_id,
                        expand: false,
                    });
                }
            }
        }

        pill_specs.sort_by(|a, b| arcs[b.0].count.cmp(&arcs[a.0].count));
        for (idx, ctrl, blended, _endpoint_lit) in pill_specs {
            let arc = &arcs[idx];
            let (src_id, dst_id) = if arc.dir_a_to_b {
                (arc.id_a, arc.id_b)
            } else {
                (arc.id_b, arc.id_a)
            };
            let Some(hit_rect) = place_slim_arc_hit(
                ctrl,
                layout.gutter_x0,
                layout.col1.left(),
                layout.body_clip,
                &placed_hits,
            ) else {
                continue;
            };
            placed_hits.push(hit_rect);
            let resp = ui
                .interact(
                    hit_rect,
                    ui.id().with(("peer-arc-rail-hit", arc.id_a, arc.id_b)),
                    Sense::click(),
                )
                .on_hover_cursor(CursorIcon::PointingHand);
            let hovered = resp.hovered();
            let resp = if hovered {
                let hover_w = 1.3_f32 + (arc.count as f32).ln().clamp(0.0_f32, 1.8_f32);
                paint_bezier_solid(
                    painter,
                    ctrl,
                    Stroke::new(hover_w, blended.gamma_multiply(0.90_f32)),
                );
                painter.circle_filled(ctrl[0], 2.4_f32, blended.gamma_multiply(0.92_f32));
                painter.circle_filled(ctrl[3], 2.4_f32, blended.gamma_multiply(0.92_f32));
                painter.circle_filled(hit_rect.center(), 3.0_f32, blended.gamma_multiply(0.95_f32));
                if tooltips_allowed(ui, view) {
                    let from_name = model.label(src_id);
                    let to_name = model.label(dst_id);
                    let tip = match arc.snippet.filter(|s| !s.trim().is_empty()) {
                        Some(snip) => format!(
                            "{from_name} → {to_name} ×{}\nLatest: \"{}\"",
                            arc.count,
                            clip(snip, 140)
                        ),
                        None => format!("{from_name} → {to_name} ×{}", arc.count),
                    };
                    resp.on_hover_text(tip)
                } else {
                    resp
                }
            } else {
                resp
            };
            if resp.clicked() {
                *focus = Focus::Event(arc.last_seq);
            }
        }
        return;
    }

    let card_left = persona_order
        .iter()
        .map(|(_, r)| r.left())
        .fold(layout.col1.left() + super::COL_INSET_X, f32::min);
    let pill_min_x = layout.gutter_x0 + PEER_GUTTER_LEFT_PAD;
    let pill_right_limit =
        (card_left - PEER_GUTTER_CARD_PAD).min(layout.col1.left() - 6.0_f32);
    let max_pill_w = (pill_right_limit - pill_min_x).max(0.0_f32);
    if max_pill_w < 20.0_f32 {
        return;
    }

    // Priority Pass 0: Place the illuminated hottest-handoff exchange badge (`S→V ×N`, full `From → To` in hover tooltip)
    let mut hottest_pill_to_paint: Option<(Rect, Arc<egui::Galley>, Color32, bool)> = None;
    if let Some((idx, ctrl, h, forward, from_base, handoff_col, endpoint_lit, stroke_w)) = hottest_pill_spec {
        let arc = &arcs[idx];
        let from_init = peer_initial(model, &h.from);
        let to_init = peer_initial(model, &h.to);
        let hot_max_w = max_pill_w;
        let galley = shape_peer_pill(ui, from_init, to_init, arc.count, hot_max_w, 8.0_f32);
        let pill_w = (galley.size().x + 8.0_f32).min(hot_max_w);
        let pill_h = (galley.size().y + 4.0_f32).clamp(16.0_f32, 18.0_f32);
        let pill_max_x = (pill_right_limit - pill_w).max(pill_min_x);

        let chosen_rect = place_peer_pill_rect(
            ctrl,
            pill_w,
            pill_h,
            pill_min_x,
            pill_max_x,
            layout.body_clip,
            &placed_pills,
        );
        if let Some(pill_rect) = chosen_rect {
            placed_pills.push(pill_rect);
            let resp = ui
                .interact(
                    pill_rect,
                    ui.id().with(("peer-hottest-pill", h.relay_id)),
                    Sense::click(),
                )
                .on_hover_cursor(CursorIcon::PointingHand);
            let hovered = resp.hovered();
            let resp = if hovered {
                // Re-stroke arc & arrowhead vividly on hover before painting pills
                paint_bezier_solid(
                    painter,
                    ctrl,
                    Stroke::new(stroke_w + 4.0_f32, handoff_col.gamma_multiply(0.24_f32)),
                );
                paint_bezier_solid(
                    painter,
                    ctrl,
                    Stroke::new((stroke_w + 0.6_f32).max(2.1_f32), handoff_col.gamma_multiply(0.98_f32)),
                );
                let to_pt = if forward { ctrl[3] } else { ctrl[0] };
                paint_right_arrowhead(
                    painter,
                    pos2(to_pt.x - 0.5_f32, to_pt.y),
                    6.0_f32,
                    2.5_f32,
                    handoff_col,
                );
                if tooltips_allowed(ui, view) {
                    resp.on_hover_text(format_handoff_tooltip(view, h))
                } else {
                    resp
                }
            } else {
                resp
            };
            if resp.clicked() {
                actions.push(Action::InspectFlowRelay {
                    relay_id: h.relay_id,
                    expand: false,
                });
            }
            hottest_pill_to_paint = Some((pill_rect, galley, from_base, hovered || endpoint_lit));
        }
    }

    // Pass 1: Layout remaining apex count pills (strongest first), resolve hover/click, and re-stroke hovered arcs BEFORE painting pills.
    pill_specs.sort_by(|a, b| arcs[b.0].count.cmp(&arcs[a.0].count));
    let mut pills_to_paint = Vec::with_capacity(pill_specs.len());
    for (idx, ctrl, blended, endpoint_lit) in pill_specs {
        let arc = &arcs[idx];
        let (src_id, dst_id) = if arc.dir_a_to_b {
            (arc.id_a, arc.id_b)
        } else {
            (arc.id_b, arc.id_a)
        };
        let from_init = peer_initial(model, src_id);
        let to_init = peer_initial(model, dst_id);
        let galley = shape_peer_pill(ui, from_init, to_init, arc.count, max_pill_w, 7.0_f32);
        let pill_w = (galley.size().x + 7.0_f32).min(max_pill_w);
        let pill_h = (galley.size().y + 3.0_f32).max(14.0_f32);
        let pill_max_x = (pill_right_limit - pill_w).max(pill_min_x);

        let Some(pill_rect) = place_peer_pill_rect(
            ctrl,
            pill_w,
            pill_h,
            pill_min_x,
            pill_max_x,
            layout.body_clip,
            &placed_pills,
        ) else {
            continue;
        };
        placed_pills.push(pill_rect);

        let resp = ui
            .interact(pill_rect, ui.id().with(("peer-arc-pill", arc.id_a, arc.id_b)), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);

        let hovered = resp.hovered();
        let resp = if hovered {
            // Re-stroke arc vividly on direct pill hover before painting pills (clean Z-order)
            let hover_w = 1.4_f32 + (arc.count as f32).ln().clamp(0.0_f32, 2.2_f32);
            paint_bezier_solid(painter, ctrl, Stroke::new(hover_w, blended.gamma_multiply(0.88_f32)));
            painter.circle_filled(ctrl[0], 2.6_f32, blended.gamma_multiply(0.92_f32));
            painter.circle_filled(ctrl[3], 2.6_f32, blended.gamma_multiply(0.92_f32));
            if tooltips_allowed(ui, view) {
                let label_a = model.label(arc.id_a);
                let label_b = model.label(arc.id_b);
                let tip = match arc.snippet.filter(|s| !s.trim().is_empty()) {
                    Some(snip) => format!(
                        "{label_a} ↔ {label_b} · {} exchanges\nLatest: \"{}\"",
                        arc.count,
                        clip(snip, 140)
                    ),
                    None => format!("{label_a} ↔ {label_b} · {} exchanges", arc.count),
                };
                resp.on_hover_text(tip)
            } else {
                resp
            }
        } else {
            resp
        };
        if resp.clicked() {
            *focus = Focus::Event(arc.last_seq);
        }
        pills_to_paint.push((pill_rect, galley, blended, endpoint_lit || hovered));
    }

    // Pass 2: Paint standard count apex pills above arc strokes.
    for (pill_rect, galley, blended, bright) in pills_to_paint {
        let pill_fill = if bright {
            p.panel.lerp_to_gamma(blended, if dark { 0.24_f32 } else { 0.14_f32 })
        } else {
            p.panel.lerp_to_gamma(p.field, 0.5_f32)
        };
        let ink = if bright {
            p.ink_on(blended, pill_fill)
        } else {
            p.ink_on(p.muted, pill_fill)
        };
        painter.rect_filled(pill_rect, CornerRadius::same(7), pill_fill);
        painter.rect_stroke(
            pill_rect,
            CornerRadius::same(7),
            Stroke::new(
                if bright { 1.0_f32 } else { 0.75_f32 },
                blended.gamma_multiply(if bright {
                    0.85_f32
                } else if dark {
                    0.36_f32
                } else {
                    0.46_f32
                }),
            ),
            StrokeKind::Inside,
        );
        let gsz = galley.size();
        painter.galley(
            pos2(
                pill_rect.center().x - gsz.x * 0.5_f32,
                pill_rect.center().y - gsz.y * 0.5_f32,
            ),
            galley,
            ink,
        );
    }

    // Pass 3: Paint illuminated hottest-handoff apex pill (`O→F`) cleanly on top with soft halo.
    if let Some((pill_rect, galley, from_base, hovered_or_lit)) = hottest_pill_to_paint {
        let halo_col = p.ink(from_base).gamma_multiply(if dark {
            if hovered_or_lit { 0.22_f32 } else { 0.14_f32 }
        } else if hovered_or_lit {
            0.16_f32
        } else {
            0.10_f32
        });
        painter.rect_filled(pill_rect.expand(2.0_f32), CornerRadius::same(11), halo_col);

        let pill_fill = if hovered_or_lit {
            p.panel.lerp_to_gamma(from_base, if dark { 0.28_f32 } else { 0.18_f32 })
        } else {
            widgets::dual_wash(p, dark, from_base)
        };
        let ink = p.ink_on(from_base, pill_fill);
        let border_col = if hovered_or_lit {
            ink
        } else {
            widgets::dual_border(p, dark, from_base)
        };
        painter.rect_filled(pill_rect, CornerRadius::same(9), pill_fill);
        painter.rect_stroke(
            pill_rect,
            CornerRadius::same(9),
            Stroke::new(1.25_f32, border_col),
            StrokeKind::Inside,
        );
        let gsz = galley.size();
        painter.galley(
            pos2(
                pill_rect.center().x - gsz.x * 0.5_f32,
                pill_rect.center().y - gsz.y * 0.5_f32,
            ),
            galley,
            ink,
        );
    }
}

pub(super) struct OutcomePort<'a> {
    pos: Pos2,
    persona_id: &'a str,
    work_id: &'a str,
    is_live: bool,
    lit: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StrandPosture {
    Active,
    Invited,
    Inactive,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_persona_work_strands<'a>(
    painter: &egui::Painter,
    view: &View<'a>,
    scoped_personas: &[&'a PersonaNow],
    persona_rects: &BTreeMap<&'a str, Rect>,
    work_rects: &BTreeMap<&'a str, Rect>,
    outcome_anchors: &BTreeMap<&'a str, Pos2>,
    outcome_ports: &mut Vec<OutcomePort<'a>>,
    work_center_targeted: &mut HashSet<&'a str>,
    persona_has_outgoing: &mut HashSet<&'a str>,
    active_lit: &LitSet,
    focus: &Focus,
    time: f64,
    p: theme::Palette,
    dark: bool,
) {
    let model = view.model;
    let mut links: BTreeSet<(&'a str, &'a str)> = BTreeSet::new();

    // Derive visible `(persona_id, work_id)` strands directly from visible works + personas (ZERO `model.edges` scan, ZERO String clones!)
    for &wid in work_rects.keys() {
        if let Some(work) = model.work(wid) {
            for m in &work.members {
                if persona_rects.contains_key(m.as_str()) {
                    links.insert((m.as_str(), wid));
                }
            }
            for m in &work.invited_members {
                if persona_rects.contains_key(m.as_str()) {
                    links.insert((m.as_str(), wid));
                }
            }
            for (m, _) in &work.declined_members {
                if persona_rects.contains_key(m.as_str()) {
                    links.insert((m.as_str(), wid));
                }
            }
        }
    }
    for person in scoped_personas {
        let pid = person.id.as_str();
        if !persona_rects.contains_key(pid) {
            continue;
        }
        if let Some(wid) = person.work.as_deref() {
            if work_rects.contains_key(wid) {
                links.insert((pid, wid));
            }
        }
        for wid in &person.works {
            if work_rects.contains_key(wid.as_str()) {
                links.insert((pid, wid.as_str()));
            }
        }
    }

    let scoped_by_id: BTreeMap<&'a str, &'a PersonaNow> = scoped_personas
        .iter()
        .map(|&pr| (pr.id.as_str(), pr))
        .collect();

    // Order: dimmed/inactive first (0), default middle (1), highlighted/live on top (2)
    let mut ordered: Vec<(u8, &'a str, &'a str, StrandPosture)> = links
        .into_iter()
        .filter_map(|(pid, wid)| {
            let person = model
                .persona_in_work(pid, wid)
                .or_else(|| scoped_by_id.get(pid).copied());
            let work = model.work(wid);
            let state = person.map(|pr| pr.state);
            let is_member = work.is_some_and(|w| w.members.iter().any(|m| m.as_str() == pid));
            let is_invited =
                work.is_some_and(|w| w.invited_members.iter().any(|m| m.as_str() == pid));
            let is_declined = work
                .is_some_and(|w| w.declined_members.iter().any(|(m, _)| m.as_str() == pid));
            let primary_matches_work = person.is_some_and(|pr| pr.work.as_deref() == Some(wid));

            let posture = if state == Some(NowState::Retired) {
                StrandPosture::Inactive
            } else if is_invited
                || (!is_member && primary_matches_work && state == Some(NowState::Invited))
            {
                StrandPosture::Invited
            } else if is_member
                && !(primary_matches_work
                    && matches!(state, Some(NowState::Declined | NowState::Departed)))
            {
                StrandPosture::Active
            } else if is_declined
                || matches!(state, Some(NowState::Declined | NowState::Departed))
            {
                StrandPosture::Inactive
            } else {
                StrandPosture::Active
            };

            let explicitly_focused = matches!(focus, Focus::Persona(fp) if fp.as_str() == pid)
                || matches!(focus, Focus::Work(fw) if fw.as_str() == wid);
            if posture == StrandPosture::Inactive && !explicitly_focused {
                return None;
            }

            let is_live = posture == StrandPosture::Active
                && person.is_some_and(|pr| pr.state.is_live());
            let both_lit = active_lit.has_persona(pid) && active_lit.has_work(wid);
            let is_peer_in_persona_focus =
                matches!(focus, Focus::Persona(fp) if fp.as_str() != pid);
            let layer = if posture == StrandPosture::Inactive {
                0
            } else if both_lit {
                if is_peer_in_persona_focus { 1 } else { 2 }
            } else if active_lit.is_empty() && is_live {
                2
            } else if !active_lit.is_empty() {
                0
            } else {
                1
            };
            Some((layer, pid, wid, posture))
        })
        .collect();
    ordered.sort_by_key(|(layer, _, _, _)| *layer);

    let mut dash_pts: Vec<Pos2> = Vec::new();
    for (layer, pid, wid, posture) in ordered {
        let Some(&p_rect) = persona_rects.get(pid) else { continue };
        let Some(&w_rect) = work_rects.get(wid) else { continue };
        persona_has_outgoing.insert(pid);
        let person = model
            .persona_in_work(pid, wid)
            .or_else(|| scoped_by_id.get(pid).copied());
        let is_live =
            posture == StrandPosture::Active && person.is_some_and(|pr| pr.state.is_live());
        let is_acting = posture == StrandPosture::Active
            && person.is_some_and(|pr| pr.state == NowState::Acting);
        let is_waiting = posture == StrandPosture::Active
            && person.is_some_and(|pr| pr.state == NowState::Waiting);
        let both_lit = active_lit.has_persona(pid) && active_lit.has_work(wid);

        // Outcome-targeted Bézier anchoring: when this active persona has a visible `active_outcome_id`
        // inside `wid`, land the strand directly on that outcome row's left edge on the Work card.
        let outcome_target = if posture == StrandPosture::Active {
            person
                .and_then(|pr| pr.active_outcome_id.as_deref())
                .filter(|oref| model.outcome(oref).is_some_and(|o| o.work == wid))
                .and_then(|oref| outcome_anchors.get(oref).copied())
        } else {
            None
        };

        let start = p_rect.right_center();
        let end = if let Some(pt) = outcome_target {
            outcome_ports.push(OutcomePort {
                pos: pt,
                persona_id: pid,
                work_id: wid,
                is_live,
                lit: active_lit.is_empty() || both_lit,
            });
            pt
        } else {
            work_center_targeted.insert(wid);
            w_rect.left_center()
        };
        let dx = (end.x - start.x) * 0.48_f32;
        let ctrl = [start, pos2(start.x + dx, start.y), pos2(end.x - dx, end.y), end];

        match posture {
            StrandPosture::Invited => {
                // Pending invitation: unmistakable dashed amber strand
                let strand_col = p.ink(p.amber);
                let (width, alpha) = match layer {
                    2 => (1.9_f32, 0.90_f32),
                    0 => (1.0_f32, if dark { 0.16_f32 } else { 0.24_f32 }),
                    _ => (1.45_f32, if dark { 0.72_f32 } else { 0.78_f32 }),
                };
                let stroke = Stroke::new(width, strand_col.gamma_multiply(alpha));
                sample_bezier_into(ctrl, 24, &mut dash_pts);
                painter.extend(Shape::dashed_line(&dash_pts, stroke, 5.0_f32, 3.5_f32));
            }
            StrandPosture::Inactive => {
                // Declined / departed / retired (only drawn when explicitly focused): faint muted dotted/dashed strand
                let alpha = if dark { 0.32_f32 } else { 0.42_f32 };
                let stroke = Stroke::new(1.0_f32, p.muted.gamma_multiply(alpha));
                sample_bezier_into(ctrl, 24, &mut dash_pts);
                painter.extend(Shape::dashed_line(&dash_pts, stroke, 2.5_f32, 4.0_f32));
            }
            StrandPosture::Active => {
                let base_col = p.ink(view.color(pid));
                let strand_col = if is_live {
                    base_col.lerp_to_gamma(p.ink(TEAL), 0.45_f32)
                } else {
                    base_col
                };

                let (width, alpha) = match layer {
                    2 => (2.2_f32, 0.90_f32),
                    0 => (1.0_f32, if dark { 0.12_f32 } else { 0.20_f32 }),
                    _ => (1.3_f32, if dark { 0.48_f32 } else { 0.56_f32 }),
                };

                let is_selected_strand = *focus != Focus::None && both_lit;
                let show_under_glow =
                    layer == 2 && (is_selected_strand || !design::is_software_gl());
                if show_under_glow {
                    paint_bezier_solid(
                        painter,
                        ctrl,
                        Stroke::new(width + 3.2_f32, strand_col.gamma_multiply(0.16_f32)),
                    );
                }

                let stroke = Stroke::new(width, strand_col.gamma_multiply(alpha));
                if is_waiting && !both_lit && layer != 0 {
                    sample_bezier_into(ctrl, 22, &mut dash_pts);
                    painter.extend(Shape::dashed_line(&dash_pts, stroke, 4.5_f32, 3.5_f32));
                } else {
                    paint_bezier_solid(painter, ctrl, stroke);
                }

                // Kinetic energy pulse packets ONLY when live (strict 0.0 Hz idle CPU)
                if is_live && layer != 0 {
                    let streaming =
                        person.is_some_and(|pr| pr.stream_bytes > 0 || pr.live_draft.is_some());
                    let speed = if is_acting {
                        0.56_f64
                    } else if streaming {
                        0.50_f64
                    } else {
                        0.38_f64
                    };
                    let phase = phase_for(pid);
                    let lead_t = ((time * speed + phase) % 1.0_f64) as f32;
                    paint_strand_pulse_train(painter, ctrl, strand_col, lead_t, 1.0_f32);
                    if streaming || is_acting {
                        let echo_t = (lead_t + 0.5_f32) % 1.0_f32;
                        paint_strand_pulse_train(painter, ctrl, strand_col, echo_t, 0.72_f32);
                    }
                }
            }
        }
    }
}

fn paint_strand_pulse_train(
    painter: &egui::Painter,
    ctrl: [Pos2; 4],
    strand_col: Color32,
    lead_t: f32,
    intensity: f32,
) {
    // 3 staggered packets: leading crisp orb + 2 soft trailing glow halos
    const PACKETS: [(f32, f32, f32, bool); 3] = [
        (-0.125_f32, 0.54_f32, 0.42_f32, false),
        (-0.062_f32, 0.76_f32, 0.72_f32, false),
        (0.000_f32, 1.00_f32, 1.00_f32, true),
    ];
    for (offset, r_scale, a_scale, has_core) in PACKETS {
        let t = (lead_t + offset).rem_euclid(1.0_f32);
        let env = ((t / 0.085_f32).min(1.0_f32) * ((1.0_f32 - t) / 0.085_f32).min(1.0_f32))
            .clamp(0.0_f32, 1.0_f32);
        if env <= 0.02_f32 {
            continue;
        }
        let pt = cubic_bezier_point(ctrl, t);
        let alpha = a_scale * intensity * env;
        painter.circle_filled(
            pt,
            7.4_f32 * r_scale,
            strand_col.gamma_multiply(0.18_f32 * alpha),
        );
        painter.circle_filled(
            pt,
            3.5_f32 * r_scale,
            strand_col.gamma_multiply(alpha),
        );
        if has_core {
            painter.circle_filled(
                pt,
                1.45_f32 * intensity.max(0.75_f32),
                Color32::from_rgba_unmultiplied(255, 255, 255, (225.0_f32 * env * intensity) as u8),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_work_delivery_strands(
    painter: &egui::Painter,
    view: &View,
    work_rects: &BTreeMap<&str, Rect>,
    delivery_rects: &[(&str, &str, &str, Rect)],
    active_lit: &LitSet,
    focus: &Focus,
    p: theme::Palette,
    dark: bool,
) {
    let mut ordered: Vec<(u8, usize)> = delivery_rects
        .iter()
        .enumerate()
        .map(|(i, &(d_ref, _, _, _))| {
            let d_lit = active_lit.has_delivery(d_ref);
            let layer = if !active_lit.is_empty() && d_lit {
                2
            } else if !active_lit.is_empty() {
                0
            } else {
                1
            };
            (layer, i)
        })
        .collect();
    ordered.sort_by_key(|&(layer, _)| layer);

    let soft_gl = design::is_software_gl();
    let has_focus = *focus != Focus::None;
    for (layer, i) in ordered {
        let (_, wid, owner_id, d_rect) = delivery_rects[i];
        let Some(&w_rect) = work_rects.get(wid) else {
            continue;
        };
        let start = w_rect.right_center();
        let end = d_rect.left_center();
        let dx = (end.x - start.x) * 0.48_f32;
        let ctrl = [start, pos2(start.x + dx, start.y), pos2(end.x - dx, end.y), end];

        let owner_ink = if owner_id.is_empty() {
            p.muted
        } else {
            p.ink(view.color(owner_id))
        };
        match layer {
            2 => {
                if has_focus || !soft_gl {
                    paint_bezier_solid(
                        painter,
                        ctrl,
                        Stroke::new(4.8_f32, owner_ink.gamma_multiply(0.15_f32)),
                    );
                }
                paint_bezier_solid(
                    painter,
                    ctrl,
                    Stroke::new(2.0_f32, owner_ink.gamma_multiply(0.86_f32)),
                );
            }
            0 => {
                let alpha = if dark { 0.10_f32 } else { 0.18_f32 };
                paint_bezier_solid(painter, ctrl, Stroke::new(0.9_f32, owner_ink.gamma_multiply(alpha)));
            }
            _ => {
                let alpha = if dark { 0.34_f32 } else { 0.44_f32 };
                paint_bezier_solid(painter, ctrl, Stroke::new(1.15_f32, owner_ink.gamma_multiply(alpha)));
            }
        }
    }
}

fn paint_socket_port(
    painter: &egui::Painter,
    pt: Pos2,
    radius: f32,
    color: Color32,
    engaged: bool,
) {
    let r = if engaged { radius } else { (radius - 0.4_f32).max(2.0_f32) };
    painter.circle_filled(pt, r, color);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_anchor_ports(
    painter: &egui::Painter,
    view: &View,
    scoped_personas: &[&PersonaNow],
    persona_rects: &BTreeMap<&str, Rect>,
    persona_has_outgoing: &HashSet<&str>,
    work_rects: &BTreeMap<&str, Rect>,
    outcome_ports: &[OutcomePort<'_>],
    work_center_targeted: &HashSet<&str>,
    delivery_rects: &[(&str, &str, &str, Rect)],
    active_lit: &LitSet,
    p: theme::Palette,
    dark: bool,
) {
    let dimmed_alpha = if dark { 0.35_f32 } else { 0.55_f32 };
    let scoped_by_id: BTreeMap<&str, &PersonaNow> = scoped_personas
        .iter()
        .map(|&pr| (pr.id.as_str(), pr))
        .collect();

    // Persona right-edge junction dots — drawn ONLY when an outgoing strand exists
    for (&pid, rect) in persona_rects {
        if !persona_has_outgoing.contains(pid) {
            continue;
        }
        let person = scoped_by_id.get(pid).copied();
        let is_live = person.is_some_and(|pr| pr.state.is_live());
        let is_invited = person.is_some_and(|pr| pr.state == NowState::Invited);
        let is_inactive = person.is_some_and(|pr| {
            matches!(
                pr.state,
                NowState::Declined | NowState::Departed | NowState::Retired
            )
        });
        let lit = active_lit.is_empty() || active_lit.has_persona(pid);
        let col = if is_invited {
            p.ink(p.amber)
        } else if is_inactive {
            p.muted
        } else {
            p.ink(view.color(pid))
        };
        let dot_col = if !lit || is_inactive {
            p.border.gamma_multiply(dimmed_alpha)
        } else if is_live || is_invited || !active_lit.is_empty() {
            col
        } else {
            p.border.lerp_to_gamma(col, 0.62_f32)
        };
        paint_socket_port(
            painter,
            rect.right_center(),
            3.0_f32,
            dot_col,
            lit && (is_live || !active_lit.is_empty()) && !is_inactive,
        );
    }

    // Work left & right junction dots — left dot ONLY when a center-targeted strand actually lands here,
    // right dot ONLY when a visible delivery strand originates here.
    for (&wid, rect) in work_rects {
        let work = view.model.work(wid);
        let lit = active_lit.is_empty() || active_lit.has_work(wid);
        let work_live = work.is_some_and(|w| {
            w.is_open()
                && w.members.iter().any(|m| {
                    view.model
                        .persona_in_work(m, &w.id)
                        .is_some_and(|pr| pr.state.is_live())
                })
        });
        let accent_col = if work_live { p.ink(TEAL) } else { p.ink(p.accent) };
        let dot_col = if !lit {
            p.border.gamma_multiply(dimmed_alpha)
        } else if !active_lit.is_empty() || work_live {
            accent_col
        } else {
            p.border.lerp_to_gamma(accent_col, 0.55_f32)
        };
        let engaged = lit && (work_live || !active_lit.is_empty());
        if work_center_targeted.contains(wid) {
            paint_socket_port(painter, rect.left_center(), 3.2_f32, dot_col, engaged);
        }
        if delivery_rects.iter().any(|&(_, dwid, _, _)| dwid == wid) {
            paint_socket_port(painter, rect.right_center(), 3.2_f32, dot_col, engaged);
        }
    }

    // Outcome-targeted left-edge junction dots (deduplicated per row Y, prioritizing live/lit)
    let mut painted_outcome_rows: BTreeMap<(&str, i32), &OutcomePort<'_>> = BTreeMap::new();
    for port in outcome_ports {
        let key = (port.work_id, port.pos.y.round() as i32);
        painted_outcome_rows
            .entry(key)
            .and_modify(|existing| {
                if (port.lit, port.is_live) > (existing.lit, existing.is_live) {
                    *existing = port;
                }
            })
            .or_insert(port);
    }
    for port in painted_outcome_rows.into_values() {
        let col = p.ink(view.color(port.persona_id));
        let dot_col = if !port.lit {
            p.border.gamma_multiply(dimmed_alpha)
        } else if port.is_live {
            col.lerp_to_gamma(p.ink(TEAL), 0.35_f32)
        } else if !active_lit.is_empty() {
            col
        } else {
            p.border.lerp_to_gamma(col, 0.65_f32)
        };
        paint_socket_port(
            painter,
            port.pos,
            2.7_f32,
            dot_col,
            port.lit && (port.is_live || !active_lit.is_empty()),
        );
    }

    // Delivery left-edge junction dots tinted in owner color (only when connected to a visible work)
    for &(d_ref, d_wid, owner_id, rect) in delivery_rects {
        if !work_rects.contains_key(d_wid) {
            continue;
        }
        let lit = active_lit.is_empty() || active_lit.has_delivery(d_ref);
        let col = if owner_id.is_empty() {
            p.muted
        } else {
            p.ink(view.color(owner_id))
        };
        let dot_col = if lit {
            col.gamma_multiply(if active_lit.is_empty() { 0.80_f32 } else { 0.96_f32 })
        } else {
            p.border.gamma_multiply(dimmed_alpha)
        };
        paint_socket_port(painter, rect.left_center(), 2.8_f32, dot_col, lit && !active_lit.is_empty());
    }
}

fn paint_bezier_solid(painter: &egui::Painter, ctrl: [Pos2; 4], stroke: Stroke) {
    painter.add(egui::epaint::CubicBezierShape::from_points_stroke(
        ctrl,
        false,
        Color32::TRANSPARENT,
        stroke,
    ));
}

fn phase_for(id: &str) -> f64 {
    let mut h = 0u64;
    for b in id.bytes() {
        h = h.wrapping_mul(31).wrapping_add(u64::from(b));
    }
    (h % 1000) as f64 / 1000.0_f64
}
