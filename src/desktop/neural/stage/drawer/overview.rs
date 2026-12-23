//! `Focus::None` holistic ensemble overview for the right Focus drawer.
use super::{
    clickable_card, compact_action_button,
    composer::{
        composer_invite_pill, paint_team_agreements_section, room_composer_ex, work_has_invitable,
    },
    count_label, delivery_card, delta_rev_headline, drawer_scroll_body_resettable, editorial_card,
    entry_semantic_micro_tag, hairline_divider, heading, humanize_token, humanize_tool_name,
    live_dock_action_label, micro_source_tag, mono_badge, non_empty, paint_model_chip,
    paint_model_chip_raw, paint_pulse_status_pill, paint_workcell_badge_chip, revision_source_description,
    revision_source_tag, sanitize_diagnostic_text, secondary_link, status_pill, utf8_tail_ellipsis,
    workcell_hover_tooltip, workcell_owner_persona, workcell_status_tone, workcell_surface_name,
    OverviewDeltaGroup, OverviewDeltasCache, OverviewScopeCache, State, CORAL, TEAL,
};
use super::super::{
    canvas::StageDeltaView,
    clock,
    model::{
        clip, outcome_is_withdrawn, Entry, EntryKind, NeedKind, NowState, PersonaNow, WorkNode,
        WorkcellSummary,
    },
    state_color,
    stream::{self, StreamMonitorState},
    Action, Actions, Focus, Tool, View,
};
use super::super::super::widgets::palette_is_dark;
use crate::desktop::{
    delta::{
        service::{DeltaService, Priority},
        ui::paint_delta_mini_thumb,
        DeltaResult, DeltaVisual, FileRevision, FileRevisionLedger, RevisionSource,
    },
    design, document,
    fmt::format_bytes,
    theme,
};
use eframe::egui::{self, pos2, vec2, Color32, FontId, RichText, Sense, Stroke, Ui};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};

fn overview_section_with_meta(ui: &mut Ui, label: &str, meta: Option<&str>) {
    overview_section_with_meta_spaced(ui, label, meta, 9.0_f32);
}

fn overview_section_with_meta_spaced(
    ui: &mut Ui,
    label: &str,
    meta: Option<&str>,
    top_space: f32,
) {
    let p = theme::palette(ui);
    if top_space > 0.0_f32 {
        ui.add_space(top_space);
    }
    if let Some(m) = meta.filter(|s| !s.is_empty()) {
        egui::Sides::new()
            .shrink_right()
            .truncate()
            .spacing(6.0_f32)
            .show(
                ui,
                |ui| {
                    ui.add(
                        egui::Label::new(design::caption(label, p.muted))
                            .wrap_mode(egui::TextWrapMode::Extend)
                            .selectable(false),
                    );
                },
                |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(m)
                                .monospace()
                                .size(10.0_f32)
                                .color(p.muted_subtle()),
                        )
                        .truncate()
                        .selectable(false),
                    )
                    .on_hover_text(m);
                },
            );
    } else {
        design::quiet_section_label(ui, label);
    }
    ui.add_space(3.0_f32);
}

// ---------------------------------------------------------------------------
// 1. Focus::None — Holistic Ensemble Overview
// ---------------------------------------------------------------------------

