//! Stage Canvas Column 1: Persona Living Cards, full-width Change Strip,
//! command/handoff badges, and status/tool pills.
use super::super::super::{widgets, TEAL};
use super::super::{
    model::{clip, Entry, Node, NowState, PersonaNow, StageModel, WorkNode},
    state_color,
    stream::{self, StreamMonitorState},
    Action, Actions, Focus, View,
};
use super::{
    delta_stage::{delta_is_visual, revision_compact_stat, revision_format_badge, revision_headline},
    lit_opacity, stage_hover_text, tooltips_allowed, LitSet, StageDeltaView, COL_INSET_X,
    CORAL_ISSUE,
};
use crate::desktop::{
    delta::{
        service::{DeltaService, Priority},
        ui as delta_ui, DeltaResult, FileRevision, FileRevisionLedger,
    },
    design,
    flow::{self, CommandRunSummary, HottestHandoff, RelayTarget},
    theme,
};
use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Margin, Rect,
    RichText, Sense, Stroke, StrokeKind, TextStyle, TextWrapMode, Ui, Vec2, WidgetText,
};
use std::{collections::BTreeMap, sync::Arc};

const SIGIL_SIZE: f32 = 48.0_f32;
const SIGIL_COMPACT_SIZE: f32 = 38.0_f32;
const SIGIL_RAIL_SIZE: f32 = 34.0_f32;
const PERSONA_MIN_H: f32 = 74.0_f32;

fn active_social_work<'a>(view: &View<'a>, person: &PersonaNow) -> Option<&'a WorkNode> {
    if let Some(wid) = view.scope_work {
        return view.model.work(wid).filter(|w| w.is_social());
    }
    person
        .work
        .as_deref()
        .and_then(|wid| view.model.work(wid))
        .filter(|w| w.is_social())
}

fn consider_persona_room_entry<'a>(
    model: &'a StageModel,
    work_id: &str,
    persona_id: &str,
    seq: i64,
    best_dialogue: &mut Option<&'a Entry>,
    best_invite: &mut Option<&'a Entry>,
) {
    let Some(entry) = model.entry(seq) else {
        return;
    };
    if entry.work != work_id || entry.actor != persona_id {
        return;
    }
    if entry.full_text.trim().is_empty() && entry.summary.trim().is_empty() {
        return;
    }
    match entry.kind.as_str() {
        "message" | "reply" => {
            if best_dialogue.is_none_or(|prev| entry.seq > prev.seq) {
                *best_dialogue = Some(entry);
            }
        }
        "invitation_response" => {
            if best_invite.is_none_or(|prev| entry.seq > prev.seq) {
                *best_invite = Some(entry);
            }
        }
        _ => {}
    }
}

fn latest_persona_room_entry<'a>(
    model: &'a StageModel,
    work_id: &str,
    persona_id: &str,
) -> Option<&'a Entry> {
    let mut best_dialogue: Option<&'a Entry> = None;
    let mut best_invite: Option<&'a Entry> = None;

    if let Some(seqs) = model.recent_dialogue_by_work.get(work_id) {
        for &seq in seqs {
            consider_persona_room_entry(
                model,
                work_id,
                persona_id,
                seq,
                &mut best_dialogue,
                &mut best_invite,
            );
        }
    }
    if let Some(seqs) = model.recent_by_work.get(work_id) {
        for &seq in seqs {
            consider_persona_room_entry(
                model,
                work_id,
                persona_id,
                seq,
                &mut best_dialogue,
                &mut best_invite,
            );
        }
    }
    if best_dialogue.is_none() {
        if let Some(seqs) = model.recent_by_persona.get(persona_id) {
            for &seq in seqs {
                consider_persona_room_entry(
                    model,
                    work_id,
                    persona_id,
                    seq,
                    &mut best_dialogue,
                    &mut best_invite,
                );
            }
        }
    }

    best_dialogue.or(best_invite)
}

fn is_task_jargon_in_social(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    lower.contains("result.deliver")
        || lower.contains("workspace.")
        || lower.contains("command.")
        || lower.contains("delivery.")
        || lower.contains("outcome.")
        || lower.contains("asset.")
        || lower.starts_with("running ")
        || lower.starts_with("queued ")
        || lower.starts_with("verifying ")
}

fn is_generic_room_doing(text: &str) -> bool {
    matches!(
        text.trim(),
        "" | "Quiet on the Stage"
            | "No open work"
            | "Participating"
            | "Ready to continue"
            | "Chose to wait"
            | "Waiting"
            | "Preparing next step…"
            | "Deciding what to do"
            | "Stopped on this work"
    )
}

