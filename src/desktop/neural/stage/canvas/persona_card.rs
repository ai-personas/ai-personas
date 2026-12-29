//! Stage Canvas Column 1: Living Persona Cards with Floating Horological Medallion,
//! 4 Live Cognitive Postures, Inner-Thinking vs Peer-Speech, Character Telemetry,
//! Optical Loupe, Active Wing vs Quiet Hallway sorting, and Birth Sanctum fidelity.
use super::super::super::{radar, widgets, TEAL};
use super::super::{
    model::{clip, Entry, Node, NowState, PersonaNow, StageModel, WorkNode, WorkcellSummary},
    state_color,
    stream::{self, StreamMonitorState},
    Action, Actions, Focus, View,
};
use super::{
    cmp_ascii_ci,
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
use ai_personas::neural::live::LivePreviewKind;
use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Margin, Pos2,
    Rect, RichText, Sense, Stroke, StrokeKind, TextStyle, TextWrapMode, Ui, Vec2, WidgetText,
};
use std::{
    cell::RefCell,
    collections::{hash_map::DefaultHasher, BTreeMap, HashMap},
    hash::{Hash, Hasher},
    sync::Arc,
};

const SIGIL_SIZE: f32 = 40.0_f32;
const SIGIL_COMPACT_SIZE: f32 = 34.0_f32;
const SIGIL_RAIL_SIZE: f32 = 32.0_f32;
const PERSONA_MIN_H: f32 = 64.0_f32;
const FOOTER_BAR_H: f32 = 22.0_f32;
const DIRECTIONAL_FOOTER_H: f32 = 19.0_f32;
const DIRECTIONAL_FOOTER_TIGHT_H: f32 = 17.5_f32;