fn cached_overview_scope(
    view: &View,
    state: &mut State,
) -> Arc<OverviewScopeCache> {
    let model = view.model;
    let scope_personas = view
        .scope_work
        .and_then(|wid| model.personas_by_work.get(wid))
        .unwrap_or(&model.personas);
    if let Some(cached) = state.overview_scope_cache.as_ref() {
        if cached.records_gen == model.records_generation
            && cached.timeline_gen == model.timeline_generation
            && cached.scope_work.as_deref() == view.scope_work
            && cached.persona_states.len() == scope_personas.len()
            && cached
                .persona_states
                .iter()
                .zip(scope_personas)
                .all(|(&(st, live), p)| p.state == st && p.live == live)
        {
            return Arc::clone(cached);
        }
    }

    let mut open_work_indices = Vec::new();
    let mut dissolved_work_indices = Vec::new();
    let mut agreement_work_indices = Vec::new();
    for (idx, w) in model.works.iter().enumerate() {
        if view.scope_work.is_some_and(|wid| w.id != wid) {
            continue;
        }
        if w.is_open() {
            open_work_indices.push(idx);
        } else {
            dissolved_work_indices.push(idx);
        }
        if !w.agreements.is_empty() && (view.scope_work.is_some() || w.is_open()) {
            agreement_work_indices.push(idx);
        }
    }

    // Default MESSAGE THE TEAM to the most recently active open work that
    // actually has `members > 0` (never an empty 0-persona work).
    let primary_open_work_idx = open_work_indices
        .iter()
        .copied()
        .filter(|&idx| model.works.get(idx).is_some_and(|w| !w.members.is_empty()))
        .max_by_key(|&idx| {
            let w = &model.works[idx];
            (w.last_seq.unwrap_or(-1), w.events, w.members.len())
        });

    let mut scoped_delivery_indices = Vec::new();
    let mut scoped_awaiting_review = 0usize;
    for (idx, d) in model.deliveries.iter().enumerate() {
        if view.scope_work.is_some_and(|wid| d.work != wid) {
            continue;
        }
        scoped_delivery_indices.push(idx);
        if d.accepted.is_none() && !d.reviewed {
            scoped_awaiting_review += 1;
        }
    }

    let scoped_outcomes_count = match view.scope_work {
        Some(wid) => model
            .outcomes
            .iter()
            .filter(|o| o.work == wid && !outcome_is_withdrawn(o))
            .count(),
        None => model
            .outcomes
            .iter()
            .filter(|o| !outcome_is_withdrawn(o))
            .count(),
    };

    let scoped_persona_indices: Vec<usize> = match view.scope_work {
        Some(wid) => {
            let member_ids: BTreeSet<&str> = model
                .work(wid)
                .map(|w| w.members.iter().map(String::as_str).collect())
                .unwrap_or_default();
            let delivery_owners: BTreeSet<&str> = scoped_delivery_indices
                .iter()
                .filter_map(|&idx| model.deliveries.get(idx))
                .map(|d| d.owner.as_str())
                .collect();
            model
                .personas
                .iter()
                .enumerate()
                .filter(|(_, person)| {
                    person.work.as_deref() == Some(wid)
                        || person.works.iter().any(|w| w == wid)
                        || member_ids.contains(person.id.as_str())
                        || delivery_owners.contains(person.id.as_str())
                })
                .map(|(idx, _)| idx)
                .collect()
        }
        None => (0..model.personas.len()).collect(),
    };

    let mut active_persona_indices = Vec::new();
    let mut non_active_persona_indices = Vec::new();
    let mut scoped_live = 0usize;
    let mut scoped_paused = 0usize;
    let mut scoped_uncertain_personas = 0usize;
    let mut scoped_waiting = 0usize;
    let mut scoped_stopped = 0usize;
    let mut scoped_idle = 0usize;
    let mut scoped_retired = 0usize;
    let mut scoped_rejections = 0usize;
    for &idx in &scoped_persona_indices {
        let base = &model.personas[idx];
        let person = model.persona_for_scope(&base.id, view.scope_work).unwrap_or(base);
        if person.live {
            scoped_live += 1;
        }
        if person.consecutive_rejections >= 2
            && !matches!(person.state, NowState::Thinking | NowState::Acting)
        {
            scoped_rejections += 1;
        }
        match person.state {
            NowState::Thinking | NowState::Acting | NowState::Ready => {
                active_persona_indices.push(idx);
            }
            NowState::Paused | NowState::Canceled => {
                scoped_paused += 1;
                non_active_persona_indices.push(idx);
            }
            NowState::Uncertain => {
                scoped_uncertain_personas += 1;
                non_active_persona_indices.push(idx);
            }
            NowState::Waiting => {
                scoped_waiting += 1;
                non_active_persona_indices.push(idx);
            }
            NowState::Stopped => {
                scoped_stopped += 1;
                non_active_persona_indices.push(idx);
            }
            NowState::Retired => {
                scoped_retired += 1;
                non_active_persona_indices.push(idx);
            }
            NowState::Idle | NowState::Declined | NowState::Departed => {
                scoped_idle += 1;
                non_active_persona_indices.push(idx);
            }
            NowState::Invited => {
                non_active_persona_indices.push(idx);
            }
        }
    }

    let scoped_requests = model
        .needs
        .iter()
        .filter(|n| {
            n.kind == NeedKind::Request
                && view
                    .scope_work
                    .is_none_or(|wid| n.work.as_deref() == Some(wid))
        })
        .count();
    let scoped_uncertain_needs = model
        .needs
        .iter()
        .filter(|n| {
            n.kind == NeedKind::UncertainEffect
                && view
                    .scope_work
                    .is_none_or(|wid| n.work.as_deref() == Some(wid))
        })
        .count();
    let scoped_uncertain = scoped_uncertain_personas.max(scoped_uncertain_needs);
    let total_scoped_personas = scoped_persona_indices.len();

    let now_meta = if total_scoped_personas == 0 {
        "none".to_owned()
    } else if !active_persona_indices.is_empty() {
        format!("{} live", active_persona_indices.len())
    } else if scoped_uncertain > 0 {
        format!("{scoped_uncertain} uncertain")
    } else if scoped_paused > 0 {
        format!("{scoped_paused} paused")
    } else if scoped_stopped == total_scoped_personas {
        "all stopped".to_owned()
    } else if scoped_retired == total_scoped_personas {
        "all retired".to_owned()
    } else if scoped_idle == total_scoped_personas {
        "all quiet".to_owned()
    } else if scoped_waiting == total_scoped_personas {
        "all waiting".to_owned()
    } else if scoped_waiting > 0 || scoped_stopped > 0 {
        let mut parts: Vec<String> = Vec::with_capacity(3);
        if scoped_waiting > 0 {
            parts.push(if scoped_stopped > 0 || scoped_idle > 0 {
                format!("{scoped_waiting} wait")
            } else {
                format!("{scoped_waiting} waiting")
            });
        }
        if scoped_stopped > 0 {
            parts.push(if scoped_waiting > 0 || scoped_idle > 0 {
                format!("{scoped_stopped} stop")
            } else {
                format!("{scoped_stopped} stopped")
            });
        }
        if scoped_idle > 0 {
            parts.push(format!("{scoped_idle} quiet"));
        }
        parts.join(" · ")
    } else if scoped_retired > 0 {
        format!("{scoped_retired} retired")
    } else {
        "quiet".to_owned()
    };

    let scoped_work_node = view.scope_work.and_then(|wid| model.work(wid));
    let scoped_social_only = scoped_work_node.is_some_and(WorkNode::is_social)
        || (!open_work_indices.is_empty()
            && open_work_indices
                .iter()
                .all(|&idx| model.works.get(idx).is_some_and(WorkNode::is_social)));
    let scoped_social_exchanges = if let Some(w) = scoped_work_node {
        w.social_exchange_count
    } else {
        open_work_indices
            .iter()
            .filter_map(|&idx| model.works.get(idx))
            .filter(|w| w.is_social())
            .map(|w| w.social_exchange_count)
            .sum()
    };

    // Precompute up to 3 newest peer-to-peer team dialogue entries in scope,
    // strictly excluding `→ You` replies shown in `REPLIES TO YOU` and operator messages.
    let human_reply_seqs: &[i64] = match view.scope_work {
        Some(wid) => model
            .recent_human_replies_by_work
            .get(wid)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        None => model.recent_human_replies.as_slice(),
    };
    let shown_human_reply_seqs: BTreeSet<i64> = human_reply_seqs
        .iter()
        .copied()
        .filter(|&seq| model.entry(seq).is_some_and(|e| !e.is_quiet()))
        .take(3)
        .collect();
    let is_peer_team_dialogue = |e: &Entry| -> bool {
        e.kind_group == EntryKind::Dialogue
            && !e.is_quiet()
            && !e.is_human_reply()
            && !e.target.eq_ignore_ascii_case("user")
            && !e.actor.eq_ignore_ascii_case("user")
            && !shown_human_reply_seqs.contains(&e.seq)
            && view.scope_work.is_none_or(|wid| e.work == wid)
    };
    let mut peer_dialogue_seqs: Vec<i64> = Vec::with_capacity(3);
    let indexed_dialogue_seqs: &[i64] = match view.scope_work {
        Some(wid) => model
            .recent_dialogue_by_work
            .get(wid)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        None => model.recent_dialogue.as_slice(),
    };
    for &seq in indexed_dialogue_seqs {
        if let Some(e) = model.entry(seq) {
            if is_peer_team_dialogue(e) && !peer_dialogue_seqs.contains(&seq) {
                peer_dialogue_seqs.push(seq);
                if peer_dialogue_seqs.len() >= 3 {
                    break;
                }
            }
        }
    }
    if peer_dialogue_seqs.len() < 3 {
        if let Some(wid) = view.scope_work {
            if let Some(work_seqs) = model.recent_by_work.get(wid) {
                for &seq in work_seqs {
                    if let Some(e) = model.entry(seq) {
                        if is_peer_team_dialogue(e) && !peer_dialogue_seqs.contains(&seq) {
                            peer_dialogue_seqs.push(seq);
                            if peer_dialogue_seqs.len() >= 3 {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    if peer_dialogue_seqs.len() < 3 {
        for e in model.timeline.iter().rev().take(240) {
            if is_peer_team_dialogue(e.as_ref()) && !peer_dialogue_seqs.contains(&e.seq) {
                peer_dialogue_seqs.push(e.seq);
                if peer_dialogue_seqs.len() >= 3 {
                    break;
                }
            }
        }
    }
    peer_dialogue_seqs.sort_unstable_by(|a, b| b.cmp(a));

    let built = Arc::new(OverviewScopeCache {
        records_gen: model.records_generation,
        timeline_gen: model.timeline_generation,
        persona_states: scope_personas.iter().map(|p| (p.state, p.live)).collect(),
        scope_work: view.scope_work.map(str::to_owned),
        open_work_indices,
        dissolved_work_indices,
        agreement_work_indices,
        primary_open_work_idx,
        scoped_delivery_indices,
        scoped_persona_indices,
        active_persona_indices,
        non_active_persona_indices,
        scoped_outcomes_count,
        scoped_live,
        scoped_uncertain,
        scoped_paused,
        scoped_waiting,
        scoped_stopped,
        scoped_idle,
        scoped_retired,
        scoped_rejections,
        scoped_requests,
        scoped_awaiting_review,
        scoped_social_only,
        scoped_social_exchanges,
        peer_dialogue_seqs,
        now_meta,
    });
    state.overview_scope_cache = Some(Arc::clone(&built));
    built
}

#[allow(clippy::too_many_arguments)]
pub(super) fn overview(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    stream: &StreamMonitorState,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    delta_view: &mut StageDeltaView,
    focus: &mut Focus,
    actions: &mut Actions,
) {
    let model = view.model;
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let ui_now = ui.ctx().input(|i| i.time);
    let time = if stream.is_animating(model, ui_now) {
        ui_now
    } else {
        0.0_f64
    };
    let scope = cached_overview_scope(view, state);
    let scoped_waiting_or_stopped = scope.scoped_waiting + scope.scoped_stopped;
    let dock_action = live_dock_action_label(stream);

    let scope_crumb = view
        .scope_work
        .and_then(|wid| model.work(wid))
        .map(|w| w.title.as_str());
    let has_scoped_uncertain = scope.scoped_uncertain > 0;
    let eyebrow_tone = if scope.scoped_live > 0 {
        Some(TEAL)
    } else if has_scoped_uncertain || scope.scoped_rejections > 0 {
        Some(CORAL)
    } else if scope.scoped_paused > 0
        || scope.scoped_requests > 0
        || scope.scoped_awaiting_review > 0
    {
        Some(p.amber)
    } else {
        None
    };
    let header_w = ui
        .available_width()
        .min(ui.clip_rect().width())
        .max(80.0_f32);
    ui.allocate_ui_with_layout(
        vec2(header_w, 0.0_f32),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.set_width(header_w);
            ui.set_max_width(header_w);
            heading(
                ui,
                "Ensemble pulse",
                eyebrow_tone,
                None,
                "",
                focus,
                actions,
                false,
            );
            // Semantic status pills (11.5pt Inter SemiBold with colored dots — zero giant serif)
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(5.0_f32, 4.0_f32);
                let mut painted_any = false;
                if scope.scoped_live > 0 {
                    paint_pulse_status_pill(
                        ui,
                        &format!("{} live", scope.scoped_live),
                        theme::GREEN,
                        true,
                    );
                    painted_any = true;
                }
                if scope.scoped_uncertain > 0 {
                    paint_pulse_status_pill(
                        ui,
                        &format!("{} uncertain", scope.scoped_uncertain),
                        p.amber,
                        true,
                    );
                    painted_any = true;
                }
                if scope.scoped_rejections > 0 {
                    paint_pulse_status_pill(
                        ui,
                        &format!("{} stalled", scope.scoped_rejections),
                        p.muted,
                        true,
                    );
                    painted_any = true;
                }
                if scope.scoped_requests > 0 {
                    paint_pulse_status_pill(
                        ui,
                        &count_label(scope.scoped_requests, "request", "requests"),
                        p.amber,
                        true,
                    );
                    painted_any = true;
                }
                if scope.scoped_paused > 0 {
                    paint_pulse_status_pill(
                        ui,
                        &format!("{} paused", scope.scoped_paused),
                        p.amber,
                        true,
                    );
                    painted_any = true;
                }
                if scope.scoped_awaiting_review > 0 {
                    paint_pulse_status_pill(
                        ui,
                        &format!("{} awaiting review", scope.scoped_awaiting_review),
                        p.accent,
                        true,
                    );
                    painted_any = true;
                }
                if !painted_any {
                    let total_personas = scope.scoped_persona_indices.len();
                    if total_personas == 0 {
                        paint_pulse_status_pill(ui, "No personas yet", p.muted, true);
                    } else if scope.scoped_stopped > 0 && scope.scoped_stopped == total_personas {
                        paint_pulse_status_pill(ui, "All stopped", p.muted, true);
                    } else if scope.scoped_retired > 0 && scope.scoped_retired == total_personas {
                        paint_pulse_status_pill(ui, "All retired", p.muted, true);
                    } else if scope.scoped_waiting > 0 || scope.scoped_stopped > 0 {
                        if scope.scoped_waiting > 0 {
                            paint_pulse_status_pill(
                                ui,
                                &format!("{} waiting", scope.scoped_waiting),
                                p.amber,
                                true,
                            );
                        }
                        if scope.scoped_stopped > 0 {
                            paint_pulse_status_pill(
                                ui,
                                &format!("{} stopped", scope.scoped_stopped),
                                p.muted,
                                true,
                            );
                        }
                        if scope.scoped_idle > 0 {
                            paint_pulse_status_pill(
                                ui,
                                &format!("{} quiet", scope.scoped_idle),
                                p.muted,
                                true,
                            );
                        }
                    } else if scope.open_work_indices.is_empty() {
                        let lbl = if scope.dissolved_work_indices.is_empty() {
                            "Ready for a brief"
                        } else {
                            "All work complete"
                        };
                        paint_pulse_status_pill(ui, lbl, p.muted, true);
                    } else {
                        paint_pulse_status_pill(ui, "All quiet", p.muted, true);
                    }
                }
            });
            ui.add_space(4.0_f32);

            // Full-width wrapped scoped work title directly beneath `ENSEMBLE PULSE`
            // so long workshop prompts never truncate on the narrow eyebrow row.
            if let Some(crumb) = scope_crumb.map(str::trim).filter(|s| !s.is_empty()) {
                ui.add_space(1.0_f32);
                ui.add(
                    egui::Label::new(design::medium(crumb, 12.2_f32).color(p.text))
                        .wrap()
                        .selectable(false),
                );
                ui.add_space(2.0_f32);
            }

            // Compact stat strip with individually wrapped tokens so narrow drawers never clip mid-token
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(4.0_f32, 2.0_f32);
                let tokens: Vec<String> = if let Some(w) = view
                    .scope_work
                    .and_then(|wid| model.work(wid))
                    .filter(|w| w.is_social())
                {
                    let mut parts = vec![
                        format!("{} in room", w.members.len()),
                        count_label(w.social_exchange_count, "exchange", "exchanges"),
                    ];
                    if !w.invited_members.is_empty() {
                        parts.push(format!("{} invited", w.invited_members.len()));
                    }
                    if scope.scoped_outcomes_count > 0 {
                        parts.push(count_label(
                            scope.scoped_outcomes_count,
                            "outcome",
                            "outcomes",
                        ));
                    }
                    if !scope.scoped_delivery_indices.is_empty() {
                        parts.push(count_label(
                            scope.scoped_delivery_indices.len(),
                            "delivery",
                            "deliveries",
                        ));
                    }
                    parts
                } else if scope.scoped_social_only
                    && scope.scoped_outcomes_count == 0
                    && scope.scoped_delivery_indices.is_empty()
                {
                    vec![
                        count_label(scope.scoped_persona_indices.len(), "persona", "personas"),
                        count_label(scope.open_work_indices.len(), "tea room", "tea rooms"),
                        count_label(scope.scoped_social_exchanges, "exchange", "exchanges"),
                    ]
                } else {
                    vec![
                        count_label(scope.scoped_persona_indices.len(), "persona", "personas"),
                        count_label(scope.open_work_indices.len(), "open work", "open works"),
                        count_label(scope.scoped_outcomes_count, "outcome", "outcomes"),
                        count_label(scope.scoped_delivery_indices.len(), "delivery", "deliveries"),
                    ]
                };
                for (i, tok) in tokens.iter().enumerate() {
                    if i > 0 {
                        ui.add(
                            egui::Label::new(
                                RichText::new("·").size(11.5_f32).color(p.muted_subtle()),
                            )
                            .selectable(false),
                        );
                    }
                    ui.add(
                        egui::Label::new(RichText::new(tok).size(11.5_f32).color(p.muted))
                            .selectable(false),
                    );
                }
            });
            ui.add_space(4.0_f32);
            hairline_divider(ui);
        },
    );

    // Bottom-pinned "Message the team" room composer BEFORE `drawer_scroll_body_resettable`
    // so typing never shifts when activity cards above change height.
    if let Some(w) = scope
        .primary_open_work_idx
        .and_then(|idx| model.works.get(idx))
    {
        let avail_before_composer = ui.available_rect_before_wrap().intersect(ui.clip_rect());
        let composer_panel = egui::TopBottomPanel::bottom("drawer-overview-composer")
            .resizable(false)
            .default_height(116.0_f32)
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(p.panel).inner_margin(egui::Margin {
                left: 0,
                right: 0,
                top: 6,
                bottom: 2,
            }))
            .show_inside(ui, |ui| {
                let composer_w = ui
                    .available_width()
                    .min(ui.clip_rect().width())
                    .max(80.0_f32);
                ui.set_width(composer_w);
                ui.set_max_width(composer_w);
                hairline_divider(ui);
                let composer_heading = if w.is_social() {
                    "Message room"
                } else {
                    "Message the team"
                };
                let meta_title = (scope.open_work_indices.len() > 1)
                    .then_some(w.title.trim())
                    .filter(|s| !s.is_empty());
                let show_header_invite = !w.members.is_empty() && work_has_invitable(view, w);
                if show_header_invite {
                    ui.add_space(6.0_f32);
                    egui::Sides::new()
                        .height(20.0_f32)
                        .shrink_left()
                        .spacing(6.0_f32)
                        .show(
                            ui,
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                ui.add(
                                    egui::Label::new(design::caption(composer_heading, p.muted))
                                        .wrap_mode(egui::TextWrapMode::Extend)
                                        .selectable(false),
                                );
                                if let Some(m) = meta_title {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(format!("· {m}"))
                                                .monospace()
                                                .size(10.0_f32)
                                                .color(p.muted_subtle()),
                                        )
                                        .truncate()
                                        .selectable(false),
                                    )
                                    .on_hover_text(w.title.as_str());
                                }
                            },
                            |ui| {
                                if composer_invite_pill(ui, !view.busy, p, dark)
                                    .on_hover_text(
                                        "Invite another colleague from the studio into this room",
                                    )
                                    .clicked()
                                {
                                    actions.push(Action::InviteToWork {
                                        work: Some(w.id.clone()),
                                        persona: None,
                                    });
                                }
                            },
                        );
                    ui.add_space(4.0_f32);
                } else {
                    ui.add_space(6.0_f32);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0_f32;
                        ui.add(
                            egui::Label::new(design::caption(composer_heading, p.muted))
                                .wrap_mode(egui::TextWrapMode::Extend)
                                .selectable(false),
                        );
                        if let Some(m) = meta_title {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("· {m}"))
                                        .monospace()
                                        .size(10.0_f32)
                                        .color(p.muted_subtle()),
                                )
                                .truncate()
                                .selectable(false),
                            )
                            .on_hover_text(w.title.as_str());
                        }
                    });
                    ui.add_space(4.0_f32);
                }
                let ctx_key = format!("overview:{}", w.id);
                room_composer_ex(ui, view, state, &ctx_key, w, false, actions);
            });
        let composer_rect = composer_panel.response.rect;
        if composer_rect.height() <= avail_before_composer.height() + 0.5_f32
            && (composer_rect.bottom() - avail_before_composer.bottom()).abs() > 1.0_f32
        {
            ui.ctx().request_repaint();
        }
    }

    let scroll_key = (view.root.to_path_buf(), view.scope_work.map(str::to_owned));
    if state.overview_scroll_key.as_ref() != Some(&scroll_key) {
        state.overview_scroll_key = Some(scroll_key);
        state.reset_overview_scroll = true;
    }
    let reset_scroll = std::mem::take(&mut state.reset_overview_scroll);
    drawer_scroll_body_resettable(
        ui,
        ("stage-drawer-overview", view.root, view.scope_work),
        4,
        16,
        reset_scroll,
        |ui| {
            paint_overview_body(
                ui,
                view,
                state,
                stream,
                ledger,
                delta_service,
                delta_view,
                &scope,
                scoped_waiting_or_stopped,
                dock_action,
                time,
                focus,
                actions,
                p,
                dark,
            );
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_overview_body(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    stream: &StreamMonitorState,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    delta_view: &mut StageDeltaView,
    scope: &OverviewScopeCache,
    scoped_waiting_or_stopped: usize,
    dock_action: Option<(&'static str, &'static str)>,
    time: f64,
    focus: &mut Focus,
    actions: &mut Actions,
    p: theme::Palette,
    dark: bool,
) {
    let model = view.model;

    // Compact 1-row-per-persona Live Roster so all 4+ personas are visible simultaneously
    // without triplicating the Stage cards or slicing personas under `More`.
    overview_section_with_meta_spaced(
        ui,
        if !scope.active_persona_indices.is_empty() {
            "Live roster"
        } else {
            "Happening right now"
        },
        Some(&scope.now_meta),
        4.0_f32,
    );

    let _ = (time, stream);
    if !scope.active_persona_indices.is_empty() {
        editorial_card(ui, Some(TEAL), |ui| {
            ui.spacing_mut().item_spacing.y = 2.0_f32;
            for (row_idx, &p_idx) in scope.active_persona_indices.iter().enumerate() {
                let Some(base): Option<&PersonaNow> = model.personas.get(p_idx) else {
                    continue;
                };
                if row_idx > 0 {
                    hairline_divider(ui);
                }
                let person = model.persona_for_scope(&base.id, view.scope_work).unwrap_or(base);
                let hue = view.color(&person.id);
                let (cog_label, pill_tone): (String, Color32) = if person.state.is_live() {
                    if let Some(detail) = person.active_phase_detail.as_deref().and_then(non_empty) {
                        if detail.eq_ignore_ascii_case("To Peer") {
                            if let Some(tgt) =
                                person.live_peer_target.as_deref().and_then(non_empty)
                            {
                                if tgt == "*" {
                                    ("→ Room".to_owned(), p.amber)
                                } else if tgt.eq_ignore_ascii_case("user") {
                                    ("→ You".to_owned(), p.accent)
                                } else {
                                    (
                                        format!("→ {}", clip(model.label(tgt), 14)),
                                        view.color(tgt),
                                    )
                                }
                            } else {
                                ("To Peer".to_owned(), p.blue)
                            }
                        } else if detail.eq_ignore_ascii_case("Considering invitation")
                            || detail.eq_ignore_ascii_case("Stepping in")
                            || person.tool.as_deref() == Some("peer.respond")
                        {
                            ("Stepping in".to_owned(), p.amber)
                        } else if detail.eq_ignore_ascii_case("Composing")
                            || detail.eq_ignore_ascii_case("Streaming response")
                            || detail.eq_ignore_ascii_case("Drafting")
                        {
                            (detail.to_owned(), theme::GREEN)
                        } else if detail.eq_ignore_ascii_case("Thinking")
                            || detail.eq_ignore_ascii_case("Deciding")
                            || detail.starts_with("Assessing")
                        {
                            (detail.to_owned(), p.purple)
                        } else if person.state == NowState::Acting || detail.starts_with("Running") {
                            let lower = detail.to_ascii_lowercase();
                            let short = if lower.contains("birth")
                                || lower.contains("sanctum")
                                || lower.contains("forging")
                            {
                                "Awakening"
                            } else if lower.starts_with("queued") {
                                "Queued"
                            } else if lower.starts_with("background") {
                                "Background"
                            } else if lower.starts_with("running")
                                || lower.starts_with("calling")
                                || lower.starts_with("using")
                            {
                                "Running"
                            } else if lower.contains("invitation") {
                                "Stepping in"
                            } else if detail.len() <= 16 {
                                detail
                            } else {
                                "Running"
                            };
                            (short.to_owned(), TEAL)
                        } else {
                            (detail.to_owned(), state_color(person.state, p))
                        }
                    } else if person.state == NowState::Thinking {
                        ("Thinking".to_owned(), p.purple)
                    } else if person.state == NowState::Acting {
                        ("Acting".to_owned(), TEAL)
                    } else {
                        (person.state.label().to_owned(), state_color(person.state, p))
                    }
                } else {
                    (person.state.label().to_owned(), state_color(person.state, p))
                };
                // Elapsed time only on Overview roster so KB/s is never duplicated from Mind Cards.
                let quiet_metric = if person.state.is_live() {
                    stream::format_elapsed(person.call_started_at)
                } else {
                    None
                };

                let primary_model = person
                    .active_call_model
                    .as_deref()
                    .and_then(non_empty)
                    .or_else(|| non_empty(&person.model));
                let roster_workcell = person
                    .active_workcell
                    .as_ref()
                    .or(person.recent_workcell.as_ref());
                let show_tool_badge = person
                    .tool
                    .as_deref()
                    .and_then(non_empty)
                    .filter(|t| !(*t == "workcell.dispatch" && person.active_workcell.is_some()));

                let row_scope = ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                    let (sigil_rect, _) =
                        ui.allocate_exact_size(vec2(24.0_f32, 24.0_f32), Sense::hover());
                    view.paint_sigil(ui, sigil_rect, &person.id);
                    ui.vertical(|ui| {
                        let col_w = ui
                            .available_width()
                            .min((ui.clip_rect().right() - ui.cursor().left()).max(40.0_f32))
                            .max(40.0_f32);
                        ui.set_width(col_w);
                        ui.set_max_width(col_w);
                        ui.spacing_mut().item_spacing.y = 2.5_f32;

                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(5.0_f32, 2.5_f32);
                            ui.add(
                                egui::Label::new(
                                    design::semibold(&person.label, 12.5_f32)
                                        .color(p.ink(hue)),
                                )
                                .selectable(false),
                            );
                            if person.epoch == 0 {
                                mono_badge(ui, "E0", p.amber);
                            }
                            status_pill(ui, &cog_label, pill_tone, person.state.is_live());
                            if let Some(ref metric) = quiet_metric {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(metric)
                                            .monospace()
                                            .size(10.0_f32)
                                            .color(p.muted),
                                    )
                                    .selectable(false),
                                );
                            }
                            if let Some(tool) = show_tool_badge {
                                mono_badge(ui, &humanize_tool_name(tool), TEAL);
                            }
                        });

                        if primary_model.is_some() || roster_workcell.is_some() {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = vec2(4.0_f32, 2.5_f32);
                                if let Some(raw_model) = primary_model {
                                    paint_model_chip(
                                        ui,
                                        raw_model,
                                        non_empty(&person.provider_route),
                                        p.muted,
                                    );
                                }
                                if let Some(wc) = roster_workcell {
                                    paint_workcell_badge_chip(ui, wc, Some(&person.label), p);
                                }
                            });
                        }
                    });
                });
                let row_rect = row_scope.response.rect.expand2(vec2(3.0_f32, 1.5_f32));
                let hit = ui
                    .interact(
                        row_rect,
                        ui.make_persistent_id(("overview-live-roster", &person.id)),
                        Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_ui(|ui| {
                        ui.label(format!("{} · {cog_label}", person.label));
                        if let Some(live_txt) = person
                            .live_draft
                            .as_deref()
                            .filter(|t| person.state.is_live() && !t.trim().is_empty())
                        {
                            let tail = utf8_tail_ellipsis(live_txt, 160, 150);
                            ui.weak(tail);
                        } else if !person.doing.trim().is_empty() {
                            ui.weak(document::excerpt(&person.doing, 140));
                        }
                    });
                if hit.hovered() {
                    ui.painter().rect_stroke(
                        row_rect,
                        5,
                        Stroke::new(0.85_f32, p.border_for(hue)),
                        egui::StrokeKind::Inside,
                    );
                }
                if hit.clicked() {
                    *focus = Focus::Persona(person.id.clone());
                }
            }
        });

        if !scope.non_active_persona_indices.is_empty() {
            ui.add_space(4.0_f32);
            paint_non_active_personas_card(
                ui,
                view,
                &scope.non_active_persona_indices,
                scoped_waiting_or_stopped,
                scope.scoped_stopped,
                dock_action,
                focus,
                actions,
                p,
            );
        } else if let Some((dock_label, dock_tip)) = dock_action {
            ui.add_space(3.0_f32);
            if compact_action_button(ui, dock_label, TEAL, true)
                .on_hover_text(dock_tip)
                .clicked()
            {
                actions.push(Action::OpenMindStream);
            }
        }
    } else if scope.scoped_persona_indices.is_empty() {
        editorial_card(ui, None, |ui| {
            let msg = if view.scope_work.is_some() {
                "No personas on this work yet."
            } else {
                "No personas in this workspace yet."
            };
            ui.label(RichText::new(msg).size(12.0_f32).color(p.muted));
        });
    } else {
        paint_non_active_personas_card(
            ui,
            view,
            &scope.scoped_persona_indices,
            scoped_waiting_or_stopped,
            scope.scoped_stopped,
            dock_action,
            focus,
            actions,
            p,
        );
    }

    // Active Delegated Workcells summary strip (ACP agent + resolved model + owner persona)
    if !model.active_workcells.is_empty() {
        let active_wcs: Vec<&WorkcellSummary> = model
            .active_workcells
            .iter()
            .filter(|wc| view.scope_work.is_none_or(|wid| wc.work == wid))
            .collect();
        if !active_wcs.is_empty() {
            overview_section_with_meta(
                ui,
                "Delegated workcells",
                Some(&format!("{} active", active_wcs.len())),
            );
            editorial_card(ui, Some(TEAL), |ui| {
                ui.spacing_mut().item_spacing.y = 3.0_f32;
                for (idx, wc) in active_wcs.iter().enumerate() {
                    if idx > 0 {
                        hairline_divider(ui);
                    }
                    let owner = workcell_owner_persona(model, wc, view.scope_work);
                    let owner_label = owner
                        .map(|o| o.label.as_str())
                        .or_else(|| non_empty(&wc.actor).map(|a| model.label(a)));
                    let st_tone = workcell_status_tone(wc, p);
                    let surface = workcell_surface_name(wc);
                    let status_lbl = non_empty(&wc.status)
                        .map(humanize_token)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "Active".to_owned());

                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(5.0_f32, 2.5_f32);
                        let (dot_r, _) =
                            ui.allocate_exact_size(vec2(8.0_f32, 14.0_f32), Sense::hover());
                        let dot_col = p.ink(st_tone);
                        ui.painter().circle_filled(
                            dot_r.center(),
                            3.6_f32,
                            dot_col.gamma_multiply(0.24_f32),
                        );
                        ui.painter().circle_filled(dot_r.center(), 2.2_f32, dot_col);

                        ui.add(
                            egui::Label::new(
                                design::semibold(surface, 11.8_f32).color(p.ink(TEAL)),
                            )
                            .selectable(false),
                        )
                        .on_hover_text(workcell_hover_tooltip(wc, owner_label));

                        if let Some(dm) = wc.display_model().and_then(non_empty) {
                            paint_model_chip_raw(ui, dm, TEAL)
                                .on_hover_text(workcell_hover_tooltip(wc, owner_label));
                        } else {
                            mono_badge(ui, &status_lbl, st_tone);
                        }

                        if let Some(own) = owner {
                            let own_hue = view.color(&own.id);
                            let own_resp = ui
                                .add(
                                    egui::Label::new(
                                        design::medium(
                                            format!("· {}", own.label),
                                            11.5_f32,
                                        )
                                        .color(p.ink(own_hue)),
                                    )
                                    .selectable(false)
                                    .sense(Sense::click()),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(format!(
                                    "Owner: {}\nClick to inspect persona",
                                    own.label
                                ));
                            if own_resp.clicked() {
                                *focus = Focus::Persona(own.id.clone());
                            }
                        } else if let Some(lbl) = owner_label {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("· {lbl}"))
                                        .size(11.5_f32)
                                        .color(p.muted),
                                )
                                .selectable(false),
                            );
                        }
                    });
                    if let Some(title) = wc.brief_title.as_deref().and_then(non_empty) {
                        let ex = document::excerpt(title, 108);
                        ui.add(
                            egui::Label::new(RichText::new(ex).size(11.0_f32).color(p.muted))
                                .wrap()
                                .selectable(false),
                        )
                        .on_hover_text(workcell_hover_tooltip(wc, owner_label));
                    }
                }
            });
        }
    }

    // Compact Live Compass / VAD Divergence Strip (only when >=2 scoped personas carry VAD
    // telemetry — gives high-value ensemble emotional spread without duplicating Stage cards).
    let vad_points: Vec<(&PersonaNow, [f32; 3])> = scope
        .scoped_persona_indices
        .iter()
        .filter_map(|&idx| model.personas.get(idx))
        .map(|base| model.persona_for_scope(&base.id, view.scope_work).unwrap_or(base))
        .filter_map(|person| {
            let vad = person.vad?;
            let finite = vad.iter().all(|v| v.is_finite());
            let non_zero = vad.iter().any(|v| v.abs() > 0.01_f32);
            (finite && non_zero).then_some((person, vad))
        })
        .collect();
    if vad_points.len() >= 2 {
        overview_section_with_meta(
            ui,
            "Ensemble compass · VAD spread",
            Some(&format!("{} minds", vad_points.len())),
        );
        editorial_card(ui, None, |ui| {
            ui.spacing_mut().item_spacing.y = 4.0_f32;
            const AXES: [(&str, usize); 3] = [("Valence", 0), ("Arousal", 1), ("Dominance", 2)];
            for (axis_lbl, axis_idx) in AXES {
                let mut min_v = 1.0_f32;
                let mut max_v = -1.0_f32;
                for &(_, vad) in &vad_points {
                    let v = vad[axis_idx].clamp(-1.0_f32, 1.0_f32);
                    min_v = min_v.min(v);
                    max_v = max_v.max(v);
                }
                let spread = (max_v - min_v).max(0.0_f32);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                    let lbl_w = 56.0_f32;
                    let (lr, _) =
                        ui.allocate_exact_size(vec2(lbl_w, 13.0_f32), Sense::hover());
                    let lg = egui::WidgetText::from(
                        RichText::new(axis_lbl)
                            .monospace()
                            .size(9.5_f32)
                            .color(p.muted),
                    )
                    .into_galley(
                        ui,
                        Some(egui::TextWrapMode::Truncate),
                        lbl_w,
                        egui::TextStyle::Small,
                    );
                    ui.painter().galley(
                        pos2(lr.left(), lr.center().y - lg.size().y * 0.5_f32),
                        lg,
                        p.muted,
                    );
                    let rail_w = (ui.available_width() - 34.0_f32).max(48.0_f32);
                    let (rail_rect, rail_resp) =
                        ui.allocate_exact_size(vec2(rail_w, 13.0_f32), Sense::hover());
                    let painter = ui.painter();
                    let cy = rail_rect.center().y;
                    let track = egui::Rect::from_min_max(
                        pos2(rail_rect.left(), cy - 2.0_f32),
                        pos2(rail_rect.right(), cy + 2.0_f32),
                    );
                    painter.rect_filled(track, 2.0_f32, p.plinth);
                    painter.line_segment(
                        [
                            pos2(rail_rect.center().x, cy - 4.0_f32),
                            pos2(rail_rect.center().x, cy + 4.0_f32),
                        ],
                        Stroke::new(
                            0.8_f32,
                            if dark {
                                p.hairline
                            } else {
                                p.muted.gamma_multiply(0.65_f32)
                            },
                        ),
                    );
                    let x_for = |val: f32| -> f32 {
                        let t = (val.clamp(-1.0_f32, 1.0_f32) + 1.0_f32) * 0.5_f32;
                        rail_rect.left() + 4.0_f32 + t * (rail_rect.width() - 8.0_f32).max(1.0_f32)
                    };
                    if spread > 0.04_f32 {
                        let span_rect = egui::Rect::from_min_max(
                            pos2(x_for(min_v), cy - 1.5_f32),
                            pos2(x_for(max_v), cy + 1.5_f32),
                        );
                        painter.rect_filled(
                            span_rect,
                            1.5_f32,
                            p.accent.gamma_multiply(if dark { 0.30_f32 } else { 0.24_f32 }),
                        );
                    }
                    for &(person, vad) in &vad_points {
                        let dot_x = x_for(vad[axis_idx]);
                        let dot_col = p.ink(view.color(&person.id));
                        painter.circle_filled(pos2(dot_x, cy), 3.4_f32, p.panel);
                        painter.circle_filled(pos2(dot_x, cy), 2.5_f32, dot_col);
                    }
                    rail_resp.on_hover_ui(|ui| {
                        ui.label(format!("{axis_lbl} spread Δ {spread:.2}"));
                        for &(person, vad) in &vad_points {
                            ui.label(format!("{} · {:+.2}", person.label, vad[axis_idx]));
                        }
                    });
                    ui.label(
                        RichText::new(format!("Δ{spread:.1}"))
                            .monospace()
                            .size(9.5_f32)
                            .color(p.muted_subtle()),
                    );
                });
            }
        });
    }

    // Replies to You (surfaced directly under Live Roster / Compass above MESSAGE THE TEAM)
    let human_reply_seqs: &[i64] = match view.scope_work {
        Some(wid) => model
            .recent_human_replies_by_work
            .get(wid)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        None => model.recent_human_replies.as_slice(),
    };
    let human_replies: Vec<&Entry> = human_reply_seqs
        .iter()
        .filter_map(|&seq| model.entry(seq))
        .filter(|e| !e.is_quiet())
        .take(3)
        .collect();
    if !human_replies.is_empty() {
        let reply_meta = if human_reply_seqs.len() > human_replies.len() {
            format!("newest {} of {}", human_replies.len(), human_reply_seqs.len())
        } else {
            count_label(human_replies.len(), "reply", "replies")
        };
        overview_section_with_meta(ui, "Replies to you", Some(&reply_meta));
        editorial_card(ui, Some(p.accent), |ui| {
            for (idx, e) in human_replies.iter().enumerate() {
                if idx > 0 {
                    hairline_divider(ui);
                }
                let inner = ui.vertical(|ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(5.0_f32, 2.0_f32);
                        if e.created > 0 {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(clock(e.created))
                                        .monospace()
                                        .size(10.5_f32)
                                        .color(p.muted),
                                )
                                .selectable(false),
                            );
                        }
                        ui.add(
                            egui::Label::new(
                                design::semibold(model.label(&e.actor), 12.0_f32)
                                    .color(p.ink(view.color(&e.actor))),
                            )
                            .selectable(false),
                        );
                        micro_source_tag(ui, "→ YOU", p.accent);
                    });
                    let src = non_empty(&e.full_text).unwrap_or(&e.summary);
                    let (clean_rep, had_noise) = sanitize_diagnostic_text(src);
                    let rep_src = if had_noise && !clean_rep.is_empty() {
                        clean_rep.as_str()
                    } else {
                        src
                    };
                    let rep_excerpt = document::excerpt(rep_src, 220);
                    ui.add(
                        egui::Label::new(RichText::new(rep_excerpt).size(12.2_f32).color(p.text))
                            .wrap()
                            .selectable(false),
                    );
                });
                let rect = inner.response.rect.expand2(vec2(3.0_f32, 2.0_f32));
                let resp = ui
                    .interact(
                        rect,
                        ui.make_persistent_id(("overview-human-reply", e.seq)),
                        Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Click to read full reply");
                if resp.hovered() {
                    ui.painter().rect_stroke(
                        rect,
                        5,
                        Stroke::new(0.85_f32, p.accent),
                        egui::StrokeKind::Inside,
                    );
                }
                if resp.clicked() {
                    *focus = Focus::Event(e.seq);
                }
            }
        });
    }

    // Latest Deliveries (promoted cleanly right below Replies to You when deliverables exist)
    if !scope.scoped_delivery_indices.is_empty() {
        let deliveries_meta = format!("{} total", scope.scoped_delivery_indices.len());
        overview_section_with_meta(ui, "Latest deliveries", Some(&deliveries_meta));
        for &d_idx in scope.scoped_delivery_indices.iter().take(5) {
            if let Some(d) = model.deliveries.get(d_idx) {
                delivery_card(ui, view, &d.reference, focus, true);
            }
        }
        if secondary_link(ui, "Delivery desk & export ↗").clicked() {
            actions.push(Action::OpenTool(Tool::Delivery));
        }
    }

    // Latest Visual Changes (newest 2–3 collapsed visual deltas across workspace)
    paint_overview_latest_deltas(ui, view, state, ledger, delta_service, delta_view, actions, p, dark);

    // Latest Team Dialogue (peer-to-peer messages only; excludes `→ You` replies
    // already displayed directly above in `REPLIES TO YOU`)
    let dialogue: Vec<&Entry> = scope
        .peer_dialogue_seqs
        .iter()
        .filter_map(|&seq| model.entry(seq))
        .collect();
    if !dialogue.is_empty() || human_replies.is_empty() {
        let dialogue_meta = (!dialogue.is_empty()).then(|| format!("newest {}", dialogue.len()));
        overview_section_with_meta(ui, "Latest team dialogue", dialogue_meta.as_deref());
        if dialogue.is_empty() {
            editorial_card(ui, None, |ui| {
                let msg = if view.scope_work.is_some() {
                    "No peer-to-peer messages on this work yet."
                } else {
                    "No peer-to-peer team dialogue yet."
                };
                ui.label(RichText::new(msg).size(12.0_f32).color(p.muted));
            });
        } else {
            editorial_card(ui, None, |ui| {
                for (idx, e) in dialogue.iter().enumerate() {
                    if idx > 0 {
                        hairline_divider(ui);
                    }
                    let inner = ui.vertical(|ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(5.0_f32, 2.0_f32);
                            if e.created > 0 {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(clock(e.created))
                                            .monospace()
                                            .size(10.5_f32)
                                            .color(p.muted),
                                    )
                                    .selectable(false),
                                );
                            }
                            ui.add(
                                egui::Label::new(
                                    design::semibold(model.label(&e.actor), 12.0_f32)
                                        .color(p.ink(view.color(&e.actor))),
                                )
                                .selectable(false),
                            );
                            if !e.target.is_empty() && e.target != e.actor {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new("→").size(11.0_f32).color(p.muted),
                                    )
                                    .selectable(false),
                                );
                                let target_col = if model.persona(&e.target).is_some() {
                                    p.ink(view.color(&e.target))
                                } else {
                                    p.muted
                                };
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(model.label(&e.target))
                                            .size(12.0_f32)
                                            .color(target_col),
                                    )
                                    .selectable(false),
                                );
                            }
                            if let Some((tag, tone)) = entry_semantic_micro_tag(e, p) {
                                micro_source_tag(ui, tag, tone);
                            }
                        });
                        let (clean_dlg, had_noise) = sanitize_diagnostic_text(&e.summary);
                        let dlg_src = if had_noise && !clean_dlg.is_empty() {
                            clean_dlg.as_str()
                        } else {
                            e.summary.as_str()
                        };
                        let dlg_excerpt = document::excerpt(dlg_src, 160);
                        ui.add(
                            egui::Label::new(
                                RichText::new(dlg_excerpt).size(12.0_f32).color(p.text),
                            )
                            .wrap()
                            .selectable(false),
                        );
                    });
                    let rect = inner.response.rect.expand2(vec2(3.0_f32, 2.0_f32));
                    let resp = ui
                        .interact(
                            rect,
                            ui.make_persistent_id(("overview-dialogue", e.seq)),
                            Sense::click(),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    if resp.hovered() {
                        ui.painter().rect_stroke(
                            rect,
                            5,
                            Stroke::new(0.85_f32, p.border),
                            egui::StrokeKind::Inside,
                        );
                    }
                    if resp.clicked() {
                        *focus = Focus::Event(e.seq);
                    }
                }
            });
        }
    }

    // Team Agreements (active scoped work or open works with active agreements)
    if !scope.agreement_work_indices.is_empty() {
        let agreement_works: Vec<&WorkNode> = scope
            .agreement_work_indices
            .iter()
            .filter_map(|&idx| model.works.get(idx))
            .collect();
        if !agreement_works.is_empty() {
            paint_team_agreements_section(ui, view, &agreement_works, 5, actions);
        }
    }

    // Open Work (with Recent Dissolved Work fallback when none are open)
    overview_section_with_meta(
        ui,
        "Open work",
        (!scope.open_work_indices.is_empty())
            .then(|| format!("{}", scope.open_work_indices.len()))
            .as_deref(),
    );
    if scope.open_work_indices.is_empty() {
        editorial_card(ui, None, |ui| {
            let msg = if view.scope_work.is_some() {
                "No open work in this scope."
            } else {
                "No open work right now."
            };
            ui.label(RichText::new(msg).size(12.0_f32).color(p.muted));
            ui.add_space(6.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                if theme::primary_btn(ui, "+ New brief").clicked() {
                    actions.push(Action::NewBrief);
                }
                if theme::tinted_btn(ui, "+ Evening Tea", p.amber).clicked() {
                    actions.push(Action::NewConversation);
                }
            });
        });
        if !scope.dissolved_work_indices.is_empty() {
            overview_section_with_meta(
                ui,
                "Recent dissolved work",
                Some(&format!("{}", scope.dissolved_work_indices.len())),
            );
            for &w_idx in scope.dissolved_work_indices.iter().take(6) {
                if let Some(w) = model.works.get(w_idx) {
                    overview_work_card(ui, w, focus, p);
                }
            }
            if scope.dissolved_work_indices.len() > 6 {
                let rem = scope.dissolved_work_indices.len() - 6;
                ui.label(
                    RichText::new(format!(
                        "+{rem} more dissolved {}",
                        if rem == 1 { "work" } else { "works" }
                    ))
                    .size(11.0_f32)
                    .color(p.muted),
                );
            }
        }
    } else {
        for &w_idx in &scope.open_work_indices {
            if let Some(w) = model.works.get(w_idx) {
                overview_work_card(ui, w, focus, p);
            }
        }
    }

    // Latest Deliveries (empty state stays calm at bottom when no formal deliveries exist yet;
    // skipped for Evening Tea rooms where formal deliveries are not expected)
    if scope.scoped_delivery_indices.is_empty() && !scope.scoped_social_only {
        overview_section_with_meta(ui, "Latest deliveries", None);
        let scoped_rev_count = match view.scope_work {
            Some(wid) => ledger.work_revision_count(wid),
            None => ledger.revisions.len(),
        };
        editorial_card(ui, None, |ui| {
            ui.label(
                RichText::new("No deliveries yet.")
                    .size(12.0_f32)
                    .color(p.muted),
            );
            if scoped_rev_count > 0 {
                ui.add_space(4.0_f32);
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "{} in-progress workspace {} — see Latest visual changes or Files.",
                            scoped_rev_count,
                            if scoped_rev_count == 1 { "edit" } else { "edits" }
                        ))
                        .size(11.2_f32)
                        .color(p.muted),
                    )
                    .wrap(),
                );
                ui.add_space(4.0_f32);
                if secondary_link(ui, "Open Files ↗").clicked() {
                    actions.push(Action::OpenTool(Tool::Artifacts));
                }
            }
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_non_active_personas_card(
    ui: &mut Ui,
    view: &View,
    persona_indices: &[usize],
    scoped_waiting_or_stopped: usize,
    scoped_stopped: usize,
    dock_action: Option<(&'static str, &'static str)>,
    focus: &mut Focus,
    actions: &mut Actions,
    p: theme::Palette,
) {
    let model = view.model;
    let dark = palette_is_dark(p);
    let mut pause_reason_counts: BTreeMap<String, (&str, usize)> = BTreeMap::new();
    for &p_idx in persona_indices {
        let Some(base) = model.personas.get(p_idx) else {
            continue;
        };
        let person = model.persona_for_scope(&base.id, view.scope_work).unwrap_or(base);
        if person.state == NowState::Paused {
            if let Some(raw) = person
                .pause_reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let key = raw.to_ascii_lowercase();
                let entry = pause_reason_counts.entry(key).or_insert((raw, 0));
                entry.1 += 1;
            }
        }
    }
    let shared_pause_reason: Option<&str> = pause_reason_counts
        .values()
        .filter(|(_, count)| *count >= 2)
        .max_by_key(|(_, count)| *count)
        .map(|(raw, _)| *raw);

    editorial_card(ui, None, |ui| {
        if let Some(shared_raw) = shared_pause_reason {
            let (clean_shared, _) = sanitize_diagnostic_text(shared_raw);
            let shared_src = if clean_shared.is_empty() {
                shared_raw
            } else {
                clean_shared.as_str()
            };
            let shared_excerpt = document::excerpt(shared_src, 120);
            let fill = p
                .canvas
                .lerp_to_gamma(p.amber, if dark { 0.085_f32 } else { 0.05_f32 });
            let ink = p.ink_on(p.amber, fill);
            let note_resp = egui::Frame::new()
                .fill(fill)
                .stroke(Stroke::NONE)
                .corner_radius(4)
                .inner_margin(egui::Margin {
                    left: 9,
                    right: 7,
                    top: 2,
                    bottom: 2,
                })
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().interact_size.y = 16.0_f32;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0_f32;
                        ui.add(
                            egui::Label::new(
                                design::mono_bold("PAUSED", 9.2_f32)
                                    .extra_letter_spacing(0.6_f32)
                                    .color(ink),
                            )
                            .selectable(false),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new("·").size(10.5_f32).color(p.muted_subtle()),
                            )
                            .selectable(false),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(&shared_excerpt)
                                    .size(11.0_f32)
                                    .color(p.text),
                            )
                            .truncate()
                            .selectable(false),
                        );
                    });
                })
                .response;
            let r = note_resp.rect;
            let spine = egui::Rect::from_min_max(
                pos2(r.left() + 1.0_f32, r.top() + 2.0_f32),
                pos2(r.left() + 3.0_f32, r.bottom() - 2.0_f32),
            );
            ui.painter()
                .rect_filled(spine, egui::CornerRadius::same(1), ink);
            if shared_raw != shared_excerpt {
                note_resp.on_hover_text(shared_raw);
            }
        }

        let mut shown = 0usize;
        for &p_idx in persona_indices {
            let Some(base) = model.personas.get(p_idx) else {
                continue;
            };
            let person = model.persona_for_scope(&base.id, view.scope_work).unwrap_or(base);
            if shown > 0 {
                hairline_divider(ui);
            }
            let tone = state_color(person.state, p);
            let matches_shared = |text: &str| {
                shared_pause_reason.is_some_and(|shared| text.eq_ignore_ascii_case(shared))
            };
            let reason = person
                .pause_reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !matches_shared(s))
                .or_else(|| {
                    person
                        .waiting_on
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !matches_shared(s))
                })
                .or_else(|| {
                    let d = person.doing.trim();
                    (!d.is_empty() && !matches_shared(d)).then_some(d)
                })
                .or_else(|| {
                    person
                        .stance
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !matches_shared(s))
                })
                .unwrap_or(match person.state {
                    NowState::Retired => "Retired",
                    NowState::Paused => "Paused",
                    NowState::Canceled => "Canceled",
                    _ => "Idle",
                });
            let (clean_reason, _) = sanitize_diagnostic_text(reason);
            let reason_src = if clean_reason.is_empty() {
                reason
            } else {
                clean_reason.as_str()
            };
            let reason_excerpt = document::excerpt(reason_src, 128);
            let primary_model = person
                .active_call_model
                .as_deref()
                .and_then(non_empty)
                .or_else(|| non_empty(&person.model));
            let roster_workcell = person
                .active_workcell
                .as_ref()
                .or(person.recent_workcell.as_ref());
            let inner = ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                let (sigil_rect, _) =
                    ui.allocate_exact_size(vec2(22.0_f32, 22.0_f32), Sense::hover());
                view.paint_sigil(ui, sigil_rect, &person.id);
                ui.vertical(|ui| {
                    let col_w = ui
                        .available_width()
                        .min((ui.clip_rect().right() - ui.cursor().left()).max(40.0_f32))
                        .max(40.0_f32);
                    ui.set_width(col_w);
                    ui.set_max_width(col_w);
                    ui.spacing_mut().item_spacing.y = 2.5_f32;
                    ui.spacing_mut().interact_size.y = 20.0_f32;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(5.0_f32, 2.5_f32);
                        ui.add(
                            egui::Label::new(
                                design::semibold(&person.label, 12.5_f32)
                                    .color(p.ink(view.color(&person.id))),
                            )
                            .selectable(false),
                        );
                        if person.epoch == 0 {
                            mono_badge(ui, "E0", p.amber);
                        }
                        if person.state == NowState::Retired {
                            let label =
                                format!("{} {}", person.state.icon(), person.state.label());
                            status_pill(ui, &label, tone, false);
                        } else {
                            status_pill(ui, person.state.label(), tone, false);
                        }
                    });
                    if primary_model.is_some() || roster_workcell.is_some() {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(4.0_f32, 2.5_f32);
                            if let Some(raw_model) = primary_model {
                                paint_model_chip(
                                    ui,
                                    raw_model,
                                    non_empty(&person.provider_route),
                                    p.muted,
                                );
                            }
                            if let Some(wc) = roster_workcell {
                                paint_workcell_badge_chip(ui, wc, Some(&person.label), p);
                            }
                        });
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(&reason_excerpt).size(11.5_f32).color(p.muted),
                        )
                        .wrap()
                        .selectable(false),
                    );
                });
            });
            let rect = inner.response.rect.expand2(vec2(3.0_f32, 2.0_f32));
            let mut resp = ui
                .interact(
                    rect,
                    ui.make_persistent_id(("overview-waiting", &person.id)),
                    Sense::click(),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            let state_tip = person.state.tooltip();
            let has_reason_tip = !reason_src.is_empty()
                && !reason_src.eq_ignore_ascii_case(person.state.label());
            if state_tip.is_some() || has_reason_tip {
                resp = resp.on_hover_ui(|ui| {
                    ui.label(format!("{} · {}", person.label, person.state.label()));
                    if has_reason_tip {
                        ui.weak(document::excerpt(reason_src, 220));
                    }
                    if let Some(tip) = state_tip {
                        ui.weak(tip);
                    }
                });
            }
            if resp.hovered() {
                ui.painter().rect_stroke(
                    rect,
                    5,
                    Stroke::new(0.85_f32, p.border),
                    egui::StrokeKind::Inside,
                );
            }
            if resp.clicked() {
                *focus = Focus::Persona(person.id.clone());
            }
            shown += 1;
        }
        if scoped_waiting_or_stopped > 0 {
            let wake_label = if scoped_stopped > 0 {
                "Wake / Resume team"
            } else {
                "Wake waiting team"
            };
            ui.add_space(5.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0_f32, 4.0_f32);
                if compact_action_button(ui, wake_label, TEAL, !view.busy).clicked() {
                    actions.push(Action::ResumeAll);
                }
                if let Some((dock_label, dock_tip)) = dock_action {
                    if secondary_link(ui, dock_label).on_hover_text(dock_tip).clicked() {
                        actions.push(Action::OpenMindStream);
                    }
                }
            });
        } else if let Some((dock_label, dock_tip)) = dock_action {
            ui.add_space(3.0_f32);
            if secondary_link(ui, dock_label).on_hover_text(dock_tip).clicked() {
                actions.push(Action::OpenMindStream);
            }
        }
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OverviewChangeSourceTag {
    Shared,
    Asset,
    SharedAndAsset,
}