fn clean_room_entry_note(entry: &Entry, root: &std::path::Path) -> Option<String> {
    let raw = if !entry.full_text.trim().is_empty() {
        entry.full_text.trim()
    } else {
        entry.summary.trim()
    };
    let cleaned =
        stream::sanitize_single_line_preview(&stream::strip_workspace_prefixes(raw, root));
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn social_room_fallback_status(work: &WorkNode, person: &PersonaNow) -> String {
    if work.invited_members.iter().any(|m| m == &person.id) {
        return "Invited to the tea room".to_owned();
    }
    if let Some((_, reason)) = work.declined_members.iter().find(|(m, _)| m == &person.id) {
        let r = reason.trim();
        return if r.is_empty() {
            "Declined invitation".to_owned()
        } else {
            format!("Declined: {}", clip(r, 120))
        };
    }
    if !work.is_open() {
        return "Tea room closed".to_owned();
    }
    if work.members.iter().any(|m| m == &person.id) {
        return "In the room · listening".to_owned();
    }
    "Quiet in the room".to_owned()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_personas_column<'a>(
    ui: &mut Ui,
    view: &View<'a>,
    stream: &StreamMonitorState,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    delta_view: &mut StageDeltaView,
    personas: &[&'a PersonaNow],
    col_rect: Rect,
    active_lit: &LitSet,
    has_focus: bool,
    hovered_node: Option<&Node>,
    time: f64,
    animating: bool,
    in_delta_rail: bool,
    focus: &mut Focus,
    actions: &mut Actions,
    next_hovered: &mut Option<Node>,
    persona_order: &mut Vec<(&'a str, Rect)>,
    persona_rects: &mut BTreeMap<&'a str, Rect>,
    p: theme::Palette,
    dark: bool,
) {
    if personas.is_empty() {
        ui.add_space(16.0_f32);
        ui.label(RichText::new("No personas in this work scope.").size(12.5_f32).color(p.muted));
        if view.scope_work.is_some()
            && ui
                .small_button("Show all work")
                .on_hover_cursor(CursorIcon::PointingHand)
                .clicked()
        {
            actions.push(Action::SetScope(None));
        }
        return;
    }

    let card_w = (col_rect.width() - COL_INSET_X * 2.0_f32).max(80.0_f32);
    let per_card_budget = if !in_delta_rail && personas.len() >= 3 {
        (col_rect.height() - 12.0_f32).max(1.0_f32) / personas.len() as f32
    } else {
        f32::INFINITY
    };
    let tight_vertical = !in_delta_rail && per_card_budget < 156.0_f32;
    let card_gap = if tight_vertical { 7.0_f32 } else { 10.0_f32 };
    let nudge_id = ui.id().with(if in_delta_rail {
        "stage-personas-delta-rail-nudge"
    } else {
        "stage-personas-nudge"
    });
    let mut scroll = egui::ScrollArea::vertical()
        .id_salt(if in_delta_rail {
            "stage-personas-delta-rail"
        } else {
            "stage-personas"
        })
        .max_height(col_rect.height())
        .auto_shrink([false, false]);
    if let Some(off) = ui.ctx().data_mut(|d| d.remove_temp::<f32>(nudge_id)) {
        scroll = scroll.vertical_scroll_offset(off);
    }
    let scroll_out = scroll.show(ui, |ui| {
        let mut hidden_above = 0usize;
        let mut hidden_below = 0usize;
        egui::Frame::new()
            .inner_margin(Margin::symmetric(COL_INSET_X as i8, 0))
            .show(ui, |ui| {
                ui.set_min_width(card_w);
                ui.add_space(2.0_f32);
                ui.spacing_mut().item_spacing.y = card_gap;
                for &person in personas {
                    let card_rect = paint_persona_card(
                        ui,
                        view,
                        stream,
                        ledger,
                        delta_service,
                        delta_view,
                        person,
                        card_w,
                        tight_vertical,
                        active_lit,
                        has_focus,
                        hovered_node,
                        time,
                        animating,
                        in_delta_rail,
                        focus,
                        actions,
                        next_hovered,
                        p,
                        dark,
                    );
                    if card_rect.top() < col_rect.top() - 6.0_f32 {
                        hidden_above += 1;
                    }
                    if card_rect.bottom() > col_rect.bottom() + 6.0_f32 {
                        hidden_below += 1;
                    }
                    if card_rect.intersects(col_rect) {
                        let vis_top = card_rect.top().max(col_rect.top());
                        let vis_bottom = card_rect.bottom().min(col_rect.bottom());
                        if vis_bottom - vis_top >= 16.0_f32 {
                            let inset = 10.0_f32.min((vis_bottom - vis_top) * 0.5_f32);
                            let anchor_y = card_rect
                                .center()
                                .y
                                .clamp(vis_top + inset, vis_bottom - inset);
                            let anchor_rect = Rect::from_min_max(
                                pos2(card_rect.left(), anchor_y),
                                pos2(card_rect.right(), anchor_y),
                            );
                            let pid = person.id.as_str();
                            persona_order.push((pid, anchor_rect));
                            persona_rects.insert(pid, anchor_rect);
                        }
                    }
                }
                ui.add_space(6.0_f32);
            });
        (hidden_above, hidden_below)
    });

    let (hidden_above, hidden_below) = scroll_out.inner;
    let max_offset = (scroll_out.content_size.y - scroll_out.inner_rect.height()).max(0.0_f32);
    if !in_delta_rail && max_offset > 2.0_f32 {
        let bay_bg = p
            .canvas
            .lerp_to_gamma(p.plinth, if dark { 0.56_f32 } else { 0.50_f32 });
        let step_y = (scroll_out.content_size.y / personas.len().max(1) as f32).max(96.0_f32);
        if hidden_above > 0
            && scroll_out.state.offset.y > 4.0_f32
            && paint_col_vscroll_cue(
                ui,
                col_rect,
                true,
                hidden_above,
                bay_bg,
                nudge_id.with("up"),
                p,
                dark,
            )
        {
            let raw = (scroll_out.state.offset.y - step_y).max(0.0_f32);
            let next = if raw < 16.0_f32 { 0.0_f32 } else { raw };
            ui.ctx().data_mut(|d| d.insert_temp(nudge_id, next));
            ui.ctx().request_repaint();
        }
        if hidden_below > 0
            && scroll_out.state.offset.y < max_offset - 4.0_f32
            && paint_col_vscroll_cue(
                ui,
                col_rect,
                false,
                hidden_below,
                bay_bg,
                nudge_id.with("down"),
                p,
                dark,
            )
        {
            let raw = scroll_out.state.offset.y + step_y;
            let next = if max_offset - raw < 20.0_f32 {
                max_offset
            } else {
                raw.min(max_offset)
            };
            ui.ctx().data_mut(|d| d.insert_temp(nudge_id, next));
            ui.ctx().request_repaint();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_col_vscroll_cue(
    ui: &mut Ui,
    col_rect: Rect,
    is_top: bool,
    hidden_count: usize,
    bay_bg: Color32,
    id: egui::Id,
    p: theme::Palette,
    dark: bool,
) -> bool {
    if col_rect.width() < 80.0_f32 || col_rect.height() < 64.0_f32 {
        return false;
    }
    let fade_h = if is_top { 10.0_f32 } else { 14.0_f32 };
    let fade_rect = if is_top {
        Rect::from_min_max(
            pos2(col_rect.left() + 2.0_f32, col_rect.top()),
            pos2(col_rect.right() - 2.0_f32, (col_rect.top() + fade_h).min(col_rect.bottom())),
        )
    } else {
        Rect::from_min_max(
            pos2(col_rect.left() + 2.0_f32, (col_rect.bottom() - fade_h).max(col_rect.top())),
            pos2(col_rect.right() - 2.0_f32, col_rect.bottom()),
        )
    };
    let solid = Color32::from_rgb(bay_bg.r(), bay_bg.g(), bay_bg.b()).gamma_multiply(0.84_f32);
    let (top_col, bot_col) = if is_top {
        (solid, Color32::TRANSPARENT)
    } else {
        (Color32::TRANSPARENT, solid)
    };
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(fade_rect.left_top(), top_col);
    mesh.colored_vertex(fade_rect.right_top(), top_col);
    mesh.colored_vertex(fade_rect.right_bottom(), bot_col);
    mesh.colored_vertex(fade_rect.left_bottom(), bot_col);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(col_rect));
    painter.add(egui::Shape::mesh(mesh));

    let label = if is_top {
        format!("▴ {hidden_count} above")
    } else {
        format!("▾ {hidden_count} more")
    };
    let galley = WidgetText::from(design::mono_bold(&label, 9.0_f32)).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    let gsz = galley.size();
    let pill_w = (gsz.x + 12.0_f32).ceil();
    let pill_h = 16.0_f32;
    let pill_y = if is_top {
        col_rect.top() + 2.0_f32
    } else {
        col_rect.bottom() - pill_h - 2.0_f32
    };
    // Tuck cleanly into the right edge (clear of the overlay scrollbar and left-aligned card footer text).
    let pill_x = (col_rect.right() - 14.0_f32 - pill_w).max(col_rect.left() + COL_INSET_X + 4.0_f32);
    let pill_rect = Rect::from_min_size(pos2(pill_x, pill_y), vec2(pill_w, pill_h));
    let resp = ui
        .interact(pill_rect, id, Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(if is_top {
            "Scroll up to earlier personas"
        } else {
            "Scroll down to more personas"
        });
    let hovered = resp.hovered();
    let fill = if hovered {
        p.panel
            .lerp_to_gamma(p.accent, if dark { 0.22_f32 } else { 0.14_f32 })
    } else {
        p.panel
    };
    let fill = Color32::from_rgb(fill.r(), fill.g(), fill.b());
    let ink = if hovered {
        p.ink_on(p.accent, fill)
    } else {
        p.ink_on(p.text, fill)
    };
    let border = if hovered {
        p.border_for(p.accent)
    } else {
        p.border
    };
    painter.rect(
        pill_rect,
        CornerRadius::same(9),
        fill,
        Stroke::new(0.85_f32, border),
        StrokeKind::Inside,
    );
    painter.galley(
        pos2(
            pill_rect.center().x - gsz.x * 0.5_f32,
            pill_rect.center().y - gsz.y * 0.5_f32,
        ),
        galley,
        ink,
    );
    resp.clicked()
}

#[allow(clippy::too_many_arguments)]
fn paint_persona_card(
    ui: &mut Ui,
    view: &View,
    stream: &StreamMonitorState,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    delta_view: &mut StageDeltaView,
    person: &PersonaNow,
    card_w: f32,
    tight_vertical: bool,
    active_lit: &LitSet,
    has_focus: bool,
    hovered_node: Option<&Node>,
    time: f64,
    animating: bool,
    in_delta_rail: bool,
    focus: &mut Focus,
    actions: &mut Actions,
    next_hovered: &mut Option<Node>,
    p: theme::Palette,
    dark: bool,
) -> Rect {
    let delta_filtered_self =
        in_delta_rail && delta_view.persona_filter.as_deref() == Some(person.id.as_str());
    let selected =
        matches!(focus, Focus::Persona(id) if id == &person.id) || delta_filtered_self;
    let hovered = matches!(hovered_node, Some(Node::Persona(id)) if id == &person.id);
    let is_lit = active_lit.has_persona(&person.id);
    let alpha = if in_delta_rail {
        if delta_view.persona_filter.is_none() || delta_filtered_self || hovered {
            1.0_f32
        } else if dark {
            0.62_f32
        } else {
            0.74_f32
        }
    } else {
        lit_opacity(dark, is_lit, active_lit.is_empty(), has_focus)
    };
    let persona_col = view.color(&person.id);
    let social_work = (!in_delta_rail)
        .then(|| active_social_work(view, person))
        .flatten();
    let in_social_room = social_work.is_some();
    let person_primary_in_scope = match view.scope_work {
        Some(wid) => person.work.as_deref() == Some(wid),
        None => true,
    };
    let display_state = if let Some(sw) = social_work {
        if person_primary_in_scope {
            person.state
        } else if sw.invited_members.iter().any(|m| m == &person.id) {
            NowState::Invited
        } else if sw.declined_members.iter().any(|(m, _)| m == &person.id) {
            NowState::Declined
        } else if !sw.is_open() {
            NowState::Stopped
        } else {
            NowState::Waiting
        }
    } else {
        person.state
    };
    let is_live_in_card = display_state.is_live() && (!in_social_room || person_primary_in_scope);
    let state_tone = state_color(display_state, p);

    let effective_work = view.scope_work.or(person.work.as_deref());
    let rev_scope = if in_delta_rail {
        view.scope_work
    } else {
        effective_work
    };
    let (rev_count, latest_rev) = if in_social_room {
        // Keep Evening Tea / social room persona cards clean of unrelated task file/asset chips.
        (0, None)
    } else {
        match rev_scope {
            None => (
                ledger.persona_revision_count(&person.id),
                ledger.latest_for_persona(&person.id),
            ),
            Some(wid) => {
                let mut count = 0usize;
                let mut latest = None;
                if let Some(idxs) = ledger.by_persona.get(&person.id) {
                    for &idx in idxs {
                        if let Some(rev) = ledger.revisions.get(idx) {
                            if rev.work_id == wid {
                                count += 1;
                                latest = Some(rev);
                            }
                        }
                    }
                }
                (count, latest)
            }
        }
    };

    let flow_p = (!in_delta_rail && !in_social_room)
        .then(|| view.flow.persona_for_scope(&person.id, effective_work))
        .flatten();
    let cmd_summary = flow_p.and_then(|fp| match effective_work {
        None => fp.live_command.as_deref().or(fp.last_command.as_deref()),
        Some(wid) => fp
            .live_command
            .as_deref()
            .filter(|c| c.work_id == wid)
            .or_else(|| {
                fp.recent_commands
                    .iter()
                    .find(|c| c.work_id == wid)
                    .map(Arc::as_ref)
            }),
    });
    let self_iter_streak = flow_p.map_or(0, |fp| fp.self_iteration_streak);
    let is_self_loop = flow_p
        .and_then(|fp| fp.last_passed_to.as_ref())
        .is_some_and(|t| matches!(t, RelayTarget::SelfLoop { .. }));
    let docked_handoff = (!in_delta_rail)
        .then(|| view.flow.hottest_peer_handoff_for(effective_work))
        .flatten()
        .filter(|h| h.to == person.id)
        .filter(|h| effective_work.is_none_or(|wid| h.work_id == wid))
        .filter(|h| social_work.is_none_or(|sw| h.work_id == sw.id));

    let has_rejection_streak =
        person.consecutive_rejections >= 2 && (!in_social_room || person_primary_in_scope);
    let is_paused = matches!(
        display_state,
        NowState::Paused | NowState::Canceled | NowState::Uncertain
    );

    let fill = if selected {
        p.panel.lerp_to_gamma(persona_col, if dark { 0.14_f32 } else { 0.08_f32 })
    } else if hovered {
        p.panel.lerp_to_gamma(p.hover, if dark { 0.60_f32 } else { 0.45_f32 })
    } else if has_rejection_streak || is_paused {
        p.panel
            .lerp_to_gamma(CORAL_ISSUE, if dark { 0.065_f32 } else { 0.042_f32 })
    } else if is_live_in_card {
        p.panel.lerp_to_gamma(TEAL, if dark { 0.055_f32 } else { 0.035_f32 })
    } else {
        p.panel
    };

    let card_stroke = if selected {
        let col = p.ink_on(persona_col, fill);
        Stroke::new(if in_delta_rail { 1.35_f32 } else { 1.5_f32 }, col)
    } else if hovered {
        let col = p.ink_on(persona_col, fill);
        Stroke::new(
            if in_delta_rail { 1.15_f32 } else { 1.35_f32 },
            col.gamma_multiply(0.82_f32),
        )
    } else if has_rejection_streak || is_paused {
        let col = p.border.lerp_to_gamma(
            p.ink(CORAL_ISSUE),
            if dark { 0.68_f32 } else { 0.58_f32 },
        );
        Stroke::new(1.25_f32, col)
    } else if is_live_in_card {
        let col = p.border.lerp_to_gamma(p.ink(TEAL), if dark { 0.65_f32 } else { 0.55_f32 });
        Stroke::new(1.25_f32, col)
    } else if is_lit && !active_lit.is_empty() {
        Stroke::new(1.2_f32, widgets::dual_border(p, dark, persona_col))
    } else {
        Stroke::new(1.0_f32, p.border)
    };

    let mut card_rect = Rect::NOTHING;
    ui.scope(|ui| {
        if alpha < 0.99_f32 {
            ui.multiply_opacity(alpha);
        }
        let compact_card = card_w < 248.0_f32 || in_delta_rail;
        let sigil_sz = if in_delta_rail {
            SIGIL_RAIL_SIZE
        } else if compact_card || tight_vertical {
            SIGIL_COMPACT_SIZE
        } else {
            SIGIL_SIZE
        };
        let col_gap_x = if compact_card {
            8.0_f32
        } else if tight_vertical {
            9.0_f32
        } else {
            11.0_f32
        };
        let inner_margin = if in_delta_rail {
            Margin { left: 10, right: 9, top: 7, bottom: 7 }
        } else if tight_vertical {
            Margin { left: 10, right: 10, top: 6, bottom: 6 }
        } else if compact_card {
            Margin { left: 11, right: 9, top: 8, bottom: 8 }
        } else {
            Margin { left: 12, right: 12, top: 10, bottom: 10 }
        };
        let inner_w = (card_w - f32::from(inner_margin.left + inner_margin.right) - 2.0_f32).max(60.0_f32);
        let content_w = (inner_w - sigil_sz - col_gap_x).max(48.0_f32);
        let corner = CornerRadius::same(10);

        let mut change_strip_hit: Option<(Rect, &FileRevision, Option<Arc<DeltaResult>>)> = None;
        let mut tool_tip_hit: Option<(Rect, String)> = None;
        let mut self_iter_tip_hit: Option<Rect> = None;
        let mut footer_epoch: Option<u64> = None;
        let mut rejection_pill_hit: Option<Rect> = None;
        let mut status_dot_tip_hit: Option<(Rect, &'static str)> = None;
        let mut cmd_badge_hit: Option<(Rect, u64)> = None;
        let mut handoff_callout_hit: Option<(Rect, u64)> = None;
        let mut invite_pill_hit: Option<(Rect, String)> = None;

        let idle_invite_work_id: Option<String> = (!in_delta_rail
            && !in_social_room
            && person.work.is_none()
            && person.state == NowState::Idle)
                .then(|| {
                    view.scope_work
                        .filter(|wid| view.model.work(*wid).is_some_and(|w| w.is_open()))
                        .or_else(|| {
                            focus
                                .work(view.model)
                                .filter(|wid| view.model.work(*wid).is_some_and(|w| w.is_open()))
                        })
                        .or_else(|| {
                            view.model
                                .works
                                .iter()
                                .find(|w| w.is_open())
                                .map(|w| w.id.as_str())
                        })
                        .map(str::to_owned)
                })
                .flatten();

        let min_card_h = if in_delta_rail || tight_vertical {
            0.0_f32
        } else {
            (PERSONA_MIN_H - f32::from(inner_margin.top + inner_margin.bottom)).max(48.0_f32)
        };
        let frame_resp = egui::Frame::new()
            .fill(fill)
            .stroke(card_stroke)
            .corner_radius(corner)
            .shadow(widgets::folio_shadow(dark))
            .inner_margin(inner_margin)
            .show(ui, |ui| {
                ui.set_width(inner_w);
                ui.set_min_width(inner_w);
                ui.set_max_width(inner_w);
                if min_card_h > 0.0_f32 {
                    ui.set_min_height(min_card_h);
                }
                ui.spacing_mut().item_spacing.y = if tight_vertical { 3.0_f32 } else { 5.0_f32 };

                if in_delta_rail {
                    // Compact Delta Rail filter card: sigil + name + status + clean `N diffs` count
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = col_gap_x;
                        let (sigil_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(sigil_sz), Sense::hover());
                        if ui.is_rect_visible(sigil_rect) {
                            view.paint_sigil(ui, sigil_rect, &person.id);
                        }
                        ui.allocate_ui_with_layout(
                            vec2(content_w, 0.0_f32),
                            egui::Layout::top_down(Align::Min),
                            |ui| {
                                ui.set_width(content_w);
                                ui.spacing_mut().item_spacing.y = 3.0_f32;
                                status_dot_tip_hit = paint_rail_persona_header(
                                    ui,
                                    person,
                                    content_w,
                                    state_tone,
                                    p,
                                    dark,
                                );
                                let diff_noun = if rev_count == 1 { "diff" } else { "diffs" };
                                let rail_rate = person
                                    .state
                                    .is_live()
                                    .then(|| stream.trace(&person.id))
                                    .flatten()
                                    .map(|t| t.bytes_per_sec)
                                    .filter(|&b| b > 0.0_f32 && b.is_finite())
                                    .map(|b| format!(" · {}", stream::format_rate(b.max(1.0_f32))))
                                    .unwrap_or_default();
                                let count_txt = if delta_filtered_self {
                                    format!("{rev_count} {diff_noun} · filtering{rail_rate}")
                                } else {
                                    format!("{rev_count} {diff_noun}{rail_rate}")
                                };
                                let count_col = if delta_filtered_self {
                                    p.ink_on(persona_col, fill)
                                } else if rev_count > 0 {
                                    p.muted
                                } else {
                                    p.muted_subtle()
                                };
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(count_txt)
                                            .monospace()
                                            .size(10.5_f32)
                                            .color(count_col),
                                    )
                                    .truncate()
                                    .selectable(false),
                                );
                            },
                        );
                    });
                    return;
                }

                let room_entry = social_work
                    .and_then(|sw| latest_persona_room_entry(view.model, &sw.id, &person.id));
                let room_note = room_entry.and_then(|e| clean_room_entry_note(e, view.root));
                let room_target_label = room_entry
                    .filter(|e| matches!(e.kind.as_str(), "message" | "reply"))
                    .filter(|e| !e.target.is_empty() && e.target != person.id)
                    .map(|e| view.model.label(&e.target));
                let mut social_footer_override: Option<String> = None;

                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = col_gap_x;

                    // Clean Astrolabe Sigil (48px / 38px compact) — zero aura ring, zero under-sigil pill
                    ui.vertical(|ui| {
                        ui.set_width(sigil_sz);
                        ui.add_space(2.0_f32);
                        let (sigil_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(sigil_sz), Sense::hover());
                        if ui.is_rect_visible(sigil_rect) {
                            view.paint_sigil(ui, sigil_rect, &person.id);
                        }
                    });

                    // Right content stack (desired height 0.0 so card grows naturally inside ScrollArea)
                    ui.allocate_ui_with_layout(
                        vec2(content_w, 0.0_f32),
                        egui::Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_width(content_w);
                            ui.spacing_mut().item_spacing.y = if tight_vertical { 2.5_f32 } else { 4.0_f32 };

                            // Row 1: Name · optional Epoch (>1) · optional `↻ N` · Unified Status Pill · optional rejection pill · turn counter
                            let display_turn = if in_social_room && !person_primary_in_scope {
                                0
                            } else {
                                person.turn
                            };
                            let (iter_hit, rej_hit, epoch_folded, dot_hit) = paint_persona_header(
                                ui,
                                person,
                                display_state,
                                display_turn,
                                has_rejection_streak,
                                in_social_room,
                                persona_col,
                                self_iter_streak,
                                is_self_loop,
                                content_w,
                                state_tone,
                                p,
                                dark,
                            );
                            self_iter_tip_hit = iter_hit;
                            rejection_pill_hit = rej_hit;
                            status_dot_tip_hit = dot_hit;
                            footer_epoch = epoch_folded.then_some(person.epoch);

                            let live_cmd_active = cmd_summary.is_some_and(|c| c.is_live);
                            let active_tool_label = (!live_cmd_active && !in_social_room)
                                .then(|| {
                                    format_persona_tool_label(
                                        person,
                                        if is_live_in_card { 38 } else { 44 },
                                    )
                                })
                                .flatten();

                            // Row 2: Live streaming snippet OR coral rejection reason OR crisp 12.5pt "Doing Now" / social room body
                            let live_draft = is_live_in_card
                                .then(|| person.live_draft.as_deref())
                                .flatten()
                                .filter(|t| !t.trim().is_empty());
                            if let Some(draft_text) = live_draft {
                                if in_social_room {
                                    if let Some(ref note) = room_note {
                                        social_footer_override = Some(match room_target_label {
                                            Some(to_lbl) => {
                                                format!("To {to_lbl} · {}", clip(note, 96))
                                            }
                                            None => format!("Latest · {}", clip(note, 104)),
                                        });
                                    }
                                }
                                stream::paint_live_snippet_line(
                                    ui,
                                    draft_text,
                                    persona_col,
                                    time,
                                    content_w,
                                    p,
                                    dark,
                                );
                            } else if let Some(reason) = has_rejection_streak
                                .then(|| {
                                    person
                                        .last_rejection_reason
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|r| !r.is_empty())
                                })
                                .flatten()
                            {
                                let char_budget =
                                    ((content_w / 7.2_f32).floor() as usize).clamp(24, 96);
                                let cleaned = stream::sanitize_single_line_preview(
                                    &stream::strip_workspace_prefixes(reason, view.root),
                                );
                                let line = format!("Rejected: {}", clip(&cleaned, char_budget));
                                let rej_col = p.ink_on(CORAL_ISSUE, fill);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(line).size(12.0_f32).color(rej_col),
                                    )
                                    .truncate()
                                    .selectable(false),
                                );
                            } else {
                                let doing_clean = if let Some(sw) = social_work {
                                    let raw_doing = if person_primary_in_scope {
                                        person.doing.trim()
                                    } else {
                                        ""
                                    };
                                    let clean_doing = (!raw_doing.is_empty()
                                        && !is_task_jargon_in_social(raw_doing)
                                        && !is_generic_room_doing(raw_doing))
                                    .then(|| {
                                        stream::sanitize_single_line_preview(
                                            &stream::strip_workspace_prefixes(raw_doing, view.root),
                                        )
                                    })
                                    .filter(|s| !s.trim().is_empty());

                                    if let Some(doing_line) = clean_doing {
                                        if let Some(ref note) = room_note {
                                            if note != &doing_line {
                                                social_footer_override =
                                                    Some(match room_target_label {
                                                        Some(to_lbl) => format!(
                                                            "To {to_lbl} · {}",
                                                            clip(note, 96)
                                                        ),
                                                        None => {
                                                            format!("Latest · {}", clip(note, 104))
                                                        }
                                                    });
                                            }
                                        }
                                        doing_line
                                    } else if let Some(ref note) = room_note {
                                        social_footer_override = room_target_label
                                            .map(|to_lbl| format!("In room · latest to {to_lbl}"));
                                        note.clone()
                                    } else {
                                        social_room_fallback_status(sw, person)
                                    }
                                } else {
                                    let doing_src = if !person.doing.trim().is_empty() {
                                        person.doing.as_str()
                                    } else {
                                        person.last_line.as_deref().unwrap_or("Quiet on the Stage")
                                    };
                                    stream::sanitize_single_line_preview(
                                        &stream::strip_workspace_prefixes(doing_src, view.root),
                                    )
                                };
                                let char_budget =
                                    (((content_w / 7.4_f32).floor() as usize).clamp(24, 68)) * 2;
                                let doing_text = clip(&doing_clean, char_budget);
                                let doing_col = match display_state {
                                    NowState::Thinking | NowState::Acting | NowState::Ready => p.text,
                                    NowState::Waiting
                                    | NowState::Invited
                                    | NowState::Paused
                                    | NowState::Canceled
                                    | NowState::Uncertain => {
                                        p.text.lerp_to_gamma(p.muted, 0.24_f32)
                                    }
                                    NowState::Stopped
                                    | NowState::Idle
                                    | NowState::Declined
                                    | NowState::Departed
                                    | NowState::Retired => p.muted,
                                };
                                let doing_size = if tight_vertical { 12.0_f32 } else { 12.5_f32 };
                                let doing_wrap = if tight_vertical {
                                    TextWrapMode::Truncate
                                } else {
                                    TextWrapMode::Wrap
                                };
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(doing_text).size(doing_size).color(doing_col),
                                    )
                                    .wrap_mode(doing_wrap)
                                    .selectable(false),
                                );
                            }

                            // Inline live telemetry micro-bar: active tool/phase (suppressed when live cmd badge is shown) + 7-bar cadence sparkline + live KB/s & bytes/elapsed chip
                            if is_live_in_card {
                                let trace = stream.trace(&person.id);
                                let live_bps = trace
                                    .map(|t| t.bytes_per_sec)
                                    .filter(|b| b.is_finite() && *b > 0.0_f32)
                                    .unwrap_or(0.0_f32);
                                let rate_str = (live_bps > 0.0_f32)
                                    .then(|| stream::format_rate(live_bps.max(1.0_f32)));
                                let reserve_w = if rate_str.is_some() {
                                    114.0_f32
                                } else {
                                    92.0_f32
                                };
                                let pill_max_w = (content_w - reserve_w).max(60.0_f32);
                                let elapsed = stream::format_elapsed(person.call_started_at);
                                let secondary_telemetry = match (
                                    rate_str.is_some(),
                                    person.stream_bytes > 0,
                                    elapsed,
                                ) {
                                    (true, true, Some(el)) if content_w >= 268.0_f32 => {
                                        Some(format!(
                                            "· {} · {el}",
                                            stream::format_bytes(person.stream_bytes)
                                        ))
                                    }
                                    (true, _, Some(el)) => Some(format!("· {el}")),
                                    (true, true, None) if content_w >= 240.0_f32 => Some(format!(
                                        "· {}",
                                        stream::format_bytes(person.stream_bytes)
                                    )),
                                    (true, _, None) => None,
                                    (false, true, Some(el)) => Some(format!(
                                        "{} · {el}",
                                        stream::format_bytes(person.stream_bytes)
                                    )),
                                    (false, true, None) => {
                                        Some(stream::format_bytes(person.stream_bytes))
                                    }
                                    (false, false, Some(el)) => Some(el),
                                    (false, false, None) => None,
                                };
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                    if !live_cmd_active {
                                        if let Some((pill_txt, tip)) = active_tool_label {
                                            let pill_r = paint_tool_pill(
                                                ui,
                                                &pill_txt,
                                                pill_max_w,
                                                TEAL,
                                                p,
                                                dark,
                                            );
                                            if let Some(t) = tip {
                                                tool_tip_hit = Some((pill_r, t));
                                            }
                                        } else if let Some(detail) = person
                                            .active_phase_detail
                                            .as_deref()
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                            .filter(|s| {
                                                !in_social_room || !is_task_jargon_in_social(s)
                                            })
                                        {
                                            let phase_r = paint_phase_micro_chip(
                                                ui,
                                                &clip(detail, 26),
                                                pill_max_w,
                                                persona_col,
                                                p,
                                                dark,
                                            );
                                            tool_tip_hit = Some((phase_r, detail.to_owned()));
                                        } else if let Some(phase) =
                                            stream::MindPhase::from_persona(person)
                                        {
                                            paint_phase_micro_chip(
                                                ui,
                                                phase.label(),
                                                pill_max_w,
                                                persona_col,
                                                p,
                                                dark,
                                            );
                                        }
                                    }
                                    stream::paint_micro_cadence_spark(
                                        ui,
                                        trace,
                                        person,
                                        persona_col,
                                        time,
                                        p,
                                        dark,
                                    );
                                    if let Some(ref rate_txt) = rate_str {
                                        ui.add(
                                            egui::Label::new(
                                                design::mono_bold(rate_txt, 10.0_f32)
                                                    .color(p.ink_on(TEAL, fill)),
                                            )
                                            .extend()
                                            .selectable(false),
                                        );
                                    }
                                    if let Some(chip_text) = secondary_telemetry {
                                        if rate_str.is_none() || ui.available_width() >= 32.0_f32 {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(chip_text)
                                                        .monospace()
                                                        .size(10.0_f32)
                                                        .color(p.ink_on(persona_col, fill)),
                                                )
                                                .truncate()
                                                .selectable(false),
                                            );
                                        }
                                    }
                                });
                            } else if let Some((pill_txt, tip)) = active_tool_label {
                                let pill_r = paint_tool_pill(
                                    ui,
                                    &pill_txt,
                                    (content_w - 4.0_f32).max(76.0_f32),
                                    TEAL,
                                    p,
                                    dark,
                                );
                                if let Some(t) = tip {
                                    tool_tip_hit = Some((pill_r, t));
                                }
                            }

                            // Live / Recent Command-Result Badge
                            if let Some(cmd) = cmd_summary {
                                let badge_rect = paint_command_result_badge(
                                    ui,
                                    cmd,
                                    view.root,
                                    content_w,
                                    time,
                                    animating,
                                    p,
                                    dark,
                                );
                                cmd_badge_hit = Some((badge_rect, cmd.id));
                            }

                            // Subtle compact "Invite +" action pill on idle hallway cards
                            if let Some(ref work_id) = idle_invite_work_id {
                                let pill_rect = paint_invite_action_pill(ui, p, dark);
                                invite_pill_hit = Some((pill_rect, work_id.clone()));
                            }
                        },
                    );
                });

                // Full-width clickable Change Strip (24px tall) — real thumb ONLY for visual media, crisp format pill otherwise
                if let Some(newest) = latest_rev {
                    let (strip_rect, latest_delta) = paint_persona_change_strip(
                        ui,
                        newest,
                        delta_service,
                        rev_count,
                        delta_view.selected_rev_id == Some(newest.id),
                        persona_col,
                        inner_w,
                        p,
                        dark,
                    );
                    change_strip_hit = Some((strip_rect, newest, latest_delta));
                }

                // Quiet neutral inset Docked Handoff Callout Strip on Recipient Card
                if let Some(h) = docked_handoff {
                    let h_rect = paint_docked_handoff_callout(ui, view, h, inner_w, p, dark);
                    handoff_callout_hit = Some((h_rect, h.relay_id));
                }

                // Full-width footer line (`Next · …` on task works; clean room note / posture in social rooms)
                paint_persona_footer(
                    ui,
                    person,
                    in_social_room,
                    social_footer_override.as_deref(),
                    footer_epoch,
                    inner_w,
                    p,
                );
            });

        card_rect = frame_resp.response.rect;

        // Subtle top border accent when selected / live / paused / rejected
        let top_accent = if selected {
            Some(persona_col)
        } else if has_rejection_streak || is_paused {
            Some(CORAL_ISSUE)
        } else if is_live_in_card {
            Some(TEAL)
        } else {
            None
        };
        design::specimen_card_chrome(ui.painter(), card_rect, 10.0_f32, top_accent, p, dark);

        // Register parent card interaction FIRST, then child widgets AFTER so egui's
        // reverse-order hit-test ALWAYS gives priority to child pills/strips/buttons!
        let card_resp = ui
            .interact(
                card_rect,
                ui.id().with(("persona-card", &person.id, in_delta_rail)),
                Sense::click(),
            )
            .on_hover_cursor(CursorIcon::PointingHand);

        let allow_tooltips = tooltips_allowed(ui, view);
        let mut child_acted = false;
        let mut child_hovered = false;

        if let Some((tip_rect, tip_txt)) = tool_tip_hit {
            let resp = stage_hover_text(
                ui.interact(
                    tip_rect,
                    ui.id().with(("persona-tool-tip", &person.id)),
                    Sense::hover(),
                ),
                allow_tooltips,
                tip_txt,
            );
            if resp.hovered() {
                child_hovered = true;
            }
        }

        if let Some((dot_rect, dot_lbl)) = status_dot_tip_hit {
            let resp = ui.interact(
                dot_rect,
                ui.id().with(("persona-status-dot", &person.id, in_delta_rail)),
                Sense::hover(),
            );
            if resp.hovered() {
                child_hovered = true;
                if allow_tooltips {
                    resp.on_hover_text(format!("State: {dot_lbl}"));
                }
            }
        }

        if let Some(iter_rect) = self_iter_tip_hit {
            let resp = stage_hover_text(
                ui.interact(
                    iter_rect,
                    ui.id().with(("persona-self-iter-tip", &person.id, in_delta_rail)),
                    Sense::hover(),
                ),
                allow_tooltips,
                "Self-iterating · command/tool outputs feeding back into next turn",
            );
            if resp.hovered() {
                child_hovered = true;
            }
        }

        if let Some(rej_rect) = rejection_pill_hit {
            let resp = ui
                .interact(
                    rej_rect,
                    ui.id().with(("persona-rejection-pill", &person.id, in_delta_rail)),
                    Sense::click(),
                )
                .on_hover_cursor(CursorIcon::PointingHand);
            let resp = if resp.hovered() {
                child_hovered = true;
                if allow_tooltips {
                    let rej_tip = match person
                        .last_rejection_reason
                        .as_deref()
                        .map(str::trim)
                        .filter(|r| !r.is_empty())
                    {
                        Some(reason) => format!(
                            "{} consecutive rejected decisions · Click to inspect\n{}",
                            person.consecutive_rejections, reason
                        ),
                        None => format!(
                            "{} consecutive rejected decisions · Click to inspect",
                            person.consecutive_rejections
                        ),
                    };
                    resp.on_hover_text(rej_tip)
                } else {
                    resp
                }
            } else {
                resp
            };
            if resp.clicked() {
                *focus = Focus::Persona(person.id.clone());
                if let Some(seq) = person.last_rejection_seq {
                    actions.push(Action::OpenRejection(seq));
                }
                child_acted = true;
            }
        }

        if let Some((cmd_rect, cmd_id)) = cmd_badge_hit {
            let resp = ui
                .interact(
                    cmd_rect,
                    ui.id().with(("persona-cmd-badge", &person.id, cmd_id, in_delta_rail)),
                    Sense::click(),
                )
                .on_hover_cursor(CursorIcon::PointingHand);
            let resp = if resp.hovered() {
                child_hovered = true;
                if allow_tooltips {
                    if let Some(cmd) = cmd_summary {
                        resp.on_hover_text(format_command_tooltip(cmd))
                    } else {
                        resp
                    }
                } else {
                    resp
                }
            } else {
                resp
            };
            if resp.clicked() {
                *focus = Focus::Persona(person.id.clone());
                actions.push(Action::InspectFlowRelay {
                    relay_id: cmd_id,
                    expand: false,
                });
                child_acted = true;
            }
        }

        if let Some((h_rect, relay_id)) = handoff_callout_hit {
            let resp = ui
                .interact(
                    h_rect,
                    ui.id().with(("persona-handoff-callout", &person.id, relay_id)),
                    Sense::click(),
                )
                .on_hover_cursor(CursorIcon::PointingHand);
            let resp = if resp.hovered() {
                child_hovered = true;
                if allow_tooltips {
                    if let Some(h) = docked_handoff {
                        resp.on_hover_text(format_handoff_tooltip(view, h))
                    } else {
                        resp
                    }
                } else {
                    resp
                }
            } else {
                resp
            };
            if resp.clicked() {
                actions.push(Action::InspectFlowRelay {
                    relay_id,
                    expand: false,
                });
                child_acted = true;
            }
        }

        if let Some((strip_rect, newest, latest_delta)) = change_strip_hit {
            let resp = ui
                .interact(
                    strip_rect,
                    ui.id().with(("persona-change-strip", &person.id, newest.id)),
                    Sense::click(),
                )
                .on_hover_cursor(CursorIcon::PointingHand);
            let resp = if resp.hovered() {
                child_hovered = true;
                if allow_tooltips {
                    let headline = revision_headline(newest, latest_delta.as_deref());
                    let count_note = if rev_count > 1 {
                        format!(" · {rev_count} total changes")
                    } else {
                        String::new()
                    };
                    let tip = format!(
                        "{} · {}{count_note}\n{headline}\nClick to open in Changes",
                        newest.current.path,
                        newest.rev_badge(),
                    );
                    resp.on_hover_text(tip)
                } else {
                    resp
                }
            } else {
                resp
            };
            if resp.clicked() {
                *focus = Focus::Persona(person.id.clone());
                delta_view.open_revision(newest.id, Some(person.id.clone()), true);
                child_acted = true;
            }
        }

        if let Some((inv_rect, work_id)) = invite_pill_hit {
            let resp = ui
                .interact(
                    inv_rect,
                    ui.id().with(("persona-invite-pill", &person.id)),
                    Sense::click(),
                )
                .on_hover_cursor(CursorIcon::PointingHand);
            let resp = if resp.hovered() {
                child_hovered = true;
                if allow_tooltips {
                    let work_title = view.model.work_title(&work_id);
                    resp.on_hover_text(format!("Invite {} to {work_title}", person.label))
                } else {
                    resp
                }
            } else {
                resp
            };
            if resp.clicked() {
                actions.push(Action::InviteToWork {
                    work: Some(work_id),
                    persona: Some(person.id.clone()),
                });
                child_acted = true;
            }
        }

        if card_resp.hovered() || child_hovered {
            *next_hovered = Some(Node::Persona(person.id.clone()));
        }
        if !child_acted && card_resp.clicked() {
            if in_delta_rail {
                if delta_filtered_self && matches!(focus, Focus::Persona(id) if id == &person.id) {
                    delta_view.persona_filter = None;
                    delta_view.file_filter = None;
                    delta_view.playing = false;
                    *focus = Focus::None;
                } else {
                    *focus = Focus::Persona(person.id.clone());
                    delta_view.persona_filter = Some(person.id.clone());
                    delta_view.file_filter = None;
                    delta_view.playing = false;
                    if let Some(newest) = latest_rev {
                        delta_view.selected_rev_id = Some(newest.id);
                    }
                }
            } else if selected {
                *focus = Focus::None;
            } else {
                *focus = Focus::Persona(person.id.clone());
            }
        }
    });

    card_rect
}