type RectTip = (Rect, String);
type StaticRectTip = (Rect, &'static str);

struct PersonaWorkRevCache {
    generation: u64,
    rev_len: usize,
    counts: HashMap<String, HashMap<String, (usize, usize)>>,
}

thread_local! {
    static PERSONA_WORK_REV_CACHE: RefCell<Option<PersonaWorkRevCache>> =
        const { RefCell::new(None) };
}

fn persona_work_rev_summary<'a>(
    ledger: &'a FileRevisionLedger,
    persona_id: &str,
    work_id: &str,
) -> (usize, Option<&'a FileRevision>) {
    let rev_len = ledger.revisions.len();
    let cached: Option<(usize, usize)> = PERSONA_WORK_REV_CACHE.with(|cell| {
        let mut slot = cell.borrow_mut();
        let needs_rebuild = slot
            .as_ref()
            .is_none_or(|c| c.generation != ledger.generation || c.rev_len != rev_len);
        if needs_rebuild {
            let mut counts: HashMap<String, HashMap<String, (usize, usize)>> = HashMap::new();
            for (pid, idxs) in &ledger.by_persona {
                let per_work = counts.entry(pid.clone()).or_default();
                for &idx in idxs {
                    if let Some(rev) = ledger.revisions.get(idx) {
                        per_work
                            .entry(rev.work_id.clone())
                            .and_modify(|(cnt, latest)| {
                                *cnt += 1;
                                *latest = idx;
                            })
                            .or_insert((1, idx));
                    }
                }
            }
            *slot = Some(PersonaWorkRevCache {
                generation: ledger.generation,
                rev_len,
                counts,
            });
        }
        slot.as_ref()
            .and_then(|c| c.counts.get(persona_id))
            .and_then(|per_work| per_work.get(work_id))
            .copied()
    });
    match cached {
        Some((cnt, latest_idx)) => (cnt, ledger.revisions.get(latest_idx)),
        None => (0, None),
    }
}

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
        "message" | "reply" if best_dialogue.is_none_or(|prev| entry.seq > prev.seq) => {
            *best_dialogue = Some(entry);
        }
        "invitation_response" if best_invite.is_none_or(|prev| entry.seq > prev.seq) => {
            *best_invite = Some(entry);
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

/// Deterministic Active Wing vs Quiet Hallway priority tier:
/// 0: Live (Thinking / Acting)
/// 1: Uncertain / Ready / Invited
/// 2: Waiting / Listening in active work
/// 3: Paused / Canceled / Stopped with active work or turn history (e.g. 25-turn Vale!)
/// 4: Quiet / Uninvited Hallway neighbors (`NowState::Idle` / Declined / Departed / cold Stopped)
/// 5: Retired
fn persona_wing_tier(person: &PersonaNow) -> u8 {
    let in_active_work = person.work.is_some() || person.turn > 0 || !person.works.is_empty();
    match person.state {
        NowState::Thinking | NowState::Acting => 0,
        NowState::Uncertain | NowState::Ready | NowState::Invited => 1,
        NowState::Waiting => 2,
        NowState::Paused | NowState::Canceled => {
            if in_active_work {
                3
            } else {
                4
            }
        }
        NowState::Stopped => {
            if in_active_work {
                3
            } else {
                4
            }
        }
        NowState::Idle | NowState::Declined | NowState::Departed => 4,
        NowState::Retired => 5,
    }
}

fn paint_quiet_hallway_divider(ui: &mut Ui, width: f32, p: theme::Palette, dark: bool) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 16.0_f32), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
    let cy = rect.center().y;
    let label_col = if dark {
        p.muted.gamma_multiply(0.72_f32)
    } else {
        p.muted
    };
    let galley = WidgetText::from(
        design::mono_bold("QUIET HALLWAY", 8.8_f32)
            .extra_letter_spacing(1.0_f32)
            .color(label_col),
    )
    .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
    let gsz = galley.size();
    let label_x = rect.left() + 2.0_f32;
    painter.galley(
        pos2(label_x, cy - gsz.y * 0.5_f32),
        galley,
        label_col,
    );
    let rule_x0 = label_x + gsz.x + 8.0_f32;
    if rule_x0 + 8.0_f32 < rect.right() {
        painter.hline(
            rule_x0..=(rect.right() - 2.0_f32),
            cy,
            Stroke::new(
                0.75_f32,
                p.hairline.gamma_multiply(if dark { 0.60_f32 } else { 0.72_f32 }),
            ),
        );
    }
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

    // Active Wing vs Quiet Hallway sorting: Live -> Invited/Ready -> Waiting -> Paused/Stopped
    // with active work (e.g. 25-turn Vale) ALWAYS sit cleanly above uninvited Idle hallway neighbors (Ada).
    let active_delta_author_id: Option<&str> = in_delta_rail
        .then(|| {
            delta_view
                .selected_rev_id
                .and_then(|id| ledger.revision_by_id(id))
                .map(|rev| rev.persona_id.as_str())
        })
        .flatten();
    let mut sorted_personas: Vec<&'a PersonaNow> = personas.to_vec();
    sorted_personas.sort_by(|a, b| {
        if in_delta_rail {
            let a_auth = active_delta_author_id.is_some_and(|id| id == a.id);
            let b_auth = active_delta_author_id.is_some_and(|id| id == b.id);
            let a_revs = ledger.persona_revision_count(&a.id);
            let b_revs = ledger.persona_revision_count(&b.id);
            return b_auth
                .cmp(&a_auth)
                .then_with(|| (b_revs > 0).cmp(&(a_revs > 0)))
                .then_with(|| persona_wing_tier(a).cmp(&persona_wing_tier(b)))
                .then_with(|| (b.epoch > 0).cmp(&(a.epoch > 0)))
                .then_with(|| b_revs.cmp(&a_revs))
                .then_with(|| b.turn.cmp(&a.turn))
                .then_with(|| cmp_ascii_ci(&a.label, &b.label))
                .then_with(|| a.id.cmp(&b.id));
        }
        persona_wing_tier(a)
            .cmp(&persona_wing_tier(b))
            .then_with(|| (b.epoch > 0).cmp(&(a.epoch > 0)))
            .then_with(|| b.turn.cmp(&a.turn))
            .then_with(|| b.last_created.unwrap_or(0).cmp(&a.last_created.unwrap_or(0)))
            .then_with(|| cmp_ascii_ci(&a.label, &b.label))
            .then_with(|| a.id.cmp(&b.id))
    });

    let card_w = (col_rect.width() - COL_INSET_X * 2.0_f32).max(80.0_f32);
    let per_card_budget = if !in_delta_rail && sorted_personas.len() >= 3 {
        (col_rect.height() - 12.0_f32).max(1.0_f32) / sorted_personas.len() as f32
    } else {
        f32::INFINITY
    };
    let tight_vertical =
        !in_delta_rail && (sorted_personas.len() >= 6 || per_card_budget < 152.0_f32);
    let hide_idle_telemetry = !in_delta_rail && per_card_budget < 104.0_f32;
    let card_gap = if tight_vertical { 5.0_f32 } else { 8.0_f32 };
    let nudge_id = ui.id().with(if in_delta_rail {
        "stage-personas-delta-rail-nudge"
    } else {
        "stage-personas-nudge"
    });

    // Oscillation-free non-overlapping overflow footer reservation under a single stable `egui::Id`:
    // compares scrollable content height (independent of footer height) against `col_rect.height()`.
    let overflow_mem_id = ui.id().with(("stage-personas-content-h", in_delta_rail));
    let overflow_stamp = (col_rect.height().round() as i32, sorted_personas.len());
    let prev_content_h = ui
        .ctx()
        .data(|d| d.get_temp::<((i32, usize), f32)>(overflow_mem_id))
        .and_then(|(stamp, val)| (stamp == overflow_stamp).then_some(val));
    let reserve_footer =
        !in_delta_rail && prev_content_h.is_some_and(|ch| ch > col_rect.height() + 2.0_f32);
    let scroll_max_h = if reserve_footer {
        (col_rect.height() - FOOTER_BAR_H).max(64.0_f32)
    } else {
        col_rect.height()
    };
    let scroll_clip_rect = Rect::from_min_max(
        col_rect.min,
        pos2(col_rect.right(), (col_rect.top() + scroll_max_h).min(col_rect.bottom())),
    );

    let mut scroll = egui::ScrollArea::vertical()
        .id_salt(if in_delta_rail {
            "stage-personas-delta-rail"
        } else {
            "stage-personas"
        })
        .max_height(scroll_max_h)
        .auto_shrink([false, false]);
    if let Some(off) = ui.ctx().data_mut(|d| d.remove_temp::<f32>(nudge_id)) {
        scroll = scroll.vertical_scroll_offset(off);
    }

    let scroll_out = scroll.show(ui, |ui| {
        let mut hidden_above = 0usize;
        let mut hidden_below = 0usize;
        let mut hidden_below_names: Vec<&'a str> = Vec::new();
        let mut seen_active_wing = false;
        let mut painted_hallway_divider = false;
        egui::Frame::new()
            .inner_margin(Margin::symmetric(COL_INSET_X as i8, 0))
            .show(ui, |ui| {
                ui.set_min_width(card_w);
                ui.add_space(2.0_f32);
                ui.spacing_mut().item_spacing.y = card_gap;
                for &person in &sorted_personas {
                    let tier = persona_wing_tier(person);
                    if !in_delta_rail {
                        if tier <= 3 {
                            seen_active_wing = true;
                        } else if person.state == NowState::Idle
                            && seen_active_wing
                            && !painted_hallway_divider
                        {
                            paint_quiet_hallway_divider(ui, card_w, p, dark);
                            painted_hallway_divider = true;
                        }
                    }

                    let card_h_id = ui.id().with((
                        "stage-persona-card-h",
                        in_delta_rail,
                        person.id.as_str(),
                    ));
                    let mut layout_hasher = DefaultHasher::new();
                    in_delta_rail.hash(&mut layout_hasher);
                    tight_vertical.hash(&mut layout_hasher);
                    hide_idle_telemetry.hash(&mut layout_hasher);
                    view.scope_work.hash(&mut layout_hasher);
                    std::mem::discriminant(&person.state).hash(&mut layout_hasher);
                    person
                        .live_kind
                        .as_ref()
                        .map(std::mem::discriminant)
                        .hash(&mut layout_hasher);
                    person.live_draft.is_some().hash(&mut layout_hasher);
                    person.live_reasoning.is_some().hash(&mut layout_hasher);
                    person.live_reply.is_some().hash(&mut layout_hasher);
                    person.live_peer_text.is_some().hash(&mut layout_hasher);
                    person.live_peer_target.is_some().hash(&mut layout_hasher);
                    person.draft.is_some().hash(&mut layout_hasher);
                    person.tool.is_some().hash(&mut layout_hasher);
                    person.active_workcell.is_some().hash(&mut layout_hasher);
                    person.recent_workcell.is_some().hash(&mut layout_hasher);
                    person
                        .last_rejection_reason
                        .is_some()
                        .hash(&mut layout_hasher);
                    (ledger.persona_revision_count(&person.id) > 0).hash(&mut layout_hasher);
                    let eff_work = view.scope_work.or(person.work.as_deref());
                    if !in_delta_rail {
                        view.flow
                            .persona_for_scope(&person.id, eff_work)
                            .map(|fp| (fp.live_command.is_some(), fp.last_command.is_some()))
                            .hash(&mut layout_hasher);
                        view.flow
                            .hottest_peer_handoff_for(eff_work)
                            .is_some_and(|h| h.to == person.id)
                            .hash(&mut layout_hasher);
                    }
                    person.work.is_none().hash(&mut layout_hasher);
                    (person.epoch > 0).hash(&mut layout_hasher);
                    (person.consecutive_rejections >= 2).hash(&mut layout_hasher);
                    let layout_sig = layout_hasher.finish();

                    let h_key = (
                        card_w.round() as i32,
                        layout_sig,
                        view.model.records_generation,
                    );
                    let cached_h = ui
                        .ctx()
                        .data(|d| d.get_temp::<((i32, u64, u64), f32)>(card_h_id))
                        .and_then(|(k, h)| {
                            (k == h_key && h.is_finite() && h > 0.0_f32).then_some(h)
                        });
                    let culled_rect = cached_h.and_then(|h| {
                        let pr = Rect::from_min_size(ui.cursor().min, vec2(card_w, h));
                        (!pr.intersects(scroll_clip_rect.expand(48.0_f32)))
                            .then(|| ui.allocate_space(pr.size()).1)
                    });
                    let card_rect = match culled_rect {
                        Some(r) => r,
                        None => {
                            let r = paint_persona_card(
                                ui,
                                view,
                                stream,
                                ledger,
                                delta_service,
                                delta_view,
                                person,
                                card_w,
                                tight_vertical,
                                hide_idle_telemetry,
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
                            if r.height().is_finite() && r.height() > 0.0_f32 {
                                ui.ctx()
                                    .data_mut(|d| d.insert_temp(card_h_id, (h_key, r.height())));
                            }
                            r
                        }
                    };
                    if card_rect.top() < scroll_clip_rect.top() - 6.0_f32 {
                        hidden_above += 1;
                    }
                    if card_rect.bottom() > scroll_clip_rect.bottom() + 6.0_f32 {
                        hidden_below += 1;
                        if hidden_below_names.len() < 3 {
                            hidden_below_names.push(person.label.as_str());
                        }
                    }
                    if card_rect.intersects(scroll_clip_rect) {
                        let vis_top = card_rect.top().max(scroll_clip_rect.top());
                        let vis_bottom = card_rect.bottom().min(scroll_clip_rect.bottom());
                        if vis_bottom - vis_top >= 16.0_f32 {
                            let inset = 10.0_f32.min((vis_bottom - vis_top) * 0.5_f32);
                            let lo = vis_top + inset;
                            let hi = (vis_bottom - inset).max(lo);
                            let anchor_y = card_rect.center().y.clamp(lo, hi);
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
                if !tight_vertical {
                    ui.add_space(6.0_f32);
                }
            });
        (hidden_above, hidden_below, hidden_below_names)
    });

    let measured_h = scroll_out.content_size.y;
    let needs_footer = !in_delta_rail && measured_h > col_rect.height() + 2.0_f32;
    ui.ctx()
        .data_mut(|d| d.insert_temp(overflow_mem_id, (overflow_stamp, measured_h)));
    if !in_delta_rail && needs_footer != reserve_footer {
        super::request_bounded_overflow_repaint(ui.ctx(), overflow_mem_id);
    }

    let (hidden_above, hidden_below, hidden_below_names) = scroll_out.inner;
    let max_offset = (scroll_out.content_size.y - scroll_out.inner_rect.height()).max(0.0_f32);
    if !in_delta_rail && max_offset > 2.0_f32 {
        // Open Canvas Scroll Fade: blend cleanly into `p.canvas` (never legacy column bay).
        let canvas_bg = p.canvas;
        if hidden_above > 0 && scroll_out.state.offset.y > 4.0_f32 {
            paint_col_edge_fade(ui, scroll_clip_rect, true, canvas_bg);
        }
        if hidden_below > 0 && scroll_out.state.offset.y < max_offset - 4.0_f32 {
            paint_col_edge_fade(ui, scroll_clip_rect, false, canvas_bg);
        }

        // Dedicated non-overlapping `22px` overflow footer slot below the ScrollArea:
        // NEVER floats on top of Tavi's or any bottom card's border/text!
        if reserve_footer {
            let footer_rect = Rect::from_min_max(
                pos2(col_rect.left() + COL_INSET_X, (col_rect.bottom() - FOOTER_BAR_H).max(scroll_clip_rect.bottom())),
                pos2(col_rect.right() - COL_INSET_X, col_rect.bottom()),
            );
            let step_y =
                (scroll_out.content_size.y / sorted_personas.len().max(1) as f32).max(96.0_f32);
            paint_personas_overflow_footer(
                ui,
                footer_rect,
                hidden_above,
                hidden_below,
                &hidden_below_names,
                scroll_out.state.offset.y,
                max_offset,
                step_y,
                nudge_id,
                p,
                dark,
            );
        }
    }
}

fn paint_col_edge_fade(ui: &Ui, clip_rect: Rect, is_top: bool, canvas_bg: Color32) {
    if !clip_rect.is_finite()
        || !clip_rect.is_positive()
        || clip_rect.width() < 80.0_f32
        || clip_rect.height() < 48.0_f32
    {
        return;
    }
    let fade_h = 12.0_f32;
    let fade_rect = if is_top {
        Rect::from_min_max(
            pos2(clip_rect.left() + 2.0_f32, clip_rect.top()),
            pos2(clip_rect.right() - 2.0_f32, (clip_rect.top() + fade_h).min(clip_rect.bottom())),
        )
    } else {
        Rect::from_min_max(
            pos2(clip_rect.left() + 2.0_f32, (clip_rect.bottom() - fade_h).max(clip_rect.top())),
            pos2(clip_rect.right() - 2.0_f32, clip_rect.bottom()),
        )
    };
    let solid = Color32::from_rgb(canvas_bg.r(), canvas_bg.g(), canvas_bg.b()).gamma_multiply(0.88_f32);
    let (top_col, bot_col) = if is_top {
        (solid, Color32::TRANSPARENT)
    } else {
        (Color32::TRANSPARENT, solid)
    };
    let fade_painter = ui
        .painter()
        .with_clip_rect(ui.clip_rect().intersect(clip_rect));
    design::paint_pooled_mesh(&fade_painter, 4, 2, |mesh| {
        mesh.colored_vertex(fade_rect.left_top(), top_col);
        mesh.colored_vertex(fade_rect.right_top(), top_col);
        mesh.colored_vertex(fade_rect.right_bottom(), bot_col);
        mesh.colored_vertex(fade_rect.left_bottom(), bot_col);
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
    });
}

#[allow(clippy::too_many_arguments)]
fn paint_personas_overflow_footer(
    ui: &mut Ui,
    footer_rect: Rect,
    hidden_above: usize,
    hidden_below: usize,
    hidden_below_names: &[&str],
    offset_y: f32,
    max_offset: f32,
    step_y: f32,
    nudge_id: egui::Id,
    p: theme::Palette,
    dark: bool,
) {
    if footer_rect.width() < 60.0_f32 || footer_rect.height() < 12.0_f32 {
        return;
    }
    let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(footer_rect));
    painter.hline(
        footer_rect.left()..=footer_rect.right(),
        footer_rect.top() + 0.5_f32,
        Stroke::new(0.75_f32, p.hairline.gamma_multiply(0.55_f32)),
    );

    let cy = footer_rect.center().y + 1.0_f32;
    let mut left_x = footer_rect.left();

    if hidden_above > 0 && offset_y > 4.0_f32 {
        let up_lbl = format!("▴ {hidden_above} above");
        let up_g = WidgetText::from(design::mono_bold(&up_lbl, 9.2_f32)).into_galley(
            ui,
            Some(TextWrapMode::Extend),
            f32::INFINITY,
            TextStyle::Small,
        );
        let up_w = (up_g.size().x + 12.0_f32).ceil();
        let up_rect = Rect::from_min_size(pos2(left_x, cy - 8.5_f32), vec2(up_w, 17.0_f32));
        let resp = ui
            .interact(up_rect, nudge_id.with("footer-up"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text("Scroll up to earlier personas");
        let hov = resp.hovered();
        let fill = if hov {
            p.panel.lerp_to_gamma(p.accent, if dark { 0.22_f32 } else { 0.14_f32 })
        } else {
            p.field
        };
        let ink = if hov { p.ink_on(p.accent, fill) } else { p.muted };
        painter.rect(
            up_rect,
            CornerRadius::same(8),
            fill,
            Stroke::new(0.75_f32, if hov { p.border_for(p.accent) } else { p.hairline }),
            StrokeKind::Inside,
        );
        painter.galley(
            pos2(up_rect.center().x - up_g.size().x * 0.5_f32, up_rect.center().y - up_g.size().y * 0.5_f32),
            up_g,
            ink,
        );
        if resp.clicked() {
            let raw = (offset_y - step_y).max(0.0_f32);
            let next = if raw < 16.0_f32 { 0.0_f32 } else { raw };
            ui.ctx().data_mut(|d| d.insert_temp(nudge_id, next));
            ui.ctx().request_repaint();
        }
        left_x = up_rect.right() + 6.0_f32;
    }

    if hidden_below > 0 && offset_y < max_offset - 4.0_f32 {
        let names_suffix = if !hidden_below_names.is_empty() {
            format!(" · {}", hidden_below_names.join(", "))
        } else {
            String::new()
        };
        let full_lbl = format!("▾ {hidden_below} more{names_suffix}");
        let short_lbl = format!("▾ {hidden_below} more");
        let avail = (footer_rect.right() - left_x).max(36.0_f32);
        let full_g = WidgetText::from(design::mono_bold(&full_lbl, 9.2_f32)).into_galley(
            ui,
            Some(TextWrapMode::Extend),
            f32::INFINITY,
            TextStyle::Small,
        );
        let dn_g = if full_g.size().x + 12.0_f32 <= avail {
            full_g
        } else {
            let max_text_w = (avail - 12.0_f32).max(24.0_f32);
            let trunc = WidgetText::from(design::mono_bold(&full_lbl, 9.2_f32)).into_galley(
                ui,
                Some(TextWrapMode::Truncate),
                max_text_w,
                TextStyle::Small,
            );
            if trunc.size().x >= 44.0_f32 {
                trunc
            } else {
                WidgetText::from(design::mono_bold(&short_lbl, 9.2_f32)).into_galley(
                    ui,
                    Some(TextWrapMode::Truncate),
                    max_text_w,
                    TextStyle::Small,
                )
            }
        };
        let dn_w = (dn_g.size().x + 12.0_f32).ceil().min(avail);
        let dn_rect = Rect::from_min_size(
            pos2((footer_rect.right() - dn_w).max(left_x), cy - 8.5_f32),
            vec2(dn_w, 17.0_f32),
        );
        let resp = ui
            .interact(dn_rect, nudge_id.with("footer-down"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text("Scroll down to more personas");
        let hov = resp.hovered();
        let fill = if hov {
            p.panel.lerp_to_gamma(p.accent, if dark { 0.22_f32 } else { 0.14_f32 })
        } else {
            p.field
        };
        let ink = if hov { p.ink_on(p.accent, fill) } else { p.text };
        painter.rect(
            dn_rect,
            CornerRadius::same(8),
            fill,
            Stroke::new(0.75_f32, if hov { p.border_for(p.accent) } else { p.hairline }),
            StrokeKind::Inside,
        );
        painter.galley(
            pos2(dn_rect.center().x - dn_g.size().x * 0.5_f32, dn_rect.center().y - dn_g.size().y * 0.5_f32),
            dn_g,
            ink,
        );
        if resp.clicked() {
            let raw = offset_y + step_y;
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum LivePostureKind {
    BirthSanctum,
    SteppingIn,
    ToolActing,
    ThinkingSelf,
    AddressingPeer,
    Speaking,
}

enum LiveUtterance<'a> {
    BirthSanctum {
        text: Option<&'a str>,
    },
    SteppingIn {
        text: Option<&'a str>,
    },
    ThinkingSelf {
        text: &'a str,
    },
    AddressingPeer {
        text: &'a str,
        peer_label: String,
        peer_hue: Color32,
    },
    Speaking {
        text: &'a str,
        to_you: bool,
    },
}

/// Strictly word-boundary truncation: NEVER slices mid-word (`acc…`, `is fu…`, `stop af…`).
fn clip_words(text: &str, max_chars: usize) -> String {
    let mut plain = String::with_capacity(text.len().min(max_chars.saturating_mul(2)));
    let mut chars = text.chars().peekable();
    let mut pending_space = false;
    while let Some(c) = chars.next() {
        if c == ']' && chars.peek() == Some(&'(') {
            for d in chars.by_ref() {
                if d == ')' {
                    break;
                }
            }
            continue;
        }
        if matches!(c, '[' | '*' | '`' | '#') {
            continue;
        }
        if c.is_whitespace() {
            pending_space = !plain.is_empty();
            continue;
        }
        if pending_space {
            plain.push(' ');
            pending_space = false;
        }
        plain.push(c);
        if plain.len() > max_chars.saturating_mul(4).max(32) {
            break;
        }
    }
    if plain.chars().count() <= max_chars {
        return plain;
    }
    if max_chars <= 3 {
        return "…".to_owned();
    }
    let cut: String = plain.chars().take(max_chars.saturating_sub(1)).collect();
    let snapped = match cut.rfind(' ') {
        Some(idx) if idx > 0 => &cut[..idx],
        _ => cut.as_str(),
    };
    let clean = snapped.trim_end_matches([',', ';', ':', '.', '·', '—', '-', ' ']);
    if clean.is_empty() {
        format!("{}…", cut.trim_end())
    } else {
        format!("{clean}…")
    }
}

/// Strip raw `Tools: snake.case` & `Working:`/`Note:`/`Model:` prefixes and humanize snake/dot tokens
/// into crisp multiline studio prose without dropping lines after line 1.
fn humanize_multiline_live_prose(raw: &str, root: &std::path::Path) -> String {
    let stripped = stream::strip_workspace_prefixes(raw, root);
    let sanitized = stream::sanitize_multiline_live_preview(&stripped);
    let mut s = sanitized.trim();
    for prefix in [
        "Tools:",
        "Tool:",
        "Thinking:",
        "Working:",
        "Note:",
        "Model:",
        "Context:",
        "Continuation:",
        "Maintenance:",
        "Status:",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim();
        }
    }
    if s.is_empty() {
        return String::new();
    }
    if !s.contains('\n') {
        if let Some(mapped) = humanize_tool_token(s) {
            return match s.split_once(" · ") {
                Some((_, target)) if !target.trim().is_empty() => {
                    format!("{mapped} · {}", shorten_tool_target(target))
                }
                _ => mapped.to_owned(),
            };
        }
    }
    if !s.contains('.') && !s.contains('_') {
        return s.to_owned();
    }
    s.replace("persona.initialize", "Forging 18→12 compass E1")
        .replace("peer.respond", "Weighing invitation")
        .replace("result.deliver", "Delivering package")
        .replace("peer_review", "Peer review")
        .replace("development.update", "2nd Heartbeat update")
        .replace("model.patch", "Refining compass")
        .replace("workspace.write", "Writing file")
        .replace("workspace.edit", "Editing file")
        .replace("command.run", "Running check")
}

/// Bottom-anchored multiline tail on clean word/line boundaries so streaming live wells
/// preserve wrapped paragraphs and never slice mid-word (`...dail ▍`).
fn tail_clean_words(raw: &str, root: &std::path::Path, max_chars: usize) -> String {
    let pre_limit = max_chars.saturating_mul(2).max(512);
    let (raw_window, pre_truncated) = if raw.len() > pre_limit {
        match raw.char_indices().rev().nth(pre_limit.saturating_sub(1)) {
            Some((start_byte, _)) if start_byte > 0 => (&raw[start_byte..], true),
            _ => (raw, false),
        }
    } else {
        (raw, false)
    };
    let clean = humanize_multiline_live_prose(raw_window, root);
    let trimmed = clean.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        if pre_truncated && !trimmed.is_empty() && !trimmed.starts_with('…') {
            let aligned = trimmed
                .split_once(char::is_whitespace)
                .map_or(trimmed, |(_, rest)| rest.trim_start());
            return format!("…{aligned}");
        }
        return trimmed.to_owned();
    }
    let keep = max_chars.saturating_sub(2).max(12);
    let start = trimmed
        .char_indices()
        .nth(count.saturating_sub(keep))
        .map_or(0, |(i, _)| i);
    let tail = &trimmed[start..];
    let prev_is_ws = start > 0
        && trimmed[..start]
            .chars()
            .next_back()
            .is_some_and(char::is_whitespace);
    let aligned = if start > 0 && !prev_is_ws {
        tail.split_once(char::is_whitespace)
            .map_or(tail, |(_, rest)| rest.trim_start())
    } else {
        tail.trim_start()
    };
    format!("…{aligned}")
}

fn humanize_tool_token(token: &str) -> Option<&'static str> {
    let lower = token.trim().to_ascii_lowercase();
    let base = lower.split([' ', '·', ':']).next().unwrap_or(lower.as_str());
    match base {
        "persona.initialize" => Some("Forging compass"),
        "peer.respond" | "invitation.respond" => Some("Weighing invitation"),
        "peer.message" | "peer.reply" | "message.send" => Some("Messaging peer"),
        "result.deliver" | "delivery.publish" | "delivery.submit" => Some("Delivering package"),
        "peer_review" | "delivery.review" | "package.review" => Some("Peer review"),
        "development.update" | "model.patch" | "character.update" => Some("2nd Heartbeat"),
        "workspace.write" => Some("Writing file"),
        "workspace.edit" => Some("Editing file"),
        "workspace.read" => Some("Reading file"),
        "command.run" | "shell.run" => Some("Running check"),
        "web.search" | "web.browse" => Some("Researching"),
        _ => None,
    }
}

/// Strip raw `Tools: snake.case` & `Working:`/`Note:`/`Model:` prefixes and humanize snake/dot tokens
/// into crisp editorial studio prose.
fn humanize_studio_prose(raw: &str, root: &std::path::Path) -> String {
    let stripped = stream::strip_workspace_prefixes(raw, root);
    let sanitized = stream::sanitize_single_line_preview(&stripped);
    let mut s = sanitized.trim();
    for prefix in [
        "Tools:",
        "Tool:",
        "Thinking:",
        "Working:",
        "Note:",
        "Model:",
        "Context:",
        "Continuation:",
        "Maintenance:",
        "Status:",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim();
        }
    }
    if s.is_empty() {
        return String::new();
    }
    if let Some(mapped) = humanize_tool_token(s) {
        return match s.split_once(" · ") {
            Some((_, target)) if !target.trim().is_empty() => {
                format!("{mapped} · {}", shorten_tool_target(target))
            }
            _ => mapped.to_owned(),
        };
    }
    s.replace("persona.initialize", "Forging 18→12 compass E1")
        .replace("peer.respond", "Weighing invitation")
        .replace("result.deliver", "Delivering package")
        .replace("peer_review", "Peer review")
        .replace("development.update", "2nd Heartbeat update")
        .replace("model.patch", "Refining compass")
        .replace("workspace.write", "Writing file")
        .replace("workspace.edit", "Editing file")
        .replace("command.run", "Running check")
}

fn is_birth_sanctum_persona(person: &PersonaNow, is_live: bool) -> bool {
    let tool_init = person
        .tool
        .as_deref()
        .is_some_and(|t| t.contains("persona.initialize") || t.contains("Forging compass"));
    let detail_init = person.active_phase_detail.as_deref().is_some_and(|d| {
        d.eq_ignore_ascii_case("Awakening")
            || d.eq_ignore_ascii_case("Initializing character")
            || d.starts_with("Birth Sanctum")
    });
    if tool_init || detail_init || person.call_stage == "initialization" {
        return true;
    }
    person.epoch == 0 && (is_live || person.work.is_some() || person.state == NowState::Ready)
}

fn is_second_heartbeat_active(person: &PersonaNow) -> bool {
    let matches_hb = |s: &str| {
        let l = s.to_ascii_lowercase();
        l.contains("development.update")
            || l.contains("model.patch")
            || l.contains("assessment")
            || l.contains("assessing")
            || l.contains("2nd heartbeat")
    };
    person.call_stage == "probe"
        || person.call_stage == "assessment"
        || person.tool.as_deref().is_some_and(matches_hb)
        || person.active_phase_detail.as_deref().is_some_and(matches_hb)
        || person.doing.to_ascii_lowercase().contains("assessing")
}

fn is_weighing_invite_persona(person: &PersonaNow, display_state: NowState) -> bool {
    display_state == NowState::Invited
        || person
            .tool
            .as_deref()
            .is_some_and(|t| t.contains("peer.respond") || t.contains("invitation"))
        || person.active_phase_detail.as_deref().is_some_and(|d| {
            d.eq_ignore_ascii_case("Considering invitation")
                || d.to_ascii_lowercase().contains("invitation")
        })
}

fn format_concise_elapsed(started_at: Option<i64>, now_unix: i64) -> Option<String> {
    let start = started_at.filter(|&ts| ts > 0)?;
    let secs = now_unix.saturating_sub(start).max(0) as u64;
    if secs < 60 {
        Some(format!("{secs}s"))
    } else if secs < 3600 {
        Some(format!("{}:{:02}", secs / 60, secs % 60))
    } else {
        Some(format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60))
    }
}

fn human_state_label(
    state: NowState,
    live_posture: Option<LivePostureKind>,
    in_social_room: bool,
    is_birth_sanctum: bool,
    is_weighing_invite: bool,
    compact: bool,
) -> &'static str {
    if is_birth_sanctum {
        return if compact { "Birth" } else { "Birth · E1" };
    }
    if let Some(posture) = live_posture {
        return match posture {
            LivePostureKind::BirthSanctum => if compact { "Birth" } else { "Birth · E1" },
            LivePostureKind::SteppingIn => "Stepping in",
            LivePostureKind::ToolActing => "Acting",
            LivePostureKind::AddressingPeer => "To Peer",
            LivePostureKind::Speaking => if in_social_room { "Speaking" } else { "Composing" },
            LivePostureKind::ThinkingSelf => "Thinking",
        };
    }
    if is_weighing_invite {
        return if compact { "Invited" } else { "Weighing invite" };
    }
    match state {
        NowState::Thinking => "Thinking",
        NowState::Acting => "Acting",
        NowState::Uncertain => "Uncertain",
        NowState::Ready => "Ready",
        NowState::Waiting if in_social_room => "Listening",
        NowState::Waiting => "Waiting",
        NowState::Paused => "Paused",
        NowState::Canceled => "Canceled",
        NowState::Invited => if compact { "Invited" } else { "Weighing invite" },
        NowState::Declined => "Declined",
        NowState::Departed => "Departed",
        NowState::Stopped => "Asleep",
        NowState::Idle => "Quiet",
        NowState::Retired => "Retired",
    }
}

fn detect_addressed_peer<'a>(
    view: &View<'a>,
    person: &PersonaNow,
    raw: &str,
    in_social_room: bool,
    room_target_label: Option<&str>,
) -> Option<(String, Color32)> {
    // 1. Track B2 typed `live_peer_target` channel takes highest precedence
    if let Some(tgt) = person
        .live_peer_target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("user") && *s != "*")
    {
        if view.model.persona(tgt).is_some() {
            return Some((view.model.label(tgt).to_owned(), view.color(tgt)));
        }
        if let Some(peer) = view
            .model
            .personas
            .iter()
            .find(|p| p.id != person.id && p.label.eq_ignore_ascii_case(tgt))
        {
            return Some((peer.label.clone(), view.color(&peer.id)));
        }
        return Some((view.model.label(tgt).to_owned(), view.color(tgt)));
    }
    // 2. Direct `"To <Peer>:"` prefix check
    if let Some(rest) = raw.strip_prefix("To ") {
        if let Some((cand, _)) = rest.split_once([':', '—', '-']) {
            let cand_trim = cand.trim();
            if !cand_trim.is_empty() && cand_trim.len() <= 24 {
                if let Some(peer) = view
                    .model
                    .personas
                    .iter()
                    .find(|p| p.id != person.id && p.label.eq_ignore_ascii_case(cand_trim))
                {
                    return Some((peer.label.clone(), view.color(&peer.id)));
                }
            }
        }
    }
    if in_social_room {
        if let Some(peer_lbl) = room_target_label.filter(|lbl| {
            !lbl.eq_ignore_ascii_case("user")
                && !lbl.eq_ignore_ascii_case("you")
                && *lbl != "*"
                && !lbl.eq_ignore_ascii_case("everyone")
        }) {
            let peer_hue = view
                .model
                .personas
                .iter()
                .find(|p| p.label == peer_lbl)
                .map(|p| view.color(&p.id))
                .or_else(|| person.peers.first().map(|l| view.color(&l.peer)))
                .unwrap_or_else(|| view.color(&person.id));
            return Some((peer_lbl.to_owned(), peer_hue));
        }
    }
    if person
        .tool
        .as_deref()
        .is_some_and(|t| t.contains("peer.message") || t.contains("peer.reply"))
    {
        if let Some(first_peer) = person.peers.first() {
            return Some((
                view.model.label(&first_peer.peer).to_owned(),
                view.color(&first_peer.peer),
            ));
        }
    }
    None
}