impl OverviewChangeSourceTag {
    fn from_source(source: &RevisionSource) -> Self {
        match source {
            RevisionSource::Workspace { .. } => Self::Shared,
            RevisionSource::Asset { .. } => Self::Asset,
        }
    }
}

fn overview_revision_stem_key(rev: &FileRevision) -> String {
    let short = rev.short_name();
    let stem = Path::new(short)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(short);
    stem.to_ascii_lowercase()
}

fn norm_overview_file_key(rev: &FileRevision) -> String {
    let trimmed = rev
        .current
        .path
        .trim()
        .trim_start_matches("./")
        .trim_start_matches('/');
    if !trimmed.is_empty() {
        trimmed.to_ascii_lowercase()
    } else {
        rev.short_name().to_ascii_lowercase()
    }
}

fn overview_rev_range_badge(
    oldest: &FileRevision,
    latest: &FileRevision,
    edit_count: usize,
) -> String {
    if edit_count <= 1 {
        return latest.rev_badge();
    }
    match (&oldest.source, &latest.source) {
        (
            RevisionSource::Asset {
                asset_id: old_id,
                revision: old_r,
                ..
            },
            RevisionSource::Asset {
                asset_id: new_id,
                revision: new_r,
                ..
            },
        ) if old_id == new_id => {
            let from_r = if *old_r <= 1 {
                *old_r
            } else {
                oldest
                    .previous
                    .as_ref()
                    .and_then(|p| p.reference.strip_prefix("asset:"))
                    .and_then(|rest| rest.rsplit_once('@'))
                    .filter(|(id, _)| *id == old_id.as_str())
                    .and_then(|(_, rs)| rs.parse::<i64>().ok())
                    .unwrap_or(*old_r)
            };
            if from_r < *new_r {
                format!("v{from_r}→v{new_r}")
            } else {
                format!("v{new_r}")
            }
        }
        (
            RevisionSource::Workspace { path_rev: old_r, .. },
            RevisionSource::Workspace { path_rev: new_r, .. },
        ) if *old_r > 0 && *new_r > *old_r => format!("v{old_r}→v{new_r}"),
        _ => latest.rev_badge(),
    }
}