fn is_pure_punct_line(line: &str) -> bool {
    let t = line.trim();
    t.is_empty() || t.starts_with("... [truncated") || !t.chars().any(char::is_alphanumeric)
}

fn clip_mono(s: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_chars.saturating_mul(2)));
    let mut count = 0usize;
    let mut pending_space = false;
    let mut truncated = false;
    for c in s.chars() {
        if c.is_whitespace() {
            if count > 0 {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            if count >= max_chars {
                truncated = true;
                break;
            }
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= max_chars {
            truncated = true;
            break;
        }
        out.push(c);
        count += 1;
    }
    if truncated && max_chars > 1 {
        if let Some((idx, _)) = out.char_indices().last() {
            out.truncate(idx);
        }
        while out.ends_with([' ', ',', ';', ':']) {
            out.pop();
        }
        out.push('…');
    }
    out
}

fn path_basename(s: &str) -> &str {
    let trimmed = s.trim().trim_matches(['"', '\'']).trim_end_matches(['/', '\\']);
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or(trimmed)
}

fn is_script_runner(prog: &str) -> bool {
    let lower = prog.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "python" | "python3" | "kicad6-python" | "sh" | "bash" | "zsh" | "dash" | "env"
    ) || lower.starts_with("python3.")
        || lower.ends_with("-python")
        || lower.ends_with("-python3")
}