fn strip_reasoning_prefix(raw: &str) -> &str {
    for prefix in [
        "Thinking:",
        "Note:",
        "Working:",
        "Model:",
        "Context:",
        "Continuation:",
        "Maintenance:",
        "Tools:",
    ] {
        if let Some(rest) = raw.strip_prefix(prefix) {
            return rest.trim();
        }
    }
    raw.trim()
}

fn classify_live_utterance<'a>(
    view: &View<'a>,
    person: &'a PersonaNow,
    in_social_room: bool,
    room_target_label: Option<&str>,
    is_birth_sanctum: bool,
    is_weighing_invite: bool,
) -> Option<LiveUtterance<'a>> {
    let non_empty = |opt: &'a Option<String>| {
        opt.as_deref().map(str::trim).filter(|s| !s.is_empty())
    };
    let live_reasoning = non_empty(&person.live_reasoning);
    let live_reply = non_empty(&person.live_reply);
    let live_peer_text = non_empty(&person.live_peer_text);
    let live_draft = non_empty(&person.live_draft);

    // 1. Birth Sanctum posture (`epoch == 0` / `"Awakening"` / `"Initializing character"`)
    if is_birth_sanctum {
        return Some(LiveUtterance::BirthSanctum {
            text: live_reasoning.or(live_draft),
        });
    }
    // 2. Stepping in / Weighing invite posture
    if is_weighing_invite {
        return Some(LiveUtterance::SteppingIn {
            text: live_reply.or(live_peer_text).or(live_reasoning).or(live_draft),
        });
    }

    // 3. Track B2 typed public reply channel (`live_reply`) — checked BEFORE `live_peer_text`
    // so transitioning from `peer.message` → top-level `reply` switches cleanly to `Speaking`,
    // and NEVER letting stale `room_target_label` hijack top-level `live_reply` into `AddressingPeer`.
    if let Some(reply_txt) = live_reply {
        return Some(LiveUtterance::Speaking {
            text: reply_txt,
            to_you: !in_social_room,
        });
    }

    // 4. Track B2 typed PeerMessage channel (`live_peer_text` or `LivePreviewKind::PeerMessage` + valid `live_peer_target`)
    let has_valid_peer_target = person
        .live_peer_target
        .as_deref()
        .map(str::trim)
        .is_some_and(|t| !t.is_empty() && !t.eq_ignore_ascii_case("user") && t != "*");
    if live_peer_text.is_some()
        || (person.live_kind == Some(LivePreviewKind::PeerMessage) && has_valid_peer_target)
    {
        if let Some(txt) = live_peer_text.or(live_draft) {
            let (peer_label, peer_hue) =
                detect_addressed_peer(view, person, txt, in_social_room, room_target_label)
                    .unwrap_or_else(|| ("Peer".to_owned(), view.color(&person.id)));
            return Some(LiveUtterance::AddressingPeer {
                text: txt,
                peer_label,
                peer_hue,
            });
        }
    }

    // 4b. Delegated workcell live output (show ACP/Gemini progress instead of sticking on old thoughts)
    if person.call_stage == "workcell" {
        if let Some(raw_wc) = live_draft {
            let duplicates_reasoning = live_reasoning.is_some_and(|r| r.trim() == raw_wc.trim());
            if !duplicates_reasoning {
                return Some(LiveUtterance::Speaking {
                    text: raw_wc,
                    to_you: false,
                });
            }
        }
    }

    // 5. Track B2 typed inner reasoning channel (`live_reasoning`)
    if let Some(think_txt) = live_reasoning {
        let cleaned = strip_reasoning_prefix(think_txt);
        if !cleaned.is_empty() {
            return Some(LiveUtterance::ThinkingSelf { text: cleaned });
        }
    }

    // 6. Fallback to `live_draft` guided by `live_kind` & concise `active_phase_detail`
    let raw = live_draft?;
    let detail = person.active_phase_detail.as_deref().unwrap_or("");
    if person.live_kind == Some(LivePreviewKind::Thinking)
        || raw.starts_with("Thinking:")
        || matches!(
            detail,
            "Thinking"
                | "Assessing"
                | "Awakening"
                | "Streaming decision"
                | "Assessing decision"
                | "Initializing character"
                | "Reasoning"
                | "Recovering context"
                | "Adopting decision"
                | "Dispatching call"
                | "Preparing next step"
        )
    {
        let cleaned = strip_reasoning_prefix(raw);
        return (!cleaned.is_empty()).then_some(LiveUtterance::ThinkingSelf { text: cleaned });
    }
    if detail == "To Peer" {
        if let Some((peer_label, peer_hue)) =
            detect_addressed_peer(view, person, raw, in_social_room, room_target_label)
        {
            return Some(LiveUtterance::AddressingPeer {
                text: raw,
                peer_label,
                peer_hue,
            });
        }
        return Some(LiveUtterance::Speaking {
            text: raw,
            to_you: !in_social_room,
        });
    }
    if matches!(detail, "Composing" | "Streaming response") {
        return Some(LiveUtterance::Speaking {
            text: raw,
            to_you: !in_social_room,
        });
    }
    for prefix in [
        "Note:",
        "Working:",
        "Model:",
        "Context:",
        "Continuation:",
        "Maintenance:",
        "Tools:",
    ] {
        if let Some(rest) = raw.strip_prefix(prefix) {
            let cleaned = rest.trim();
            return (!cleaned.is_empty()).then_some(LiveUtterance::ThinkingSelf { text: cleaned });
        }
    }
    if let Some((peer_label, peer_hue)) =
        detect_addressed_peer(view, person, raw, in_social_room, room_target_label)
    {
        return Some(LiveUtterance::AddressingPeer {
            text: raw,
            peer_label,
            peer_hue,
        });
    }
    Some(LiveUtterance::Speaking {
        text: raw,
        to_you: !in_social_room,
    })
}