/// Collapse Shared+Asset duplicate pairs and roll up consecutive edits of the
/// same normalized file path into the top `max_files` distinct files.
fn group_overview_latest_changes(
    raw_revs: &[&FileRevision],
    max_files: usize,
) -> (Vec<OverviewDeltaGroup>, usize, bool) {
    let mut cards: Vec<(&FileRevision, Option<u64>, OverviewChangeSourceTag)> =
        Vec::with_capacity(raw_revs.len());
    let mut open_single_idx: BTreeMap<(String, String, String), usize> = BTreeMap::new();
    let mut merged_pairs: usize = 0;

    for &rev in raw_revs {
        let incoming_tag = OverviewChangeSourceTag::from_source(&rev.source);
        let digest = rev.current.blob_digest.trim();
        let key = if !digest.is_empty() {
            Some((
                rev.persona_id.trim().to_owned(),
                digest.to_ascii_lowercase(),
                overview_revision_stem_key(rev),
            ))
        } else {
            None
        };

        if let Some(ref k) = key {
            if let Some(&idx) = open_single_idx.get(k) {
                let existing_tag = cards[idx].2;
                if existing_tag != incoming_tag
                    && existing_tag != OverviewChangeSourceTag::SharedAndAsset
                {
                    let existing_rev = cards[idx].0;
                    let existing_has_ext = !existing_rev.ext().is_empty();
                    let incoming_has_ext = !rev.ext().is_empty();
                    let choose_incoming = match (&existing_rev.source, &rev.source) {
                        (RevisionSource::Workspace { .. }, RevisionSource::Asset { .. }) => {
                            (incoming_has_ext || !existing_has_ext)
                                && (rev.previous.is_some() || existing_rev.previous.is_none())
                        }
                        (RevisionSource::Asset { .. }, RevisionSource::Workspace { .. }) => {
                            (incoming_has_ext && !existing_has_ext)
                                || (rev.previous.is_some() && existing_rev.previous.is_none())
                        }
                        _ => false,
                    };
                    if choose_incoming {
                        cards[idx].1 = Some(existing_rev.id);
                        cards[idx].0 = rev;
                    } else {
                        cards[idx].1 = Some(rev.id);
                    }
                    cards[idx].2 = OverviewChangeSourceTag::SharedAndAsset;
                    open_single_idx.remove(k);
                    merged_pairs = merged_pairs.saturating_add(1);
                    continue;
                }
            }
        }

        let idx = cards.len();
        cards.push((rev, None, incoming_tag));
        if let Some(k) = key {
            open_single_idx.entry(k).or_insert(idx);
        }
    }

    let mut seen_shared = false;
    let mut seen_asset = false;
    for &(_, _, tag) in &cards {
        match tag {
            OverviewChangeSourceTag::Shared => seen_shared = true,
            OverviewChangeSourceTag::Asset => seen_asset = true,
            OverviewChangeSourceTag::SharedAndAsset => {
                seen_shared = true;
                seen_asset = true;
            }
        }
    }
    let has_mixed_sources = seen_shared && seen_asset;

    struct PendingGroup<'a> {
        latest: &'a FileRevision,
        paired_id: Option<u64>,
        oldest: &'a FileRevision,
        edit_count: usize,
    }
    let mut pending: Vec<PendingGroup<'_>> = Vec::with_capacity(max_files);
    let mut by_path: BTreeMap<String, usize> = BTreeMap::new();
    for (rev, paired_id, _) in cards {
        let path_key = norm_overview_file_key(rev);
        if let Some(&g_idx) = by_path.get(&path_key) {
            pending[g_idx].edit_count = pending[g_idx].edit_count.saturating_add(1);
            pending[g_idx].oldest = rev;
        } else if pending.len() < max_files {
            let g_idx = pending.len();
            by_path.insert(path_key, g_idx);
            pending.push(PendingGroup {
                latest: rev,
                paired_id,
                oldest: rev,
                edit_count: 1,
            });
        }
    }

    let groups = pending
        .into_iter()
        .map(|g| OverviewDeltaGroup {
            latest_rev_id: g.latest.id,
            paired_rev_id: g.paired_id,
            edit_count: g.edit_count,
            rev_range: overview_rev_range_badge(g.oldest, g.latest, g.edit_count),
        })
        .collect();
    (groups, merged_pairs, has_mixed_sources)
}