fn split_cmd_tokens(cmd_line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for c in cmd_line.chars() {
        if escaped {
            cur.push(c);
            escaped = false;
            continue;
        }
        match quote {
            Some(q) => {
                if c == '\\' && (q == '"' || q == '\'') {
                    escaped = true;
                } else if c == q {
                    quote = None;
                } else {
                    cur.push(c);
                }
            }
            None => {
                if c == '\\' {
                    escaped = true;
                } else if c == '\'' || c == '"' {
                    quote = Some(c);
                } else if c.is_whitespace() {
                    if !cur.is_empty() {
                        tokens.push(std::mem::take(&mut cur));
                    }
                } else {
                    cur.push(c);
                }
            }
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn extract_runner_target(prog: &str, args: &[String], depth: u8) -> Option<String> {
    if depth > 2 {
        return None;
    }
    let lower = prog.to_ascii_lowercase();
    let is_shell = matches!(lower.as_str(), "sh" | "bash" | "zsh" | "dash");
    let is_env = lower == "env";
    let mut i = 0usize;
    while i < args.len() {
        let tok = args[i].trim();
        if tok.is_empty() {
            i += 1;
            continue;
        }
        if is_env && tok.contains('=') && !tok.starts_with('-') {
            i += 1;
            continue;
        }
        if is_env && !tok.starts_with('-') {
            let sub = path_basename(tok);
            if is_script_runner(sub) {
                return extract_runner_target(sub, &args[i + 1..], depth + 1)
                    .or_else(|| Some(sub.to_owned()));
            }
            return Some(sub.to_owned());
        }
        if tok == "--" {
            if let Some(next) = args.get(i + 1) {
                let base = path_basename(next);
                if !base.is_empty() {
                    return Some(base.to_owned());
                }
            }
            return None;
        }
        if tok.starts_with('-') {
            if !is_shell && tok == "-m" {
                if let Some(module) = args.get(i + 1).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                    return Some(module.to_owned());
                }
                return None;
            }
            if !is_shell && tok == "-c" {
                return None;
            }
            if is_shell && !tok.starts_with("--") && tok.contains('c') {
                if let Some(inline) = args.get(i + 1) {
                    let inner = split_cmd_tokens(inline);
                    if let Some(first) = inner.first() {
                        let first_clean = first.trim();
                        let ok_cmd = !first_clean.is_empty()
                            && !first_clean.contains('=')
                            && !first_clean
                                .chars()
                                .any(|c| matches!(c, ';' | '|' | '&' | '(' | ')' | '$'))
                            && !matches!(
                                first_clean,
                                "set"
                                    | "cd"
                                    | "export"
                                    | "if"
                                    | "for"
                                    | "while"
                                    | "echo"
                                    | "true"
                                    | "false"
                            );
                        if ok_cmd {
                            let sub = path_basename(first_clean);
                            if is_script_runner(sub) {
                                return extract_runner_target(sub, &inner[1..], depth + 1)
                                    .or_else(|| Some(sub.to_owned()));
                            }
                            return Some(sub.to_owned());
                        }
                    }
                }
                return None;
            }
            if (!is_shell && matches!(tok, "-W" | "-X"))
                || (is_shell && matches!(tok, "-o" | "+o"))
            {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        let base = path_basename(tok);
        if !base.is_empty() && base.chars().any(char::is_alphanumeric) {
            return Some(base.to_owned());
        }
        i += 1;
    }
    None
}

fn cmd_badge_program(cmd: &CommandRunSummary) -> String {
    let raw_prog = cmd.program.trim();
    let base_prog = if !raw_prog.is_empty() {
        path_basename(raw_prog)
    } else if !cmd.tool.trim().is_empty() {
        cmd.tool.trim()
    } else {
        "cmd"
    };
    if is_script_runner(base_prog) {
        let cmd_line = cmd.command_line.trim();
        if !cmd_line.is_empty() {
            let tokens = split_cmd_tokens(cmd_line);
            let args = match tokens.first() {
                Some(first) if path_basename(first).eq_ignore_ascii_case(base_prog) => &tokens[1..],
                _ => tokens.as_slice(),
            };
            if let Some(target) = extract_runner_target(base_prog, args, 0) {
                return target;
            }
        }
    }
    base_prog.to_owned()
}

fn meaningful_cmd_line(text: &str) -> Option<String> {
    let line = flow::meaningful_output_line(text, 64);
    (!line.is_empty()).then_some(line)
}

fn fit_badge_tail(tail: &str, budget: usize) -> String {
    if tail.chars().count() <= budget {
        return tail.to_owned();
    }
    if let Some((first, _)) = tail.split_once(" · ") {
        if first.chars().count() <= budget {
            return first.to_owned();
        }
        return clip_mono(first, 64);
    }
    clip_mono(tail, 64)
}

fn format_command_tooltip(cmd: &CommandRunSummary) -> String {
    let cmd_line = cmd.command_line.trim();
    let header_cmd = if !cmd_line.is_empty() {
        cmd_line
    } else if !cmd.program.trim().is_empty() {
        cmd.program.trim()
    } else {
        cmd.tool.trim()
    };
    let mut out = format!("$ {}", clip(header_cmd, 140));
    let status = if cmd.is_live {
        let st = cmd.live_state.trim();
        if st.is_empty() {
            "Running".to_owned()
        } else {
            format!("Running ({st})")
        }
    } else if cmd.timed_out {
        "Timed out".to_owned()
    } else if cmd.cancelled {
        "Cancelled".to_owned()
    } else if let Some(code) = cmd.exit_code {
        format!("Exit {code}")
    } else if let Some(sig) = cmd.signal {
        format!("Signal {sig}")
    } else if cmd.problem {
        "Failed".to_owned()
    } else {
        "Completed".to_owned()
    };
    out.push('\n');
    out.push_str(&status);
    if let Some(ms) = cmd.elapsed_ms {
        out.push_str(" · ");
        out.push_str(&flow::format_elapsed_ms(ms));
    }

    let mut lines_added = 0usize;
    if let Some(err) = cmd.error.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        out.push('\n');
        out.push_str(&clip(err, 110));
        lines_added += 1;
    }
    let streams: [&str; 2] = if cmd.problem || cmd.exit_code.is_some_and(|c| c != 0) {
        [cmd.stderr_preview.as_str(), cmd.stdout_preview.as_str()]
    } else {
        [cmd.stdout_preview.as_str(), cmd.stderr_preview.as_str()]
    };
    for stream_text in streams {
        for line in stream_text
            .lines()
            .map(str::trim)
            .filter(|l| !is_pure_punct_line(l))
        {
            if lines_added >= 5 {
                break;
            }
            out.push('\n');
            out.push_str(&clip(line, 110));
            lines_added += 1;
        }
        if lines_added >= 5 {
            break;
        }
    }
    out.push_str("\nClick to inspect output in Flow & Outputs");
    out
}

pub(super) fn format_handoff_tooltip(view: &View, h: &HottestHandoff) -> String {
    let from_name = view.model.label(&h.from);
    let to_name = view.model.label(&h.to);
    let snip = h.snippet.trim();
    let body = if !snip.is_empty() {
        clip(snip, 160)
    } else {
        clip(&h.headline, 160)
    };
    if body.is_empty() {
        format!("{from_name} → {to_name} ({})\nClick to inspect in Flow & Outputs", h.kind_badge)
    } else {
        format!(
            "{from_name} → {to_name} ({})\n{body}\nClick to inspect in Flow & Outputs",
            h.kind_badge
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_command_result_badge(
    ui: &mut Ui,
    cmd: &CommandRunSummary,
    root: &std::path::Path,
    content_w: f32,
    time: f64,
    animating: bool,
    p: theme::Palette,
    dark: bool,
) -> Rect {
    let (rect, _) = ui.allocate_exact_size(vec2(content_w, 19.0_f32), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return rect;
    }

    let is_running = cmd.is_live;
    let is_succeeded = !is_running
        && !cmd.problem
        && !cmd.timed_out
        && !cmd.cancelled
        && cmd.exit_code.is_none_or(|c| c == 0);
    let tone = if is_running {
        TEAL
    } else if is_succeeded {
        theme::GREEN
    } else {
        CORAL_ISSUE
    };

    let hovered = ui.rect_contains_pointer(rect);
    let fill = if hovered {
        p.panel.lerp_to_gamma(tone, if dark { 0.24_f32 } else { 0.14_f32 })
    } else {
        widgets::dual_wash(p, dark, tone)
    };
    let ink = p.ink_on(tone, fill);
    let border_col = if hovered {
        ink.gamma_multiply(0.78_f32)
    } else {
        widgets::dual_border(p, dark, tone)
    };

    let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
    painter.rect_filled(rect, CornerRadius::same(6), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(6),
        Stroke::new(if hovered { 1.05_f32 } else { 0.85_f32 }, border_col),
        StrokeKind::Inside,
    );

    let cy = rect.center().y;
    let prog_label = cmd_badge_program(cmd);

    // Reserve right pill strictly for running / failures / timeout / stopped (`✓` already signals exit 0)
    let right_tag: Option<String> = if is_running {
        Some("RUN".to_owned())
    } else if is_succeeded {
        None
    } else if cmd.timed_out {
        Some("TIMEOUT".to_owned())
    } else if cmd.cancelled {
        Some("STOP".to_owned())
    } else if let Some(c) = cmd.exit_code {
        Some(format!("exit {c}"))
    } else if let Some(sig) = cmd.signal {
        Some(format!("sig {sig}"))
    } else {
        Some("ERR".to_owned())
    };

    // Narrow fallback (< 190px): single clean truncated mono line
    if content_w < 190.0_f32 {
        let mut left_x = rect.left() + 6.0_f32;
        if is_running {
            let dot_c = pos2(rect.left() + 8.5_f32, cy);
            if animating {
                let pulse = ((time * 3.2_f64).sin() * 0.5_f64 + 0.5_f64) as f32;
                painter.circle_filled(dot_c, 3.8_f32 + 1.1_f32 * pulse, ink.gamma_multiply(0.22_f32));
            }
            painter.circle_filled(dot_c, 2.2_f32, ink);
            left_x = rect.left() + 14.5_f32;
        }
        let compact_txt = if is_running {
            format!("$ {prog_label} · RUN")
        } else if is_succeeded {
            format!("✓ $ {prog_label}")
        } else {
            format!("✗ $ {prog_label} · {}", right_tag.as_deref().unwrap_or("ERR"))
        };
        let avail_w = (rect.right() - left_x - 5.0_f32).max(20.0_f32);
        let galley = WidgetText::from(RichText::new(compact_txt).monospace().size(10.0_f32).color(ink))
            .into_galley(ui, Some(TextWrapMode::Truncate), avail_w, TextStyle::Small);
        painter.galley(
            pos2(left_x, cy - galley.size().y * 0.5_f32),
            galley,
            ink,
        );
        return rect;
    }

    // Standard width (>= 190px): left status + `$ <script/program> · <tail>` | optional failure/run pill + hover-only `↗`
    let mut right_edge = rect.right() - 5.0_f32;
    if hovered && !is_running {
        painter.text(
            pos2(right_edge - 4.0_f32, cy),
            Align2::CENTER_CENTER,
            "↗",
            FontId::proportional(10.0_f32),
            ink.gamma_multiply(0.85_f32),
        );
        right_edge -= 12.0_f32;
    }

    if let Some(tag_txt) = right_tag.as_deref() {
        let tag_galley = WidgetText::from(design::mono_bold(tag_txt, 9.2_f32).color(ink))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
        let tag_w = tag_galley.size().x + 8.0_f32;
        let tag_h = 13.5_f32;
        let tag_rect = Rect::from_min_size(
            pos2((right_edge - tag_w).max(rect.left() + 60.0_f32), cy - tag_h * 0.5_f32),
            vec2(tag_w, tag_h),
        );
        let tag_fill = fill.lerp_to_gamma(ink, if dark { 0.16_f32 } else { 0.10_f32 });
        let tag_ink = p.ink_on(tone, tag_fill);
        painter.rect_filled(tag_rect, CornerRadius::same(4), tag_fill);
        painter.rect_stroke(
            tag_rect,
            CornerRadius::same(4),
            Stroke::new(0.7_f32, tag_ink.gamma_multiply(0.38_f32)),
            StrokeKind::Inside,
        );
        painter.galley(
            pos2(
                tag_rect.center().x - tag_galley.size().x * 0.5_f32,
                tag_rect.center().y - tag_galley.size().y * 0.5_f32,
            ),
            tag_galley,
            tag_ink,
        );
        right_edge = tag_rect.left() - 5.0_f32;
    }

    let left_x = if is_running {
        let dot_c = pos2(rect.left() + 8.5_f32, cy);
        if animating {
            let pulse = ((time * 3.2_f64).sin() * 0.5_f64 + 0.5_f64) as f32;
            painter.circle_filled(dot_c, 3.8_f32 + 1.1_f32 * pulse, ink.gamma_multiply(0.22_f32));
        }
        painter.circle_filled(dot_c, 2.3_f32, ink);
        rect.left() + 15.0_f32
    } else {
        rect.left() + 6.5_f32
    };
    let left_max_w = (right_edge - left_x).max(24.0_f32);
    let max_chars = (left_max_w / 6.0_f32).floor() as usize;

    let left_txt = if is_running {
        let prog_cap = max_chars.saturating_sub(13).clamp(10, 28);
        let prog_disp = clip_mono(&prog_label, prog_cap);
        format!("$ {prog_disp} · running…")
    } else {
        let glyph = if is_succeeded { "✓" } else { "✗" };
        let tail = if is_succeeded {
            meaningful_cmd_line(&cmd.stdout_preview)
                .or_else(|| meaningful_cmd_line(&cmd.stderr_preview))
        } else {
            cmd.error
                .as_deref()
                .map(str::trim)
                .filter(|s| !is_pure_punct_line(s))
                .map(|s| clip_mono(s, 64))
                .or_else(|| meaningful_cmd_line(&cmd.stderr_preview))
                .or_else(|| meaningful_cmd_line(&cmd.stdout_preview))
        }
        .map(|raw| {
            stream::sanitize_single_line_preview(&stream::strip_workspace_prefixes(&raw, root))
        })
        .filter(|s| !s.is_empty());
        match tail {
            Some(t) => {
                let avail = max_chars.saturating_sub(7);
                let first_len = t.split(" · ").next().unwrap_or(&t).chars().count();
                let prog_cap = avail.saturating_sub(first_len.min(14)).clamp(10, 28);
                let prog_disp = clip_mono(&prog_label, prog_cap);
                let tail_budget = avail.saturating_sub(prog_disp.chars().count());
                let tail_disp = fit_badge_tail(&t, tail_budget);
                format!("{glyph} $ {prog_disp} · {tail_disp}")
            }
            None => format!("{glyph} $ {prog_label}"),
        }
    };

    let left_galley = WidgetText::from(RichText::new(left_txt).monospace().size(10.0_f32).color(ink))
        .into_galley(ui, Some(TextWrapMode::Truncate), left_max_w, TextStyle::Small);
    painter.galley(
        pos2(left_x, cy - left_galley.size().y * 0.5_f32),
        left_galley,
        ink,
    );
    rect
}

#[allow(clippy::too_many_arguments)]
fn paint_persona_change_strip(
    ui: &mut Ui,
    rev: &FileRevision,
    delta_service: &mut DeltaService,
    rev_count: usize,
    selected_rev: bool,
    persona_col: Color32,
    width: f32,
    p: theme::Palette,
    dark: bool,
) -> (Rect, Option<Arc<DeltaResult>>) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 24.0_f32), Sense::hover());
    let delta = delta_service.get_or_request_for_rev(rev, Priority::Visible);
    if !ui.is_rect_visible(rect) {
        return (rect, delta);
    }

    let hovered = ui.rect_contains_pointer(rect);
    let fill = if hovered {
        p.panel
            .lerp_to_gamma(TEAL, if dark { 0.16_f32 } else { 0.09_f32 })
    } else if selected_rev {
        p.panel
            .lerp_to_gamma(persona_col, if dark { 0.13_f32 } else { 0.075_f32 })
    } else {
        p.field
    };
    let border_col = if hovered {
        p.ink_on(TEAL, fill).gamma_multiply(0.55_f32)
    } else if selected_rev {
        p.ink_on(persona_col, fill).gamma_multiply(0.55_f32)
    } else {
        p.hairline
    };

    let strip_clip = ui.clip_rect().intersect(rect);
    let painter = ui.painter().with_clip_rect(strip_clip);
    painter.rect_filled(rect, CornerRadius::same(6), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(6),
        Stroke::new(if hovered || selected_rev { 0.95_f32 } else { 0.75_f32 }, border_col),
        StrokeKind::Inside,
    );

    let cy = rect.center().y;
    let mut left_x = rect.left() + 5.0_f32;

    // Left slot: real 22×16px thumbnail ONLY for genuinely visual media; compact format pill otherwise
    if delta_is_visual(delta.as_deref()) {
        let thumb_rect = Rect::from_min_size(pos2(left_x, cy - 8.0_f32), vec2(22.0_f32, 16.0_f32));
        delta_ui::paint_delta_mini_thumb(
            ui,
            thumb_rect,
            rev,
            delta.as_deref(),
            delta_service,
            persona_col,
            p,
            dark,
        );
        left_x = thumb_rect.right() + 6.0_f32;
    } else {
        let (fmt_tag, fmt_col) = revision_format_badge(rev, delta.as_deref());
        let pill_fill = widgets::dual_wash(p, dark, fmt_col);
        let pill_ink = p.ink_on(fmt_col, pill_fill);
        let tag_g = WidgetText::from(design::mono_bold(fmt_tag, 8.8_f32).color(pill_ink))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
        let tsz = tag_g.size();
        let pill_w = (tsz.x + 8.0_f32).clamp(22.0_f32, 42.0_f32);
        let pill_rect = Rect::from_min_size(pos2(left_x, cy - 8.0_f32), vec2(pill_w, 16.0_f32));
        let clip_p = ui.painter().with_clip_rect(strip_clip);
        clip_p.rect_filled(pill_rect, CornerRadius::same(4), pill_fill);
        clip_p.rect_stroke(
            pill_rect,
            CornerRadius::same(4),
            Stroke::new(0.7_f32, pill_ink.gamma_multiply(0.36_f32)),
            StrokeKind::Inside,
        );
        clip_p.galley(
            pos2(
                pill_rect.center().x - tsz.x * 0.5_f32,
                pill_rect.center().y - tsz.y * 0.5_f32,
            ),
            tag_g,
            pill_ink,
        );
        left_x = pill_rect.right() + 6.0_f32;
    }

    let painter = ui.painter().with_clip_rect(strip_clip);
    let mut right_x = rect.right() - 6.0_f32;

    if hovered {
        let arrow_col = p.ink_on(TEAL, fill);
        painter.text(
            pos2(right_x - 3.5_f32, cy),
            Align2::CENTER_CENTER,
            "↗",
            FontId::proportional(10.0_f32),
            arrow_col,
        );
        right_x -= 11.0_f32;
    }

    // Subtle `+N` count when persona has > 1 revision
    if rev_count > 1 && right_x - left_x > 84.0_f32 {
        let more_txt = format!("+{}", rev_count - 1);
        let more_g = WidgetText::from(
            RichText::new(more_txt)
                .monospace()
                .size(9.5_f32)
                .color(p.muted),
        )
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
        let msz = more_g.size();
        painter.galley(pos2(right_x - msz.x, cy - msz.y * 0.5_f32), more_g, p.muted);
        right_x -= msz.x + 6.0_f32;
    }

    // Right-aligned real delta stat (`+111 −19`, `+7 files`, `6→24r`, etc.)
    if right_x - left_x > 110.0_f32 {
        if let Some((stat_txt, stat_tone)) = revision_compact_stat(rev, delta.as_deref(), p) {
            let stat_ink = if stat_tone == p.muted {
                p.muted
            } else {
                p.ink_on(stat_tone, fill)
            };
            let stat_g = WidgetText::from(design::mono_bold(&stat_txt, 9.5_f32).color(stat_ink))
                .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
            let ssz = stat_g.size();
            if right_x - ssz.x - left_x >= 56.0_f32 {
                painter.galley(
                    pos2(right_x - ssz.x, cy - ssz.y * 0.5_f32),
                    stat_g,
                    stat_ink,
                );
                right_x -= ssz.x + 7.0_f32;
            }
        }
    }

    // Readable filename + `· rev_badge()` filling all remaining width
    let name_avail = (right_x - left_x).max(0.0_f32);
    if name_avail >= 24.0_f32 {
        let badge_txt = format!(" · {}", rev.rev_badge());
        let badge_g = WidgetText::from(
            RichText::new(&badge_txt)
                .monospace()
                .size(9.5_f32)
                .color(p.muted),
        )
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
        let bsz = badge_g.size();
        let show_badge = name_avail >= bsz.x + 52.0_f32;
        let name_max_w = if show_badge {
            (name_avail - bsz.x).max(32.0_f32)
        } else {
            name_avail
        };
        let fitted_name = theme::elide_filename_to_width(
            ui,
            rev.short_name(),
            name_max_w,
            |s| design::medium(s, 10.8_f32).color(p.text),
        );
        let name_g = WidgetText::from(design::medium(fitted_name.as_ref(), 10.8_f32).color(p.text))
            .into_galley(ui, Some(TextWrapMode::Truncate), name_max_w, TextStyle::Small);
        let nsz = name_g.size();
        painter.galley(pos2(left_x, cy - nsz.y * 0.5_f32), name_g, p.text);
        if show_badge {
            let bx = left_x + nsz.x.min(name_max_w);
            painter.galley(pos2(bx, cy - bsz.y * 0.5_f32), badge_g, p.muted);
        }
    }

    (rect, delta)
}

fn paint_docked_handoff_callout(
    ui: &mut Ui,
    view: &View,
    h: &HottestHandoff,
    width: f32,
    p: theme::Palette,
    dark: bool,
) -> Rect {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 22.0_f32), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return rect;
    }

    let from_col = view.color(&h.from);
    let hovered = ui.rect_contains_pointer(rect);
    let fill = if hovered { p.hover } else { p.field };
    let border_col = if hovered {
        p.border.lerp_to_gamma(p.ink(from_col), 0.45_f32)
    } else {
        p.hairline
    };

    let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
    painter.rect_filled(rect, CornerRadius::same(6), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(6),
        Stroke::new(0.8_f32, border_col),
        StrokeKind::Inside,
    );

    let cy = rect.center().y;
    let from_name = view.model.label(&h.from);
    let tag_fill = widgets::dual_wash(p, dark, from_col);
    let tag_ink = p.ink_on(from_col, tag_fill);
    let tag_max_inner_w = (width * 0.42_f32 - 9.0_f32).max(31.0_f32);
    let tag_g = WidgetText::from(
        design::semibold(format!("← {}", clip(from_name, 14)), 9.6_f32).color(tag_ink),
    )
    .into_galley(ui, Some(TextWrapMode::Truncate), tag_max_inner_w, TextStyle::Small);
    let tsz = tag_g.size();
    let tag_w = tsz.x.min(tag_max_inner_w) + 9.0_f32;
    let tag_rect = Rect::from_min_size(pos2(rect.left() + 4.0_f32, cy - 7.5_f32), vec2(tag_w, 15.0_f32));
    painter.rect_filled(tag_rect, CornerRadius::same(4), tag_fill);
    painter.galley(
        pos2(
            tag_rect.left() + 4.5_f32,
            tag_rect.center().y - tsz.y * 0.5_f32,
        ),
        tag_g,
        tag_ink,
    );

    let mut right_edge = rect.right() - 6.0_f32;
    if hovered {
        painter.text(
            pos2(right_edge - 3.5_f32, cy),
            Align2::CENTER_CENTER,
            "↗",
            FontId::proportional(10.0_f32),
            p.text,
        );
        right_edge -= 11.0_f32;
    }

    let snip = h.snippet.trim();
    let body = if !snip.is_empty() {
        clip(snip, 84)
    } else if !h.headline.trim().is_empty() {
        clip(h.headline.trim(), 84)
    } else {
        h.kind_badge.clone()
    };
    let text_x = tag_rect.right() + 6.0_f32;
    let text_max_w = (right_edge - text_x).max(20.0_f32);
    let body_col = if hovered { p.text } else { p.muted };
    let galley = WidgetText::from(RichText::new(body).size(10.8_f32).color(body_col))
        .into_galley(ui, Some(TextWrapMode::Truncate), text_max_w, TextStyle::Small);
    painter.galley(
        pos2(text_x, cy - galley.size().y * 0.5_f32),
        galley,
        body_col,
    );
    rect
}

fn paint_rail_persona_header(
    ui: &mut Ui,
    person: &PersonaNow,
    content_w: f32,
    state_tone: Color32,
    p: theme::Palette,
    dark: bool,
) -> Option<(Rect, &'static str)> {
    const MIN_RAIL_NAME_W: f32 = 64.0_f32;
    let status_fill = if state_tone == p.muted {
        p.field
    } else {
        widgets::dual_wash(p, dark, state_tone)
    };
    let status_ink = p.ink_on(state_tone, status_fill);
    let status_galley = WidgetText::from(
        design::semibold(person.state.label(), 10.0_f32).color(status_ink),
    )
    .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
    let status_pill_w = status_galley.size().x + 23.0_f32;
    let compact_dot = content_w - (status_pill_w + 6.0_f32) < MIN_RAIL_NAME_W;
    let used_status_w = if compact_dot { 14.0_f32 } else { status_pill_w + 5.0_f32 };
    let name_max_w = (content_w - used_status_w).max(36.0_f32);
    let name_galley = WidgetText::from(design::semibold(&person.label, 13.5_f32).color(p.text))
        .into_galley(ui, Some(TextWrapMode::Truncate), name_max_w, TextStyle::Body);
    let name_w = name_galley.size().x.min(name_max_w);

    let mut status_dot_rect: Option<(Rect, &'static str)> = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0_f32;
        let (nr, _) = ui.allocate_exact_size(vec2(name_w, 17.0_f32), Sense::hover());
        ui.painter().galley(
            pos2(nr.left(), nr.center().y - name_galley.size().y * 0.5_f32),
            name_galley,
            p.text,
        );
        if compact_dot {
            let (dot_r, _) = ui.allocate_exact_size(vec2(10.0_f32, 17.0_f32), Sense::hover());
            let c = dot_r.center();
            let dot_col = p.ink(state_tone);
            if person.state.is_live() {
                ui.painter().circle_filled(c, 4.4_f32, dot_col.gamma_multiply(0.24_f32));
            }
            ui.painter().circle_filled(c, 2.8_f32, dot_col);
            status_dot_rect = Some((dot_r, person.state.label()));
        } else {
            paint_status_pill_galley(
                ui,
                person.state,
                status_galley,
                state_tone,
                status_fill,
                status_ink,
                p,
            );
        }
    });
    status_dot_rect
}