fn paint_dashed_rect_border(
    painter: &egui::Painter,
    rect: Rect,
    stroke: Stroke,
    dash_len: f32,
    gap_len: f32,
) {
    let step = (dash_len + gap_len).max(2.0_f32);
    let inset = if rect.height() < 52.0_f32 {
        5.0_f32
    } else {
        8.0_f32
    };
    let edges: [(Pos2, Pos2); 4] = [
        (
            pos2(rect.left() + inset, rect.top() + 0.5_f32),
            pos2(rect.right() - inset, rect.top() + 0.5_f32),
        ),
        (
            pos2(rect.right() - 0.5_f32, rect.top() + inset),
            pos2(rect.right() - 0.5_f32, rect.bottom() - inset),
        ),
        (
            pos2(rect.right() - inset, rect.bottom() - 0.5_f32),
            pos2(rect.left() + inset, rect.bottom() - 0.5_f32),
        ),
        (
            pos2(rect.left() + 0.5_f32, rect.bottom() - inset),
            pos2(rect.left() + 0.5_f32, rect.top() + inset),
        ),
    ];
    for (a, b) in edges {
        let delta = b - a;
        let len = delta.length();
        if len < 2.0_f32 {
            continue;
        }
        let dir = delta / len;
        let mut d = 0.0_f32;
        while d < len {
            let d1 = (d + dash_len).min(len);
            painter.line_segment([a + dir * d, a + dir * d1], stroke);
            d += step;
        }
    }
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
    hide_idle_telemetry: bool,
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
    let is_active_delta_author = in_delta_rail
        && delta_view
            .selected_rev_id
            .and_then(|id| ledger.revision_by_id(id))
            .is_some_and(|rev| rev.persona_id == person.id);
    let selected =
        matches!(focus, Focus::Persona(id) if id == &person.id) || delta_filtered_self;
    let hovered = matches!(hovered_node, Some(Node::Persona(id)) if id == &person.id);
    let is_lit = active_lit.has_persona(&person.id);
    let alpha = if in_delta_rail {
        if delta_view.persona_filter.is_none()
            || delta_filtered_self
            || is_active_delta_author
            || hovered
        {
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
    let is_birth_sanctum = !in_delta_rail && is_birth_sanctum_persona(person, is_live_in_card);
    let is_weighing_invite = !in_delta_rail && is_weighing_invite_persona(person, display_state);
    let is_second_heartbeat =
        !in_delta_rail && (!in_social_room || person_primary_in_scope) && is_second_heartbeat_active(person);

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
            Some(wid) => persona_work_rev_summary(ledger, &person.id, wid),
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
    let live_cmd_active = cmd_summary.is_some_and(|c| c.is_live);
    let self_iter_streak = flow_p.map_or(0, |fp| fp.self_iteration_streak);
    let is_self_loop = flow_p
        .and_then(|fp| fp.last_passed_to.as_ref())
        .is_some_and(|t| matches!(t, RelayTarget::SelfLoop { .. }));

    // Suppress docked room handoff callout strips during Birth Sanctum (until E1 is adopted!)
    let docked_handoff = (!in_delta_rail && !is_birth_sanctum && person.epoch > 0)
        .then(|| view.flow.hottest_peer_handoff_for(effective_work))
        .flatten()
        .filter(|h| h.to == person.id)
        .filter(|h| effective_work.is_none_or(|wid| h.work_id == wid))
        .filter(|h| social_work.is_none_or(|sw| h.work_id == sw.id));

    let room_entry = social_work
        .and_then(|sw| latest_persona_room_entry(view.model, &sw.id, &person.id));
    let room_note = room_entry.and_then(|e| clean_room_entry_note(e, view.root));
    let room_target_label = room_entry
        .filter(|e| matches!(e.kind.as_str(), "message" | "reply"))
        .filter(|e| {
            !e.target.is_empty()
                && e.target != person.id
                && !e.target.eq_ignore_ascii_case("user")
                && e.target != "*"
        })
        .map(|e| view.model.label(&e.target));

    let live_utterance = is_live_in_card
        .then(|| {
            classify_live_utterance(
                view,
                person,
                in_social_room,
                room_target_label,
                is_birth_sanctum,
                is_weighing_invite,
            )
        })
        .flatten();
    let is_tool_acting = is_live_in_card
        && (display_state == NowState::Acting || live_cmd_active || person.tool.is_some())
        && !is_birth_sanctum
        && !is_weighing_invite;

    let (posture_kind, peer_target_hue): (LivePostureKind, Option<Color32>) = if is_birth_sanctum {
        (LivePostureKind::BirthSanctum, None)
    } else if is_tool_acting {
        (LivePostureKind::ToolActing, None)
    } else if let Some(ref u) = live_utterance {
        match u {
            LiveUtterance::BirthSanctum { .. } => (LivePostureKind::BirthSanctum, None),
            LiveUtterance::SteppingIn { .. } => (LivePostureKind::SteppingIn, None),
            LiveUtterance::ThinkingSelf { .. } => (LivePostureKind::ThinkingSelf, None),
            LiveUtterance::AddressingPeer { peer_hue, .. } => {
                (LivePostureKind::AddressingPeer, Some(*peer_hue))
            }
            LiveUtterance::Speaking { .. } => (LivePostureKind::Speaking, None),
        }
    } else if is_weighing_invite {
        (LivePostureKind::SteppingIn, None)
    } else {
        (LivePostureKind::ThinkingSelf, None)
    };

    // Reserve full coral alerts STRICTLY for Uncertain / rejection streak / deadlock —
    // NEVER flood calm Paused cards with coral borders/washes!
    let has_rejection_streak =
        person.consecutive_rejections >= 2 && (!in_social_room || person_primary_in_scope);
    let is_critical_alert = has_rejection_streak || display_state == NowState::Uncertain;
    let is_paused_calm = matches!(display_state, NowState::Paused | NowState::Canceled) && !is_critical_alert;

    let state_tone = if is_birth_sanctum {
        p.purple.lerp_to_gamma(p.amber, 0.35_f32)
    } else if is_weighing_invite {
        p.amber
    } else if is_paused_calm {
        // Calm warm amber ONLY on the compact `|| Paused` status badge
        p.amber
    } else if is_live_in_card {
        match posture_kind {
            LivePostureKind::ToolActing => p.teal,
            LivePostureKind::SteppingIn => p.amber,
            LivePostureKind::AddressingPeer => p.blue,
            LivePostureKind::ThinkingSelf => p.purple,
            LivePostureKind::BirthSanctum => p.purple.lerp_to_gamma(p.amber, 0.35_f32),
            LivePostureKind::Speaking => persona_col,
        }
    } else {
        state_color(display_state, p)
    };

    let live_breath = if animating && is_live_in_card {
        design::organic_breath(time, 3.8_f64, super::edges::phase_for(&person.id))
    } else {
        0.40_f32
    };
    let birth_hue = p.purple.lerp_to_gamma(p.amber, 0.36_f32);

    // Own Your Jewel Identity When Live (NO flat TEAL override; reserve TEAL strictly for tool execution!)
    let fill = if selected {
        p.panel.lerp_to_gamma(persona_col, if dark { 0.14_f32 } else { 0.08_f32 })
    } else if is_active_delta_author {
        p.panel.lerp_to_gamma(persona_col, if dark { 0.145_f32 } else { 0.085_f32 })
    } else if hovered {
        p.panel.lerp_to_gamma(p.hover, if dark { 0.60_f32 } else { 0.45_f32 })
    } else if is_critical_alert {
        p.panel
            .lerp_to_gamma(CORAL_ISSUE, if dark { 0.075_f32 } else { 0.048_f32 })
    } else if is_birth_sanctum {
        p.panel
            .lerp_to_gamma(birth_hue, if dark { 0.085_f32 } else { 0.050_f32 })
    } else if is_live_in_card {
        match posture_kind {
            LivePostureKind::ToolActing => {
                p.panel.lerp_to_gamma(TEAL, if dark { 0.065_f32 } else { 0.040_f32 })
            }
            LivePostureKind::Speaking => {
                // Bright elevated jewel surface
                let amt = if dark { 0.105_f32 + 0.025_f32 * live_breath } else { 0.060_f32 + 0.018_f32 * live_breath };
                p.panel.lerp_to_gamma(persona_col, amt)
            }
            LivePostureKind::AddressingPeer => {
                let peer_col = peer_target_hue.unwrap_or(p.blue);
                p.panel.lerp_to_gamma(
                    if dark { peer_col } else { p.ink(peer_col) },
                    if dark { 0.085_f32 } else { 0.042_f32 },
                )
            }
            LivePostureKind::SteppingIn => {
                // Pure warm amber/brass wash (never sRGB-averaged with cool persona hues!)
                p.panel
                    .lerp_to_gamma(p.amber, if dark { 0.095_f32 } else { 0.055_f32 })
            }
            LivePostureKind::ThinkingSelf | LivePostureKind::BirthSanctum => {
                let amt = if dark { 0.065_f32 + 0.020_f32 * live_breath } else { 0.038_f32 + 0.012_f32 * live_breath };
                p.panel.lerp_to_gamma(persona_col, amt)
            }
        }
    } else {
        // Calm lifted plate (including Paused — preserves jewel identity via left lamp-spine!)
        p.panel
    };

    let resting_border = p.hairline.lerp_to_gamma(p.border, 0.45_f32);
    let card_stroke = if selected {
        let col = p.ink_on(persona_col, fill);
        Stroke::new(if in_delta_rail { 1.35_f32 } else { 1.5_f32 }, col)
    } else if is_active_delta_author {
        Stroke::new(1.4_f32, p.ink_on(persona_col, fill))
    } else if hovered {
        let col = p.ink_on(persona_col, fill);
        Stroke::new(
            if in_delta_rail { 1.15_f32 } else { 1.35_f32 },
            col.gamma_multiply(0.82_f32),
        )
    } else if is_critical_alert {
        let col = p.border.lerp_to_gamma(
            p.ink(CORAL_ISSUE),
            if dark { 0.72_f32 } else { 0.62_f32 },
        );
        Stroke::new(1.25_f32, col)
    } else if is_birth_sanctum {
        // Dashed violet-brass perimeter painted cleanly after Frame below
        Stroke::new(0.6_f32, birth_hue.gamma_multiply(0.28_f32))
    } else if is_live_in_card {
        match posture_kind {
            LivePostureKind::ToolActing => {
                let col = p.border.lerp_to_gamma(p.ink(TEAL), if dark { 0.65_f32 } else { 0.55_f32 });
                Stroke::new(1.25_f32, col)
            }
            LivePostureKind::Speaking => {
                // Luminous solid persona-hue border
                Stroke::new(1.4_f32, p.ink_on(persona_col, fill).gamma_multiply(0.88_f32))
            }
            LivePostureKind::AddressingPeer => {
                let accent = peer_target_hue.unwrap_or(p.blue);
                Stroke::new(1.3_f32, p.ink_on(accent, fill).gamma_multiply(0.84_f32))
            }
            LivePostureKind::SteppingIn => {
                // Dashed golden doorway perimeter painted cleanly after Frame below
                Stroke::new(
                    0.6_f32,
                    p.amber.gamma_multiply(if dark { 0.28_f32 } else { 0.22_f32 }),
                )
            }
            LivePostureKind::ThinkingSelf | LivePostureKind::BirthSanctum => {
                let b = 0.48_f32 + 0.30_f32 * live_breath;
                Stroke::new(1.15_f32, p.border.lerp_to_gamma(p.ink(persona_col), b))
            }
        }
    } else if is_lit && !active_lit.is_empty() {
        Stroke::new(1.15_f32, widgets::dual_border(p, dark, persona_col))
    } else {
        Stroke::new(0.85_f32, resting_border)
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
        let medallion_pad = if in_delta_rail {
            0.0_f32
        } else if tight_vertical {
            2.0_f32
        } else {
            3.0_f32
        };
        let medallion_outer_sz = sigil_sz + medallion_pad * 2.0_f32;
        let col_gap_x = if compact_card || tight_vertical {
            8.0_f32
        } else {
            9.0_f32
        };
        let inner_margin = if in_delta_rail {
            Margin { left: 10, right: 8, top: 6, bottom: 6 }
        } else if tight_vertical {
            Margin { left: 10, right: 9, top: 6, bottom: 6 }
        } else if compact_card {
            Margin { left: 10, right: 9, top: 7, bottom: 7 }
        } else {
            Margin { left: 11, right: 10, top: 8, bottom: 8 }
        };
        let inner_w = (card_w - f32::from(inner_margin.left + inner_margin.right) - 2.0_f32).max(60.0_f32);
        let content_w = (inner_w - medallion_outer_sz - col_gap_x).max(48.0_f32);
        let corner = CornerRadius::same(10);

        let mut sigil_hit_rect: Option<Rect> = None;
        let mut vad_tip_hit: Option<(Rect, String)> = None;
        let mut change_strip_hit: Option<(Rect, &FileRevision, Option<Arc<DeltaResult>>)> = None;
        let mut tool_tip_hit: Option<(Rect, String)> = None;
        let mut workcell_badge_hit: Option<(Rect, String)> = None;
        let mut model_chip_hit: Option<(Rect, String)> = None;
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
                        .filter(|wid| view.model.work(wid).is_some_and(|w| w.is_open()))
                        .or_else(|| {
                            focus
                                .work(view.model)
                                .filter(|wid| view.model.work(wid).is_some_and(|w| w.is_open()))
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
                ui.spacing_mut().item_spacing.y = if tight_vertical { 2.5_f32 } else { 4.0_f32 };

                if in_delta_rail {
                    // Compact Delta Rail filter card: sigil + name + status + clean `N diffs` count + active author cue
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = col_gap_x;
                        let (sigil_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(sigil_sz), Sense::hover());
                        if ui.is_rect_visible(sigil_rect) {
                            let mut spec = person.sigil;
                            spec.housing = design::SigilHousing::Medallion;
                            spec.compass_ring = false;
                            design::persona_medallion(ui, sigil_rect, &person.label, persona_col, &spec);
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
                                    is_live_in_card.then_some(posture_kind),
                                    content_w,
                                    state_tone,
                                    p,
                                    dark,
                                );
                                let diff_noun = if rev_count == 1 { "diff" } else { "diffs" };
                                let count_txt = if delta_filtered_self {
                                    format!("{rev_count} {diff_noun} · filtering")
                                } else if is_active_delta_author {
                                    format!("{rev_count} {diff_noun} · viewing diff")
                                } else {
                                    format!("{rev_count} {diff_noun}")
                                };
                                let count_col = if delta_filtered_self || is_active_delta_author {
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
                                            .size(10.2_f32)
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

                let mut social_footer_override: Option<String> = None;
                let trace = stream.trace(&person.id);
                let live_bps = trace
                    .map(|t| t.bytes_per_sec)
                    .filter(|b| b.is_finite() && *b > 0.0_f32)
                    .unwrap_or(0.0_f32);
                let now_unix = stream::frame_unix_secs(ui.ctx());
                let elapsed_short = is_live_in_card
                    .then(|| format_concise_elapsed(person.call_started_at, now_unix))
                    .flatten();

                let sigil_focus = if !is_live_in_card {
                    design::SigilFocus::Calm
                } else {
                    match posture_kind {
                        LivePostureKind::AddressingPeer | LivePostureKind::Speaking => {
                            design::SigilFocus::AddressingPeer
                        }
                        LivePostureKind::ThinkingSelf
                        | LivePostureKind::BirthSanctum
                        | LivePostureKind::SteppingIn
                        | LivePostureKind::ToolActing => design::SigilFocus::ThinkingSelf,
                    }
                };

                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = col_gap_x;

                    // Floating Horological Medallion with unclipped soft radial aura & 12-axis live bezel ticks
                    ui.vertical(|ui| {
                        ui.set_width(medallion_outer_sz);
                        ui.add_space(1.0_f32);
                        let mrect = paint_horological_medallion(
                            ui,
                            person,
                            sigil_sz,
                            persona_col,
                            sigil_focus,
                            is_live_in_card,
                            live_bps,
                            selected,
                            hovered,
                            time,
                            animating,
                            p,
                            dark,
                        );
                        sigil_hit_rect = Some(mrect);
                    });

                    // Right content stack (desired height 0.0 so card grows naturally inside ScrollArea)
                    ui.allocate_ui_with_layout(
                        vec2(content_w, 0.0_f32),
                        egui::Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_width(content_w);
                            ui.spacing_mut().item_spacing.y =
                                if tight_vertical { 2.0_f32 } else { 3.5_f32 };

                            // Row 1: Editorial Instrument Serif Name · E{n} Epoch · optional `↻ N` · Status Pill · optional rejection pill · `8t · 7s`
                            let display_turn = if in_social_room && !person_primary_in_scope {
                                0
                            } else {
                                person.turn
                            };
                            let (iter_hit, rej_hit, epoch_folded, dot_hit) = paint_persona_header(
                                ui,
                                person,
                                display_state,
                                is_live_in_card.then_some(posture_kind),
                                display_turn,
                                elapsed_short.as_deref(),
                                has_rejection_streak,
                                in_social_room,
                                is_birth_sanctum,
                                is_weighing_invite,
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

                            let active_tool_label = (!live_cmd_active && !in_social_room)
                                .then(|| format_persona_tool_label(person, 22))
                                .flatten();

                            // Row 2: 2-line word-wrapped Live Utterance Well (4 cognitive postures) OR rejection reason OR humanized "Doing Now"
                            if let Some(ref utterance) = live_utterance {
                                if in_social_room {
                                    if let Some(ref note) = room_note {
                                        social_footer_override =
                                            Some(format!("Prior · {}", clip_words(note, 96)));
                                    }
                                }
                                paint_live_utterance_well(
                                    ui,
                                    utterance,
                                    view.root,
                                    persona_col,
                                    &person.id,
                                    time,
                                    animating,
                                    tight_vertical,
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
                                    ((content_w / 6.8_f32).floor() as usize).clamp(24, 96);
                                let cleaned = humanize_studio_prose(reason, view.root);
                                let line = format!("Rejected: {}", clip_words(&cleaned, char_budget));
                                let rej_col = p.ink_on(CORAL_ISSUE, fill);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(line).size(12.0_f32).color(rej_col),
                                    )
                                    .truncate()
                                    .selectable(false),
                                );
                            } else {
                                let doing_clean = if is_birth_sanctum {
                                    let raw = humanize_studio_prose(&person.doing, view.root);
                                    if raw.is_empty() || raw.eq_ignore_ascii_case("Initializing character") {
                                        "Forging 18→12 compass E1…".to_owned()
                                    } else {
                                        raw
                                    }
                                } else if is_weighing_invite {
                                    let raw = humanize_studio_prose(&person.doing, view.root);
                                    if raw.is_empty() || is_generic_room_doing(&raw) {
                                        "Weighing invitation…".to_owned()
                                    } else {
                                        raw
                                    }
                                } else if let Some(sw) = social_work {
                                    let raw_doing = if person_primary_in_scope {
                                        person.doing.trim()
                                    } else {
                                        ""
                                    };
                                    let clean_doing = (!raw_doing.is_empty()
                                        && !is_task_jargon_in_social(raw_doing)
                                        && !is_generic_room_doing(raw_doing))
                                    .then(|| humanize_studio_prose(raw_doing, view.root))
                                    .filter(|s| !s.trim().is_empty());

                                    if let Some(doing_line) = clean_doing {
                                        if let Some(ref note) = room_note {
                                            if note != &doing_line {
                                                social_footer_override =
                                                    Some(match room_target_label {
                                                        Some(to_lbl) => format!(
                                                            "To {to_lbl} · {}",
                                                            clip_words(note, 88)
                                                        ),
                                                        None => {
                                                            format!("Latest · {}", clip_words(note, 96))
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
                                } else if display_state == NowState::Stopped {
                                    let raw = humanize_studio_prose(&person.doing, view.root);
                                    if raw.is_empty() || is_generic_room_doing(&raw) {
                                        "Asleep · stopped cleanly".to_owned()
                                    } else {
                                        raw
                                    }
                                } else {
                                    let doing_src = if !person.doing.trim().is_empty() {
                                        person.doing.as_str()
                                    } else {
                                        person.last_line.as_deref().unwrap_or("Quiet in the studio")
                                    };
                                    humanize_studio_prose(doing_src, view.root)
                                };
                                let char_budget =
                                    (((content_w / 7.2_f32).floor() as usize).clamp(28, 72)) * 2;
                                let doing_text = clip_words(&doing_clean, char_budget);
                                let doing_col = match display_state {
                                    NowState::Thinking | NowState::Acting | NowState::Ready => p.text,
                                    NowState::Waiting
                                    | NowState::Invited
                                    | NowState::Paused
                                    | NowState::Canceled
                                    | NowState::Uncertain => {
                                        p.text.lerp_to_gamma(p.muted, 0.22_f32)
                                    }
                                    NowState::Stopped
                                    | NowState::Idle
                                    | NowState::Declined
                                    | NowState::Departed
                                    | NowState::Retired => p.muted,
                                };
                                let doing_size = if tight_vertical { 11.5_f32 } else { 12.0_f32 };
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

                            // Row 3: Zero-Clipping Measure-Then-Drop Telemetry + Character Micro-Row
                            // (No cramped B/s spark; crisp posture/2nd-Heartbeat/tool chip + 16×16 VAD dot + inline compass pull pill!)
                            if is_live_in_card {
                                let (t_tip, v_hit) = paint_live_telemetry_bar(
                                    ui,
                                    person,
                                    posture_kind,
                                    live_utterance.as_ref(),
                                    active_tool_label,
                                    live_cmd_active,
                                    is_birth_sanctum,
                                    is_second_heartbeat,
                                    persona_col,
                                    content_w,
                                    p,
                                    dark,
                                );
                                if t_tip.is_some() {
                                    tool_tip_hit = t_tip;
                                }
                                if v_hit.is_some() {
                                    vad_tip_hit = v_hit;
                                }
                            } else {
                                if let Some((pill_txt, tip)) = active_tool_label {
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
                                } else if is_second_heartbeat {
                                    paint_amethyst_heartbeat_pill(ui, p, dark);
                                }
                                if !hide_idle_telemetry {
                                    let v_hit = paint_character_telemetry_row(
                                        ui,
                                        person,
                                        persona_col,
                                        content_w,
                                        p,
                                        dark,
                                    );
                                    if v_hit.is_some() {
                                        vad_tip_hit = v_hit;
                                    }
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

                // Prominent teal ACP badge for live workcells, or subtle muted chip for recent completed ACP workcells
                if let Some(wc) = person.active_workcell.as_ref() {
                    workcell_badge_hit = Some(paint_workcell_badge(
                        ui,
                        wc,
                        true,
                        inner_w,
                        time,
                        animating,
                        p,
                        dark,
                    ));
                } else if let Some(wc) = person.recent_workcell.as_ref() {
                    workcell_badge_hit = Some(paint_workcell_badge(
                        ui,
                        wc,
                        false,
                        inner_w,
                        time,
                        false,
                        p,
                        dark,
                    ));
                }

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

                // Quiet neutral inset Docked Handoff Callout Strip on Recipient Card (suppressed during Birth Sanctum)
                if let Some(h) = docked_handoff {
                    let h_rect = paint_docked_handoff_callout(ui, view, h, inner_w, p, dark);
                    handoff_callout_hit = Some((h_rect, h.relay_id));
                }

                // Fixed-height flush-left directional footer (`← Veritas` / `To Solis` / `Next · Peer review` / `Asleep · stopped cleanly`)
                let directional_hint: Option<String> = if docked_handoff.is_none()
                    && !is_birth_sanctum
                    && person.epoch > 0
                {
                    match &live_utterance {
                        Some(LiveUtterance::AddressingPeer { peer_label, .. }) => {
                            if is_live_in_card && posture_kind == LivePostureKind::AddressingPeer {
                                None
                            } else {
                                Some(format!("↗ To {}", clip_words(peer_label, 18)))
                            }
                        }
                        Some(_) => None,
                        None => flow_p.and_then(|fp| match fp.last_passed_to.as_ref()? {
                            RelayTarget::Peer(peer_id) => {
                                Some(format!("→ {}", clip_words(view.model.label(peer_id), 18)))
                            }
                            _ => None,
                        }),
                    }
                } else {
                    None
                };
                model_chip_hit = paint_persona_footer(
                    ui,
                    person,
                    display_state,
                    view.root,
                    in_social_room,
                    is_birth_sanctum,
                    tight_vertical,
                    social_footer_override.as_deref(),
                    directional_hint.as_deref(),
                    footer_epoch,
                    inner_w,
                    p,
                );
            });

        card_rect = frame_resp.response.rect;

        // Birth Sanctum dashed violet-brass posture border
        if is_birth_sanctum && !selected {
            paint_dashed_rect_border(
                ui.painter(),
                card_rect,
                Stroke::new(1.15_f32, p.ink_on(birth_hue, fill).gamma_multiply(0.85_f32)),
                6.0_f32,
                4.0_f32,
            );
        } else if is_live_in_card
            && posture_kind == LivePostureKind::SteppingIn
            && !selected
            && !hovered
            && !is_critical_alert
        {
            // Stepping-in doorway posture: crisp dashed golden border matching the Octagonal Table doorway
            paint_dashed_rect_border(
                ui.painter(),
                card_rect,
                Stroke::new(
                    1.3_f32,
                    p.ink_on(p.amber, fill)
                        .gamma_multiply(if dark { 0.88_f32 } else { 0.86_f32 }),
                ),
                6.0_f32,
                4.0_f32,
            );
        }

        // Left jewel lamp-spine: preserves EACH persona's own jewel identity when live, paused,
        // or active delta author (with dual-hue split when addressing a peer!).
        let spine_top = card_rect.top() + 8.0_f32;
        let spine_bot = card_rect.bottom() - 8.0_f32;
        if spine_bot > spine_top + 4.0_f32 {
            let spine_w = if is_active_delta_author {
                3.0_f32
            } else if is_live_in_card || is_paused_calm || selected || is_birth_sanctum {
                2.5_f32
            } else if persona_wing_tier(person) <= 3 {
                2.0_f32
            } else {
                0.0_f32
            };
            if spine_w > 0.0_f32 {
                let x0 = card_rect.left() + 1.5_f32;
                let x1 = x0 + spine_w;
                if is_live_in_card && posture_kind == LivePostureKind::AddressingPeer {
                    let mid = (spine_top + spine_bot) * 0.5_f32;
                    let top_col = p.ink_on(persona_col, fill);
                    let bot_col = p.ink_on(peer_target_hue.unwrap_or(persona_col), fill);
                    ui.painter().rect_filled(
                        Rect::from_min_max(pos2(x0, spine_top), pos2(x1, mid)),
                        CornerRadius::same(1),
                        top_col,
                    );
                    ui.painter().rect_filled(
                        Rect::from_min_max(pos2(x0, mid), pos2(x1, spine_bot)),
                        CornerRadius::same(1),
                        bot_col,
                    );
                } else {
                    let spine_col = if is_critical_alert {
                        p.ink_on(CORAL_ISSUE, fill)
                    } else if is_birth_sanctum {
                        p.ink_on(birth_hue, fill)
                    } else if is_active_delta_author || selected {
                        p.ink_on(persona_col, fill)
                    } else if is_live_in_card {
                        match posture_kind {
                            LivePostureKind::ToolActing => p.ink_on(TEAL, fill),
                            LivePostureKind::SteppingIn => p.ink_on(p.amber, fill),
                            LivePostureKind::Speaking => p.ink_on(persona_col, fill),
                            _ => p.ink_on(persona_col, fill).gamma_multiply(0.68_f32 + 0.30_f32 * live_breath),
                        }
                    } else if is_paused_calm {
                        // Living identity preserved while paused: persona's OWN jewel hue!
                        p.ink_on(persona_col, fill).gamma_multiply(0.86_f32)
                    } else {
                        p.ink_on(persona_col, fill).gamma_multiply(0.46_f32)
                    };
                    ui.painter().rect_filled(
                        Rect::from_min_max(pos2(x0, spine_top), pos2(x1, spine_bot)),
                        CornerRadius::same(1),
                        spine_col,
                    );
                }
            }
        }

        // Subtle top border catchlight accent matching jewel posture (never generic coral for calm Paused!)
        let top_accent = if selected || is_active_delta_author {
            Some(persona_col)
        } else if is_critical_alert {
            Some(CORAL_ISSUE)
        } else if is_birth_sanctum {
            Some(birth_hue)
        } else if is_live_in_card {
            match posture_kind {
                LivePostureKind::ToolActing => Some(TEAL),
                LivePostureKind::SteppingIn => Some(p.amber),
                LivePostureKind::AddressingPeer => Some(peer_target_hue.unwrap_or(p.blue)),
                _ => Some(persona_col),
            }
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
        let mut show_loupe = false;

        if let Some(mrect) = sigil_hit_rect {
            let sigil_resp = ui
                .interact(
                    mrect,
                    ui.id().with(("persona-medallion-loupe", &person.id, in_delta_rail)),
                    Sense::click(),
                )
                .on_hover_cursor(CursorIcon::PointingHand);
            if sigil_resp.hovered() {
                child_hovered = true;
                if allow_tooltips && !in_delta_rail {
                    show_loupe = true;
                }
            }
            if sigil_resp.clicked() {
                if selected {
                    *focus = Focus::None;
                } else {
                    *focus = Focus::Persona(person.id.clone());
                }
                child_acted = true;
            }
        }

        if let Some((vrect, vtip)) = vad_tip_hit {
            let vresp = ui.interact(
                vrect,
                ui.id().with(("persona-vad-dot", &person.id, in_delta_rail)),
                Sense::hover(),
            );
            if vresp.hovered() {
                child_hovered = true;
                if allow_tooltips && !in_delta_rail {
                    show_loupe = true;
                } else if allow_tooltips {
                    vresp.on_hover_text(vtip);
                }
            }
        }

        if show_loupe {
            paint_optical_loupe_popover(ui.ctx(), person, card_rect, persona_col, p, dark);
        }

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

        if let Some((wc_rect, wc_tip)) = workcell_badge_hit {
            let resp = stage_hover_text(
                ui.interact(
                    wc_rect,
                    ui.id().with(("persona-workcell-tip", &person.id)),
                    Sense::hover(),
                ),
                allow_tooltips,
                wc_tip,
            );
            if resp.hovered() {
                child_hovered = true;
            }
        }

        if let Some((m_rect, m_tip)) = model_chip_hit {
            let resp = stage_hover_text(
                ui.interact(
                    m_rect,
                    ui.id().with(("persona-model-tip", &person.id)),
                    Sense::hover(),
                ),
                allow_tooltips,
                m_tip,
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
                        format!(" · {rev_count} total revisions")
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

// ---------------------------------------------------------------------------
// Living Horological Medallion, 4-Posture Live Utterance Well, Telemetry & Loupe
// ---------------------------------------------------------------------------

fn vad_aura_hue(vad: Option<[f32; 3]>, fallback: Color32, p: theme::Palette, dark: bool) -> Color32 {
    let Some([v, a, _]) = vad.filter(|[v, a, d]| v.is_finite() && a.is_finite() && d.is_finite()) else {
        return fallback;
    };
    let warm = if dark { Color32::from_rgb(242, 188, 98) } else { p.amber };
    let cool = if dark { Color32::from_rgb(108, 166, 236) } else { p.blue };
    let charge = if dark { Color32::from_rgb(238, 128, 120) } else { p.coral };
    let base = if v >= 0.0_f32 {
        fallback.lerp_to_gamma(warm, (v * 0.72_f32).clamp(0.0_f32, 0.72_f32))
    } else {
        fallback.lerp_to_gamma(cool, (-v * 0.72_f32).clamp(0.0_f32, 0.72_f32))
    };
    if a > 0.25_f32 {
        base.lerp_to_gamma(charge, ((a - 0.25_f32) * 0.40_f32).clamp(0.0_f32, 0.30_f32))
    } else {
        base
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_horological_medallion(
    ui: &mut Ui,
    person: &PersonaNow,
    sigil_sz: f32,
    persona_col: Color32,
    sigil_focus: design::SigilFocus,
    is_live: bool,
    live_bps: f32,
    selected: bool,
    hovered: bool,
    time: f64,
    animating: bool,
    p: theme::Palette,
    dark: bool,
) -> Rect {
    let bezel_pad = 4.0_f32;
    let total_sz = sigil_sz + bezel_pad * 2.0_f32;
    let (outer_rect, _) = ui.allocate_exact_size(Vec2::splat(total_sz), Sense::hover());
    if !ui.is_rect_visible(outer_rect) {
        return outer_rect;
    }

    let center = outer_rect.center();
    let aura_hue = vad_aura_hue(person.vad, persona_col, p, dark);
    let arousal = person
        .vad
        .map_or(0.0_f32, |[_, a, _]| if a.is_finite() { a.clamp(-1.0_f32, 1.0_f32) } else { 0.0_f32 });
    let vel_boost = (live_bps / 240.0_f32).clamp(0.0_f32, 1.0_f32);
    let period = (3.8_f64 - f64::from(arousal) * 1.0_f64 - f64::from(vel_boost) * 0.5_f64)
        .clamp(2.2_f64, 5.0_f64);
    let breath = if animating && is_live {
        design::organic_breath(time, period, super::edges::phase_for(&person.id))
    } else {
        0.35_f32
    };

    let painter = ui.painter();
    let soft_gl = design::is_software_gl();

    // 1. Unclipped Soft Radial Aura directly on card background (`radius = sigil_sz * 0.85`, 0.18 → 0.0 alpha)
    if !soft_gl && (is_live || selected || hovered || person.vad.is_some()) {
        let base_alpha = if is_live {
            (if dark { 0.18_f32 } else { 0.12_f32 }) + 0.09_f32 * breath + 0.04_f32 * vel_boost
        } else if selected || hovered {
            if dark { 0.15_f32 } else { 0.095_f32 }
        } else if dark {
            0.095_f32
        } else {
            0.060_f32
        };
        let aura_r = sigil_sz * 0.85_f32 + if is_live { 3.5_f32 * breath } else { 0.0_f32 };
        design::paint_pooled_mesh(painter, 18, 16, |mesh| {
            super::append_radial_pool(
                mesh,
                center,
                aura_r,
                aura_r,
                aura_hue.gamma_multiply(base_alpha),
                16,
            );
        });
    } else if soft_gl && (is_live || selected) {
        painter.circle_stroke(
            center,
            sigil_sz * 0.5_f32 + 2.8_f32,
            Stroke::new(1.2_f32, p.ink(aura_hue).gamma_multiply(0.58_f32)),
        );
    }

    // 2. Miniature 12-axis live compass bezel ticks around the circular medallion
    // (skip solid outer ring when unborn `epoch == 0` so `design::persona_medallion`'s
    // dashed birth curtain bezel remains crisp and unobstructed!)
    let bezel_r = sigil_sz * 0.5_f32 + 1.8_f32;
    if person.epoch > 0 {
        let bezel_col = if is_live || selected {
            p.ink(aura_hue).gamma_multiply(if dark { 0.48_f32 } else { 0.42_f32 })
        } else {
            p.hairline.lerp_to_gamma(p.ink(persona_col), 0.28_f32)
        };
        painter.circle_stroke(center, bezel_r, Stroke::new(0.75_f32, bezel_col));
    }

    let dirs = radar::radar_dirs_12();
    let live_vals = &person.radar_live;
    let base_vals = &person.radar_base;
    if live_vals.len() >= 12 {
        let ink = p.ink(persona_col);
        let shift_ink = p.ink(p.amber);
        for (i, &dir) in dirs.iter().enumerate() {
            let lv_raw = live_vals[i].1;
            let lv = if lv_raw.is_finite() {
                lv_raw.clamp(-1.0_f32, 1.0_f32)
            } else {
                0.0_f32
            };
            let bv = base_vals.get(i).map_or(lv, |&(_, v)| {
                if v.is_finite() {
                    v.clamp(-1.0_f32, 1.0_f32)
                } else {
                    0.0_f32
                }
            });
            let shifted = (lv - bv).abs() >= 0.12_f32;
            let norm = (lv + 1.0_f32) * 0.5_f32;
            let len = 1.2_f32 + norm * 2.2_f32;
            let col = if shifted {
                shift_ink.gamma_multiply(0.88_f32)
            } else if lv >= 0.35_f32 {
                ink.gamma_multiply(0.72_f32)
            } else {
                p.muted.gamma_multiply(0.42_f32)
            };
            painter.line_segment(
                [center + dir * bezel_r, center + dir * (bezel_r + len)],
                Stroke::new(if shifted { 1.2_f32 } else { 0.8_f32 }, col),
            );
        }
    }

    // 3. Un-caged Circular Horological Medallion via Track A2 `design::persona_medallion`
    let mut spec = person.sigil;
    spec.housing = design::SigilHousing::Medallion;
    spec.compass_ring = true;
    spec.focus = sigil_focus;
    spec.peer_angle = (sigil_focus == design::SigilFocus::AddressingPeer).then_some(0.0_f32);
    spec.active = is_live;
    let inner_rect = Rect::from_center_size(center, Vec2::splat(sigil_sz));
    design::persona_medallion(ui, inner_rect, &person.label, persona_col, &spec);
    outer_rect
}

const LIVE_UTTERANCE_MAX_ROWS: usize = 7;
const MAX_LIVE_UTTERANCE_GALLEY_CACHE: usize = 16;
const MAX_LIVE_UTTERANCE_GALLEY_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct LiveUtteranceGalleyKey {
    text_hash: u64,
    width_px_bucket: u32,
    font_size_tenths: u16,
    italic: bool,
    dark: bool,
    galley_epoch: u64,
}

fn estimate_live_utterance_galley_bytes(galley: &egui::Galley) -> usize {
    galley
        .num_vertices
        .saturating_mul(20)
        .saturating_add(galley.num_indices.saturating_mul(4))
        .saturating_add(galley.job.text.len().saturating_mul(80))
}

#[derive(Default)]
struct LiveUtteranceGalleyCache {
    last_env: Option<(u64, [usize; 2])>,
    total_bytes: usize,
    clock: u64,
    entries: HashMap<LiveUtteranceGalleyKey, (Arc<egui::Galley>, usize, u64)>,
}

impl LiveUtteranceGalleyCache {
    fn sync_env(&mut self, epoch: u64, atlas_size: [usize; 2]) {
        let env = Some((epoch, atlas_size));
        if self.last_env != env {
            self.last_env = env;
            self.entries.clear();
            self.total_bytes = 0;
        }
    }

    fn get(&mut self, key: &LiveUtteranceGalleyKey) -> Option<Arc<egui::Galley>> {
        let (galley, _, stamp) = self.entries.get_mut(key)?;
        self.clock = self.clock.wrapping_add(1);
        *stamp = self.clock;
        Some(Arc::clone(galley))
    }

    fn insert(&mut self, key: LiveUtteranceGalleyKey, galley: Arc<egui::Galley>) {
        let bytes = estimate_live_utterance_galley_bytes(&galley);
        if let Some((_, old_bytes, _)) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
        }
        if bytes > MAX_LIVE_UTTERANCE_GALLEY_BYTES {
            return;
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= MAX_LIVE_UTTERANCE_GALLEY_CACHE
                || self.total_bytes.saturating_add(bytes) > MAX_LIVE_UTTERANCE_GALLEY_BYTES)
        {
            let Some(evicted) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, _, stamp))| *stamp)
                .map(|(&k, _)| k)
            else {
                break;
            };
            if let Some((_, old_bytes, _)) = self.entries.remove(&evicted) {
                self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
            }
        }
        self.clock = self.clock.wrapping_add(1);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(key, (galley, bytes, self.clock));
    }
}

thread_local! {
    static LIVE_UTTERANCE_GALLEY_CACHE: RefCell<LiveUtteranceGalleyCache> =
        RefCell::new(LiveUtteranceGalleyCache::default());
}

#[allow(clippy::too_many_arguments)]
fn layout_cached_live_utterance_galley(
    ui: &Ui,
    prefix: Option<(&str, Color32)>,
    body: &str,
    font_size: f32,
    italic: bool,
    text_col: Color32,
    wrap_w: f32,
    dark: bool,
) -> Arc<egui::Galley> {
    let width_px_bucket = wrap_w.max(1.0_f32).floor() as u32;
    let bucketed_w = width_px_bucket as f32;
    let font_size_tenths =
        (font_size * 10.0_f32).round().clamp(1.0_f32, f32::from(u16::MAX)) as u16;
    let galley_epoch = theme::galley_epoch(ui.ctx());
    let atlas_size = ui.ctx().fonts_mut(|f| f.font_image_size());
    let text_hash = {
        let mut h = DefaultHasher::new();
        if let Some((pfx, pfx_col)) = prefix {
            1u8.hash(&mut h);
            pfx.hash(&mut h);
            pfx_col.to_array().hash(&mut h);
        } else {
            0u8.hash(&mut h);
        }
        body.hash(&mut h);
        text_col.to_array().hash(&mut h);
        atlas_size.hash(&mut h);
        h.finish()
    };
    let key = LiveUtteranceGalleyKey {
        text_hash,
        width_px_bucket,
        font_size_tenths,
        italic,
        dark,
        galley_epoch,
    };
    if let Some(hit) = LIVE_UTTERANCE_GALLEY_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        cache.sync_env(galley_epoch, atlas_size);
        cache.get(&key)
    }) {
        return hit;
    }

    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = bucketed_w;
    job.wrap.max_rows = LIVE_UTTERANCE_MAX_ROWS;
    job.wrap.overflow_character = Some('…');
    if let Some((pfx, pfx_col)) = prefix {
        job.append(
            pfx,
            0.0_f32,
            egui::TextFormat {
                font_id: FontId::new(11.6_f32, theme::font_semibold()),
                color: pfx_col,
                ..Default::default()
            },
        );
    }
    let body_font = if italic {
        design::display_italic_font_for(body, font_size)
    } else {
        FontId::proportional(font_size)
    };
    job.append(
        body,
        0.0_f32,
        egui::TextFormat {
            font_id: body_font,
            color: text_col,
            ..Default::default()
        },
    );
    let galley = ui.ctx().fonts_mut(|f| f.layout_job(job));
    LIVE_UTTERANCE_GALLEY_CACHE.with(|c| c.borrow_mut().insert(key, Arc::clone(&galley)));
    galley
}

#[allow(clippy::too_many_arguments)]
fn paint_live_utterance_caret(
    painter: &egui::Painter,
    galley: &egui::Galley,
    galley_pos: Pos2,
    text_max_w: f32,
    font_size: f32,
    caret_w: f32,
    caret_gap: f32,
    caret_col: Color32,
) {
    let caret_rect = if let Some(last_row) = galley.rows.last() {
        let row_r = last_row.rect().translate(galley_pos.to_vec2());
        let caret_h = (row_r.height() * 0.78_f32).clamp(9.0_f32, font_size.max(10.0_f32));
        let cx = (row_r.right() + caret_gap).min(galley_pos.x + text_max_w - caret_w);
        let cy = row_r.center().y - caret_h * 0.5_f32;
        Rect::from_min_size(pos2(cx, cy), vec2(caret_w, caret_h))
    } else {
        let caret_h = (font_size * 0.9_f32).clamp(9.0_f32, 14.0_f32);
        Rect::from_min_size(galley_pos, vec2(caret_w, caret_h))
    };
    painter.rect_filled(caret_rect, CornerRadius::same(1), caret_col);
}

fn live_utterance_well_height(utterance: &LiveUtterance<'_>, tight_vertical: bool) -> f32 {
    let is_italic_well = matches!(
        utterance,
        LiveUtterance::ThinkingSelf { .. } | LiveUtterance::BirthSanctum { .. }
    );
    if tight_vertical {
        if is_italic_well {
            112.0_f32
        } else {
            104.0_f32
        }
    } else if is_italic_well {
        148.0_f32
    } else {
        138.0_f32
    }
}

/// Multi-line word-wrapped live well (`104–148px`, up to 7 wrapped lines) with zero mid-word
/// slicing (`...dail ▍`) and 4 unmistakable live cognitive postures
/// (ThinkingSelf, AddressingPeer, Speaking, SteppingIn / BirthSanctum).
#[allow(clippy::too_many_arguments)]
fn paint_live_utterance_well(
    ui: &mut Ui,
    utterance: &LiveUtterance<'_>,
    root: &std::path::Path,
    persona_col: Color32,
    persona_id: &str,
    time: f64,
    animating: bool,
    tight_vertical: bool,
    max_w: f32,
    p: theme::Palette,
    dark: bool,
) {
    let w = max_w.max(60.0_f32);
    let h = live_utterance_well_height(utterance, tight_vertical);
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }

    let breath = if animating {
        design::organic_breath(time, 3.0_f64, super::edges::phase_for(persona_id))
    } else {
        0.55_f32
    };
    let clip = ui.clip_rect().intersect(rect);
    let painter = ui.painter().with_clip_rect(clip);
    let italic_sz = if tight_vertical { 12.5_f32 } else { 14.0_f32 };
    let well_y_for = |galley_h: f32, pad_y: f32| -> f32 {
        if galley_h + pad_y * 2.0_f32 >= rect.height() {
            rect.top() + pad_y
        } else {
            (rect.center().y - galley_h * 0.5_f32).max(rect.top() + pad_y)
        }
    };

    match utterance {
        LiveUtterance::ThinkingSelf { text } => {
            // Recessed jewel/amethyst alcove + breathing vertical pulse spine + 7-pt neural sine wave + Instrument Serif Italic
            let amethyst = p.purple.lerp_to_gamma(persona_col, 0.25_f32);
            let well_fill = p
                .plinth
                .lerp_to_gamma(amethyst, if dark { 0.10_f32 } else { 0.055_f32 });
            let inner_border = p.ink_on(amethyst, well_fill).gamma_multiply(if dark {
                0.18_f32 + 0.16_f32 * breath
            } else {
                0.65_f32 + 0.16_f32 * breath
            });
            painter.rect(
                rect,
                CornerRadius::same(6),
                well_fill,
                Stroke::new(if dark { 0.75_f32 } else { 0.85_f32 }, inner_border),
                StrokeKind::Inside,
            );

            let spine_col = p.ink_on(p.purple, well_fill);
            let spine_rect = Rect::from_min_max(
                pos2(rect.left() + 2.5_f32, rect.top() + 4.0_f32),
                pos2(rect.left() + 4.8_f32, rect.bottom() - 4.0_f32),
            );
            painter.rect_filled(
                spine_rect,
                CornerRadius::same(1),
                spine_col.gamma_multiply(0.45_f32 + 0.50_f32 * breath),
            );

            // Subtle 7-point procedural neural sine wave (top-right corner)
            let wave_w = 22.0_f32;
            let show_wave = w >= 120.0_f32;
            let right_reserve = if show_wave { wave_w + 10.0_f32 } else { 6.0_f32 };
            if show_wave {
                let wx0 = rect.right() - wave_w - 6.0_f32;
                let cy = rect.top() + 11.0_f32;
                let phase = if animating { (time * 3.2_f64) as f32 } else { 0.0_f32 };
                let mut pts = [Pos2::ZERO; 7];
                for (i, slot) in pts.iter_mut().enumerate() {
                    let frac = i as f32 / 6.0_f32;
                    let win = (frac * std::f32::consts::PI).sin();
                    let y = cy + (phase + i as f32 * 0.95_f32).sin() * (3.2_f32 * win);
                    *slot = pos2(wx0 + frac * wave_w, y);
                }
                let wave_stroke = Stroke::new(
                    1.15_f32,
                    spine_col.gamma_multiply(0.50_f32 + 0.35_f32 * breath),
                );
                for seg in pts.windows(2) {
                    painter.line_segment([seg[0], seg[1]], wave_stroke);
                }
            }

            let text_x = rect.left() + 9.5_f32;
            let text_max_w = (rect.right() - right_reserve - text_x).max(24.0_f32);
            let char_budget = (((text_max_w / 6.2_f32).floor() as usize).clamp(20, 74)) * 7;
            let snippet = tail_clean_words(text, root, char_budget);
            let text_col = p
                .text
                .lerp_to_gamma(p.purple, if dark { 0.22_f32 } else { 0.16_f32 })
                .gamma_multiply(if dark { 0.88_f32 } else { 0.90_f32 });
            let galley = layout_cached_live_utterance_galley(
                ui,
                None,
                &snippet,
                italic_sz,
                true,
                text_col,
                text_max_w,
                dark,
            );
            let gy = well_y_for(galley.size().y, 5.0_f32);
            painter.galley(pos2(text_x, gy), galley, text_col);
        }
        LiveUtterance::BirthSanctum { text } => {
            let birth_hue = p.purple.lerp_to_gamma(p.amber, 0.38_f32);
            let well_fill = p
                .plinth
                .lerp_to_gamma(birth_hue, if dark { 0.12_f32 } else { 0.065_f32 });
            painter.rect_filled(rect, CornerRadius::same(6), well_fill);
            let spine_col = p.ink_on(birth_hue, well_fill);
            painter.rect_filled(
                Rect::from_min_max(
                    pos2(rect.left() + 2.5_f32, rect.top() + 4.0_f32),
                    pos2(rect.left() + 4.8_f32, rect.bottom() - 4.0_f32),
                ),
                CornerRadius::same(1),
                spine_col.gamma_multiply(0.55_f32 + 0.40_f32 * breath),
            );
            let text_x = rect.left() + 9.5_f32;
            let text_max_w = (rect.right() - 7.0_f32 - text_x).max(24.0_f32);
            let char_budget = (((text_max_w / 6.3_f32).floor() as usize).clamp(20, 72)) * 7;
            let body = text
                .map(|t| tail_clean_words(t, root, char_budget))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Forging 18→12 character compass E1…".to_owned());
            let text_col = p.text.lerp_to_gamma(birth_hue, 0.18_f32);
            let galley = layout_cached_live_utterance_galley(
                ui,
                None,
                &body,
                italic_sz,
                true,
                text_col,
                text_max_w,
                dark,
            );
            let gy = well_y_for(galley.size().y, 5.0_f32);
            painter.galley(pos2(text_x, gy), galley, text_col);
        }
        LiveUtterance::SteppingIn { text } => {
            // Crisp warm amber/brass doorway well (never muddy sRGB-average with cool persona hues!)
            let well_fill = if dark {
                p.panel.lerp_to_gamma(p.amber, 0.14_f32)
            } else {
                p.field.lerp_to_gamma(p.amber, 0.11_f32)
            };
            let amber_ink = p.ink_on(p.amber, well_fill);
            painter.rect_filled(rect, CornerRadius::same(6), well_fill);
            paint_dashed_rect_border(
                &painter,
                rect,
                Stroke::new(
                    1.05_f32,
                    amber_ink.gamma_multiply(if dark { 0.80_f32 } else { 0.86_f32 }),
                ),
                5.0_f32,
                3.5_f32,
            );
            painter.rect_filled(
                Rect::from_min_max(
                    pos2(rect.left() + 2.5_f32, rect.top() + 4.0_f32),
                    pos2(rect.left() + 4.6_f32, rect.bottom() - 4.0_f32),
                ),
                CornerRadius::same(1),
                amber_ink,
            );
            let text_x = rect.left() + 9.5_f32;
            let text_max_w = (rect.right() - 7.0_f32 - text_x).max(24.0_f32);
            let char_budget = (((text_max_w / 6.4_f32).floor() as usize).clamp(20, 72)) * 5;
            let body = text
                .map(|t| tail_clean_words(t, root, char_budget))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Weighing invitation and stepping into the room…".to_owned());
            let caret_col = stream::phosphor_caret_color(p.amber, time, p);
            let caret_w = 4.5_f32;
            let caret_gap = 2.5_f32;
            let wrap_w = (text_max_w - caret_w - caret_gap - 1.0_f32).max(24.0_f32);
            let galley = layout_cached_live_utterance_galley(
                ui,
                None,
                body.trim_end(),
                11.8_f32,
                false,
                p.text,
                wrap_w,
                dark,
            );
            let galley_pos = pos2(text_x, well_y_for(galley.size().y, 5.0_f32));
            painter.galley(galley_pos, Arc::clone(&galley), p.text);
            paint_live_utterance_caret(
                &painter,
                &galley,
                galley_pos,
                text_max_w,
                11.8_f32,
                caret_w,
                caret_gap,
                caret_col,
            );
        }
        LiveUtterance::AddressingPeer {
            text,
            peer_label,
            peer_hue,
        } => {
            let well_fill = if dark {
                p.panel.lerp_to_gamma(*peer_hue, 0.14_f32)
            } else {
                p.field.lerp_to_gamma(p.ink(*peer_hue), 0.10_f32)
            };
            let peer_ink = p.ink_on(*peer_hue, well_fill);
            let border_col = peer_ink.gamma_multiply(if dark { 0.65_f32 } else { 0.82_f32 });
            painter.rect(
                rect,
                CornerRadius::same(6),
                well_fill,
                Stroke::new(if dark { 0.9_f32 } else { 1.0_f32 }, border_col),
                StrokeKind::Inside,
            );
            painter.rect_filled(
                Rect::from_min_max(
                    pos2(rect.left() + 2.5_f32, rect.top() + 4.0_f32),
                    pos2(rect.left() + 4.6_f32, rect.bottom() - 4.0_f32),
                ),
                CornerRadius::same(1),
                peer_ink,
            );
            let text_x = rect.left() + 9.5_f32;
            let text_max_w = (rect.right() - 7.0_f32 - text_x).max(24.0_f32);
            let char_budget = (((text_max_w / 6.5_f32).floor() as usize).clamp(18, 68)) * 7;
            let snippet = tail_clean_words(text, root, char_budget);
            let ivory = if dark { Color32::from_rgb(248, 244, 234) } else { p.text };
            let caret_col = stream::phosphor_caret_color(*peer_hue, time, p);
            let caret_w = 4.5_f32;
            let caret_gap = 2.5_f32;
            let wrap_w = (text_max_w - caret_w - caret_gap - 1.0_f32).max(24.0_f32);
            let prefix_str = format!("To {}: ", clip_words(peer_label, 14));
            let galley = layout_cached_live_utterance_galley(
                ui,
                Some((&prefix_str, peer_ink)),
                snippet.trim_end(),
                11.8_f32,
                false,
                ivory,
                wrap_w,
                dark,
            );
            let galley_pos = pos2(text_x, well_y_for(galley.size().y, 5.0_f32));
            painter.galley(galley_pos, Arc::clone(&galley), ivory);
            paint_live_utterance_caret(
                &painter,
                &galley,
                galley_pos,
                text_max_w,
                11.8_f32,
                caret_w,
                caret_gap,
                caret_col,
            );
        }
        LiveUtterance::Speaking { text, to_you } => {
            let speech_hue = if *to_you { p.amber } else { persona_col };
            let well_fill = if dark {
                p.panel.lerp_to_gamma(speech_hue, 0.14_f32)
            } else {
                p.field.lerp_to_gamma(p.ink(speech_hue), 0.10_f32)
            };
            let speech_ink = p.ink_on(speech_hue, well_fill);
            let border_col = speech_ink.gamma_multiply(if dark { 0.68_f32 } else { 0.82_f32 });
            painter.rect(
                rect,
                CornerRadius::same(6),
                well_fill,
                Stroke::new(if dark { 0.9_f32 } else { 1.0_f32 }, border_col),
                StrokeKind::Inside,
            );
            painter.rect_filled(
                Rect::from_min_max(
                    pos2(rect.left() + 2.5_f32, rect.top() + 4.0_f32),
                    pos2(rect.left() + 4.6_f32, rect.bottom() - 4.0_f32),
                ),
                CornerRadius::same(1),
                speech_ink,
            );
            let text_x = rect.left() + 9.5_f32;
            let text_max_w = (rect.right() - 7.0_f32 - text_x).max(24.0_f32);
            let char_budget = (((text_max_w / 6.5_f32).floor() as usize).clamp(20, 72)) * 7;
            let snippet = tail_clean_words(text, root, char_budget);
            let ivory = if dark { Color32::from_rgb(250, 247, 239) } else { p.text };
            let caret_col = stream::phosphor_caret_color(speech_hue, time, p);
            let caret_w = 4.5_f32;
            let caret_gap = 2.5_f32;
            let wrap_w = (text_max_w - caret_w - caret_gap - 1.0_f32).max(24.0_f32);
            let galley = layout_cached_live_utterance_galley(
                ui,
                None,
                snippet.trim_end(),
                11.9_f32,
                false,
                ivory,
                wrap_w,
                dark,
            );
            let galley_pos = pos2(text_x, well_y_for(galley.size().y, 5.0_f32));
            painter.galley(galley_pos, Arc::clone(&galley), ivory);
            paint_live_utterance_caret(
                &painter,
                &galley,
                galley_pos,
                text_max_w,
                11.9_f32,
                caret_w,
                caret_gap,
                caret_col,
            );
        }
    }
}

fn paint_amethyst_heartbeat_pill(ui: &mut Ui, p: theme::Palette, dark: bool) {
    let fill = widgets::dual_wash(p, dark, p.purple);
    let ink = p.ink_on(p.purple, fill);
    let g = WidgetText::from(design::mono_bold("✦ 2nd Heartbeat", 9.4_f32).color(ink))
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
    let sz = g.size();
    let (r, _) = ui.allocate_exact_size(vec2((sz.x + 11.0_f32).ceil(), 16.0_f32), Sense::hover());
    ui.painter().rect_filled(r, CornerRadius::same(8), fill);
    ui.painter().rect_stroke(
        r,
        CornerRadius::same(8),
        Stroke::new(0.75_f32, ink.gamma_multiply(0.45_f32)),
        StrokeKind::Inside,
    );
    ui.painter().galley(
        pos2(r.center().x - sz.x * 0.5_f32, r.center().y - sz.y * 0.5_f32),
        g,
        ink,
    );
}

/// Zero-clipping measure-then-drop live telemetry & character row:
/// Drops cramped `B/s` micro-spark (Bottom Dock owns stream velocity; elapsed timer sits beside turn count).
/// Surfaces: (1) Posture / 2nd Heartbeat / Birth / Tool badge (`Extend`), (2) `16×16` VAD Circumplex dot,
/// (3) Inline active compass pull pill (`Verification +0.38 ↑` when shifted by contextual weather!).
#[allow(clippy::too_many_arguments)]
fn paint_live_telemetry_bar(
    ui: &mut Ui,
    person: &PersonaNow,
    posture_kind: LivePostureKind,
    utterance: Option<&LiveUtterance<'_>>,
    active_tool_label: Option<(String, Option<String>)>,
    live_cmd_active: bool,
    is_birth_sanctum: bool,
    is_second_heartbeat: bool,
    persona_col: Color32,
    content_w: f32,
    p: theme::Palette,
    dark: bool,
) -> (Option<RectTip>, Option<RectTip>) {
    let gap = 6.0_f32;

    // Priority 1: Operational pill badge (Birth / 2nd Heartbeat / Tool) OR borderless contextual
    // well eyebrow (`Speaking to room`, `Weighing invitation`, `↗ To Veritas`, `◎ Thinking to self`)
    // so Row 3 never duplicates Row 1's status pill!
    let (primary_lbl, primary_tip, primary_tone, primary_is_pill): (
        Option<String>,
        Option<String>,
        Color32,
        bool,
    ) = if live_cmd_active {
        (None, None, p.teal, false)
    } else if is_birth_sanctum {
        (
            Some("Birth · Forging E1".to_owned()),
            Some("Birth Sanctum · initializing 18→12 character compass E1".to_owned()),
            p.purple.lerp_to_gamma(p.amber, 0.36_f32),
            true,
        )
    } else if is_second_heartbeat {
        (
            Some("✦ 2nd Heartbeat".to_owned()),
            person
                .active_phase_detail
                .clone()
                .or_else(|| Some("Second Heartbeat character assessment / refinement".to_owned())),
            p.purple,
            true,
        )
    } else if let Some((tool_txt, tip)) =
        active_tool_label.filter(|_| posture_kind != LivePostureKind::SteppingIn)
    {
        (Some(clip_words(&tool_txt, 16)), tip.or(Some(tool_txt)), p.teal, true)
    } else {
        match (posture_kind, utterance) {
            (
                LivePostureKind::AddressingPeer,
                Some(LiveUtterance::AddressingPeer {
                    peer_label,
                    peer_hue,
                    ..
                }),
            ) => (
                Some(format!("↗ To {}", clip_words(peer_label, 12))),
                Some(format!("Addressing {peer_label}")),
                *peer_hue,
                false,
            ),
            (LivePostureKind::Speaking, Some(LiveUtterance::Speaking { to_you: true, .. })) => (
                Some("Speaking to you".to_owned()),
                Some("Replying directly to you".to_owned()),
                p.amber,
                false,
            ),
            (LivePostureKind::Speaking, _) => (
                Some("Speaking to room".to_owned()),
                Some("Speaking in the room".to_owned()),
                persona_col,
                false,
            ),
            (LivePostureKind::SteppingIn, _) => {
                if person
                    .live_reply
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    (
                        Some("Joining room · replying".to_owned()),
                        Some("Accepting invitation and replying to the room".to_owned()),
                        p.amber,
                        false,
                    )
                } else {
                    (
                        Some("Weighing invitation".to_owned()),
                        Some("Weighing invitation and joining".to_owned()),
                        p.amber,
                        false,
                    )
                }
            }
            (LivePostureKind::ToolActing, _) => (
                Some("Running craft tool".to_owned()),
                person.active_phase_detail.clone(),
                p.teal,
                false,
            ),
            _ => (
                Some("◎ Thinking to self".to_owned()),
                person.active_phase_detail.clone(),
                p.purple,
                false,
            ),
        }
    };

    let primary_g = primary_lbl.as_ref().map(|lbl| {
        let (bf, bi) = if primary_is_pill {
            let bf = widgets::dual_wash(p, dark, primary_tone);
            let bi = p.ink_on(primary_tone, bf);
            (Some(bf), bi)
        } else {
            (None, p.ink(primary_tone))
        };
        let g = WidgetText::from(design::mono_bold(lbl, 9.2_f32).color(bi)).into_galley(
            ui,
            Some(TextWrapMode::Extend),
            f32::INFINITY,
            TextStyle::Small,
        );
        (g, bf, bi)
    });

    // Priority 2: 16×16 VAD Circumplex micro-dot (supports partial 1–2 channel appraisals)
    let finite_vad_channels: Option<[Option<f32>; 3]> = person
        .vad_channels
        .or_else(|| person.vad.map(|[v, a, d]| [Some(v), Some(a), Some(d)]))
        .map(|[v, a, d]| {
            [
                v.filter(|x| x.is_finite()).map(|x| x.clamp(-1.0_f32, 1.0_f32)),
                a.filter(|x| x.is_finite()).map(|x| x.clamp(-1.0_f32, 1.0_f32)),
                d.filter(|x| x.is_finite()).map(|x| x.clamp(-1.0_f32, 1.0_f32)),
            ]
        })
        .filter(|chs| chs.iter().any(Option::is_some));

    // Priority 3: Inline active compass pull pill (`Verification +0.38 ↑`) when contextual weather shifted it!
    let compass_pull_chip = person
        .top_drives
        .iter()
        .max_by(|a, b| a.delta.abs().total_cmp(&b.delta.abs()))
        .filter(|d| person.eval_basis == "Contextual" && d.delta.abs() >= 0.05_f32)
        .or_else(|| person.top_drives.first())
        .map(|d| {
            let is_shift = person.eval_basis == "Contextual" && d.delta.abs() >= 0.05_f32;
            let arrow = if d.delta >= 0.0_f32 { "↑" } else { "↓" };
            let name = widgets::short_axis_label(&d.id);
            let txt = if is_shift {
                format!("{name} {:+.2} {arrow}", d.delta)
            } else {
                format!("{name} {:+.2}", d.value)
            };
            let tone = if is_shift { p.amber } else { persona_col };
            let fill = widgets::dual_wash(p, dark, tone);
            let ink = p.ink_on(tone, fill);
            let g = WidgetText::from(design::mono_bold(&txt, 9.0_f32).color(ink)).into_galley(
                ui,
                Some(TextWrapMode::Extend),
                f32::INFINITY,
                TextStyle::Small,
            );
            (g, fill, ink)
        });

    let mut used = 0.0_f32;
    let take_if_fits = |used: &mut f32, item_w: f32| -> bool {
        let needed = if *used > 0.0_f32 { gap + item_w } else { item_w };
        if *used + needed <= content_w + 0.5_f32 {
            *used += needed;
            true
        } else {
            false
        }
    };

    let show_primary = primary_g.as_ref().is_some_and(|(g, bf, _)| {
        let pad = if bf.is_some() { 11.0_f32 } else { 2.0_f32 };
        take_if_fits(&mut used, g.size().x.ceil() + pad)
    });
    let show_vad = finite_vad_channels.is_some() && take_if_fits(&mut used, 16.0_f32);
    let show_pull = compass_pull_chip
        .as_ref()
        .is_some_and(|(g, ..)| take_if_fits(&mut used, g.size().x.ceil() + 10.0_f32));

    let mut tip_hit: Option<(Rect, String)> = None;
    let mut vad_hit: Option<(Rect, String)> = None;

    if show_primary || show_vad || show_pull {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            if show_primary {
                if let Some((g, bf, bi)) = primary_g {
                    let sz = g.size();
                    let r = if let Some(fill) = bf {
                        let (r, _) = ui.allocate_exact_size(
                            vec2((sz.x + 11.0_f32).ceil(), 16.0_f32),
                            Sense::hover(),
                        );
                        ui.painter().rect_filled(r, CornerRadius::same(8), fill);
                        ui.painter().rect_stroke(
                            r,
                            CornerRadius::same(8),
                            Stroke::new(
                                if dark { 0.7_f32 } else { 0.85_f32 },
                                if dark {
                                    bi.gamma_multiply(0.32_f32)
                                } else {
                                    p.border_for(primary_tone)
                                },
                            ),
                            StrokeKind::Inside,
                        );
                        ui.painter().galley(
                            pos2(r.center().x - sz.x * 0.5_f32, r.center().y - sz.y * 0.5_f32),
                            g,
                            bi,
                        );
                        r
                    } else {
                        let (r, _) = ui.allocate_exact_size(
                            vec2((sz.x + 2.0_f32).ceil(), 16.0_f32),
                            Sense::hover(),
                        );
                        ui.painter().galley(
                            pos2(r.left(), r.center().y - sz.y * 0.5_f32),
                            g,
                            bi,
                        );
                        r
                    };
                    if let Some(tip) = primary_tip {
                        tip_hit = Some((r, tip));
                    }
                }
            }
            if show_vad {
                if let Some(channels) = finite_vad_channels {
                    vad_hit = Some(paint_vad_micro_dot(ui, channels, persona_col, p, dark));
                }
            }
            if show_pull {
                if let Some((g, cf, ci)) = compass_pull_chip {
                    let sz = g.size();
                    let (cr, _) =
                        ui.allocate_exact_size(vec2((sz.x + 10.0_f32).ceil(), 15.5_f32), Sense::hover());
                    ui.painter().rect_filled(cr, CornerRadius::same(7), cf);
                    ui.painter().galley(
                        pos2(cr.center().x - sz.x * 0.5_f32, cr.center().y - sz.y * 0.5_f32),
                        g,
                        ci,
                    );
                }
            }
        });
    }

    (tip_hit, vad_hit)
}

fn paint_vad_micro_dot(
    ui: &mut Ui,
    channels: [Option<f32>; 3],
    persona_col: Color32,
    p: theme::Palette,
    dark: bool,
) -> (Rect, String) {
    let [v_opt, a_opt, d_opt] = channels;
    let v = v_opt.unwrap_or(0.0_f32);
    let a = a_opt.unwrap_or(0.0_f32);
    let d = d_opt.unwrap_or(0.0_f32);
    let vad = [v, a, d];
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(16.0_f32), Sense::hover());
    let c = rect.center();
    let well_r = 7.2_f32;
    let well_fill = if dark { p.plinth } else { p.field };
    let rim_col = if dark { p.hairline } else { p.border };
    let axis_col = if dark {
        p.hairline
    } else {
        p.border.gamma_multiply(0.80_f32)
    };
    let painter = ui.painter();
    painter.circle_filled(c, well_r, well_fill);
    painter.circle_stroke(c, well_r, Stroke::new(0.75_f32, rim_col));
    painter.line_segment(
        [pos2(c.x - 5.2_f32, c.y), pos2(c.x + 5.2_f32, c.y)],
        Stroke::new(0.55_f32, axis_col),
    );
    painter.line_segment(
        [pos2(c.x, c.y - 5.2_f32), pos2(c.x, c.y + 5.2_f32)],
        Stroke::new(0.55_f32, axis_col),
    );

    let dot_pt = pos2(c.x + v * 4.8_f32, c.y - a * 4.8_f32);
    let dot_hue = p.ink(vad_aura_hue(Some(vad), persona_col, p, dark));
    let dom_r = 2.6_f32 + ((d + 1.0_f32) * 0.5_f32) * 2.2_f32;
    painter.circle_stroke(
        dot_pt,
        dom_r,
        Stroke::new(
            0.85_f32,
            dot_hue.gamma_multiply(if d_opt.is_some() { 0.62_f32 } else { 0.25_f32 }),
        ),
    );
    painter.circle_filled(dot_pt, 1.9_f32, dot_hue);
    let fmt_ch = |opt: Option<f32>| match opt {
        Some(val) => format!("{val:+.2}"),
        None => "—".to_owned(),
    };
    (
        rect,
        format!(
            "Affect (VAD)\nValence {} · Arousal {} · Dominance {}",
            fmt_ch(v_opt),
            fmt_ch(a_opt),
            fmt_ch(d_opt)
        ),
    )
}

/// Compact character telemetry row on non-live cards: 16×16 VAD Circumplex + top drive/shift chip.
fn paint_character_telemetry_row(
    ui: &mut Ui,
    person: &PersonaNow,
    persona_col: Color32,
    content_w: f32,
    p: theme::Palette,
    dark: bool,
) -> Option<(Rect, String)> {
    let finite_vad_channels: Option<[Option<f32>; 3]> = person
        .vad_channels
        .or_else(|| person.vad.map(|[v, a, d]| [Some(v), Some(a), Some(d)]))
        .map(|[v, a, d]| {
            [
                v.filter(|x| x.is_finite()).map(|x| x.clamp(-1.0_f32, 1.0_f32)),
                a.filter(|x| x.is_finite()).map(|x| x.clamp(-1.0_f32, 1.0_f32)),
                d.filter(|x| x.is_finite()).map(|x| x.clamp(-1.0_f32, 1.0_f32)),
            ]
        })
        .filter(|chs| chs.iter().any(Option::is_some));
    let top_drive = if person.eval_basis == "Contextual" {
        person
            .top_drives
            .iter()
            .max_by(|a, b| a.delta.abs().total_cmp(&b.delta.abs()))
    } else {
        person.top_drives.first()
    };
    if finite_vad_channels.is_none() && top_drive.is_none() {
        return None;
    }

    let mut vad_hit: Option<(Rect, String)> = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0_f32;
        let mut used = 0.0_f32;

        if let Some(channels) = finite_vad_channels {
            vad_hit = Some(paint_vad_micro_dot(ui, channels, persona_col, p, dark));
            used += 22.0_f32;
        }

        if let Some(drive) = top_drive {
            let is_shift = person.eval_basis == "Contextual" && drive.delta.abs() >= 0.05_f32;
            let short = widgets::short_axis_label(&drive.id);
            let arrow = if drive.delta >= 0.0_f32 { "↑" } else { "↓" };
            let chip_txt = if is_shift {
                format!("{short} {:+.2} {arrow}", drive.delta)
            } else {
                format!("{short} {:+.2}", drive.value)
            };
            let tone = if is_shift { p.amber } else { persona_col };
            let cfill = widgets::dual_wash(p, dark, tone);
            let cink = p.ink_on(tone, cfill);
            let g = WidgetText::from(design::mono_bold(&chip_txt, 9.0_f32).color(cink))
                .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
            let cw = g.size().x.ceil() + 10.0_f32;
            if used + cw <= content_w + 0.5_f32 {
                let (cr, _) = ui.allocate_exact_size(vec2(cw, 15.5_f32), Sense::hover());
                ui.painter().rect_filled(cr, CornerRadius::same(7), cfill);
                ui.painter().galley(
                    pos2(cr.center().x - g.size().x * 0.5_f32, cr.center().y - g.size().y * 0.5_f32),
                    g,
                    cink,
                );
            }
        }
    });
    vad_hit
}

/// Astrolabe "Optical Loupe" hover popover on medallion hover: mini live-vs-base 12-axis Hero Compass.
fn paint_optical_loupe_popover(
    ctx: &egui::Context,
    person: &PersonaNow,
    anchor_card: Rect,
    persona_col: Color32,
    p: theme::Palette,
    dark: bool,
) {
    let pop_w = 248.0_f32;
    let screen = ctx.content_rect();
    let x = if anchor_card.right() + 10.0_f32 + pop_w <= screen.right() - 8.0_f32 {
        anchor_card.right() + 10.0_f32
    } else {
        (anchor_card.left() - pop_w - 10.0_f32).max(screen.left() + 8.0_f32)
    };
    let y = anchor_card.top().clamp(
        screen.top() + 8.0_f32,
        (screen.bottom() - 260.0_f32).max(screen.top() + 8.0_f32),
    );

    let glass_fill = if dark {
        Color32::from_rgba_unmultiplied(21, 23, 27, 244)
    } else {
        Color32::from_rgba_unmultiplied(253, 251, 246, 248)
    };

    egui::Area::new(egui::Id::new(("stage-optical-loupe", &person.id)))
        .order(egui::Order::Tooltip)
        .interactable(false)
        .constrain(true)
        .fixed_pos(pos2(x, y))
        .show(ctx, |ui| {
            let frame_resp = egui::Frame::new()
                .fill(glass_fill)
                .stroke(Stroke::new(1.0_f32, p.border_for(persona_col)))
                .corner_radius(CornerRadius::same(12))
                .shadow(p.elevated_shadow())
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    let inner_w = pop_w - 24.0_f32;
                    ui.set_width(inner_w);
                    ui.spacing_mut().item_spacing.y = 6.0_f32;

                    // Header: Crisp Inter SemiBold Name + `E{n}`/`E0` · `{eval_basis}`
                    ui.horizontal(|ui| {
                        ui.label(design::semibold(&person.label, 14.0_f32).color(p.text));
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            let basis_tone = if person.eval_basis == "Contextual" {
                                p.teal
                            } else {
                                p.muted
                            };
                            ui.label(
                                design::mono_bold(
                                    format!(
                                        "{} · {}",
                                        model_epoch_tag(person.epoch),
                                        person.eval_basis
                                    ),
                                    9.2_f32,
                                )
                                .color(p.ink_on(basis_tone, glass_fill)),
                            );
                        });
                    });

                    // Mini 12-Axis Live-vs-Base Hero Compass (zero-alloc stack arrays)
                    if !person.radar_live.is_empty() || !person.radar_base.is_empty() {
                        let compass_h = 130.0_f32;
                        let (crect, _) =
                            ui.allocate_exact_size(vec2(inner_w, compass_h), Sense::hover());
                        let cp = ui.painter().with_clip_rect(crect);
                        let center = crect.center();
                        let radius = 44.0_f32;
                        let is_ctx =
                            person.eval_basis == "Contextual" && !person.radar_live.is_empty();
                        let pts_src = if is_ctx {
                            &person.radar_live
                        } else if !person.radar_base.is_empty() {
                            &person.radar_base
                        } else {
                            &person.radar_live
                        };
                        let n = pts_src.len().min(12);
                        let ink = p.ink_on(persona_col, glass_fill);

                        let dial_fill = if dark { p.plinth } else { p.field };
                        let spoke_col = if dark {
                            p.hairline
                        } else {
                            p.border.gamma_multiply(0.85_f32)
                        };
                        cp.circle_filled(center, radius, dial_fill);
                        cp.circle_stroke(center, radius, Stroke::new(0.85_f32, p.border));
                        widgets::paint_dashed_circle(
                            &cp,
                            center,
                            radius * radar::RADAR_ZERO_RATIO,
                            Stroke::new(0.8_f32, p.muted.gamma_multiply(0.50_f32)),
                            widgets::radar_zero_dashes(radius, n.max(1)),
                        );

                        for (i, (code, _)) in pts_src.iter().take(n).enumerate() {
                            let dir = radar::radar_dir(i, n);
                            cp.line_segment(
                                [center, center + dir * radius],
                                Stroke::new(0.55_f32, spoke_col),
                            );
                            cp.text(
                                center + dir * (radius + 11.5_f32),
                                Align2::CENTER_CENTER,
                                code,
                                FontId::monospace(8.2_f32),
                                p.muted,
                            );
                        }

                        // Baseline ghost polygon (subtly tinted with persona hue for crisp figure/ground)
                        if is_ctx && person.radar_base.len() >= n && n >= 3 {
                            let mut bpts = [Pos2::ZERO; 12];
                            for (i, (slot, (_, val))) in
                                bpts.iter_mut().zip(person.radar_base.iter()).take(n).enumerate()
                            {
                                let r = radar::radar_val_radius(radius, f64::from(*val));
                                *slot = center + radar::radar_dir(i, n) * r;
                            }
                            let bstroke = Stroke::new(1.0_f32, ink.gamma_multiply(0.35_f32));
                            for i in 0..n {
                                cp.line_segment([bpts[i], bpts[(i + 1) % n]], bstroke);
                            }
                        }

                        // Live polygon mesh + outline (Baseline tinted softly with persona hue, never dead gray)
                        if n >= 3 {
                            let mut lpts = [Pos2::ZERO; 12];
                            for (i, (slot, (_, val))) in
                                lpts.iter_mut().zip(pts_src.iter()).take(n).enumerate()
                            {
                                let r = radar::radar_val_radius(radius, f64::from(*val));
                                *slot = center + radar::radar_dir(i, n) * r;
                            }
                            let poly_fill = if is_ctx {
                                ink.gamma_multiply(0.22_f32)
                            } else {
                                ink.gamma_multiply(0.14_f32)
                            };
                            radar::paint_radar_polygon_mesh(
                                &cp,
                                center,
                                poly_fill,
                                lpts[..n].iter().map(|&pt| Some((pt, poly_fill))),
                            );
                            let stroke = Stroke::new(
                                1.5_f32,
                                if is_ctx {
                                    ink
                                } else {
                                    ink.gamma_multiply(0.55_f32)
                                },
                            );
                            for i in 0..n {
                                cp.line_segment([lpts[i], lpts[(i + 1) % n]], stroke);
                            }
                        }
                    }

                    // Stance quote
                    if let Some(st) = person
                        .stance
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        ui.add(
                            egui::Label::new(
                                design::italic(format!("“{}”", clip_words(st, 128)), 11.2_f32)
                                    .color(p.muted),
                            )
                            .wrap()
                            .selectable(false),
                        );
                    }

                    // Top 3 drives
                    if !person.top_drives.is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(5.0_f32, 3.0_f32);
                            for d in person.top_drives.iter().take(3) {
                                let txt = if person.eval_basis == "Contextual"
                                    && d.delta.abs() >= 0.04_f32
                                {
                                    format!(
                                        "{} {:+.2} ({:+.2})",
                                        widgets::short_axis_label(&d.id),
                                        d.value,
                                        d.delta
                                    )
                                } else {
                                    format!(
                                        "{} {:+.2}",
                                        widgets::short_axis_label(&d.id),
                                        d.value
                                    )
                                };
                                ui.label(
                                    RichText::new(txt)
                                        .monospace()
                                        .size(9.5_f32)
                                        .color(p.ink_on(persona_col, glass_fill)),
                                );
                            }
                        });
                    }
                });
            design::specimen_card_chrome(
                ui.painter(),
                frame_resp.response.rect,
                12.0_f32,
                Some(persona_col),
                p,
                dark,
            );
        });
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
            Stroke::new(
                if dark { 0.7_f32 } else { 0.85_f32 },
                if dark {
                    tag_ink.gamma_multiply(0.38_f32)
                } else {
                    p.border_for(tone)
                },
            ),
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
    if !ui.is_rect_visible(rect) {
        return (rect, None);
    }
    let delta = delta_service.get_or_request_for_rev(rev, Priority::Visible);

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
            Stroke::new(
                if dark { 0.7_f32 } else { 0.85_f32 },
                if dark {
                    pill_ink.gamma_multiply(0.36_f32)
                } else {
                    p.border_for(fmt_col)
                },
            ),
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

    // Fix `+1 -3 +1` & `Metadata +1` stat fusion: delimit revision counts cleanly
    // (`+1 −3 · 2 revs`, `Meta · 0 B · 2 revs`) instead of bare adjacent `+1`!
    let revs_txt = (rev_count > 1).then(|| format!(" · {rev_count} revs"));
    let stat_opt = revision_compact_stat(rev, delta.as_deref(), p);

    if let Some(ref revs_s) = revs_txt {
        let revs_g = WidgetText::from(
            RichText::new(revs_s)
                .monospace()
                .size(9.2_f32)
                .color(p.muted),
        )
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
        let rsz = revs_g.size();
        if right_x - rsz.x - left_x >= 62.0_f32 {
            painter.galley(pos2(right_x - rsz.x, cy - rsz.y * 0.5_f32), revs_g, p.muted);
            right_x -= rsz.x;
        }
    }

    // Right-aligned real delta stat (`+1 −3`, `Meta · 0 B`, `+7 files`, `6→24r`, etc.)
    if let Some((stat_txt, stat_tone)) = stat_opt {
        let stat_ink = if stat_tone == p.muted {
            p.muted
        } else {
            p.ink_on(stat_tone, fill)
        };
        let stat_g = WidgetText::from(design::mono_bold(&stat_txt, 9.4_f32).color(stat_ink))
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
    } else if revs_txt.is_some() {
        right_x -= 6.0_f32;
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

fn model_epoch_tag(epoch: u64) -> String {
    format!("E{epoch}")
}

fn model_epoch_pill_label(epoch: u64) -> String {
    if epoch == 0 {
        "E0 · Seed".to_owned()
    } else {
        model_epoch_tag(epoch)
    }
}

fn paint_dashed_rect_outline(painter: &egui::Painter, rect: Rect, color: Color32) {
    let stroke = Stroke::new(0.85_f32, color);
    let dash = 3.0_f32;
    let gap = 2.0_f32;
    let draw_edge = |a: Pos2, b: Pos2| {
        let d = b - a;
        let len = d.length();
        if len <= 1.0_f32 {
            return;
        }
        let dir = d / len;
        let mut t = 1.0_f32;
        while t < len - 1.0_f32 {
            let t1 = (t + dash).min(len - 1.0_f32);
            painter.line_segment([a + dir * t, a + dir * t1], stroke);
            t += dash + gap;
        }
    };
    let r = rect.shrink(0.5_f32);
    draw_edge(r.left_top(), r.right_top());
    draw_edge(r.right_top(), r.right_bottom());
    draw_edge(r.right_bottom(), r.left_bottom());
    draw_edge(r.left_bottom(), r.left_top());
}

fn paint_model_epoch_pill(
    ui: &mut Ui,
    epoch: u64,
    _is_birth: bool,
    _persona_col: Color32,
    p: theme::Palette,
    dark: bool,
) {
    let is_seed = epoch == 0;
    let (tone, fill) = if is_seed {
        (p.muted, p.field)
    } else if epoch == 1 {
        (TEAL, widgets::dual_wash(p, dark, TEAL))
    } else {
        (p.amber, widgets::dual_wash(p, dark, p.amber))
    };
    let ink = p.ink_on(tone, fill);
    let lbl = model_epoch_pill_label(epoch);
    let galley = WidgetText::from(design::mono_bold(&lbl, 9.6_f32).color(ink))
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
    let sz = galley.size();
    let (rect, resp) = ui.allocate_exact_size(
        vec2((sz.x + 9.0_f32).ceil(), (sz.y + 3.0_f32).max(15.5_f32).ceil()),
        Sense::hover(),
    );
    if is_seed {
        ui.painter().rect_filled(rect, CornerRadius::same(5), fill);
        paint_dashed_rect_outline(ui.painter(), rect, ink.gamma_multiply(0.55_f32));
    } else {
        ui.painter().rect(
            rect,
            CornerRadius::same(5),
            fill,
            Stroke::new(
                if dark { 0.7_f32 } else { 0.85_f32 },
                if dark {
                    ink.gamma_multiply(0.32_f32)
                } else {
                    p.border_for(tone)
                },
            ),
            StrokeKind::Inside,
        );
    }
    ui.painter().galley(
        pos2(rect.center().x - sz.x * 0.5_f32, rect.center().y - sz.y * 0.5_f32),
        galley,
        ink,
    );
    let tip = if is_seed {
        "Unborn seed (Epoch 0) — compass not yet adopted".to_owned()
    } else if epoch == 1 {
        "Epoch 1 — initial adopted compass".to_owned()
    } else {
        format!("Evolved compass Epoch {epoch} (E{epoch})")
    };
    resp.on_hover_text(tip);
}

fn paint_rail_persona_header(
    ui: &mut Ui,
    person: &PersonaNow,
    live_posture: Option<LivePostureKind>,
    content_w: f32,
    state_tone: Color32,
    p: theme::Palette,
    dark: bool,
) -> Option<(Rect, &'static str)> {
    const MIN_RAIL_NAME_W: f32 = 64.0_f32;
    let state_lbl = human_state_label(person.state, live_posture, false, false, false, true);
    let status_fill = if state_tone == p.muted {
        p.field
    } else {
        widgets::dual_wash(p, dark, state_tone)
    };
    let status_ink = p.ink_on(state_tone, status_fill);
    let status_galley = WidgetText::from(design::semibold(state_lbl, 9.8_f32).color(status_ink))
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
    let status_pill_w = status_galley.size().x + 22.0_f32;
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
            status_dot_rect = Some((dot_r, state_lbl));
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
    live_posture: Option<LivePostureKind>,
    display_turn: u64,
    elapsed_short: Option<&str>,
    show_rejection: bool,
    in_social_room: bool,
    is_birth_sanctum: bool,
    is_weighing_invite: bool,
    persona_col: Color32,
    self_iter_streak: u32,
    is_self_loop: bool,
    content_w: f32,
    state_tone: Color32,
    p: theme::Palette,
    dark: bool,
) -> (Option<Rect>, Option<Rect>, bool, Option<StaticRectTip>) {
    const MIN_NAME_W: f32 = 66.0_f32;
    let compact_hdr = content_w < 192.0_f32;
    let row_h = if compact_hdr { 19.0_f32 } else { 20.5_f32 };
    let name_sz = if compact_hdr { 13.5_f32 } else { 14.0_f32 };

    // Always show `E0 · Seed` for unborn seeds and `E{epoch}` for adopted epochs (`epoch >= 1`).
    let has_epoch_badge = true;
    let epoch_w = if has_epoch_badge {
        let eg = WidgetText::from(design::mono_bold(model_epoch_pill_label(person.epoch), 9.6_f32))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
        (eg.size().x + 9.0_f32).ceil()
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
        WidgetText::from(design::mono_bold(lbl, 9.4_f32).color(self_iter_ink))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
    });
    let self_iter_w = self_iter_galley
        .as_ref()
        .map_or(0.0_f32, |g| g.size().x + 7.0_f32 + 5.0_f32);

    let state_lbl = human_state_label(
        display_state,
        live_posture,
        in_social_room,
        is_birth_sanctum,
        is_weighing_invite,
        compact_hdr,
    );
    let status_fill = if state_tone == p.muted {
        p.field
    } else {
        widgets::dual_wash(p, dark, state_tone)
    };
    let status_ink = p.ink_on(state_tone, status_fill);
    let status_galley = WidgetText::from(design::semibold(state_lbl, 10.0_f32).color(status_ink))
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
    let status_pill_w = status_galley.size().x + 22.0_f32;

    let rej_fill = widgets::dual_wash(p, dark, CORAL_ISSUE);
    let rej_ink = p.ink_on(CORAL_ISSUE, rej_fill);
    let rej_galley = show_rejection.then(|| {
        let rej_lbl = if content_w < 200.0_f32 {
            format!("!{}", person.consecutive_rejections)
        } else {
            format!("{} rejected", person.consecutive_rejections)
        };
        WidgetText::from(design::mono_bold(rej_lbl, 9.6_f32).color(rej_ink))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
    });
    let rej_w = rej_galley
        .as_ref()
        .map_or(0.0_f32, |g| g.size().x + 12.0_f32 + 5.0_f32);

    // Measure concise turn + live elapsed counter (`8t · 7s`, `7s`, `8t`, `1 folio`) with `Extend`
    let counter_str: Option<String> = match (display_turn > 0, elapsed_short) {
        (true, Some(el)) => Some(format!("{display_turn}t · {el}")),
        (true, None) => Some(format!("{display_turn}t")),
        (false, Some(el)) => Some(el.to_owned()),
        (false, None) if !in_social_room && !person.deliveries.is_empty() => {
            let n = person.deliveries.len();
            Some(if n == 1 {
                "1 folio".to_owned()
            } else {
                format!("{n} folios")
            })
        }
        _ => None,
    };
    let counter_candidate = counter_str.as_deref().map(|s| {
        WidgetText::from(RichText::new(s).monospace().size(10.0_f32).color(p.muted))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
    });

    // Greedy adaptive density: guarantee editorial serif name room; fold E{n} to footer first if tight
    let mut show_epoch_inline = has_epoch_badge;
    let mut compact_status_dot = false;
    let mut used_epoch_w = if has_epoch_badge { epoch_w + 5.0_f32 } else { 0.0_f32 };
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
    let counter_galley = counter_candidate.filter(|g| {
        let cw = g.size().x + 6.0_f32;
        content_w - fixed_badges_w - cw >= MIN_NAME_W
    });
    let counter_w = counter_galley.as_ref().map_or(0.0_f32, |g| g.size().x + 6.0_f32);
    let name_max_w = (content_w - counter_w - fixed_badges_w)
        .max(MIN_NAME_W.min(content_w - 18.0_f32).max(40.0_f32));

    // Crisp Inter SemiBold Persona Name (`14.0pt` standard / `13.5pt` compact)
    let name_galley = WidgetText::from(design::semibold(&person.label, name_sz).color(p.text))
        .into_galley(ui, Some(TextWrapMode::Truncate), name_max_w, TextStyle::Body);
    let name_w = name_galley.size().x.min(name_max_w);

    let mut self_iter_rect: Option<Rect> = None;
    let mut rejection_pill_rect: Option<Rect> = None;
    let mut status_dot_rect: Option<(Rect, &'static str)> = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0_f32;
        let (nr, _) = ui.allocate_exact_size(vec2(name_w, row_h), Sense::hover());
        ui.painter().galley(
            pos2(nr.left(), nr.center().y - name_galley.size().y * 0.5_f32),
            name_galley,
            p.text,
        );

        // Character model epoch pill (`E{epoch}` when `epoch >= 1`, `E0` in Birth Sanctum)
        if show_epoch_inline {
            paint_model_epoch_pill(ui, person.epoch, is_birth_sanctum, persona_col, p, dark);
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
            let (dot_r, _) = ui.allocate_exact_size(vec2(10.0_f32, row_h), Sense::hover());
            let c = dot_r.center();
            let dot_col = p.ink(state_tone);
            if display_state.is_live() {
                ui.painter().circle_filled(c, 4.6_f32, dot_col.gamma_multiply(0.24_f32));
            }
            ui.painter().circle_filled(c, 3.0_f32, dot_col);
            status_dot_rect = Some((dot_r, state_lbl));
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
                let (r, _) = ui.allocate_exact_size(vec2(sz.x, row_h), Sense::hover());
                ui.painter().galley(pos2(r.left(), r.center().y - sz.y * 0.5_f32), galley, p.muted);
            });
        }
    });
    (
        self_iter_rect,
        rejection_pill_rect,
        has_epoch_badge && !show_epoch_inline,
        status_dot_rect,
    )
}