fn delta_has_real_visual_media(delta: Option<&DeltaResult>) -> bool {
    crate::desktop::delta::ui::is_visual_delta(delta)
}

enum OverviewDeltaStat {
    Lines { added: usize, removed: usize },
    Single { text: String, tone: Color32 },
}

fn overview_delta_stat(
    rev: &FileRevision,
    delta: Option<&DeltaResult>,
    fmt_tag: &str,
    fmt_display: &str,
) -> Option<OverviewDeltaStat> {
    if let Some(res) = delta {
        match &res.visual {
            DeltaVisual::Document(d) if d.added_lines > 0 || d.removed_lines > 0 => {
                return Some(OverviewDeltaStat::Lines {
                    added: d.added_lines,
                    removed: d.removed_lines,
                });
            }
            DeltaVisual::Code(c) if c.added_lines > 0 || c.removed_lines > 0 => {
                return Some(OverviewDeltaStat::Lines {
                    added: c.added_lines,
                    removed: c.removed_lines,
                });
            }
            DeltaVisual::RichPreview(r) => {
                if let Some(c) = r.secondary_hunks.as_ref() {
                    if c.added_lines > 0 || c.removed_lines > 0 {
                        return Some(OverviewDeltaStat::Lines {
                            added: c.added_lines,
                            removed: c.removed_lines,
                        });
                    }
                }
            }
            _ => {}
        }
        if let Some((txt, col)) = res.chips.iter().find(|(t, _)| {
            let clean = t.trim();
            !clean.is_empty()
                && !clean.eq_ignore_ascii_case(fmt_tag)
                && !clean.eq_ignore_ascii_case(fmt_display)
        }) {
            return Some(OverviewDeltaStat::Single {
                text: txt.clone(),
                tone: *col,
            });
        }
    }
    rev.byte_delta().filter(|&b| b != 0).map(|bd| {
        if bd > 0 {
            OverviewDeltaStat::Single {
                text: format!("+{}", format_bytes(bd as u64)),
                tone: theme::GREEN,
            }
        } else {
            OverviewDeltaStat::Single {
                text: format!("−{}", format_bytes(bd.unsigned_abs())),
                tone: CORAL,
            }
        }
    })
}