#[allow(clippy::too_many_arguments)]
fn paint_persona_header(
    ui: &mut Ui,
    person: &PersonaNow,
    display_state: NowState,
    display_turn: u64,
    show_rejection: bool,
    suppress_folio_count: bool,
    persona_col: Color32,
    self_iter_streak: u32,
    is_self_loop: bool,
    content_w: f32,
    state_tone: Color32,
    p: theme::Palette,
    dark: bool,
) -> (Option<Rect>, Option<Rect>, bool, Option<(Rect, &'static str)>) {
    const MIN_NAME_W: f32 = 72.0_f32;
    let has_notable_epoch = person.epoch > 1;
    let epoch_w = if has_notable_epoch {
        let epoch_galley =
            WidgetText::from(design::mono_bold(format!("E{}", person.epoch), 10.5_f32))
                .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
        (epoch_galley.size().x + 10.0_f32).ceil()
    } else {
        0.0_f32
    };

    let show_self_iter = self_iter_streak >= 2 || is_self_loop;
    let self_iter_tone = if display_state.is_live() {
        TEAL
    } else {
        p.amber
    };
    let self_iter_fill = widgets::dual_wash(p, dark, self_iter_tone);
    let self_iter_ink = p.ink_on(self_iter_tone, self_iter_fill);
    let self_iter_galley = show_self_iter.then(|| {
        let lbl = if self_iter_streak >= 2 {
            format!("↻ {self_iter_streak}")
        } else {
            "↻".to_owned()
        };
        WidgetText::from(design::mono_bold(lbl, 9.5_f32).color(self_iter_ink))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
    });
    let self_iter_w = self_iter_galley
        .as_ref()
        .map_or(0.0_f32, |g| g.size().x + 7.0_f32 + 5.0_f32);

    let status_fill = if state_tone == p.muted {
        p.field
    } else {
        widgets::dual_wash(p, dark, state_tone)
    };
    let status_ink = p.ink_on(state_tone, status_fill);
    let status_galley = WidgetText::from(
        design::semibold(display_state.label(), 10.5_f32).color(status_ink),
    )
    .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
    let status_pill_w = status_galley.size().x + 23.0_f32;

    let rej_fill = widgets::dual_wash(p, dark, CORAL_ISSUE);
    let rej_ink = p.ink_on(CORAL_ISSUE, rej_fill);
    let rej_galley = show_rejection.then(|| {
        let rej_lbl = if content_w < 190.0_f32 {
            format!("!{}", person.consecutive_rejections)
        } else {
            format!("{} rejected", person.consecutive_rejections)
        };
        WidgetText::from(design::mono_bold(rej_lbl, 9.8_f32).color(rej_ink))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
    });
    let rej_w = rej_galley
        .as_ref()
        .map_or(0.0_f32, |g| g.size().x + 12.0_f32 + 5.0_f32);

    // Adaptive density: guarantee >= 72px persona label width by folding Epoch (>1) to footer first,
    // then compacting status pill to a crisp colored status dot when still tight.
    let mut show_epoch_inline = has_notable_epoch;
    let mut compact_status_dot = false;
    let mut used_epoch_w = if has_notable_epoch {
        epoch_w + 5.0_f32
    } else {
        0.0_f32
    };
    let mut used_status_w = status_pill_w + 5.0_f32;

    if show_epoch_inline
        && content_w - (used_epoch_w + used_status_w + self_iter_w + rej_w + 4.0_f32) < MIN_NAME_W
    {
        show_epoch_inline = false;
        used_epoch_w = 0.0_f32;
    }
    if content_w - (used_epoch_w + used_status_w + self_iter_w + rej_w + 4.0_f32) < MIN_NAME_W {
        compact_status_dot = true;
        used_status_w = 15.0_f32;
    }

    let fixed_badges_w = used_status_w + used_epoch_w + self_iter_w + rej_w + 4.0_f32;
    let counter_galley = if display_turn > 0 {
        let g = WidgetText::from(
            RichText::new(format!("{display_turn}t"))
                .monospace()
                .size(10.5_f32)
                .color(p.muted),
        )
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
        let cw = g.size().x + 6.0_f32;
        (content_w - fixed_badges_w - cw >= 84.0_f32).then_some(g)
    } else if !suppress_folio_count && !person.deliveries.is_empty() {
        let n = person.deliveries.len();
        let verbose = if n == 1 {
            "1 folio".to_owned()
        } else {
            format!("{n} folios")
        };
        let vg = WidgetText::from(RichText::new(&verbose).monospace().size(10.5_f32).color(p.muted))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
        if content_w - fixed_badges_w - (vg.size().x + 6.0_f32) >= 84.0_f32 {
            Some(vg)
        } else {
            let sg = WidgetText::from(
                RichText::new(format!("{n}f"))
                    .monospace()
                    .size(10.5_f32)
                    .color(p.muted),
            )
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
            (content_w - fixed_badges_w - (sg.size().x + 6.0_f32) >= 84.0_f32).then_some(sg)
        }
    } else {
        None
    };

    let counter_w = counter_galley.as_ref().map_or(0.0_f32, |g| g.size().x + 6.0_f32);
    let name_max_w = (content_w - counter_w - fixed_badges_w)
        .max(MIN_NAME_W.min(content_w - 18.0_f32).max(40.0_f32));
    let name_galley = WidgetText::from(
        design::semibold(
            &person.label,
            if content_w < 175.0_f32 { 13.5_f32 } else { 15.0_f32 },
        )
        .color(p.text),
    )
    .into_galley(ui, Some(TextWrapMode::Truncate), name_max_w, TextStyle::Body);
    let name_w = name_galley.size().x.min(name_max_w);

    let mut self_iter_rect: Option<Rect> = None;
    let mut rejection_pill_rect: Option<Rect> = None;
    let mut status_dot_rect: Option<(Rect, &'static str)> = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0_f32;
        let (nr, _) = ui.allocate_exact_size(vec2(name_w, 18.0_f32), Sense::hover());
        ui.painter().galley(
            pos2(nr.left(), nr.center().y - name_galley.size().y * 0.5_f32),
            name_galley,
            p.text,
        );

        // Character epoch pill (`design::epoch_pill`, folded to footer when card is compact)
        if show_epoch_inline {
            design::epoch_pill(ui, person.epoch, persona_col);
        }

        // Optional `↻ N` Self-Iteration badge
        if let Some(iter_galley) = self_iter_galley {
            self_iter_rect = Some(paint_self_iter_badge_galley(
                ui,
                iter_galley,
                self_iter_tone,
                self_iter_fill,
                self_iter_ink,
                p,
                dark,
            ));
        }

        // Unified Live Status Pill OR crisp compact status dot when tight
        if compact_status_dot {
            let (dot_r, _) = ui.allocate_exact_size(vec2(10.0_f32, 18.0_f32), Sense::hover());
            let c = dot_r.center();
            let dot_col = p.ink(state_tone);
            if display_state.is_live() {
                ui.painter().circle_filled(c, 4.6_f32, dot_col.gamma_multiply(0.24_f32));
            }
            ui.painter().circle_filled(c, 3.0_f32, dot_col);
            status_dot_rect = Some((dot_r, display_state.label()));
        } else {
            paint_status_pill_galley(
                ui,
                display_state,
                status_galley,
                state_tone,
                status_fill,
                status_ink,
                p,
            );
        }

        // Coral consecutive-rejection streak pill right next to the status pill
        if let Some(galley) = rej_galley {
            let sz = galley.size();
            let (rect, _) = ui.allocate_exact_size(
                vec2(sz.x + 12.0_f32, (sz.y + 4.0_f32).max(17.0_f32)),
                Sense::hover(),
            );
            let painter = ui.painter();
            painter.rect_filled(rect, CornerRadius::same(9), rej_fill);
            painter.rect_stroke(
                rect,
                CornerRadius::same(9),
                Stroke::new(0.85_f32, widgets::dual_border(p, dark, CORAL_ISSUE)),
                StrokeKind::Inside,
            );
            painter.galley(
                pos2(rect.center().x - sz.x * 0.5_f32, rect.center().y - sz.y * 0.5_f32),
                galley,
                rej_ink,
            );
            rejection_pill_rect = Some(rect);
        }

        if let Some(galley) = counter_galley {
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                let sz = galley.size();
                let (r, _) = ui.allocate_exact_size(vec2(sz.x, 18.0_f32), Sense::hover());
                ui.painter().galley(pos2(r.left(), r.center().y - sz.y * 0.5_f32), galley, p.muted);
            });
        }
    });
    (
        self_iter_rect,
        rejection_pill_rect,
        has_notable_epoch && !show_epoch_inline,
        status_dot_rect,
    )
}