/// Render a live (prominent crisp teal) or recent (subtle muted) ACP workcell attribution badge
/// displaying `wc.badge_label()` with full surface & resolved model ID/name on hover.
#[allow(clippy::too_many_arguments)]
fn paint_workcell_badge(
    ui: &mut Ui,
    wc: &WorkcellSummary,
    is_active: bool,
    max_w: f32,
    time: f64,
    animating: bool,
    p: theme::Palette,
    dark: bool,
) -> (Rect, String) {
    let badge = wc.badge_label();
    let label = if badge.trim().is_empty() {
        "ACP Workcell".to_owned()
    } else {
        badge
    };
    let accent = if wc.did_failover() { p.amber } else { TEAL };
    let fill = if is_active || wc.did_failover() {
        widgets::dual_wash(p, dark, accent)
    } else {
        p.field
    };
    let ink = if is_active || wc.did_failover() {
        p.ink_on(accent, fill)
    } else {
        p.muted
    };
    let stroke = if is_active || wc.did_failover() {
        Stroke::new(0.9_f32, p.border_for(accent))
    } else {
        Stroke::new(0.75_f32, p.hairline)
    };
    let dot_zone = 12.0_f32;
    let chrome_w = dot_zone + 12.0_f32;
    let max_text_w = (max_w - chrome_w).max(40.0_f32);
    let rt = if is_active {
        design::semibold(&label, theme::CAPTION_TEXT).color(ink)
    } else {
        RichText::new(&label)
            .size(theme::CAPTION_TEXT)
            .color(ink)
    };
    let galley =
        WidgetText::from(rt).into_galley(ui, Some(TextWrapMode::Truncate), max_text_w, TextStyle::Small);
    let sz = galley.size();
    let pill_w = (chrome_w + sz.x.min(max_text_w)).ceil().min(max_w);
    let pill_h = if is_active { 18.5_f32 } else { 17.5_f32 };
    let (rect, _) = ui.allocate_exact_size(vec2(pill_w, pill_h), Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
        painter.rect(rect, CornerRadius::same(6), fill, stroke, StrokeKind::Inside);
        let cy = rect.center().y;
        let dot_c = pos2(rect.left() + 8.5_f32, cy);
        if is_active {
            let phase = if animating {
                0.45_f32 + 0.55_f32 * design::organic_breath(time, 2.8_f64, 0.0_f64)
            } else {
                0.75_f32
            };
            painter.circle_filled(dot_c, 4.0_f32, ink.gamma_multiply(0.26_f32 * phase));
            painter.circle_filled(dot_c, 2.3_f32, ink);
        } else {
            let quiet_teal = p.ink_on(TEAL, fill).gamma_multiply(0.65_f32);
            painter.circle_filled(dot_c, 2.0_f32, quiet_teal);
        }
        painter.galley(
            pos2(rect.left() + 6.0_f32 + dot_zone, cy - sz.y * 0.5_f32),
            galley,
            ink,
        );
    }

    let surface = if wc.surface_label.trim().is_empty() {
        "ACP"
    } else {
        wc.surface_label.trim()
    };
    let resolved = match (
        wc.model_name.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        wc.model_id.as_deref().map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(name), Some(id)) if !name.eq_ignore_ascii_case(id) => format!("{name} ({id})"),
        (Some(name), _) => name.to_owned(),
        (None, Some(id)) => id.to_owned(),
        (None, None) => wc
            .display_model()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(if is_active {
                "Resolving model…"
            } else {
                "Model unavailable"
            })
            .to_owned(),
    };
    let heading = if is_active {
        "Live ACP Workcell"
    } else {
        "Recent ACP Workcell"
    };
    let mut tip = format!(
        "{heading}\nSurface: {surface}\nModel: {resolved}\nStatus: {}",
        wc.status
    );
    if wc.did_failover() {
        tip.push_str(&format!(
            "\nRequested: {} -> Actual: {}",
            wc.surface,
            wc.effective_execution_surface()
        ));
        if let Some(reason) = wc
            .failover_reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            tip.push_str(&format!("\nFailover: {reason}"));
        }
    }
    (rect, tip)
}