fn paint_overview_delta_stat(ui: &mut Ui, stat: &OverviewDeltaStat, p: theme::Palette) {
    match stat {
        OverviewDeltaStat::Lines { added, removed } => {
            let mut job = egui::text::LayoutJob::default();
            if *added > 0 {
                job.append(
                    &format!("+{added}"),
                    0.0_f32,
                    egui::TextFormat {
                        font_id: FontId::monospace(9.8_f32),
                        color: p.ink(theme::GREEN),
                        ..Default::default()
                    },
                );
            }
            if *added > 0 && *removed > 0 {
                job.append(
                    " ",
                    0.0_f32,
                    egui::TextFormat {
                        font_id: FontId::monospace(9.8_f32),
                        color: p.muted,
                        ..Default::default()
                    },
                );
            }
            if *removed > 0 {
                job.append(
                    &format!("−{removed}"),
                    0.0_f32,
                    egui::TextFormat {
                        font_id: FontId::monospace(9.8_f32),
                        color: p.ink(CORAL),
                        ..Default::default()
                    },
                );
            }
            ui.add(egui::Label::new(job).wrap_mode(egui::TextWrapMode::Extend).selectable(false));
        }
        OverviewDeltaStat::Single { text, tone } => {
            ui.add(
                egui::Label::new(
                    RichText::new(text)
                        .monospace()
                        .size(9.8_f32)
                        .color(p.ink(*tone)),
                )
                .wrap_mode(egui::TextWrapMode::Extend)
                .selectable(false),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_overview_latest_deltas(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    delta_view: &mut StageDeltaView,
    actions: &mut Actions,
    p: theme::Palette,
    dark: bool,
) {
    let scoped_rev_count = match view.scope_work {
        Some(wid) => ledger.work_revision_count(wid),
        None => ledger.revisions.len(),
    };
    if scoped_rev_count == 0 {
        return;
    }

    let cache_hit = state.overview_deltas_cache.as_ref().is_some_and(|c| {
        c.ledger_gen == ledger.generation
            && c.revisions_len == ledger.revisions.len()
            && c.scope_work.as_deref() == view.scope_work
    });
    if !cache_hit {
        let raw_latest_revs: Vec<&FileRevision> = match view.scope_work {
            Some(wid) => ledger.latest_for_work(wid, 96),
            None => ledger.latest_revisions(96),
        };
        let (groups, merged_pairs, has_mixed_sources) =
            group_overview_latest_changes(&raw_latest_revs, 3);
        let total_changes = scoped_rev_count
            .saturating_sub(merged_pairs)
            .max(groups.len());
        state.overview_deltas_cache = Some(OverviewDeltasCache {
            ledger_gen: ledger.generation,
            revisions_len: ledger.revisions.len(),
            scope_work: view.scope_work.map(str::to_owned),
            groups,
            total_changes,
            has_mixed_sources,
        });
    }
    let Some(cache) = state.overview_deltas_cache.as_ref() else {
        return;
    };
    let total_deltas = cache.total_changes;
    let has_mixed_sources = cache.has_mixed_sources;
    let latest_groups: Vec<(&FileRevision, Option<u64>, usize, String)> = cache
        .groups
        .iter()
        .filter_map(|g| {
            ledger
                .revision_by_id(g.latest_rev_id)
                .map(|rev| (rev, g.paired_rev_id, g.edit_count, g.rev_range.clone()))
        })
        .collect();
    if latest_groups.is_empty() {
        return;
    }
    ui.add_space(9.0_f32);
    egui::Sides::new().shrink_left().spacing(6.0_f32).show(
        ui,
        |ui| {
            design::quiet_section_label(ui, "Latest visual changes");
        },
        |ui| {
            ui.spacing_mut().item_spacing.x = 6.0_f32;
            if secondary_link(ui, "Files ↗")
                .on_hover_text("Browse all workspace files & artifacts")
                .clicked()
            {
                actions.push(Action::OpenTool(Tool::Artifacts));
            }
            ui.add(
                egui::Label::new(
                    RichText::new(format!("{total_deltas} total"))
                        .monospace()
                        .size(10.0_f32)
                        .color(p.muted_subtle()),
                )
                .wrap_mode(egui::TextWrapMode::Extend),
            );
        },
    );
    ui.add_space(3.0_f32);

    for (idx, (rev, paired_rev_id, edit_count, rev_range)) in latest_groups.into_iter().enumerate() {
        if idx > 0 {
            ui.add_space(2.0_f32);
        }
        let predicted = egui::Rect::from_min_size(
            ui.cursor().min,
            vec2(ui.available_width().max(120.0_f32), 54.0_f32),
        );
        let delta = if ui.is_rect_visible(predicted) {
            delta_service.get_or_request(rev.delta_key(), Priority::Visible)
        } else {
            delta_service.get(&rev.delta_key())
        };
        let has_real_visual = delta_has_real_visual_media(delta.as_deref());
        let media_opt =
            (!rev.current.media.trim().is_empty()).then_some(rev.current.media.as_str());
        let fmt_pres = delta
            .as_deref()
            .and_then(|d| d.visual.preview())
            .map(|pl| pl.probe.presentation)
            .unwrap_or_else(|| {
                crate::desktop::renderers::probe_path(&rev.current.path, media_opt)
            });
        let stat = overview_delta_stat(rev, delta.as_deref(), fmt_pres.tag, fmt_pres.display_name);
        let author_hue = view.color(&rev.persona_id);
        let author_name = view.model.label(&rev.persona_id);
        let (source_tag, source_tone) = revision_source_tag(rev, p);
        let raw_headline = delta_rev_headline(rev, delta.as_deref());
        let headline = if edit_count > 1 && raw_headline.trim().eq_ignore_ascii_case("unchanged") {
            let is_metadata = matches!(
                stat.as_ref(),
                Some(OverviewDeltaStat::Single { text, .. })
                    if text.trim().eq_ignore_ascii_case("metadata")
            ) || delta.as_deref().is_some_and(|d| {
                d.chips
                    .iter()
                    .any(|(t, _)| t.trim().eq_ignore_ascii_case("metadata"))
            });
            if is_metadata {
                format!("Metadata updated across {edit_count} revisions")
            } else {
                format!("Updated across {edit_count} revisions")
            }
        } else {
            raw_headline
        };
        let is_selected = delta_view.expanded
            && delta_view
                .selected_rev_id
                .is_some_and(|sid| sid == rev.id || paired_rev_id == Some(sid));
        let rev_summary_full = if edit_count > 1 {
            format!("{rev_range} · {edit_count} edits")
        } else {
            rev_range.clone()
        };

        let resp = clickable_card(ui, ("overview-delta", rev.id), None, is_selected, |ui| {
            if has_real_visual {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0_f32;
                    let (thumb_rect, _) =
                        ui.allocate_exact_size(vec2(66.0_f32, 44.0_f32), Sense::hover());
                    paint_delta_mini_thumb(
                        ui,
                        thumb_rect,
                        rev,
                        delta.as_deref(),
                        delta_service,
                        author_hue,
                        p,
                        dark,
                    );
                    ui.vertical(|ui| {
                        let col_w = ui.available_width().max(80.0_f32);
                        ui.set_width(col_w);
                        ui.spacing_mut().item_spacing.y = 2.0_f32;
                        let compact_rev = if edit_count > 1 && col_w < 200.0_f32 {
                            format!("{rev_range} · {edit_count}×")
                        } else {
                            rev_summary_full.clone()
                        };
                        egui::Sides::new()
                            .height(19.0_f32)
                            .spacing(5.0_f32)
                            .shrink_left()
                            .show(
                                ui,
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0_f32;
                                    micro_source_tag(ui, fmt_pres.tag, fmt_pres.color);
                                    ui.add(
                                        egui::Label::new(
                                            design::semibold(rev.short_name(), 12.0_f32)
                                                .color(p.text),
                                        )
                                        .truncate()
                                        .selectable(false),
                                    );
                                },
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&compact_rev)
                                                .monospace()
                                                .size(9.5_f32)
                                                .color(p.muted),
                                        )
                                        .wrap_mode(egui::TextWrapMode::Extend)
                                        .selectable(false),
                                    );
                                },
                            );
                        ui.add(
                            egui::Label::new(
                                RichText::new(&headline).size(11.0_f32).color(p.muted),
                            )
                            .truncate()
                            .selectable(false),
                        );
                        egui::Sides::new()
                            .height(18.0_f32)
                            .spacing(5.0_f32)
                            .shrink_left()
                            .show(
                                ui,
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0_f32;
                                    let dot_col = p.ink(author_hue);
                                    let (dot_r, _) = ui.allocate_exact_size(
                                        vec2(6.5_f32, 6.5_f32),
                                        Sense::hover(),
                                    );
                                    ui.painter().circle_filled(
                                        dot_r.center(),
                                        3.0_f32,
                                        dot_col.gamma_multiply(0.24_f32),
                                    );
                                    ui.painter().circle_filled(dot_r.center(), 1.9_f32, dot_col);
                                    ui.add(
                                        egui::Label::new(
                                            design::semibold(author_name, 10.5_f32).color(dot_col),
                                        )
                                        .truncate()
                                        .selectable(false),
                                    );
                                    if has_mixed_sources {
                                        micro_source_tag(ui, source_tag, source_tone);
                                    }
                                },
                                |ui| {
                                    if rev.created > 0 {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(clock(rev.created))
                                                    .monospace()
                                                    .size(9.5_f32)
                                                    .color(p.muted),
                                            )
                                            .wrap_mode(egui::TextWrapMode::Extend)
                                            .selectable(false),
                                        );
                                    }
                                },
                            );
                    });
                });
            } else {
                // Non-visual file: reclaim full width with crisp 3px format-color left spine
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0_f32;
                    ui.add_space(4.0_f32);
                    ui.vertical(|ui| {
                        let col_w = ui.available_width().max(80.0_f32);
                        ui.set_width(col_w);
                        ui.spacing_mut().item_spacing.y = 3.0_f32;

                        // Row 1: `[MD] rendering_architecture.md` + `v1→v3 · 3 edits` + `+111 −19`
                        let compact_rev = if edit_count > 1 && col_w < 290.0_f32 {
                            format!("{rev_range} · {edit_count}×")
                        } else {
                            rev_summary_full.clone()
                        };
                        egui::Sides::new()
                            .height(19.0_f32)
                            .spacing(6.0_f32)
                            .shrink_left()
                            .show(
                                ui,
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                                    micro_source_tag(ui, fmt_pres.tag, fmt_pres.color);
                                    ui.add(
                                        egui::Label::new(
                                            design::semibold(rev.short_name(), 12.0_f32)
                                                .color(p.text),
                                        )
                                        .truncate()
                                        .selectable(false),
                                    );
                                },
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                                    // Right-to-left order: `+111 −19` rightmost, `v1→v3` to its left
                                    if let Some(ref st) = stat {
                                        paint_overview_delta_stat(ui, st, p);
                                    }
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&compact_rev)
                                                .monospace()
                                                .size(9.5_f32)
                                                .color(p.muted),
                                        )
                                        .wrap_mode(egui::TextWrapMode::Extend)
                                        .selectable(false),
                                    );
                                },
                            );

                        // Row 2: real semantic headline + author dot + timestamp (+ source tag only if mixed)
                        let show_author_name = col_w >= 245.0_f32;
                        egui::Sides::new()
                            .height(18.0_f32)
                            .spacing(6.0_f32)
                            .shrink_left()
                            .show(
                                ui,
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&headline).size(11.0_f32).color(p.muted),
                                        )
                                        .truncate()
                                        .selectable(false),
                                    );
                                },
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0_f32;
                                    // Right-to-left order: timestamp rightmost, optional mixed source tag, author name, author dot
                                    if rev.created > 0 {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(clock(rev.created))
                                                    .monospace()
                                                    .size(9.5_f32)
                                                    .color(p.muted),
                                            )
                                            .wrap_mode(egui::TextWrapMode::Extend)
                                            .selectable(false),
                                        );
                                    }
                                    if has_mixed_sources {
                                        micro_source_tag(ui, source_tag, source_tone);
                                    }
                                    let dot_col = p.ink(author_hue);
                                    if show_author_name {
                                        ui.add(
                                            egui::Label::new(
                                                design::semibold(clip(author_name, 14), 10.5_f32)
                                                    .color(dot_col),
                                            )
                                            .wrap_mode(egui::TextWrapMode::Extend)
                                            .selectable(false),
                                        );
                                    }
                                    let (dot_r, _) = ui.allocate_exact_size(
                                        vec2(6.5_f32, 6.5_f32),
                                        Sense::hover(),
                                    );
                                    ui.painter().circle_filled(
                                        dot_r.center(),
                                        3.0_f32,
                                        dot_col.gamma_multiply(0.24_f32),
                                    );
                                    ui.painter().circle_filled(dot_r.center(), 1.9_f32, dot_col);
                                },
                            );
                    });
                });
            }
        });

        if !has_real_visual {
            let cr = resp.rect;
            let spine = egui::Rect::from_min_max(
                pos2(cr.left() + 1.5_f32, cr.top() + 5.0_f32),
                pos2(cr.left() + 4.5_f32, cr.bottom() - 5.0_f32),
            );
            ui.painter().rect_filled(
                spine,
                egui::CornerRadius::same(1),
                p.ink(fmt_pres.color).gamma_multiply(0.85_f32),
            );
        }

        let resp = resp.on_hover_ui(|ui| {
            ui.label(format!(
                "{} ({rev_summary_full} · {})\nBy {author_name}\n{headline}\nClick to inspect on Stage Canvas",
                rev.current.path,
                revision_source_description(rev)
            ));
        });
        if resp.clicked() {
            delta_view.open_revision(rev.id, Some(rev.persona_id.clone()), true);
        }
    }
}