#[allow(clippy::too_many_arguments)]
fn paint_persona_footer(
    ui: &mut Ui,
    person: &PersonaNow,
    in_social_room: bool,
    social_footer: Option<&str>,
    folded_epoch: Option<u64>,
    content_w: f32,
    p: theme::Palette,
) {
    let epoch_tag = folded_epoch.filter(|&ep| ep > 1).map(|ep| format!("E{ep}"));

    let left_text = if in_social_room {
        social_footer
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| (false, s))
    } else if let Some(next) = person.next_step.as_deref().filter(|s| !s.trim().is_empty()) {
        Some((true, next))
    } else {
        person.last_line.as_deref().filter(|s| !s.trim().is_empty()).map(|s| (false, s))
    };

    if left_text.is_none() && epoch_tag.is_none() {
        return;
    }

    ui.add_space(1.0_f32);
    let counts_galley = epoch_tag.as_deref().map(|txt| {
        WidgetText::from(RichText::new(txt).monospace().size(10.5_f32).color(p.muted))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
    });
    let right_w = counts_galley.as_ref().map_or(0.0_f32, |g| g.size().x + 4.0_f32);
    let left_w = if counts_galley.is_some() {
        (content_w - right_w - 8.0_f32).max(0.0_f32)
    } else {
        content_w
    };

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0_f32;
        if let Some((is_next, body)) = left_text {
            if left_w >= 20.0_f32 {
                let line = if is_next {
                    format!("Next · {}", clip(body, 112))
                } else {
                    clip(body, 112)
                };
                ui.add_sized(
                    [left_w, 15.0_f32],
                    egui::Label::new(RichText::new(line).size(11.0_f32).color(p.muted))
                        .truncate()
                        .selectable(false)
                        .halign(Align::Min),
                );
            }
        }
        if let Some(galley) = counts_galley {
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                let sz = galley.size();
                let (r, _) = ui.allocate_exact_size(vec2(sz.x, 15.0_f32), Sense::hover());
                ui.painter().galley(pos2(r.left(), r.center().y - sz.y * 0.5_f32), galley, p.muted);
            });
        }
    });
}