/// Fixed-height (`19px` / `17.5px`) flush-left directional & primary-model footer:
/// - Replaces `ui.add_sized` with direct flush-left `into_galley` + `painter().galley` (fixes Kestrel centered-footer bug!)
/// - Never shows stale `Next ·` queue strings on `NowState::Stopped` (shows calm `Asleep · stopped cleanly`)
/// - Shows the persona's primary model (`CAPTION_TEXT` 10.5pt subtle mono chip via `design::short_model_badge`) on the right
/// - Humanizes `next_step` (`peer_review` → `Peer review`, `result.deliver` → `Delivering package`) & enforces word-boundary truncation.
#[allow(clippy::too_many_arguments)]
fn paint_persona_footer(
    ui: &mut Ui,
    person: &PersonaNow,
    display_state: NowState,
    root: &std::path::Path,
    in_social_room: bool,
    is_birth_sanctum: bool,
    tight_vertical: bool,
    social_footer: Option<&str>,
    directional_hint: Option<&str>,
    folded_epoch: Option<u64>,
    content_w: f32,
    p: theme::Palette,
) -> Option<(Rect, String)> {
    let epoch_tag = folded_epoch.map(model_epoch_tag);
    let primary_model_raw = person
        .active_call_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let m = person.model.trim();
            (!m.is_empty()).then_some(m)
        });
    let model_badge = primary_model_raw
        .map(design::short_model_badge)
        .filter(|s| !s.is_empty());
    let in_active_wing = persona_wing_tier(person) <= 3;
    let footer_h = if tight_vertical {
        DIRECTIONAL_FOOTER_TIGHT_H
    } else {
        DIRECTIONAL_FOOTER_H
    };

    let left_line: Option<String> = if display_state == NowState::Stopped {
        // NEVER show stale `Next ·` queue strings on stopped personas!
        Some("Asleep · stopped cleanly".to_owned())
    } else if is_birth_sanctum {
        Some("Birth Sanctum · awaiting E1 compass".to_owned())
    } else if in_social_room {
        if display_state.is_live() && directional_hint.is_some() {
            directional_hint.map(|d| d.to_owned())
        } else {
            social_footer
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| clip_words(s, 112))
                .or_else(|| directional_hint.map(|d| d.to_owned()))
        }
    } else if let Some(next) = person.next_step.as_deref().filter(|s| !s.trim().is_empty()) {
        let clean = humanize_studio_prose(next, root);
        let prefix = match directional_hint {
            Some(dir) => format!("{dir} · Next: "),
            None => "Next · ".to_owned(),
        };
        Some(format!("{prefix}{}", clip_words(&clean, 108)))
    } else if let Some(dir) = directional_hint {
        Some(dir.to_owned())
    } else {
        person
            .last_line
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| clip_words(&humanize_studio_prose(s, root), 112))
    };

    if left_line.is_none()
        && epoch_tag.is_none()
        && model_badge.is_none()
        && (!in_active_wing || tight_vertical)
    {
        return None;
    }

    ui.add_space(1.0_f32);
    let counts_galley = epoch_tag.as_deref().map(|txt| {
        WidgetText::from(RichText::new(txt).monospace().size(10.0_f32).color(p.muted))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
    });
    let max_model_w = (content_w * 0.56_f32).clamp(64.0_f32, 148.0_f32);
    let model_galley = model_badge.as_deref().map(|txt| {
        WidgetText::from(
            RichText::new(txt)
                .monospace()
                .size(theme::CAPTION_TEXT)
                .color(p.muted),
        )
        .into_galley(
            ui,
            Some(TextWrapMode::Truncate),
            (max_model_w - 10.0_f32).max(32.0_f32),
            TextStyle::Small,
        )
    });
    let model_chip_w = model_galley
        .as_ref()
        .map_or(0.0_f32, |g| (g.size().x + 10.0_f32).ceil());
    let epoch_w = counts_galley
        .as_ref()
        .map_or(0.0_f32, |g| g.size().x.ceil());
    let right_gap = if model_galley.is_some() && counts_galley.is_some() {
        5.0_f32
    } else {
        0.0_f32
    };
    let right_w = model_chip_w + epoch_w + right_gap;
    let left_w = if right_w > 0.0_f32 {
        (content_w - right_w - 6.0_f32).max(0.0_f32)
    } else {
        content_w
    };

    let mut model_hit: Option<(Rect, String)> = None;
    ui.allocate_ui_with_layout(
        vec2(content_w, footer_h),
        egui::Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_width(content_w);
            ui.set_min_height(footer_h);
            ui.spacing_mut().item_spacing.x = 4.0_f32;
            if let Some(ref line) = left_line {
                if left_w >= 24.0_f32 {
                    let galley = WidgetText::from(
                        RichText::new(line).size(theme::CAPTION_TEXT).color(p.muted),
                    )
                    .into_galley(ui, Some(TextWrapMode::Truncate), left_w, TextStyle::Small);
                    let sz = galley.size();
                    let (r, _) =
                        ui.allocate_exact_size(vec2(left_w, footer_h), Sense::hover());
                    ui.painter().galley(
                        pos2(r.left(), r.center().y - sz.y * 0.5_f32),
                        galley,
                        p.muted,
                    );
                }
            } else if in_active_wing && left_w >= 1.0_f32 {
                // Fixed-height directional footer reservation prevents vertical layout jitter mid-stream
                ui.allocate_exact_size(vec2(left_w, footer_h), Sense::hover());
            }
            if model_galley.is_some() || counts_galley.is_some() {
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                    if let Some(mg) = model_galley {
                        let msz = mg.size();
                        let chip_h = (msz.y + 3.0_f32).clamp(15.0_f32, footer_h);
                        let (mr, _) =
                            ui.allocate_exact_size(vec2(model_chip_w, chip_h), Sense::hover());
                        let painter = ui.painter();
                        painter.rect(
                            mr,
                            CornerRadius::same(4),
                            p.field,
                            Stroke::new(0.65_f32, p.hairline),
                            StrokeKind::Inside,
                        );
                        painter.galley(
                            pos2(mr.center().x - msz.x * 0.5_f32, mr.center().y - msz.y * 0.5_f32),
                            mg,
                            p.muted,
                        );
                        if let Some(raw_model) = primary_model_raw {
                            let tip = if person.provider_route.trim().is_empty() {
                                format!("Primary model: {raw_model}")
                            } else {
                                format!(
                                    "Primary model: {raw_model}\nRoute: {}",
                                    person.provider_route.trim()
                                )
                            };
                            model_hit = Some((mr, tip));
                        }
                    }
                    if let Some(galley) = counts_galley {
                        let sz = galley.size();
                        let (r, _) =
                            ui.allocate_exact_size(vec2(sz.x, footer_h), Sense::hover());
                        ui.painter().galley(
                            pos2(r.left(), r.center().y - sz.y * 0.5_f32),
                            galley,
                            p.muted,
                        );
                    }
                });
            }
        },
    );
    model_hit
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
            if p.dark { 0.75_f32 } else { 0.85_f32 },
            if p.dark {
                ink.gamma_multiply(if tone == p.muted { 0.25_f32 } else { 0.36_f32 })
            } else {
                p.border_for(tone)
            },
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
            let bw = 1.6_f32;
            let bh = 5.8_f32;
            let gap = 1.4_f32;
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
        Stroke::new(
            if dark { 0.75_f32 } else { 0.85_f32 },
            if dark {
                ink.gamma_multiply(0.36_f32)
            } else {
                p.border_for(tone)
            },
        ),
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
    let friendly = humanize_tool_token(tool).unwrap_or(tool);
    if let Some(target) = person
        .tool_target
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        let short_target = shorten_tool_target(target);
        let full = format!("{queued_prefix}{tool} · {target}");
        let display = clip_words(&format!("{queued_prefix}{friendly} · {short_target}"), max_chars);
        return Some((display, Some(full)));
    }
    if let Some(detail) = person
        .active_phase_detail
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        let mapped = humanize_tool_token(detail).unwrap_or(friendly);
        let tip = if detail == mapped {
            None
        } else {
            Some(detail.to_owned())
        };
        return Some((clip_words(&format!("{queued_prefix}{mapped}"), max_chars), tip));
    }
    let tip = (friendly != tool).then(|| format!("{queued_prefix}{tool}"));
    Some((clip_words(&format!("{queued_prefix}{friendly}"), max_chars), tip))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn model_epoch_tag_formats_e_prefix_and_never_m0() {
        assert_eq!(model_epoch_tag(0), "E0");
        assert_eq!(model_epoch_tag(1), "E1");
        assert_eq!(model_epoch_tag(2), "E2");
        assert_eq!(model_epoch_tag(12), "E12");
        for epoch in 0..=10 {
            let tag = model_epoch_tag(epoch);
            assert!(tag.starts_with('E'));
            assert!(!tag.starts_with('M'));
            assert_ne!(tag, "M0");
        }

        let mut unborn = PersonaNow::test_fixture("seed", NowState::Thinking);
        unborn.epoch = 0;
        assert!(is_birth_sanctum_persona(&unborn, true));

        let adopted = PersonaNow::test_fixture("ada", NowState::Thinking);
        assert_eq!(adopted.epoch, 1);
        assert!(!is_birth_sanctum_persona(&adopted, true));
    }

    #[test]
    fn live_utterance_well_height_and_multiline_preview_helpers() {
        assert_eq!(LIVE_UTTERANCE_MAX_ROWS, 7);

        let thinking = LiveUtterance::ThinkingSelf { text: "Pondering" };
        let birth = LiveUtterance::BirthSanctum {
            text: Some("Awakening"),
        };
        let speaking = LiveUtterance::Speaking {
            text: "Ready to review",
            to_you: true,
        };
        let peer = LiveUtterance::AddressingPeer {
            text: "Checking your patch",
            peer_label: "Solis".to_owned(),
            peer_hue: Color32::WHITE,
        };
        let stepping = LiveUtterance::SteppingIn { text: None };

        assert_eq!(live_utterance_well_height(&thinking, false), 148.0_f32);
        assert_eq!(live_utterance_well_height(&birth, false), 148.0_f32);
        assert_eq!(live_utterance_well_height(&thinking, true), 112.0_f32);
        assert_eq!(live_utterance_well_height(&speaking, false), 138.0_f32);
        assert_eq!(live_utterance_well_height(&peer, false), 138.0_f32);
        assert_eq!(live_utterance_well_height(&stepping, true), 104.0_f32);
        assert!(
            live_utterance_well_height(&thinking, false)
                > live_utterance_well_height(&speaking, false)
        );
        assert!(
            live_utterance_well_height(&speaking, false)
                > live_utterance_well_height(&speaking, true)
        );

        let root = Path::new("/tmp/ws");
        let multiline = humanize_multiline_live_prose(
            "Thinking: Reviewing /tmp/ws/src/main.rs\n\nNext step: command.run",
            root,
        );
        assert_eq!(multiline, "Reviewing src/main.rs\n\nNext step: Running check");

        let single_tool =
            humanize_multiline_live_prose("workspace.write · /tmp/ws/src/app.rs", root);
        assert_eq!(single_tool, "Writing file · app.rs");

        // `tail_clean_words` keeps short multiline text intact and snaps long tails to word boundaries.
        let short_tail = tail_clean_words("Line one\n\nLine two", root, 80);
        assert_eq!(short_tail, "Line one\n\nLine two");

        let long_tail =
            tail_clean_words("alpha bravo charlie delta echo foxtrot golf", root, 24);
        assert_eq!(long_tail, "…echo foxtrot golf");
        assert!(long_tail.chars().count() <= 24);

        // Active Wing vs Quiet Hallway priority tiers stay strictly ordered.
        let live = PersonaNow::test_fixture("a", NowState::Thinking);
        let ready = PersonaNow::test_fixture("b", NowState::Ready);
        let waiting = PersonaNow::test_fixture("c", NowState::Waiting);
        let mut paused_active = PersonaNow::test_fixture("d", NowState::Paused);
        paused_active.turn = 4;
        let idle = PersonaNow::test_fixture("e", NowState::Idle);
        let retired = PersonaNow::test_fixture("f", NowState::Retired);

        assert!(persona_wing_tier(&live) < persona_wing_tier(&ready));
        assert!(persona_wing_tier(&ready) < persona_wing_tier(&waiting));
        assert!(persona_wing_tier(&waiting) < persona_wing_tier(&paused_active));
        assert!(persona_wing_tier(&paused_active) < persona_wing_tier(&idle));
        assert!(persona_wing_tier(&idle) < persona_wing_tier(&retired));
    }
}