fn overview_work_card(ui: &mut Ui, w: &WorkNode, focus: &mut Focus, p: theme::Palette) {
    let resp = clickable_card(ui, ("overview-work", &w.id), None, false, |ui| {
        let card_title = if w.title.trim().is_empty() && w.is_social() {
            "Evening Tea"
        } else {
            w.title.as_str()
        };
        ui.add(egui::Label::new(design::semibold(card_title, 13.0_f32).color(p.text)).wrap());
        ui.add_space(3.0_f32);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(5.0_f32, 3.0_f32);
            if w.is_social() {
                ui.label(
                    RichText::new(format!(
                        "{} in room · {}",
                        w.members.len(),
                        count_label(w.social_exchange_count, "exchange", "exchanges"),
                    ))
                    .size(11.0_f32)
                    .color(p.muted),
                );
            } else {
                let withdrawn_outcomes = w.outcomes.len().saturating_sub(w.outcomes_active);
                let outcomes_part = if w.outcomes_active == 0 {
                    "0 outcomes".to_owned()
                } else {
                    let outcomes_noun = if w.outcomes_active == 1 {
                        "outcome"
                    } else {
                        "outcomes"
                    };
                    format!("{}/{} {outcomes_noun}", w.outcomes_complete, w.outcomes_active)
                };
                let withdrawn_suffix = if withdrawn_outcomes > 0 {
                    format!(" · {withdrawn_outcomes} withdrawn")
                } else {
                    String::new()
                };
                ui.label(
                    RichText::new(format!(
                        "{} · {outcomes_part}{withdrawn_suffix} · {}",
                        count_label(w.members.len(), "persona", "personas"),
                        count_label(w.deliveries.len(), "delivery", "deliveries"),
                    ))
                    .size(11.0_f32)
                    .color(p.muted),
                );
            }
            if w.is_open() && !w.invited_members.is_empty() {
                status_pill(
                    ui,
                    &format!("{} invited", w.invited_members.len()),
                    p.amber,
                    false,
                );
            }
            if w.deliveries_issues > 0 {
                status_pill(
                    ui,
                    &format!("! {}", count_label(w.deliveries_issues, "issue", "issues")),
                    CORAL,
                    false,
                );
            } else if w.deliveries_verified > 0 {
                status_pill(
                    ui,
                    &format!("✓ {} checked", w.deliveries_verified),
                    theme::GREEN,
                    false,
                );
            } else if !w.is_open() && w.deliveries_accepted > 0 {
                status_pill(
                    ui,
                    &format!("{} accepted", w.deliveries_accepted),
                    theme::GREEN,
                    false,
                );
            }
            if w.open_requests > 0 {
                status_pill(
                    ui,
                    &format!("{} needs you", w.open_requests),
                    p.amber,
                    false,
                );
            }
        });
    });
    if resp.clicked() {
        *focus = Focus::Work(w.id.clone());
    }
    ui.add_space(4.0_f32);
}