fn paint_self_iter_badge_galley(
    ui: &mut Ui,
    galley: Arc<egui::Galley>,
    tone: Color32,
    fill: Color32,
    ink: Color32,
    p: theme::Palette,
    dark: bool,
) -> Rect {
    let sz = galley.size();
    let (rect, _) = ui.allocate_exact_size(vec2(sz.x + 7.0_f32, 15.0_f32), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(4), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(4),
        Stroke::new(0.8_f32, widgets::dual_border(p, dark, tone)),
        StrokeKind::Inside,
    );
    painter.galley(
        pos2(rect.center().x - sz.x * 0.5_f32, rect.center().y - sz.y * 0.5_f32),
        galley,
        ink,
    );
    rect
}

fn paint_status_pill_galley(
    ui: &mut Ui,
    state: NowState,
    galley: Arc<egui::Galley>,
    tone: Color32,
    fill: Color32,
    ink: Color32,
    p: theme::Palette,
) {
    let sz = galley.size();
    let mark_zone = 12.0_f32;
    let (rect, _) = ui.allocate_exact_size(
        vec2(sz.x + mark_zone + 11.0_f32, (sz.y + 4.0_f32).max(17.0_f32)),
        Sense::hover(),
    );
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(9), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(9),
        Stroke::new(
            0.75_f32,
            ink.gamma_multiply(if tone == p.muted { 0.25_f32 } else { 0.36_f32 }),
        ),
        StrokeKind::Inside,
    );
    let c = pos2(rect.left() + 9.0_f32, rect.center().y);
    match state {
        NowState::Thinking | NowState::Acting | NowState::Ready => {
            painter.circle_filled(c, 2.8_f32, ink);
        }
        NowState::Waiting | NowState::Invited => {
            painter.circle_stroke(c, 2.8_f32, Stroke::new(1.0_f32, ink));
            painter.circle_filled(c, 1.3_f32, ink);
        }
        NowState::Paused => {
            let bw = 1.7_f32;
            let bh = 6.2_f32;
            let gap = 1.5_f32;
            painter.rect_filled(
                Rect::from_center_size(pos2(c.x - (bw + gap) * 0.5_f32, c.y), vec2(bw, bh)),
                CornerRadius::same(1),
                ink,
            );
            painter.rect_filled(
                Rect::from_center_size(pos2(c.x + (bw + gap) * 0.5_f32, c.y), vec2(bw, bh)),
                CornerRadius::same(1),
                ink,
            );
        }
        NowState::Canceled => {
            let r = 2.6_f32;
            let stroke = Stroke::new(1.3_f32, ink);
            painter.line_segment([pos2(c.x - r, c.y - r), pos2(c.x + r, c.y + r)], stroke);
            painter.line_segment([pos2(c.x - r, c.y + r), pos2(c.x + r, c.y - r)], stroke);
        }
        NowState::Uncertain => {
            painter.rect_filled(
                Rect::from_center_size(pos2(c.x, c.y - 1.2_f32), vec2(1.6_f32, 3.8_f32)),
                CornerRadius::same(1),
                ink,
            );
            painter.circle_filled(pos2(c.x, c.y + 2.4_f32), 0.95_f32, ink);
        }
        NowState::Stopped
        | NowState::Idle
        | NowState::Declined
        | NowState::Departed
        | NowState::Retired => {
            painter.circle_stroke(c, 2.8_f32, Stroke::new(1.0_f32, ink));
        }
    }
    painter.galley(
        pos2(rect.left() + mark_zone + 4.5_f32, rect.center().y - sz.y * 0.5_f32),
        galley,
        ink,
    );
}

fn paint_tool_pill(
    ui: &mut Ui,
    label: &str,
    max_w: f32,
    tone: Color32,
    p: theme::Palette,
    dark: bool,
) -> Rect {
    let fill = widgets::dual_wash(p, dark, tone);
    let ink = p.ink_on(tone, fill);
    let icon_zone = 13.0_f32;
    let text_max = (max_w.min(ui.available_width()) - icon_zone - 11.0_f32).max(40.0_f32);
    let galley = WidgetText::from(RichText::new(label).monospace().size(10.0_f32).color(ink))
        .into_galley(ui, Some(TextWrapMode::Truncate), text_max, TextStyle::Small);
    let sz = galley.size();
    let (rect, _) = ui.allocate_exact_size(
        vec2(sz.x + icon_zone + 11.0_f32, (sz.y + 4.0_f32).max(17.0_f32)),
        Sense::hover(),
    );
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(9), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(9),
        Stroke::new(0.75_f32, ink.gamma_multiply(0.36_f32)),
        StrokeKind::Inside,
    );
    // Crisp vector gear/sprocket mark (no Unicode ⚙ emoji).
    let c = pos2(rect.left() + 9.5_f32, rect.center().y);
    painter.circle_stroke(c, 2.4_f32, Stroke::new(1.1_f32, ink));
    for (dx, dy) in [(0.0_f32, -1.0_f32), (1.0_f32, 0.0_f32), (0.0_f32, 1.0_f32), (-1.0_f32, 0.0_f32)] {
        painter.line_segment(
            [pos2(c.x + dx * 2.5_f32, c.y + dy * 2.5_f32), pos2(c.x + dx * 4.0_f32, c.y + dy * 4.0_f32)],
            Stroke::new(1.1_f32, ink),
        );
    }
    painter.galley(
        pos2(rect.left() + icon_zone + 4.5_f32, rect.center().y - sz.y * 0.5_f32),
        galley,
        ink,
    );
    rect
}

fn paint_invite_action_pill(ui: &mut Ui, p: theme::Palette, dark: bool) -> Rect {
    let galley = WidgetText::from(design::semibold("Invite +", 10.0_f32)).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    let sz = galley.size();
    let (rect, _) = ui.allocate_exact_size(
        vec2((sz.x + 14.0_f32).ceil(), (sz.y + 4.0_f32).max(18.0_f32)),
        Sense::hover(),
    );
    let hovered = ui.rect_contains_pointer(rect);
    let fill = if hovered {
        p.panel
            .lerp_to_gamma(p.accent, if dark { 0.22_f32 } else { 0.14_f32 })
    } else {
        p.panel
            .lerp_to_gamma(p.accent, if dark { 0.10_f32 } else { 0.06_f32 })
    };
    let ink = p.ink_on(p.accent, fill);
    let border = if hovered {
        ink.gamma_multiply(0.75_f32)
    } else {
        widgets::dual_border(p, dark, p.accent)
    };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(9), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(9),
        Stroke::new(if hovered { 0.95_f32 } else { 0.75_f32 }, border),
        StrokeKind::Inside,
    );
    painter.galley(
        pos2(
            rect.center().x - sz.x * 0.5_f32,
            rect.center().y - sz.y * 0.5_f32,
        ),
        galley,
        ink,
    );
    rect
}

fn paint_phase_micro_chip(
    ui: &mut Ui,
    label: &str,
    max_w: f32,
    tone: Color32,
    p: theme::Palette,
    dark: bool,
) -> Rect {
    let fill = widgets::dual_wash(p, dark, tone);
    let ink = p.ink_on(tone, fill);
    let text_max = (max_w.min(ui.available_width()) - 12.0_f32).max(36.0_f32);
    let galley = WidgetText::from(design::mono_bold(label, 9.8_f32).color(ink))
        .into_galley(ui, Some(TextWrapMode::Truncate), text_max, TextStyle::Small);
    let sz = galley.size();
    let (rect, _) = ui.allocate_exact_size(
        vec2(sz.x + 12.0_f32, (sz.y + 4.0_f32).max(16.0_f32)),
        Sense::hover(),
    );
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(8), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(8),
        Stroke::new(0.75_f32, ink.gamma_multiply(0.38_f32)),
        StrokeKind::Inside,
    );
    painter.galley(
        pos2(rect.center().x - sz.x * 0.5_f32, rect.center().y - sz.y * 0.5_f32),
        galley,
        ink,
    );
    rect
}

fn shorten_tool_target(target: &str) -> &str {
    let trimmed = target.trim();
    if !trimmed.contains(char::is_whitespace) && (trimmed.contains('/') || trimmed.contains('\\')) {
        let stripped = trimmed.trim_end_matches(['/', '\\']);
        stripped
            .rsplit(['/', '\\'])
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(trimmed)
    } else {
        trimmed
    }
}

fn format_persona_tool_label(
    person: &PersonaNow,
    max_chars: usize,
) -> Option<(String, Option<String>)> {
    let tool = person.tool.as_deref().map(str::trim).filter(|t| !t.is_empty())?;
    let queued_prefix = if person.tool_queued { "Queued · " } else { "" };
    if let Some(target) = person
        .tool_target
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        let short_target = shorten_tool_target(target);
        let full = format!("{queued_prefix}{tool} · {target}");
        let display = clip(&format!("{queued_prefix}{tool} · {short_target}"), max_chars);
        return Some((display, Some(full)));
    }
    if let Some(detail) = person
        .active_phase_detail
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        return Some((clip(detail, max_chars), Some(detail.to_owned())));
    }
    Some((clip(&format!("{queued_prefix}{tool}"), max_chars), None))
}
