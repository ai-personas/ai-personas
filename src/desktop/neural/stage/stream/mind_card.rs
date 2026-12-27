//! `DeltaSequence` virtualized filmstrip (`O(1)` `by_id` index) and Living
//! `MindCard` mission-control cards (presence header + status pill + 4-stage
//! cognitive phase stepper, cadence waveform + tool trail, recessed `LAST RESPONSE`
//! / `12.2pt` live streaming draft well, embedded visual diff / command mini-strip,
//! and Mind Weather footer with bipolar shift-drive bars + passing pill).

use super::super::super::{widgets, TEAL};
use super::super::{
    clock,
    model::{clip, DriveChip, NowState, PersonaNow, WorkcellSummary},
    state_color, Action, Actions, Focus, View,
};
use super::{
    clip_words,
    dock::{
        consume_hwheel_card_step, measure_edge_stepper_rail_w, paint_edge_stepper_rail,
        sanitize_plain_single_line_preview, solve_whole_card_window, WholeCardWindowSpec,
    },
    flow_dock::{
        command_output_preview_line, command_status_pill_spec, meaningful_output_preview,
        relay_badge_spec,
    },
    format_active_tool_only_chip, format_bytes, format_duration_ms, format_elapsed_at, format_rate,
    human_tool_verb, is_visual_delta, phosphor_caret_color,
    prose::{
        fit_docked_prose_job, inline_markdown_galley, inline_markdown_galley_for_slot,
        paint_cadence_wave_bars_only, paint_micro_cadence_spark, paint_top_scroll_fade,
        repair_midword_truncation, sanitize_live_voice_prose, ProseBaseStyle,
    },
    resolve_work_status_chip, revision_headline_text, scoped_revision_count, short_format_badge,
    strip_workspace_prefixes, theater_pill_btn, throughput_summary, CardStripKind, DeltaBinStat,
    DeltaDensityCache, DockMode, DockOutput, DockSize, FlowKindFilter, MindPhase,
    PersonaStreamTrace, StreamMonitorState, CORAL,
};
use ai_personas::neural::live::LivePreviewKind;
use crate::desktop::{
    delta::{
        self,
        service::{DeltaService, Priority},
        ChangeKind, DeltaResult, DeltaVisual, FileRevision, FileRevisionLedger, RevisionSource,
    },
    design, document,
    flow::{CommandRunSummary, FlowRelay, FlowRelayKind, RelayTarget, TurnResponseSummary},
    theme,
};
use eframe::egui::{
    self, pos2, vec2, Align, Color32, CornerRadius, CursorIcon, FontId, Margin, Rect, RichText,
    Sense, Stroke, StrokeKind, TextStyle, TextWrapMode, Ui, WidgetText,
};
use std::{
    collections::{hash_map::DefaultHasher, HashMap},
    hash::{Hash, Hasher},
    sync::Arc,
};

/// Zero-allocation slice view over `FileRevisionLedger` for O(1) virtualized `DeltaSequence`.
struct DeltaViewSlice<'a> {
    by_id: &'a HashMap<u64, usize>,
    kind: DeltaViewSliceKind<'a>,
}

enum DeltaViewSliceKind<'a> {
    All(&'a [FileRevision]),
    Indices {
        all: &'a [FileRevision],
        indices: &'a [usize],
    },
    Owned {
        all: &'a [FileRevision],
        indices: Vec<usize>,
    },
}

impl<'a> DeltaViewSlice<'a> {
    fn from_scope(
        view: &View<'a>,
        ledger: &'a FileRevisionLedger,
        persona_filter: Option<&str>,
    ) -> Self {
        let all = ledger.revisions.as_slice();
        let by_id = ledger.by_id.as_ref();
        let kind = match (view.scope_work, persona_filter) {
            (None, None) => DeltaViewSliceKind::All(all),
            (None, Some(pid)) => DeltaViewSliceKind::Indices {
                all,
                indices: ledger.by_persona.get(pid).map_or(&[], Vec::as_slice),
            },
            (Some(wid), None) => DeltaViewSliceKind::Indices {
                all,
                indices: ledger.work_revision_indices(wid),
            },
            (Some(wid), Some(pid)) => {
                let work_idxs = ledger.work_revision_indices(wid);
                let pers_idxs: &[usize] = ledger.by_persona.get(pid).map_or(&[], Vec::as_slice);
                let indices = if pers_idxs.len() <= work_idxs.len() {
                    pers_idxs
                        .iter()
                        .copied()
                        .filter(|&idx| all.get(idx).is_some_and(|r| r.work_id == wid))
                        .collect()
                } else {
                    work_idxs
                        .iter()
                        .copied()
                        .filter(|&idx| all.get(idx).is_some_and(|r| r.persona_id == pid))
                        .collect()
                };
                DeltaViewSliceKind::Owned { all, indices }
            }
        };
        Self { by_id, kind }
    }

    fn len(&self) -> usize {
        match &self.kind {
            DeltaViewSliceKind::All(s) => s.len(),
            DeltaViewSliceKind::Indices { indices, .. } => indices.len(),
            DeltaViewSliceKind::Owned { indices, .. } => indices.len(),
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn get_chrono(&self, chrono_idx: usize) -> Option<&'a FileRevision> {
        match &self.kind {
            DeltaViewSliceKind::All(s) => s.get(chrono_idx),
            DeltaViewSliceKind::Indices { all, indices } => {
                indices.get(chrono_idx).and_then(|&i| all.get(i))
            }
            DeltaViewSliceKind::Owned { all, indices } => {
                indices.get(chrono_idx).and_then(|&i| all.get(i))
            }
        }
    }

    fn get_display(&self, disp_idx: usize, newest_first: bool) -> Option<(usize, &'a FileRevision)> {
        let n = self.len();
        if disp_idx >= n {
            return None;
        }
        let chrono_idx = if newest_first {
            n.saturating_sub(1).saturating_sub(disp_idx)
        } else {
            disp_idx
        };
        self.get_chrono(chrono_idx)
            .map(|rev| (chrono_idx.saturating_add(1), rev))
    }

    fn position_chrono_by_id(&self, rev_id: u64) -> Option<usize> {
        let &global_idx = self.by_id.get(&rev_id)?;
        match &self.kind {
            DeltaViewSliceKind::All(s) => {
                s.get(global_idx).filter(|r| r.id == rev_id).map(|_| global_idx)
            }
            DeltaViewSliceKind::Indices { indices, .. } => indices.binary_search(&global_idx).ok(),
            DeltaViewSliceKind::Owned { indices, .. } => indices.binary_search(&global_idx).ok(),
        }
    }
}

#[derive(Default)]
pub(super) struct MindCardInteraction {
    focus_persona: bool,
    open_rejection_seq: Option<i64>,
    open_rev_id: Option<u64>,
    inspect_flow_relay: Option<(u64, bool)>,
    open_persona_flow: Option<String>,
    toggle_strip_pref: Option<CardStripKind>,
}

pub(super) fn apply_mind_card_interaction(
    persona_id: &str,
    interaction: MindCardInteraction,
    view: &View,
    state: &mut StreamMonitorState,
    focus: &mut Focus,
    actions: &mut Actions,
    mut output: Option<&mut DockOutput>,
) {
    if let Some(pref) = interaction.toggle_strip_pref {
        state.card_strip_pref.insert(persona_id.to_owned(), pref);
    }
    if let Some(seq) = interaction.open_rejection_seq {
        *focus = Focus::Persona(persona_id.to_owned());
        actions.push(Action::OpenRejection(seq));
    } else if let Some((relay_id, expand)) = interaction.inspect_flow_relay {
        *focus = Focus::Persona(persona_id.to_owned());
        actions.push(Action::InspectFlowRelay { relay_id, expand });
    } else if let Some(pid) = interaction.open_persona_flow {
        *focus = Focus::Persona(pid.clone());
        state.mode = DockMode::FlowAndOutputs;
        state.persona_filter = Some(pid.clone());
        state.flow_kind_filter = FlowKindFilter::All;
        state.flow_follow_live = false;
        state.last_scrolled_flow_id = None;
        let latest_for_p = view
            .flow
            .persona(&pid)
            .and_then(|fp| {
                fp.last_passed_relay_id
                    .or_else(|| fp.live_command.as_ref().map(|c| c.id))
                    .or_else(|| fp.last_command.as_ref().map(|c| c.id))
            })
            .or_else(|| {
                view.flow
                    .persona_relay_indices(&pid)
                    .last()
                    .and_then(|&idx| view.flow.relays.get(idx))
                    .map(|r| r.id)
            });
        if let Some(rid) = latest_for_p {
            state.selected_flow_id = Some(rid);
        }
        if state.size == DockSize::Ticker {
            state.set_size(DockSize::Docked);
        }
    } else if let Some(rev_id) = interaction.open_rev_id {
        *focus = Focus::Persona(persona_id.to_owned());
        if let Some(out) = output.as_deref_mut() {
            out.select_revision = Some(rev_id);
            out.open_delta_on_stage = Some(rev_id);
        }
    } else if interaction.focus_persona {
        *focus = Focus::Persona(persona_id.to_owned());
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn show_mode_delta_sequence(
    ui: &mut Ui,
    in_central_panel: bool,
    view: &View,
    state: &mut StreamMonitorState,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    selected_rev_id: Option<u64>,
    focus: &mut Focus,
    output: &mut DockOutput,
    p: theme::Palette,
    dark: bool,
) {
    let total_scoped = scoped_revision_count(view, ledger);
    if total_scoped == 0 {
        ui.label(
            RichText::new(
                "No visual file changes recorded yet — file edits and saved artifacts will appear here live.",
            )
            .size(12.0_f32)
            .color(p.muted),
        );
        return;
    }

    let slice = DeltaViewSlice::from_scope(view, ledger, state.persona_filter.as_deref());
    if slice.is_empty() {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("No visual changes recorded for this persona filter.")
                    .size(12.0_f32)
                    .color(p.muted),
            );
            if theater_pill_btn(ui, "Show all personas", true, p.accent, p, dark).clicked() {
                state.persona_filter = None;
            }
        });
        return;
    }

    let total_steps = slice.len();
    let newest_first = state.delta_newest_first;
    let active_rev_id = selected_rev_id
        .or(state.selected_delta_rev)
        .filter(|&id| slice.position_chrono_by_id(id).is_some())
        .or_else(|| slice.get_display(0, newest_first).map(|(_, r)| r.id));

    if !in_central_panel {
        // Responsive whole-card Docked filmstrip — fits all <= 4 cards cleanly when >= 200px each,
        // and uses non-overlapping edge stepper rails when overflowing so NO card is ever clipped.
        let avail_h = ui.available_height().max(1.0_f32);
        let density_h = if total_steps >= 2 && avail_h >= 122.0_f32 {
            11.0_f32
        } else {
            0.0_f32
        };
        let density_gap = if density_h > 0.0_f32 { 3.0_f32 } else { 0.0_f32 };
        let strip_avail_h = (avail_h - density_h - density_gap).max(1.0_f32);
        let rail_h = 15.0_f32;
        let rail_gap = 2.0_f32;
        let card_h = (strip_avail_h - rail_h - rail_gap - 2.0_f32).max(0.0_f32);
        let slot_h = (rail_h + rail_gap + card_h).min(strip_avail_h);

        let (picked_strip, viewport_frac) = paint_delta_sequence_filmstrip(
            ui,
            false,
            view,
            state,
            &slice,
            active_rev_id,
            newest_first,
            rail_h,
            rail_gap,
            card_h,
            slot_h,
            delta_service,
            p,
            dark,
        );
        let mut clicked_rev: Option<(u64, String)> =
            picked_strip.map(|(rev_id, pid, _)| (rev_id, pid));

        if density_h > 0.0_f32 {
            ui.add_space(density_gap);
            if let Some(pick) = paint_delta_density_rail(
                ui,
                view,
                state,
                ledger,
                delta_service,
                &slice,
                active_rev_id,
                newest_first,
                viewport_frac,
                ui.available_width().max(120.0_f32),
                density_h,
                p,
                dark,
            ) {
                state.pending_delta_scroll_rev = Some(pick.0);
                ui.ctx().request_repaint();
                clicked_rev = Some(pick);
            }
        }

        if let Some((rev_id, pid)) = clicked_rev {
            if !pid.is_empty() {
                *focus = Focus::Persona(pid);
            }
            state.selected_delta_rev = Some(rev_id);
            output.select_revision = Some(rev_id);
            output.open_delta_on_stage = Some(rev_id);
        }
        return;
    }

    // Expanded (CentralPanel) mode: responsive whole-card top filmstrip + density rail + bottom full interactive inspector
    let total_avail_h = ui.available_height().max(320.0_f32);
    let rail_h = 14.0_f32;
    let rail_gap = 2.0_f32;
    let strip_card_h =
        122.0_f32.min((total_avail_h * 0.44_f32 - rail_h - rail_gap).max(112.0_f32));
    let slot_h = rail_h + rail_gap + strip_card_h;

    let (mut selected_in_strip, viewport_frac) = paint_delta_sequence_filmstrip(
        ui,
        true,
        view,
        state,
        &slice,
        active_rev_id,
        newest_first,
        rail_h,
        rail_gap,
        strip_card_h,
        slot_h,
        delta_service,
        p,
        dark,
    );

    if total_steps >= 2 {
        ui.add_space(3.0_f32);
        if let Some((rev_id, pid)) = paint_delta_density_rail(
            ui,
            view,
            state,
            ledger,
            delta_service,
            &slice,
            active_rev_id,
            newest_first,
            viewport_frac,
            ui.available_width().max(240.0_f32),
            12.0_f32,
            p,
            dark,
        ) {
            state.pending_delta_scroll_rev = Some(rev_id);
            ui.ctx().request_repaint();
            selected_in_strip = Some((rev_id, pid, false));
        }
    }

    if let Some((rev_id, pid, open_on_stage)) = selected_in_strip {
        if !pid.is_empty() {
            *focus = Focus::Persona(pid);
        }
        state.selected_delta_rev = Some(rev_id);
        output.select_revision = Some(rev_id);
        if open_on_stage {
            output.open_delta_on_stage = Some(rev_id);
            state.set_size(DockSize::Docked);
        }
    }

    // Hairline divider between top filmstrip and bottom interactive inspector
    let (div_r, _) =
        ui.allocate_exact_size(vec2(ui.available_width().max(120.0_f32), 6.0_f32), Sense::hover());
    ui.painter().line_segment(
        [
            pos2(div_r.left(), div_r.center().y),
            pos2(div_r.right(), div_r.center().y),
        ],
        Stroke::new(1.0_f32, p.border),
    );

    let Some(chrono_pos) = state
        .selected_delta_rev
        .or(active_rev_id)
        .and_then(|id| slice.position_chrono_by_id(id))
        .or_else(|| {
            slice
                .get_display(0, newest_first)
                .map(|(step, _)| step.saturating_sub(1))
        })
    else {
        return;
    };
    let Some(mut active_rev) = slice.get_chrono(chrono_pos) else {
        return;
    };
    let step_no = chrono_pos.saturating_add(1);
    let has_prev = chrono_pos > 0;
    let has_next = chrono_pos.saturating_add(1) < total_steps;

    let mut step_delta: i8 = 0;
    let mut open_stage_clicked = false;
    let nav_h = 22.0_f32;
    egui::Sides::new()
        .height(nav_h)
        .spacing(8.0_f32)
        .shrink_left()
        .show(
            ui,
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                ui.add_enabled_ui(has_prev, |ui| {
                    if theater_pill_btn(ui, "‹ Prev", false, p.muted, p, dark)
                        .on_hover_text("Previous chronological change")
                        .clicked()
                    {
                        step_delta = -1;
                    }
                });
                ui.add_enabled_ui(has_next, |ui| {
                    if theater_pill_btn(ui, "Next ›", false, p.muted, p, dark)
                        .on_hover_text("Next chronological change")
                        .clicked()
                    {
                        step_delta = 1;
                    }
                });
                ui.label(
                    design::mono_bold(format!("Step #{step_no} of {total_steps}"), 10.5_f32)
                        .color(p.ink(p.amber)),
                );
                if !active_rev.persona_id.is_empty() {
                    let hue = view.color(&active_rev.persona_id);
                    ui.label(
                        design::semibold(
                            format!("· {}", view.model.label(&active_rev.persona_id)),
                            11.5_f32,
                        )
                        .color(p.ink(hue)),
                    );
                }
                if active_rev.created > 0 {
                    ui.label(
                        RichText::new(format!("· {} UTC", clock(active_rev.created)))
                            .monospace()
                            .size(10.0_f32)
                            .color(p.muted),
                    );
                }
            },
            |ui| {
                if theater_pill_btn(ui, "Open on Stage ↙", false, p.accent, p, dark)
                    .on_hover_text("Return dock to bottom & inspect this diff on the Stage Canvas")
                    .clicked()
                {
                    open_stage_clicked = true;
                }
            },
        );

    if step_delta < 0 && has_prev {
        if let Some(prev_rev) = slice.get_chrono(chrono_pos.saturating_sub(1)) {
            active_rev = prev_rev;
            state.selected_delta_rev = Some(prev_rev.id);
            state.pending_delta_scroll_rev = Some(prev_rev.id);
            output.select_revision = Some(prev_rev.id);
            if !prev_rev.persona_id.is_empty() {
                *focus = Focus::Persona(prev_rev.persona_id.clone());
            }
            ui.ctx().request_repaint();
        }
    } else if step_delta > 0 && has_next {
        if let Some(next_rev) = slice.get_chrono(chrono_pos.saturating_add(1)) {
            active_rev = next_rev;
            state.selected_delta_rev = Some(next_rev.id);
            state.pending_delta_scroll_rev = Some(next_rev.id);
            output.select_revision = Some(next_rev.id);
            if !next_rev.persona_id.is_empty() {
                *focus = Focus::Persona(next_rev.persona_id.clone());
            }
            ui.ctx().request_repaint();
        }
    }
    if open_stage_clicked {
        output.select_revision = Some(active_rev.id);
        output.open_delta_on_stage = Some(active_rev.id);
        state.set_size(DockSize::Docked);
    }

    ui.add_space(4.0_f32);
    let inspector_h = ui.available_height().max(180.0_f32);
    let active_delta = delta_service.get_or_request(active_rev.delta_key(), Priority::Interactive);
    delta::ui::paint_delta_inspector(
        ui,
        active_rev,
        active_delta.as_deref(),
        delta_service,
        &mut state.inspector,
        inspector_h,
        crate::desktop::delta::ui::DeltaChromeMode::Full,
        p,
        dark,
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_delta_sequence_filmstrip(
    ui: &mut Ui,
    in_central_panel: bool,
    view: &View,
    state: &mut StreamMonitorState,
    slice: &DeltaViewSlice<'_>,
    active_rev_id: Option<u64>,
    newest_first: bool,
    rail_h: f32,
    rail_gap: f32,
    card_h: f32,
    slot_h: f32,
    delta_service: &mut DeltaService,
    p: theme::Palette,
    dark: bool,
) -> (Option<(u64, String, bool)>, Option<(f32, f32)>) {
    let total_steps = slice.len();
    if total_steps == 0 {
        return (None, None);
    }
    let avail_w = ui.available_width().max(180.0_f32);
    let gap = 8.0_f32;
    let edge_pad_x = 0.0_f32;
    let stepper_gap = 6.0_f32;
    let min_card_w = 200.0_f32;
    let max_card_w = if total_steps == 1 {
        340.0_f32
    } else {
        320.0_f32
    };
    let compact_rails = avail_w < 540.0_f32;
    let left_btn_w = measure_edge_stepper_rail_w(ui, total_steps, true, compact_rails);
    let right_btn_w = measure_edge_stepper_rail_w(ui, total_steps, false, compact_rails);
    let left_rail_w = left_btn_w + stepper_gap;
    let right_rail_w = right_btn_w + stepper_gap;

    let win_id = egui::Id::new((
        if in_central_panel {
            "stage-delta-sequence-expanded-window-start"
        } else {
            "stage-delta-sequence-docked-window-start"
        },
        view.scope_work,
        state.persona_filter.as_deref(),
        newest_first,
    ));
    let saved_start = ui.ctx().data(|d| d.get_temp::<usize>(win_id).unwrap_or(0));

    let solve = |desired_start: usize, anchor_to_end: bool| {
        solve_whole_card_window(WholeCardWindowSpec {
            total: total_steps,
            avail_w,
            desired_start,
            anchor_to_end,
            min_card_w,
            max_card_w,
            gap,
            edge_pad_x,
            left_rail_w,
            right_rail_w,
        })
    };

    let mut desired_start = saved_start;
    let mut anchor_to_end = false;
    let mut ensure_disp: Option<usize> = None;

    if let Some(scroll_rev) = state.pending_delta_scroll_rev.take() {
        if let Some(chrono_idx) = slice.position_chrono_by_id(scroll_rev) {
            let disp_idx = if newest_first {
                total_steps.saturating_sub(1).saturating_sub(chrono_idx)
            } else {
                chrono_idx
            };
            ensure_disp = Some(disp_idx);
            let prov = solve(saved_start, false);
            let in_view = disp_idx >= prov.start_idx
                && disp_idx < prov.start_idx.saturating_add(prov.visible_count);
            if !in_view {
                if disp_idx.saturating_add(1) >= total_steps {
                    anchor_to_end = true;
                } else if disp_idx < prov.start_idx {
                    desired_start = disp_idx;
                } else {
                    desired_start = disp_idx
                        .saturating_add(1)
                        .saturating_sub(prov.visible_count.max(1));
                }
            }
        }
    }

    let mut win = solve(desired_start, anchor_to_end);
    if let Some(disp_idx) = ensure_disp {
        let vis_end = win.start_idx.saturating_add(win.visible_count);
        if disp_idx >= vis_end {
            win = solve(disp_idx, disp_idx.saturating_add(1) >= total_steps);
        } else if disp_idx < win.start_idx {
            win = solve(disp_idx, false);
        }
    }

    let (ribbon_rect, _) = ui.allocate_exact_size(vec2(avail_w, slot_h), Sense::hover());
    let card_top_y = ribbon_rect.top() + rail_h + rail_gap;
    let cards_left = ribbon_rect.left() + edge_pad_x + win.left_rail_reserved;
    let card_w = win.card_w;
    let stride = card_w + gap;

    let mut next_start: Option<usize> =
        (win.start_idx != saved_start).then_some(win.start_idx);
    let mut picked: Option<(u64, String, bool)> = None;

    if win.hidden_left > 0 {
        let left_rect = Rect::from_min_size(
            pos2(ribbon_rect.left() + edge_pad_x, card_top_y),
            vec2(left_btn_w, card_h),
        );
        if paint_edge_stepper_rail(
            ui,
            left_rect,
            true,
            win.hidden_left,
            compact_rails,
            p.amber,
            win_id.with("left-rail"),
            &format!(
                "Show {} changes ({} hidden on left)",
                if newest_first { "newer" } else { "earlier" },
                win.hidden_left
            ),
            p,
            dark,
        ) {
            next_start = Some(win.start_idx.saturating_sub(win.visible_count.max(1)));
        }
    }

    for slot_i in 0..win.visible_count {
        let disp_idx = win.start_idx.saturating_add(slot_i);
        let Some((step_no, rev)) = slice.get_display(disp_idx, newest_first) else {
            continue;
        };
        let is_selected = active_rev_id == Some(rev.id);
        let has_next = slot_i.saturating_add(1) < win.visible_count
            && disp_idx.saturating_add(1) < total_steps;
        let slot_x = cards_left + (slot_i as f32) * stride;
        let slot_rect = Rect::from_min_size(pos2(slot_x, ribbon_rect.top()), vec2(card_w, slot_h));
        let mut slot_ui = ui.new_child(
            egui::UiBuilder::new()
                .id_salt((
                    if in_central_panel {
                        "delta-seq-expanded-slot"
                    } else {
                        "delta-seq-docked-slot"
                    },
                    rev.id,
                ))
                .max_rect(slot_rect)
                .layout(egui::Layout::top_down(Align::Min)),
        );
        let (clicked, dbl_clicked) = paint_sequence_filmstrip_slot(
            &mut slot_ui,
            view,
            rev,
            step_no,
            total_steps,
            has_next,
            is_selected,
            card_w,
            rail_h,
            rail_gap,
            card_h,
            slot_h,
            delta_service,
            p,
            dark,
        );
        if dbl_clicked {
            picked = Some((rev.id, rev.persona_id.clone(), true));
        } else if clicked {
            picked = Some((rev.id, rev.persona_id.clone(), false));
        }
    }

    if win.hidden_right > 0 {
        let right_rect = Rect::from_min_size(
            pos2(ribbon_rect.right() - edge_pad_x - right_btn_w, card_top_y),
            vec2(right_btn_w, card_h),
        );
        if paint_edge_stepper_rail(
            ui,
            right_rect,
            false,
            win.hidden_right,
            compact_rails,
            p.amber,
            win_id.with("right-rail"),
            &format!(
                "Show {} changes ({} more on right)",
                if newest_first { "older" } else { "later" },
                win.hidden_right
            ),
            p,
            dark,
        ) {
            next_start = Some(win.start_idx.saturating_add(win.visible_count.max(1)));
        }
    }

    let wheel_step = consume_hwheel_card_step(
        ui,
        ribbon_rect,
        win_id.with("wheel"),
        win.hidden_left > 0,
        win.hidden_right > 0,
    );
    if wheel_step > 0 {
        next_start = Some(win.start_idx.saturating_add(wheel_step as usize));
    } else if wheel_step < 0 {
        next_start = Some(win.start_idx.saturating_sub(wheel_step.unsigned_abs()));
    }

    if let Some(ns) = next_start {
        ui.ctx().data_mut(|d| d.insert_temp(win_id, ns));
        if ns != win.start_idx {
            ui.ctx().request_repaint();
        }
    }

    let f0 = (win.start_idx as f32 / total_steps as f32).clamp(0.0_f32, 1.0_f32);
    let f1 = ((win.start_idx.saturating_add(win.visible_count)) as f32 / total_steps as f32)
        .clamp(f0, 1.0_f32);
    (picked, Some((f0, f1)))
}

#[allow(clippy::too_many_arguments)]
fn paint_sequence_filmstrip_slot(
    ui: &mut Ui,
    view: &View,
    rev: &FileRevision,
    step_no: usize,
    total_steps: usize,
    has_next: bool,
    selected: bool,
    card_w: f32,
    rail_h: f32,
    rail_gap: f32,
    card_h: f32,
    slot_h: f32,
    delta_service: &mut DeltaService,
    p: theme::Palette,
    dark: bool,
) -> (bool, bool) {
    let slot_rect = Rect::from_min_size(ui.cursor().min, vec2(card_w, slot_h));
    let delta = if ui.is_rect_visible(slot_rect.expand(card_w * 0.6_f32)) {
        delta_service.get_or_request(rev.delta_key(), Priority::Visible)
    } else {
        delta_service.get(&rev.delta_key())
    };
    let persona_name = if rev.persona_id.is_empty() {
        ""
    } else {
        view.model.label(&rev.persona_id)
    };
    let persona_color = if rev.persona_id.is_empty() {
        p.accent
    } else {
        view.color(&rev.persona_id)
    };

    let mut clicked = false;
    let mut dbl_clicked = false;
    ui.allocate_ui_with_layout(
        vec2(card_w, slot_h),
        egui::Layout::top_down(Align::Min),
        |ui| {
            ui.set_width(card_w);
            ui.set_min_height(slot_h);
            ui.set_max_height(slot_h);
            ui.spacing_mut().item_spacing.y = rail_gap;

            // Sequence step connector rail (`● #14 / 48 ────────`)
            let (rail_r, _) = ui.allocate_exact_size(vec2(card_w, rail_h), Sense::hover());
            if ui.is_rect_visible(rail_r) {
                let painter = ui.painter();
                let cy = rail_r.center().y;
                let dot_c = pos2(rail_r.left() + 5.0_f32, cy);
                let tone = if selected {
                    p.ink(persona_color)
                } else {
                    p.ink(persona_color).gamma_multiply(0.75_f32)
                };
                if selected {
                    painter.circle_filled(dot_c, 4.4_f32, tone.gamma_multiply(0.24_f32));
                }
                painter.circle_filled(dot_c, if selected { 2.8_f32 } else { 2.2_f32 }, tone);
                let step_txt = format!("#{step_no}/{total_steps}");
                let g = painter.layout_no_wrap(
                    step_txt,
                    FontId::monospace(9.0_f32),
                    if selected { p.text } else { p.muted },
                );
                let gsz = g.size();
                let txt_x = dot_c.x + 6.0_f32;
                painter.galley(
                    pos2(txt_x, cy - gsz.y * 0.5_f32),
                    g,
                    if selected { p.text } else { p.muted },
                );
                if has_next {
                    let line_x0 = txt_x + gsz.x + 6.0_f32;
                    let line_x1 = rail_r.right() + 7.0_f32;
                    if line_x1 > line_x0 + 4.0_f32 {
                        painter.line_segment(
                            [pos2(line_x0, cy), pos2(line_x1, cy)],
                            Stroke::new(0.9_f32, p.hairline),
                        );
                    }
                }
            }

            let resp = delta::ui::paint_delta_card(
                ui,
                rev,
                delta.as_deref(),
                delta_service,
                persona_name,
                persona_color,
                selected,
                card_w,
                card_h,
                p,
                dark,
            );
            clicked = resp.clicked();
            dbl_clicked = resp.double_clicked();
        },
    );
    (clicked, dbl_clicked)
}

/// Living 5-Zone Mission-Control Mind Card:
/// 1. Presence Header: Optical Astrolabe + Name + rounded Status pill + crisp timestamp
///    + adaptive 4-stage Cognitive Phase Stepper (`Appraise — Reason — Tool — Compose`) with glyph.
/// 2. Always-Present Cadence Waveform (`16px`) + concise active tool / recent tool breadcrumb trail.
/// 3. Recessed `LAST RESPONSE` (or `12.2pt` Live Streaming Draft) well with rich inline Markdown.
/// 4. Embedded Visual Diff (`44×24px` thumbnail + `[Cmd]` toggle) / Command (`$ cmd` + exit pill + `[Δ]` toggle) strip.
/// 5. Mind Weather Footer: bipolar shift-drive bars (+ optional VAD gauges) + clickable recipient passing pill.
#[allow(clippy::too_many_arguments)]
pub(super) fn paint_mind_card_with_delta(
    ui: &mut Ui,
    view: &View,
    person: &PersonaNow,
    trace: Option<&PersonaStreamTrace>,
    latest_rev: Option<&FileRevision>,
    persona_rev_count: usize,
    mut delta_service: Option<&mut DeltaService>,
    strip_pref: Option<CardStripKind>,
    shared_pause_reason: Option<&str>,
    card_w: f32,
    card_h: f32,
    expanded: bool,
    time: f64,
    now_unix: i64,
    focus: &Focus,
    p: theme::Palette,
    dark: bool,
) -> MindCardInteraction {
    let (slot_id, card_slot_rect) = ui.allocate_space(vec2(card_w, card_h));
    if !ui.is_rect_visible(card_slot_rect) {
        let _ = ui.interact(card_slot_rect, slot_id, Sense::hover());
        return MindCardInteraction::default();
    }

    let mut interaction = MindCardInteraction::default();
    let hue = view.color(&person.id);
    let is_live = person.state.is_live();
    let active_phase = MindPhase::from_persona(person);
    let mind_status = MindStatusKind::from_persona(person);
    let selected = *focus == Focus::Persona(person.id.clone());
    let corner = CornerRadius::same(10);
    let eff_work = view.scope_work.or(person.work.as_deref());
    let flow_persona = view.flow.persona_for_scope(&person.id, eff_work);
    let live_or_last_cmd =
        flow_persona.and_then(|fp| fp.live_command.as_deref().or(fp.last_command.as_deref()));

    let is_paused = matches!(
        person.state,
        NowState::Paused | NowState::Canceled | NowState::Uncertain
    );
    let pause_reason = is_paused
        .then(|| {
            person
                .pause_reason
                .as_deref()
                .map(str::trim)
                .filter(|r| !r.is_empty())
        })
        .flatten();
    let pause_ts: Option<i64> = is_paused
        .then(|| {
            person.paused_at.filter(|&ts| ts > 0).or_else(|| {
                view.model.recent_by_persona.get(&person.id).and_then(|seqs| {
                    seqs.iter().take(12).find_map(|&seq| {
                        let entry = view.model.entry(seq)?;
                        matches!(entry.kind.as_str(), "runner_failure" | "control_changed")
                            .then_some(entry.created)
                            .filter(|&ts| ts > 0)
                    })
                })
            })
        })
        .flatten();

    let has_rejection_streak = person.consecutive_rejections >= 2;
    let rejection_reason = has_rejection_streak
        .then(|| {
            person
                .last_rejection_reason
                .as_deref()
                .map(str::trim)
                .filter(|r| !r.is_empty())
        })
        .flatten();
    let is_error_posture =
        has_rejection_streak || matches!(person.state, NowState::Uncertain | NowState::Canceled);

    // Keep Paused cards in calm persona identity (never wash all 4 cards coral-red!).
    let fill = if selected {
        p.panel
            .lerp_to_gamma(hue, if dark { 0.12_f32 } else { 0.065_f32 })
    } else if is_error_posture {
        p.panel
            .lerp_to_gamma(CORAL, if dark { 0.075_f32 } else { 0.045_f32 })
    } else if is_live {
        p.panel
            .lerp_to_gamma(hue, if dark { 0.06_f32 } else { 0.032_f32 })
    } else {
        p.panel
    };
    let border_col = if selected {
        p.ink_on(hue, fill)
    } else if is_error_posture {
        p.border
            .lerp_to_gamma(p.ink(CORAL), if dark { 0.72_f32 } else { 0.62_f32 })
    } else if is_live {
        p.border_for(hue)
    } else {
        p.border
    };
    let stroke_w = if selected {
        1.35_f32
    } else if is_error_posture {
        1.2_f32
    } else if is_live {
        1.05_f32
    } else {
        0.9_f32
    };

    let compact_card = card_w < 224.0_f32;
    let margin = if compact_card {
        Margin::symmetric(7, 5)
    } else {
        Margin::symmetric(9, 5)
    };
    let frame_pad_x = f32::from(margin.left + margin.right) + stroke_w * 2.0_f32;
    let frame_pad_y = f32::from(margin.top + margin.bottom) + stroke_w * 2.0_f32;
    let inner_w = (card_w - frame_pad_x).max(150.0_f32);
    let inner_h = (card_h - frame_pad_y).max(48.0_f32);
    let gap_y = if expanded { 4.0_f32 } else { 3.0_f32 };

    let live_bps = trace
        .map(|t| t.bytes_per_sec)
        .filter(|b| b.is_finite() && *b > 0.0_f32)
        .unwrap_or(0.0_f32);
    let has_live_wave =
        is_live || live_bps > 0.0_f32 || trace.is_some_and(|t| t.window_peak() > 0.5_f32);
    // Strict tool-only chip: NEVER echoes `"Streaming decision"` into Row 2!
    let active_tool_chip = format_active_tool_only_chip(person, 30);
    // Most recent 2 complete human craft verbs (never mid-token `result.del...`).
    let human_recent_tools: Vec<String> = person
        .recent_tools
        .iter()
        .rev()
        .take(2)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|t| human_tool_verb(t))
        .collect();
    let has_trail = active_tool_chip.is_some() || !human_recent_tools.is_empty();
    // In Docked mode, flatten away Box #2 (cadence wave) when live (micro-spark + rate live in Row 1).
    let show_row2 = if expanded {
        has_live_wave || has_trail
    } else {
        active_tool_chip.is_some() || (!is_live && !human_recent_tools.is_empty())
    };

    let row1_h = 22.0_f32;
    let row2_h = if expanded { 16.0_f32 } else { 14.0_f32 };
    let cmd_strip_h = if expanded { 34.0_f32 } else { 21.0_f32 };
    let rev_strip_h = if expanded { 30.0_f32 } else { 21.0_f32 };
    let row_weather_h = if expanded { 20.0_f32 } else { 18.0_f32 };
    let base_h = row1_h + gap_y + if show_row2 { row2_h + gap_y } else { 0.0_f32 };
    let rej_banner_h = 18.0_f32;
    let show_rej_banner =
        rejection_reason.is_some() && inner_h >= base_h + gap_y + rej_banner_h + 16.0_f32;
    let rej_h = if show_rej_banner {
        gap_y + rej_banner_h
    } else {
        0.0_f32
    };

    let has_cmd = live_or_last_cmd.is_some();
    let has_rev = latest_rev.is_some() && delta_service.is_some();
    let (show_cmd, show_rev, can_toggle_strip) = if inner_h >= 210.0_f32 {
        (has_cmd, has_rev, false)
    } else if inner_h >= 124.0_f32 {
        match (has_cmd, has_rev) {
            (true, true) => {
                let default_kind = match (live_or_last_cmd, latest_rev) {
                    (Some(c), Some(r)) if c.is_live || c.created >= r.created => {
                        CardStripKind::Command
                    }
                    (Some(_), None) => CardStripKind::Command,
                    _ => CardStripKind::Delta,
                };
                let chosen = strip_pref.unwrap_or(default_kind);
                (
                    chosen == CardStripKind::Command,
                    chosen == CardStripKind::Delta,
                    true,
                )
            }
            (true, false) => (true, false, false),
            (false, true) => (false, true, false),
            (false, false) => (false, false, false),
        }
    } else {
        (false, false, false)
    };

    let row4_h = (if show_cmd { gap_y + cmd_strip_h } else { 0.0_f32 })
        + (if show_rev { gap_y + rev_strip_h } else { 0.0_f32 });

    // Omit per-card pause banner whenever the dock header already shows the shared workspace pause pill!
    let unique_pause_reason = pause_reason.filter(|r| {
        !shared_pause_reason.is_some_and(|shared| shared.eq_ignore_ascii_case(r))
    });
    let pause_banner_line: Option<String> = unique_pause_reason.and_then(|reason| {
        let cleaned =
            sanitize_plain_single_line_preview(&strip_workspace_prefixes(reason, view.root));
        (!cleaned.is_empty()).then(|| format!("Paused · {cleaned}"))
    });
    let single_line_chars = ((inner_w - 16.0_f32) / 5.8_f32).floor().max(24.0_f32) as usize;
    let pause_needs_two_lines = pause_banner_line
        .as_deref()
        .is_some_and(|s| s.chars().count() > single_line_chars);
    let pause_banner_h = if pause_banner_line.is_none() {
        0.0_f32
    } else if pause_needs_two_lines
        && inner_h >= base_h + rej_h + row4_h + gap_y + 32.0_f32 + 40.0_f32
    {
        32.0_f32
    } else if inner_h >= base_h + rej_h + gap_y + 20.0_f32 + 16.0_f32 {
        20.0_f32
    } else {
        0.0_f32
    };
    let show_pause_banner = pause_banner_h > 0.0_f32;
    let pause_h = if show_pause_banner {
        gap_y + pause_banner_h
    } else {
        0.0_f32
    };

    let primary_model_raw = person
        .active_call_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let m = person.model.trim();
            (!m.is_empty()).then_some(m)
        });
    let primary_model_short = primary_model_raw
        .map(design::short_model_badge)
        .filter(|s| !s.is_empty());

    let has_passing = !is_live
        && flow_persona
            .and_then(|fp| fp.last_passed_to.as_ref())
            .is_some();
    let has_weather_content = person.vad.is_some()
        || !person.top_drives.is_empty()
        || has_passing
        || person.epoch == 0
        || primary_model_short.is_some();
    // Keep Row 5 Character Drives & compact VAD visible on ALL cards!
    let has_weather = has_weather_content
        && inner_h >= base_h + rej_h + pause_h + row4_h + 22.0_f32 + gap_y + row_weather_h;
    let fixed_h = base_h
        + rej_h
        + pause_h
        + row4_h
        + if has_weather {
            gap_y + row_weather_h
        } else {
            0.0_f32
        };
    let pane_h = (inner_h - fixed_h).max(0.0_f32);

    // Pre-fetch visible latest delta ONLY when rendering the embedded visual change strip.
    let latest_delta: Option<Arc<DeltaResult>> = if show_rev {
        match (latest_rev, delta_service.as_deref_mut()) {
            (Some(rev), Some(svc)) => {
                if ui.is_rect_visible(card_slot_rect.expand(card_w * 0.5_f32)) {
                    svc.get_or_request(rev.delta_key(), Priority::Visible)
                } else {
                    svc.get(&rev.delta_key())
                }
            }
            _ => None,
        }
    } else {
        None
    };

    let card_resp = ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(card_slot_rect)
            .layout(egui::Layout::top_down(Align::Min)),
        |ui| {
            ui.set_width(card_w);
            ui.set_min_height(card_h);
            ui.set_max_height(card_h);

            egui::Frame::new()
                .fill(fill)
                .stroke(Stroke::new(stroke_w, border_col))
                .corner_radius(corner)
                .shadow(p.shadow())
                .inner_margin(margin)
                .show(ui, |ui| {
                    ui.set_width(inner_w);
                    ui.set_min_height(inner_h);
                    ui.set_max_height(inner_h);
                    ui.spacing_mut().item_spacing.y = gap_y;

                    // Row 1 (22px fixed): Symmetric Measure-Then-Drop Header
                    // Left:  [20px Sigil] [Name] [Human Status Pill] [opt rejection pill]
                    // Right: [20×20 V×A Circumplex] [Exact Timer] [Single Rate OR Uniform Resting] [Spark/Stepper]
                    let mut rej_chip_rect: Option<Rect> = None;
                    let hdr = ui
                        .allocate_ui_with_layout(
                            vec2(inner_w, row1_h),
                            egui::Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.set_width(inner_w);
                                ui.set_min_height(row1_h);
                                ui.set_max_height(row1_h);
                                let hdr_gap = if compact_card { 3.5_f32 } else { 5.0_f32 };
                                let sigil_sz = 20.0_f32;
                                ui.spacing_mut().item_spacing.x = hdr_gap;

                                let (sigil_rect, sigil_resp) = ui.allocate_exact_size(
                                    vec2(sigil_sz, sigil_sz),
                                    Sense::hover(),
                                );
                                view.paint_sigil(ui, sigil_rect, &person.id);
                                sigil_resp.on_hover_ui(|ui| {
                                    ui.label(format!("Focus {} on Stage & Drawer", person.label));
                                });

                                #[derive(Clone, Copy)]
                                enum MindTimeKind {
                                    Live,
                                    Paused { last_active: Option<i64> },
                                    LastActive,
                                }
                                let time_str: Option<(String, MindTimeKind)> = if is_live {
                                    format_elapsed_at(person.call_started_at, now_unix)
                                        .map(|s| (s, MindTimeKind::Live))
                                } else if let Some(pts) = pause_ts {
                                    Some((
                                        clock(pts),
                                        MindTimeKind::Paused {
                                            last_active: person.last_created.filter(|&ts| ts > 0),
                                        },
                                    ))
                                } else {
                                    person
                                        .last_created
                                        .filter(|&ts| ts > 0)
                                        .map(|ts| (clock(ts), MindTimeKind::LastActive))
                                };
                                // Single canonical throughput readout (never duplicated in Row 2!).
                                let tp: Option<String> = if is_live {
                                    if live_bps > 0.0_f32 {
                                        if expanded && inner_w >= 336.0_f32 {
                                            throughput_summary(person, trace)
                                        } else {
                                            Some(format_rate(live_bps.max(1.0_f32)))
                                        }
                                    } else if person.stream_bytes > 0 {
                                        Some(format_bytes(person.stream_bytes))
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                };
                                let resting_candidates: Vec<String> = if !is_live {
                                    format_resting_count_candidates(person, persona_rev_count)
                                } else {
                                    Vec::new()
                                };

                                let is_unborn = person.epoch == 0;
                                // Omit duplicate header rejection pill whenever the card already
                                // renders the dedicated coral rejection banner directly below Row 1.
                                let mut show_rej_chip = has_rejection_streak && !show_rej_banner;
                                let mut show_e0_badge = is_unborn;
                                let mut compact_status_dot = false;
                                let status_pill_w = measure_status_pill_w(ui, mind_status);
                                let e0_badge_w = if show_e0_badge {
                                    measure_e0_badge_w(ui) + hdr_gap
                                } else {
                                    0.0_f32
                                };
                                let rej_chip_w = if show_rej_chip {
                                    measure_mini_rejection_chip_width(
                                        ui,
                                        person.consecutive_rejections,
                                    ) + hdr_gap
                                } else {
                                    0.0_f32
                                };
                                // Hard floor: NEVER allow persona name width to shrink below 72px!
                                const MIN_NAME_W: f32 = 72.0_f32;
                                let calc_left_fixed =
                                    |with_e0: bool, with_rej: bool, compact_dot: bool| -> f32 {
                                        let st_w = if compact_dot { 12.0_f32 } else { status_pill_w };
                                        sigil_sz
                                            + hdr_gap
                                            + st_w
                                            + if with_e0 { e0_badge_w } else { 0.0_f32 }
                                            + if with_rej { rej_chip_w } else { 0.0_f32 }
                                            + hdr_gap
                                            + hdr_gap
                                            + 1.0_f32
                                    };
                                if show_rej_chip
                                    && inner_w
                                        - calc_left_fixed(show_e0_badge, true, compact_status_dot)
                                        < MIN_NAME_W
                                {
                                    show_rej_chip = false;
                                }
                                if show_e0_badge
                                    && inner_w
                                        - calc_left_fixed(true, show_rej_chip, compact_status_dot)
                                        < MIN_NAME_W
                                {
                                    show_e0_badge = false;
                                }
                                if inner_w
                                    - calc_left_fixed(show_e0_badge, show_rej_chip, false)
                                    < MIN_NAME_W
                                {
                                    compact_status_dot = true;
                                }
                                let left_fixed = calc_left_fixed(
                                    show_e0_badge,
                                    show_rej_chip,
                                    compact_status_dot,
                                );
                                let full_name_w = WidgetText::from(
                                    design::semibold(&person.label, 12.6_f32),
                                )
                                .into_galley(
                                    ui,
                                    Some(TextWrapMode::Extend),
                                    f32::INFINITY,
                                    TextStyle::Body,
                                )
                                .size()
                                .x
                                .ceil();

                                let r_gap = 4.5_f32;
                                let time_exact_w = time_str.as_ref().map_or(0.0_f32, |(s, _)| {
                                    measure_mono_text_w(ui, s, 9.5_f32) + 2.0_f32
                                });
                                let time_reserve = time_exact_w;
                                let vad_header_w = if person
                                    .vad
                                    .is_some_and(|vad| vad.iter().all(|v| v.is_finite()))
                                {
                                    20.0_f32 + if time_reserve > 0.0_f32 { r_gap } else { 0.0_f32 }
                                } else {
                                    0.0_f32
                                };
                                let show_header_circumplex = vad_header_w > 0.0_f32
                                    && inner_w - left_fixed - full_name_w - time_reserve
                                        >= vad_header_w;
                                let circumplex_reserve =
                                    if show_header_circumplex { vad_header_w } else { 0.0_f32 };
                                let tp_exact_w = tp.as_ref().map_or(0.0_f32, |s| {
                                    let rt = if live_bps > 0.0_f32 {
                                        design::mono_bold(s, 9.5_f32)
                                    } else {
                                        RichText::new(s).monospace().size(9.5_f32)
                                    };
                                    WidgetText::from(rt)
                                        .into_galley(
                                            ui,
                                            Some(TextWrapMode::Extend),
                                            f32::INFINITY,
                                            TextStyle::Small,
                                        )
                                        .size()
                                        .x
                                        .ceil()
                                        + 8.0_f32
                                });
                                let resting_min_w = resting_candidates
                                    .last()
                                    .map_or(0.0_f32, |s| measure_mono_text_w(ui, s, 9.2_f32) + 8.0_f32);

                                // Only reserve optional throughput/resting width when the full
                                // protagonist name (`Kestrel`, `Veritas`) fits completely untruncated
                                // alongside the circumplex + timer — never truncate names for a chip
                                // that Priority 3 would drop anyway.
                                let rem_for_optional = inner_w
                                    - left_fixed
                                    - time_reserve
                                    - circumplex_reserve
                                    - full_name_w;
                                let essential_right_w = circumplex_reserve
                                    + time_reserve
                                    + if tp_exact_w > 0.0_f32
                                        && rem_for_optional >= tp_exact_w + r_gap
                                    {
                                        tp_exact_w + r_gap
                                    } else if tp_exact_w == 0.0_f32
                                        && resting_min_w > 0.0_f32
                                        && inner_w >= 210.0_f32
                                        && rem_for_optional >= resting_min_w + r_gap
                                    {
                                        resting_min_w + r_gap
                                    } else {
                                        0.0_f32
                                    };

                                let avail_for_name = (inner_w - left_fixed).max(MIN_NAME_W);
                                let max_name_w = (inner_w - left_fixed - essential_right_w)
                                    .max(MIN_NAME_W)
                                    .min(avail_for_name);
                                let name_g = WidgetText::from(
                                    design::semibold(&person.label, 12.6_f32).color(p.text),
                                )
                                .into_galley(
                                    ui,
                                    Some(TextWrapMode::Truncate),
                                    max_name_w,
                                    TextStyle::Body,
                                );
                                let nsz = name_g.size();
                                let (nr, nresp) = ui.allocate_exact_size(
                                    vec2(nsz.x.min(max_name_w).ceil(), nsz.y.max(16.0_f32)),
                                    Sense::hover(),
                                );
                                ui.painter().galley(
                                    pos2(nr.left(), nr.center().y - nsz.y * 0.5_f32),
                                    name_g,
                                    p.text,
                                );
                                nresp.on_hover_ui(|ui| {
                                    if let Some(raw_m) = primary_model_raw {
                                        ui.label(format!(
                                            "{} · {}\nFocus on Stage & Drawer",
                                            person.label, raw_m
                                        ));
                                    } else {
                                        ui.label(format!("Focus {} on Stage & Drawer", person.label));
                                    }
                                });

                                if compact_status_dot {
                                    let st_tone = mind_status.tone(hue, p);
                                    let (dot_r, dot_resp) = ui.allocate_exact_size(
                                        vec2(10.0_f32, row1_h),
                                        Sense::hover(),
                                    );
                                    let dot_col = p.ink(st_tone);
                                    if person.state.is_live() {
                                        ui.painter().circle_filled(
                                            dot_r.center(),
                                            4.4_f32,
                                            dot_col.gamma_multiply(0.24_f32),
                                        );
                                    }
                                    ui.painter().circle_filled(dot_r.center(), 2.8_f32, dot_col);
                                    dot_resp.on_hover_text(format!("State: {}", mind_status.label()));
                                } else {
                                    paint_status_pill(
                                        ui,
                                        mind_status,
                                        person.state,
                                        hue,
                                        person.waiting_on.as_deref(),
                                        pause_reason,
                                        p,
                                        dark,
                                    );
                                }
                                if show_e0_badge {
                                    paint_e0_badge(ui, p, dark);
                                }
                                if show_rej_chip {
                                    rej_chip_rect = Some(paint_mini_rejection_chip(
                                        ui,
                                        person.consecutive_rejections,
                                        p,
                                        dark,
                                    ));
                                }

                                // Strict Measure-Then-Drop right side: NEVER truncate timers (`00...`) or chips!
                                let rem_w = ui.available_width();
                                if rem_w >= 20.0_f32 {
                                    ui.allocate_ui_with_layout(
                                        vec2(rem_w, row1_h),
                                        egui::Layout::right_to_left(Align::Center),
                                        |ui| {
                                            ui.set_width(rem_w);
                                            ui.spacing_mut().item_spacing.x = r_gap;
                                            let mut budget = rem_w;

                                            if show_header_circumplex {
                                                if let Some(vad) = person.vad {
                                                    let min_budget_for_vad = 20.0_f32
                                                        + if time_exact_w > 0.0_f32 {
                                                            r_gap + time_exact_w
                                                        } else {
                                                            0.0_f32
                                                        };
                                                    if budget >= min_budget_for_vad {
                                                        paint_circumplex_micro_dot(
                                                            ui, vad, hue, p, dark,
                                                        );
                                                        budget = (budget - 20.0_f32 - r_gap)
                                                            .max(0.0_f32);
                                                    }
                                                }
                                            }

                                            // Priority 2: Exact untruncated timer/timestamp (neutral muted when paused!)
                                            let mut painted_time = false;
                                            if let Some((ref ts_lbl, time_kind)) = time_str {
                                                if budget >= time_exact_w {
                                                    let ts_col = match time_kind {
                                                        MindTimeKind::Live => p.ink_on(hue, fill),
                                                        MindTimeKind::Paused { .. }
                                                        | MindTimeKind::LastActive => p.muted,
                                                    };
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(ts_lbl)
                                                                .monospace()
                                                                .size(9.5_f32)
                                                                .color(ts_col),
                                                        )
                                                        .extend()
                                                        .selectable(false),
                                                    )
                                                    .on_hover_ui(|ui| match time_kind {
                                                        MindTimeKind::Live => {
                                                            ui.label("Elapsed time in current turn");
                                                        }
                                                        MindTimeKind::Paused { last_active } => {
                                                            let mut tip =
                                                                format!("Paused at {ts_lbl} UTC");
                                                            if let Some(last_ts) = last_active {
                                                                let last_lbl = clock(last_ts);
                                                                if last_lbl != *ts_lbl {
                                                                    tip.push_str(&format!(
                                                                        "\nLast active turn: {last_lbl} UTC"
                                                                    ));
                                                                }
                                                            }
                                                            ui.label(tip);
                                                        }
                                                        MindTimeKind::LastActive => {
                                                            ui.label(format!(
                                                                "Last active {ts_lbl} UTC"
                                                            ));
                                                        }
                                                    });
                                                    budget =
                                                        (budget - time_exact_w - r_gap).max(0.0_f32);
                                                    painted_time = true;
                                                }
                                            }

                                            // Priority 3: Single live throughput chip OR uniform resting counters (`9t · 1Δ ·`)
                                            if let Some(ref tp_str) = tp {
                                                if budget >= tp_exact_w {
                                                    paint_throughput_chip(
                                                        ui,
                                                        tp_str,
                                                        live_bps > 0.0_f32,
                                                        person.stream_bytes,
                                                        person.stream_observed_at,
                                                        p,
                                                        dark,
                                                    );
                                                    budget =
                                                        (budget - tp_exact_w - r_gap).max(0.0_f32);
                                                }
                                            } else if !is_live && !resting_candidates.is_empty() {
                                                let sep_suffix = if painted_time { " ·" } else { "" };
                                                let chosen =
                                                    resting_candidates.iter().find_map(|cand| {
                                                        let disp = format!("{cand}{sep_suffix}");
                                                        let g = WidgetText::from(
                                                            RichText::new(&disp)
                                                                .monospace()
                                                                .size(9.2_f32)
                                                                .color(p.muted),
                                                        )
                                                        .into_galley(
                                                            ui,
                                                            Some(TextWrapMode::Extend),
                                                            f32::INFINITY,
                                                            TextStyle::Small,
                                                        );
                                                        (g.size().x.ceil() <= budget).then_some(g)
                                                    });
                                                if let Some(mg) = chosen {
                                                    let msz = mg.size();
                                                    let (mr, mresp) = ui.allocate_exact_size(
                                                        vec2(msz.x.ceil(), row1_h),
                                                        Sense::hover(),
                                                    );
                                                    ui.painter().galley(
                                                        pos2(
                                                            mr.left(),
                                                            mr.center().y - msz.y * 0.5_f32,
                                                        ),
                                                        mg,
                                                        p.muted,
                                                    );
                                                    if let Some(full_tip) =
                                                        resting_candidates.first()
                                                    {
                                                        let full_tip = full_tip.clone();
                                                        mresp.on_hover_ui(move |ui| {
                                                            ui.label(&full_tip);
                                                        });
                                                    }
                                                    budget = (budget - msz.x.ceil() - r_gap)
                                                        .max(0.0_f32);
                                                }
                                            }

                                            // Priority 4: Compact 28px micro-spark in Docked live mode
                                            // OR inline phase stepper ONLY in Expanded wide mode.
                                            if !expanded && has_live_wave && budget >= 28.0_f32 {
                                                paint_micro_cadence_spark(
                                                    ui, trace, person, hue, time, p, dark,
                                                );
                                            } else if expanded
                                                && active_phase.is_some()
                                                && budget >= 84.0_f32
                                            {
                                                paint_inline_phase_stepper(
                                                    ui, person, hue, time, budget, selected, p,
                                                    dark,
                                                );
                                            }
                                        },
                                    );
                                }
                            },
                        )
                        .response
                        .interact(Sense::click())
                        .on_hover_cursor(CursorIcon::PointingHand);
                    let mut rej_chip_acted = false;
                    if let Some(r_rect) = rej_chip_rect {
                        let rej_count = person.consecutive_rejections;
                        let r_resp = ui
                            .interact(
                                r_rect,
                                ui.id().with(("mind-rej-chip", &person.id)),
                                Sense::click(),
                            )
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .on_hover_ui(|ui| match rejection_reason {
                                Some(why) => {
                                    ui.label(format!(
                                        "{rej_count} consecutive rejected decisions · Click to inspect\n{why}"
                                    ));
                                }
                                None => {
                                    ui.label(format!(
                                        "{rej_count} consecutive rejected decisions · Click to inspect"
                                    ));
                                }
                            });
                        if r_resp.clicked() {
                            if let Some(seq) = person.last_rejection_seq {
                                interaction.open_rejection_seq = Some(seq);
                            } else {
                                interaction.focus_persona = true;
                            }
                            rej_chip_acted = true;
                        }
                    }
                    if !rej_chip_acted && hdr.clicked() {
                        interaction.focus_persona = true;
                    }

                    // Row 2: Borderless human craft verbs (Docked) OR bars-only cadence wave + craft verbs (Expanded).
                    if show_row2 {
                        let mut trail_clicked = false;
                        ui.allocate_ui_with_layout(
                            vec2(inner_w, row2_h),
                            egui::Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.set_width(inner_w);
                                ui.set_min_height(row2_h);
                                ui.set_max_height(row2_h);
                                ui.spacing_mut().item_spacing.x = 6.0_f32;

                                if !expanded || !has_live_wave {
                                    let chip_tone = if person.tool_queued { p.amber } else { TEAL };
                                    if paint_inline_tool_trail(
                                        ui,
                                        active_tool_chip
                                            .as_ref()
                                            .map(|(l, t)| (l.as_str(), t.as_str())),
                                        &human_recent_tools,
                                        inner_w,
                                        row2_h,
                                        chip_tone,
                                        p,
                                        dark,
                                    ) {
                                        trail_clicked = true;
                                    }
                                } else if !has_trail {
                                    paint_cadence_wave_bars_only(
                                        ui, trace, person, hue, time, inner_w, row2_h, p, dark,
                                    );
                                } else {
                                    let chip_w =
                                        active_tool_chip.as_ref().map_or(0.0_f32, |(lbl, _)| {
                                            measure_mono_text_w(ui, lbl, 9.5_f32) + 12.0_f32
                                        });
                                    let recent_w = if human_recent_tools.is_empty() {
                                        0.0_f32
                                    } else {
                                        let joined = human_recent_tools.join(" › ");
                                        measure_mono_text_w(ui, &joined, 9.5_f32) + 4.0_f32
                                    };
                                    let both_gap = if active_tool_chip.is_some()
                                        && !human_recent_tools.is_empty()
                                    {
                                        5.0_f32
                                    } else {
                                        0.0_f32
                                    };
                                    let desired_trail_w = chip_w + both_gap + recent_w;
                                    let min_wave_w = 88.0_f32.min(inner_w);
                                    let (wave_w, actual_trail_w) =
                                        if inner_w - min_wave_w - 6.0_f32 < 40.0_f32 {
                                            (inner_w, 0.0_f32)
                                        } else {
                                            let max_trail_w = (inner_w - min_wave_w - 6.0_f32)
                                                .min((inner_w * 0.58_f32).clamp(72.0_f32, 232.0_f32));
                                            let trail_w = desired_trail_w.min(max_trail_w);
                                            let w = (inner_w - trail_w - 6.0_f32).max(min_wave_w);
                                            (w, (inner_w - w - 6.0_f32).max(0.0_f32))
                                        };

                                    paint_cadence_wave_bars_only(
                                        ui, trace, person, hue, time, wave_w, row2_h, p, dark,
                                    );
                                    if actual_trail_w >= 40.0_f32 {
                                        let chip_tone =
                                            if person.tool_queued { p.amber } else { TEAL };
                                        if paint_inline_tool_trail(
                                            ui,
                                            active_tool_chip
                                                .as_ref()
                                                .map(|(l, t)| (l.as_str(), t.as_str())),
                                            &human_recent_tools,
                                            actual_trail_w,
                                            row2_h,
                                            chip_tone,
                                            p,
                                            dark,
                                        ) {
                                            trail_clicked = true;
                                        }
                                    }
                                }
                            },
                        );
                        if trail_clicked {
                            interaction.open_persona_flow = Some(person.id.clone());
                        }
                    }

                    // Optional coral rejection reason banner (18px fixed)
                    if show_rej_banner {
                        if let Some(reason) = rejection_reason {
                            let rej_fill = widgets::dual_wash(p, dark, CORAL);
                            let rej_ink = p.ink_on(CORAL, rej_fill);
                            let cleaned_reason = sanitize_plain_single_line_preview(
                                &strip_workspace_prefixes(reason, view.root),
                            );
                            let line = format!(
                                "!{} Rejected: {}",
                                person.consecutive_rejections,
                                document::excerpt(&cleaned_reason, 96)
                            );
                            let (strip_r, strip_resp) = ui.allocate_exact_size(
                                vec2(inner_w, rej_banner_h),
                                Sense::click(),
                            );
                            let painter =
                                ui.painter().with_clip_rect(ui.clip_rect().intersect(strip_r));
                            painter.rect_filled(strip_r, CornerRadius::same(5), rej_fill);
                            painter.rect_stroke(
                                strip_r,
                                CornerRadius::same(5),
                                Stroke::new(0.75_f32, widgets::dual_border(p, dark, CORAL)),
                                StrokeKind::Inside,
                            );
                            let galley = WidgetText::from(
                                design::medium(&line, 10.5_f32).color(rej_ink),
                            )
                            .into_galley(
                                ui,
                                Some(TextWrapMode::Truncate),
                                (inner_w - 12.0_f32).max(40.0_f32),
                                TextStyle::Small,
                            );
                            painter.galley(
                                pos2(
                                    strip_r.left() + 6.0_f32,
                                    strip_r.center().y - galley.size().y * 0.5_f32,
                                ),
                                galley,
                                rej_ink,
                            );
                            let rej_count = person.consecutive_rejections;
                            if strip_resp
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_ui(|ui| {
                                    ui.label(format!(
                                        "{rej_count} consecutive rejected decisions · Click to inspect\n{reason}"
                                    ));
                                })
                                .clicked()
                            {
                                if let Some(seq) = person.last_rejection_seq {
                                    interaction.open_rejection_seq = Some(seq);
                                } else {
                                    interaction.focus_persona = true;
                                }
                            }
                        }
                    }

                    // Dedicated per-card pause banner ONLY when unique to this persona (deduplicated from shared dock pill!)
                    if show_pause_banner {
                        if let (Some(line), Some(raw_reason)) =
                            (pause_banner_line.as_deref(), unique_pause_reason)
                        {
                            let pause_fill = widgets::dual_wash(p, dark, CORAL);
                            let pause_ink = p.ink_on(CORAL, pause_fill);
                            let (strip_r, strip_resp) = ui.allocate_exact_size(
                                vec2(inner_w, pause_banner_h),
                                Sense::click(),
                            );
                            let painter =
                                ui.painter().with_clip_rect(ui.clip_rect().intersect(strip_r));
                            painter.rect_filled(strip_r, CornerRadius::same(5), pause_fill);
                            painter.rect_stroke(
                                strip_r,
                                CornerRadius::same(5),
                                Stroke::new(0.75_f32, widgets::dual_border(p, dark, CORAL)),
                                StrokeKind::Inside,
                            );
                            painter.rect_filled(
                                Rect::from_min_max(
                                    pos2(strip_r.left() + 1.5_f32, strip_r.top() + 3.0_f32),
                                    pos2(strip_r.left() + 3.5_f32, strip_r.bottom() - 3.0_f32),
                                ),
                                CornerRadius::same(1),
                                pause_ink,
                            );
                            let text_x = strip_r.left() + 8.0_f32;
                            let text_w = (strip_r.right() - text_x - 6.0_f32).max(40.0_f32);
                            let max_rows = if pause_banner_h >= 28.0_f32 { 2 } else { 1 };
                            let mut job = egui::text::LayoutJob::simple(
                                line.to_owned(),
                                FontId::proportional(10.5_f32),
                                pause_ink,
                                text_w,
                            );
                            job.wrap.max_rows = max_rows;
                            job.wrap.overflow_character = Some('…');
                            let galley = ui.painter().layout_job(job);
                            let gy = (strip_r.center().y - galley.size().y * 0.5_f32)
                                .max(strip_r.top() + 2.0_f32);
                            painter.galley(pos2(text_x, gy), galley, pause_ink);
                            if strip_resp
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_ui(|ui| {
                                    let hdr = match pause_ts {
                                        Some(pts) => format!(
                                            "Paused at {} UTC · Click to inspect in Persona drawer",
                                            clock(pts)
                                        ),
                                        None => {
                                            "Paused · Click to inspect in Persona drawer".to_owned()
                                        }
                                    };
                                    ui.label(format!("{hdr}\n{raw_reason}"));
                                })
                                .clicked()
                            {
                                interaction.focus_persona = true;
                            }
                        }
                    }

                    // Row 3 (flex): Borderless Dual-Channel Live Well OR Calm Contemplating Well OR Recessed Response/Stance Well
                    if pane_h >= 16.0_f32 {
                        ui.allocate_ui_with_layout(
                            vec2(inner_w, pane_h),
                            egui::Layout::top_down(Align::Min),
                            |ui| {
                                ui.set_width(inner_w);
                                ui.set_min_height(pane_h);
                                ui.set_max_height(pane_h);
                                let painted_live = is_live
                                    && paint_dual_channel_live_well(
                                        ui, view, person, hue, time, inner_w, pane_h, expanded, p,
                                        dark,
                                    );
                                if !painted_live {
                                    let last_response =
                                        flow_persona.and_then(|fp| fp.last_response.as_deref());
                                    if is_live {
                                        // Calm Contemplating well during live transitions (no clashing `PREVIOUS` + `Streaming decision`!)
                                        paint_contemplating_live_well(
                                            ui,
                                            person,
                                            last_response,
                                            hue,
                                            time,
                                            inner_w,
                                            pane_h,
                                            p,
                                            dark,
                                        );
                                    } else {
                                        let recent_peer_relay = latest_outgoing_peer_relay(
                                            view,
                                            &person.id,
                                            eff_work,
                                            last_response,
                                        );
                                        match paint_response_or_stance_well(
                                            ui,
                                            view,
                                            person,
                                            last_response,
                                            recent_peer_relay,
                                            hue,
                                            inner_w,
                                            pane_h,
                                            expanded,
                                            p,
                                            dark,
                                        ) {
                                            ResponseWellClick::None => {}
                                            ResponseWellClick::OpenPersonaFlow => {
                                                interaction.open_persona_flow =
                                                    Some(person.id.clone());
                                            }
                                            ResponseWellClick::InspectRelay(rid) => {
                                                interaction.inspect_flow_relay = Some((rid, false));
                                            }
                                        }
                                    }
                                }
                            },
                        );
                    }

                    // Row 4a: Embedded Command Strip (21px flat hairline in Docked, 34px 2-line in Expanded)
                    if show_cmd {
                        if let Some(cmd) = live_or_last_cmd {
                            let (clicked_cmd, flipped_to_delta) = paint_persona_command_strip(
                                ui,
                                cmd,
                                view.root,
                                inner_w,
                                cmd_strip_h,
                                can_toggle_strip,
                                p,
                                dark,
                            );
                            if flipped_to_delta {
                                interaction.toggle_strip_pref = Some(CardStripKind::Delta);
                            } else if clicked_cmd {
                                interaction.inspect_flow_relay = Some((cmd.id, false));
                            }
                        }
                    }

                    // Row 4b: Embedded Visual Diff Strip (21px flat inline in Docked, 30px plaque in Expanded)
                    if show_rev {
                        if let (Some(rev), Some(svc)) = (latest_rev, delta_service.as_deref_mut()) {
                            let (clicked_rev, flipped_to_cmd) = paint_persona_latest_change_strip(
                                ui,
                                rev,
                                latest_delta.as_deref(),
                                svc,
                                hue,
                                inner_w,
                                rev_strip_h,
                                can_toggle_strip,
                                p,
                                dark,
                            );
                            if flipped_to_cmd {
                                interaction.toggle_strip_pref = Some(CardStripKind::Command);
                            } else if clicked_rev {
                                interaction.open_rev_id = Some(rev.id);
                            }
                        }
                    }

                    // Row 5 (18–20px fixed): ALWAYS-VISIBLE Mind Weather Footer
                    // Compact 3-bar VAD micro-glyph + Character Compass Drives + clickable recipient passing pill.
                    if has_weather {
                        let mut passed_clicked = false;
                        let mut weather_clicked = false;
                        egui::Sides::new()
                            .height(row_weather_h)
                            .spacing(6.0_f32)
                            .shrink_left()
                            .show(
                                ui,
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                                    let left_resp = ui
                                        .horizontal_centered(|ui| {
                                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                                            if let Some(vad) = person.vad {
                                                if expanded && ui.available_width() >= 250.0_f32 {
                                                    paint_inline_vad_gauges(
                                                        ui,
                                                        vad,
                                                        hue,
                                                        !person.top_drives.is_empty(),
                                                        p,
                                                        dark,
                                                    );
                                                } else {
                                                    paint_compact_vad_bars(ui, vad, hue, p, dark);
                                                }
                                            }
                                            if !person.top_drives.is_empty() {
                                                paint_top_shift_drives(ui, person, hue, p, dark);
                                            } else if person.epoch == 0 {
                                                let unborn_footer = if is_live {
                                                    "Forging E1 compass…"
                                                } else {
                                                    "E0 · Unborn seed · lazy-on-invite"
                                                };
                                                ui.add(
                                                    egui::Label::new(
                                                        design::italic(unborn_footer, 10.0_f32)
                                                            .color(p.muted),
                                                    )
                                                    .truncate()
                                                    .selectable(false),
                                                );
                                            }
                                        })
                                        .response
                                        .interact(Sense::click())
                                        .on_hover_cursor(CursorIcon::PointingHand);
                                    if left_resp.clicked() {
                                        weather_clicked = true;
                                    }
                                },
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0_f32;
                                    if !person.state.is_live() {
                                        if let Some(fp) = flow_persona {
                                            if let Some(target) = fp.last_passed_to.as_ref() {
                                                if paint_passing_pill(
                                                    ui,
                                                    view,
                                                    target,
                                                    fp.last_passed_snippet.as_deref(),
                                                    fp.last_passed_created,
                                                    p,
                                                    dark,
                                                ) {
                                                    passed_clicked = true;
                                                }
                                            }
                                        }
                                    }
                                    if let Some(ref short_m) = primary_model_short {
                                        let max_m_w =
                                            ui.available_width().min(108.0_f32).max(0.0_f32);
                                        if max_m_w >= 44.0_f32 {
                                            let mg = WidgetText::from(
                                                RichText::new(short_m)
                                                    .monospace()
                                                    .size(theme::CAPTION_TEXT.min(10.0_f32))
                                                    .color(p.muted),
                                            )
                                            .into_galley(
                                                ui,
                                                Some(TextWrapMode::Truncate),
                                                (max_m_w - 8.0_f32).max(28.0_f32),
                                                TextStyle::Small,
                                            );
                                            let msz = mg.size();
                                            let mw = (msz.x + 8.0_f32).ceil().min(max_m_w);
                                            let (mr, mresp) = ui.allocate_exact_size(
                                                vec2(mw, 15.0_f32),
                                                Sense::hover(),
                                            );
                                            ui.painter().rect(
                                                mr,
                                                CornerRadius::same(4),
                                                p.field,
                                                Stroke::new(0.65_f32, p.hairline),
                                                StrokeKind::Inside,
                                            );
                                            ui.painter().galley(
                                                pos2(
                                                    mr.center().x - msz.x * 0.5_f32,
                                                    mr.center().y - msz.y * 0.5_f32,
                                                ),
                                                mg,
                                                p.muted,
                                            );
                                            if let Some(raw_m) = primary_model_raw {
                                                let route = person.provider_route.trim();
                                                let wc_note = person
                                                    .active_workcell
                                                    .as_ref()
                                                    .or(person.recent_workcell.as_ref())
                                                    .map(|wc| {
                                                        let state_lbl = if wc.is_active {
                                                            "Live ACP"
                                                        } else {
                                                            "Recent ACP"
                                                        };
                                                        format!(
                                                            "\n{state_lbl}: {}",
                                                            wc.badge_label()
                                                        )
                                                    })
                                                    .unwrap_or_default();
                                                let tip = if route.is_empty() {
                                                    format!("Primary model: {raw_m}{wc_note}")
                                                } else {
                                                    format!(
                                                        "Primary model: {raw_m}\nRoute: {route}{wc_note}"
                                                    )
                                                };
                                                mresp.on_hover_text(tip);
                                            }
                                        }
                                    }
                                },
                            );
                        if passed_clicked {
                            if let Some(rid) = flow_persona.and_then(|fp| fp.last_passed_relay_id)
                            {
                                interaction.inspect_flow_relay = Some((rid, false));
                            } else {
                                interaction.open_persona_flow = Some(person.id.clone());
                            }
                        } else if weather_clicked {
                            interaction.focus_persona = true;
                        }
                    }
                })
        },
    );

    // Top specular/accent specimen chrome + persona-identity 2.5px left spine
    // (always in the persona's own hue when live/resting/paused; coral ONLY on real errors).
    let rect = card_resp.inner.response.rect;
    let spine_tone = if is_error_posture {
        CORAL
    } else if person.state == NowState::Ready {
        theme::GREEN
    } else {
        hue
    };
    let chrome_tone = if is_error_posture {
        Some(CORAL)
    } else if is_live || selected {
        Some(hue)
    } else {
        None
    };
    design::specimen_card_chrome(ui.painter(), rect, 10.0_f32, chrome_tone, p, dark);
    let spine_r = Rect::from_min_max(
        pos2(rect.left() + 2.0_f32, rect.top() + 8.0_f32),
        pos2(rect.left() + 4.5_f32, rect.bottom() - 8.0_f32),
    );
    if spine_r.height() >= 8.0_f32 {
        let spine_alpha = if is_live || selected {
            0.88_f32
        } else if is_error_posture {
            0.80_f32
        } else {
            0.55_f32
        };
        let spine_col = p.ink_on(spine_tone, fill).gamma_multiply(spine_alpha);
        ui.painter()
            .rect_filled(spine_r, CornerRadius::same(2), spine_col);
    }

    interaction
}

fn is_stepping_in(person: &PersonaNow) -> bool {
    person
        .active_phase_detail
        .as_deref()
        .is_some_and(|d| d.to_ascii_lowercase().contains("invitation"))
        || person
            .tool
            .as_deref()
            .is_some_and(|t| t.contains("peer.respond"))
        || (person.live_peer_target.is_none()
            && person.live_peer_text.as_deref().is_some_and(|s| {
                let t = s.trim_start();
                t.starts_with("Accepting") || t.starts_with("Declining")
            }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MindStatusKind {
    Thinking,
    SteppingIn,
    ToPeer,
    Composing,
    Acting,
    Waiting,
    Paused,
    Ready,
    Uncertain,
    Canceled,
    Invited,
    Stopped,
    Declined,
    Departed,
    Retired,
    Idle,
}

impl MindStatusKind {
    fn from_persona(person: &PersonaNow) -> Self {
        match person.state {
            NowState::Acting => {
                if person
                    .live_reply
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    Self::Composing
                } else if is_stepping_in(person) {
                    Self::SteppingIn
                } else {
                    Self::Acting
                }
            }
            NowState::Thinking => {
                let has_reply = person
                    .live_reply
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                    || matches!(
                        person.active_phase_detail.as_deref(),
                        Some("Streaming response" | "Composing")
                    );
                if has_reply {
                    return Self::Composing;
                }
                if is_stepping_in(person) {
                    return Self::SteppingIn;
                }
                let has_peer = person
                    .live_peer_text
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                    || person.live_kind == Some(LivePreviewKind::PeerMessage)
                    || person.live_peer_target.is_some()
                    || person.active_phase_detail.as_deref() == Some("To Peer")
                    || person.live_draft.as_deref().is_some_and(|d| {
                        let t = d.trim_start();
                        t.starts_with("Tools: peer.") || t.starts_with("Tool: peer.")
                    });
                if person.call_stage == "tool" || person.tool.is_some() {
                    Self::Acting
                } else if has_peer {
                    Self::ToPeer
                } else {
                    Self::Thinking
                }
            }
            NowState::Waiting => Self::Waiting,
            NowState::Paused => Self::Paused,
            NowState::Ready => Self::Ready,
            NowState::Uncertain => Self::Uncertain,
            NowState::Canceled => Self::Canceled,
            NowState::Invited => Self::Invited,
            NowState::Stopped => Self::Stopped,
            NowState::Declined => Self::Declined,
            NowState::Departed => Self::Departed,
            NowState::Retired => Self::Retired,
            NowState::Idle => Self::Idle,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Thinking => "Thinking",
            Self::SteppingIn => "Stepping in",
            Self::ToPeer => "To Peer",
            Self::Composing => "Composing",
            Self::Acting => "Acting",
            Self::Waiting => "Waiting",
            Self::Paused => "Paused",
            Self::Ready => "Ready",
            Self::Uncertain => "Uncertain",
            Self::Canceled => "Canceled",
            Self::Invited => "Invited",
            Self::Stopped => "Stopped",
            Self::Declined => "Declined",
            Self::Departed => "Departed",
            Self::Retired => "Retired",
            Self::Idle => "Quiet",
        }
    }

    fn tone(self, persona_hue: Color32, p: theme::Palette) -> Color32 {
        match self {
            Self::Thinking => p.purple,
            Self::SteppingIn => p.amber,
            Self::ToPeer => p.blue,
            Self::Composing | Self::Ready => p.green,
            Self::Acting => TEAL,
            Self::Waiting => p.amber,
            Self::Paused => p.amber,
            Self::Uncertain | Self::Canceled => CORAL,
            Self::Invited => persona_hue,
            Self::Stopped | Self::Declined | Self::Departed | Self::Retired | Self::Idle => p.muted,
        }
    }
}

fn measure_status_pill_w(ui: &Ui, status: MindStatusKind) -> f32 {
    WidgetText::from(design::semibold(status.label(), 9.5_f32))
        .into_galley(
            ui,
            Some(TextWrapMode::Extend),
            f32::INFINITY,
            TextStyle::Small,
        )
        .size()
        .x
        .ceil()
        + 10.0_f32
}

fn measure_e0_badge_w(ui: &Ui) -> f32 {
    WidgetText::from(design::mono_bold("E0", 9.2_f32))
        .into_galley(
            ui,
            Some(TextWrapMode::Extend),
            f32::INFINITY,
            TextStyle::Small,
        )
        .size()
        .x
        .ceil()
        + 9.0_f32
}

fn paint_e0_badge(ui: &mut Ui, p: theme::Palette, dark: bool) {
    let fill = widgets::dual_wash(p, dark, p.amber);
    let ink = p.ink_on(p.amber, fill);
    let stroke_col = if dark {
        ink.gamma_multiply(0.38_f32)
    } else {
        p.border_for(p.amber)
    };
    let g = WidgetText::from(design::mono_bold("E0", 9.2_f32).color(ink))
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
    let sz = g.size();
    let (r, resp) = ui.allocate_exact_size(vec2(sz.x.ceil() + 9.0_f32, 15.5_f32), Sense::hover());
    ui.painter().rect(
        r,
        CornerRadius::same(5),
        fill,
        Stroke::new(0.75_f32, stroke_col),
        StrokeKind::Inside,
    );
    ui.painter().galley(
        pos2(r.center().x - sz.x * 0.5_f32, r.center().y - sz.y * 0.5_f32),
        g,
        ink,
    );
    resp.on_hover_text("Unborn seed (Epoch 0) — compass activates lazily on first invite");
}

#[allow(clippy::too_many_arguments)]
fn paint_status_pill(
    ui: &mut Ui,
    status: MindStatusKind,
    state: NowState,
    hue: Color32,
    waiting_on: Option<&str>,
    pause_reason: Option<&str>,
    p: theme::Palette,
    dark: bool,
) {
    let tone = status.tone(hue, p);
    let fill = if tone == p.muted {
        p.field
    } else {
        widgets::dual_wash(p, dark, tone)
    };
    let ink = p.ink_on(tone, fill);
    let stroke_col = if dark {
        ink.gamma_multiply(0.38_f32)
    } else {
        p.border_for(tone)
    };
    let g = WidgetText::from(design::semibold(status.label(), 9.5_f32).color(ink))
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
    let sz = g.size();
    let (r, resp) = ui.allocate_exact_size(vec2(sz.x.ceil() + 10.0_f32, 15.5_f32), Sense::hover());
    ui.painter().rect(
        r,
        CornerRadius::same(7),
        fill,
        Stroke::new(0.75_f32, stroke_col),
        StrokeKind::Inside,
    );
    ui.painter().galley(
        pos2(r.center().x - sz.x * 0.5_f32, r.center().y - sz.y * 0.5_f32),
        g,
        ink,
    );
    if state == NowState::Waiting {
        let wait_reason = waiting_on.map(str::trim).filter(|s| !s.is_empty());
        resp.on_hover_ui(|ui| {
            if let Some(reason) = wait_reason {
                ui.label(format!(
                    "{reason}\nWaiting on chosen arrival/timer · explicit resume or brief amendment also wakes"
                ));
            } else {
                ui.label(
                    "Waiting on chosen arrival/timer · explicit resume or brief amendment also wakes",
                );
            }
        });
    } else if matches!(state, NowState::Paused | NowState::Canceled) {
        let reason = pause_reason.map(str::trim).filter(|s| !s.is_empty());
        let prefix = if state == NowState::Canceled {
            "Canceled"
        } else {
            "Paused"
        };
        resp.on_hover_ui(|ui| match reason {
            Some(r) => {
                ui.label(format!("{prefix}: {r}"));
            }
            None => {
                ui.label(format!("Scheduling {}", prefix.to_ascii_lowercase()));
            }
        });
    } else if state == NowState::Uncertain {
        resp.on_hover_ui(|ui| {
            ui.label("Uncertain tool or model outcome — verify before retrying");
        });
    } else if state == NowState::Declined {
        resp.on_hover_ui(|ui| {
            ui.label("Declined invitation to join this work");
        });
    } else if state == NowState::Departed {
        resp.on_hover_ui(|ui| {
            ui.label("Voluntarily departed from this work");
        });
    } else if state == NowState::Retired {
        resp.on_hover_ui(|ui| {
            ui.label("Retired from active workspace participation");
        });
    }
}

/// Compact `20×20` Valence × Arousal Circumplex micro-dot instrument.
/// Horizontal = Valence (`−1..+1`), Vertical = Arousal (`−1..+1`, up = high activation),
/// dot diameter subtly reflects Dominance.
fn paint_circumplex_micro_dot(
    ui: &mut Ui,
    vad: [f32; 3],
    hue: Color32,
    p: theme::Palette,
    dark: bool,
) {
    let [v_raw, a_raw, d_raw] = vad;
    if !(v_raw.is_finite() && a_raw.is_finite() && d_raw.is_finite()) {
        return;
    }
    let v = v_raw.clamp(-1.0_f32, 1.0_f32);
    let a = a_raw.clamp(-1.0_f32, 1.0_f32);
    let d = d_raw.clamp(-1.0_f32, 1.0_f32);

    let (rect, resp) = ui.allocate_exact_size(vec2(20.0_f32, 20.0_f32), Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
        let center = rect.center();
        let radius = 8.5_f32;
        let well_fill = if dark { p.plinth } else { p.field };
        painter.circle_filled(center, radius, well_fill);
        painter.circle_stroke(center, radius, Stroke::new(0.75_f32, p.hairline));

        let axis_r = radius - 1.5_f32;
        let axis_stroke = Stroke::new(0.6_f32, p.hairline.gamma_multiply(0.9_f32));
        painter.line_segment(
            [
                pos2(center.x - axis_r, center.y),
                pos2(center.x + axis_r, center.y),
            ],
            axis_stroke,
        );
        painter.line_segment(
            [
                pos2(center.x, center.y - axis_r),
                pos2(center.x, center.y + axis_r),
            ],
            axis_stroke,
        );

        let r_max = radius - 2.4_f32;
        let mag = (v * v + a * a).sqrt();
        let (nx, ny) = if mag > 1.0_f32 {
            (v / mag, -a / mag)
        } else {
            (v, -a)
        };
        let dot_pos = pos2(center.x + nx * r_max, center.y + ny * r_max);
        let (_, mood_tone) = vad_mood_tag(v, a, d, hue, p);
        let dot_tone = if mood_tone == p.muted {
            if v >= 0.0_f32 && a >= 0.0_f32 {
                theme::GREEN
            } else if v >= 0.0_f32 {
                TEAL
            } else if a >= 0.0_f32 {
                CORAL
            } else {
                p.purple
            }
        } else {
            mood_tone
        };
        let dot_ink = p.ink_on(dot_tone, well_fill);
        let core_r = (1.8_f32 + 0.6_f32 * ((d + 1.0_f32) * 0.5_f32)).clamp(1.7_f32, 2.5_f32);
        painter.circle_filled(dot_pos, core_r + 1.6_f32, dot_ink.gamma_multiply(0.28_f32));
        painter.circle_filled(dot_pos, core_r, dot_ink);
    }

    let (mood_lbl, _) = vad_mood_tag(v, a, d, hue, p);
    resp.on_hover_ui(move |ui| {
        ui.label(format!(
            "{mood_lbl} · Valence {v:+.2} · Arousal {a:+.2} · Dominance {d:+.2}"
        ));
    });
}

/// Compact `26×12px` 3-bar `V A D` micro-glyph always visible in Row 5 alongside top compass
/// drives so affect is never hidden on narrow 4-column cards, with full numeric VAD on hover.
fn paint_compact_vad_bars(
    ui: &mut Ui,
    vad: [f32; 3],
    hue: Color32,
    p: theme::Palette,
    dark: bool,
) {
    let [v_raw, a_raw, d_raw] = vad;
    if !(v_raw.is_finite() && a_raw.is_finite() && d_raw.is_finite()) {
        return;
    }
    let v = v_raw.clamp(-1.0_f32, 1.0_f32);
    let a = a_raw.clamp(-1.0_f32, 1.0_f32);
    let d = d_raw.clamp(-1.0_f32, 1.0_f32);

    let (rect, resp) = ui.allocate_exact_size(vec2(26.0_f32, 14.0_f32), Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
        let bg = if dark { p.plinth } else { p.field };
        painter.rect(
            rect,
            CornerRadius::same(4),
            bg,
            Stroke::new(0.65_f32, p.hairline),
            StrokeKind::Inside,
        );
        let cy = rect.center().y;
        let inner = rect.shrink2(vec2(3.5_f32, 2.5_f32));
        painter.line_segment(
            [pos2(inner.left(), cy), pos2(inner.right(), cy)],
            Stroke::new(0.6_f32, p.hairline),
        );
        let vals = [
            (v, if v >= 0.0_f32 { theme::GREEN } else { CORAL }),
            (a, if a >= 0.0_f32 { p.amber } else { TEAL }),
            (d, hue),
        ];
        let slot_w = inner.width() / 3.0_f32;
        let bar_w = (slot_w - 2.0_f32).clamp(2.5_f32, 4.5_f32);
        let half_max = (inner.height() * 0.5_f32).max(2.0_f32);
        for (i, (val, tone)) in vals.into_iter().enumerate() {
            let cx = inner.left() + (i as f32 + 0.5_f32) * slot_w;
            let mag = (val.abs() * half_max).max(1.2_f32);
            let bar_r = if val >= 0.0_f32 {
                Rect::from_min_max(
                    pos2(cx - bar_w * 0.5_f32, cy - mag),
                    pos2(cx + bar_w * 0.5_f32, cy),
                )
            } else {
                Rect::from_min_max(
                    pos2(cx - bar_w * 0.5_f32, cy),
                    pos2(cx + bar_w * 0.5_f32, cy + mag),
                )
            };
            painter.rect_filled(bar_r, CornerRadius::same(1), p.ink_on(tone, bg));
        }
    }

    let (mood_lbl, _) = vad_mood_tag(v, a, d, hue, p);
    resp.on_hover_ui(move |ui| {
        ui.label(format!(
            "{mood_lbl} · Valence {v:+.2} · Arousal {a:+.2} · Dominance {d:+.2}"
        ));
    });
}

pub(in crate::desktop::neural::stage) enum LiveChannelKind<'a> {
    /// Inner Thinking: translucent amethyst wash + breathing amethyst spine + italic (`BODY_TEXT` full, `SMALL_TEXT` dual-channel compressed).
    Thinking { eyebrow: &'a str, compressed: bool },
    /// Outward Speech / Peer Dialogue / Live Workcell: crisp upright Inter (`SMALL_TEXT`) + directional/workcell pill.
    Speech {
        recipient_label: &'a str,
        recipient_tone: Color32,
        recipient_tooltip: Option<&'a str>,
        truncated_tail: bool,
    },
}

pub(in crate::desktop::neural::stage) fn format_workcell_hover_tooltip(wc: &WorkcellSummary) -> String {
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
            .unwrap_or(if wc.is_active {
                "Resolving model…"
            } else {
                "Model unavailable"
            })
            .to_owned(),
    };
    let hdr = if wc.is_active {
        "Live ACP Workcell"
    } else {
        "Recent ACP Workcell"
    };
    format!(
        "{hdr}\nSurface: {surface}\nModel: {resolved}\nStatus: {}",
        wc.status
    )
}

#[allow(clippy::too_many_arguments)]
pub(in crate::desktop::neural::stage) fn paint_dual_channel_live_well(
    ui: &mut Ui,
    view: &View,
    person: &PersonaNow,
    hue: Color32,
    time: f64,
    well_w: f32,
    well_h: f32,
    expanded: bool,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let raw_reasoning = person
        .live_reasoning
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let raw_peer_text = person
        .live_peer_text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let raw_reply_text = person
        .live_reply
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // Sanitize raw voice strings so `[Turn N · ...]` and `Tools: peer.message · ` become clean eyebrows.
    let reasoning_clean: Option<(String, String)> = raw_reasoning.and_then(|r| {
        let (hint, body) = sanitize_live_voice_prose(r);
        let text = if body.is_empty() {
            hint.clone().unwrap_or_default()
        } else {
            body
        };
        (!text.is_empty()).then(|| {
            (
                hint.unwrap_or_else(|| "THINKING".to_owned())
                    .to_ascii_uppercase(),
                text,
            )
        })
    });

    let in_social_work = person
        .work
        .as_deref()
        .and_then(|wid| view.model.work(wid))
        .is_some_and(|w| w.is_social());
    let reply_recipient_label = if in_social_work { "To Room" } else { "→ You" };
    let stepping_in = is_stepping_in(person);

    let peer_target_badge = |fallback_lbl: &str| -> (String, Color32) {
        if stepping_in {
            return ("Invitation".to_owned(), p.amber);
        }
        match person
            .live_peer_target
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty() && *t != "*")
        {
            Some(t) if t.eq_ignore_ascii_case("user") => ("→ You".to_owned(), p.amber),
            Some(pid) if view.model.persona(pid).is_some() => (
                format!("→ {}", clip(view.model.label(pid), 14)),
                view.color(pid),
            ),
            Some(other) => (format!("→ {}", clip(other, 14)), p.blue),
            None => (fallback_lbl.to_owned(), p.blue),
        }
    };

    let mut outward: Option<(String, String, Color32, bool, Option<String>)> = raw_reply_text
        .and_then(|rt| {
            let (_, body) = sanitize_live_voice_prose(rt);
            let text = if body.is_empty() {
                rt.to_owned()
            } else {
                body
            };
            (!text.is_empty()).then(|| {
                (
                    text,
                    reply_recipient_label.to_owned(),
                    hue,
                    person.draft_truncated,
                    None,
                )
            })
        })
        .or_else(|| {
            raw_peer_text.and_then(|pt| {
                let (hint, body) = sanitize_live_voice_prose(pt);
                let text = if body.is_empty() {
                    hint.clone().unwrap_or_default()
                } else {
                    body
                };
                if text.is_empty() {
                    return None;
                }
                let hint_is_invitation = hint
                    .as_deref()
                    .is_some_and(|h| h.to_ascii_lowercase().contains("invitation"));
                let (lbl, tone) = if stepping_in || hint_is_invitation {
                    ("Invitation".to_owned(), p.amber)
                } else {
                    peer_target_badge("To Room")
                };
                Some((text, lbl, tone, false, None))
            })
        });

    // For delegated workcells (ACP / Gemini Browser), always surface `live_draft` in the
    // outward channel with a teal `wc.badge_label()` pill + full model hover tooltip —
    // even when `live_reasoning` is also present — so live ACP output/model attribution is unmistakable.
    if (person.call_stage == "workcell" || person.active_workcell.is_some()) && outward.is_none() {
        if let Some(raw_wc) = person
            .live_draft
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let duplicates_reasoning = reasoning_clean
                .as_ref()
                .is_some_and(|(_, r)| r.trim() == raw_wc);
            if !duplicates_reasoning {
                let badge = person
                    .active_workcell
                    .as_ref()
                    .map(|wc| wc.badge_label())
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        person
                            .active_phase_detail
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| "Workcell".to_owned());
                let wc_tip = person
                    .active_workcell
                    .as_ref()
                    .map(format_workcell_hover_tooltip);
                outward = Some((
                    raw_wc.to_owned(),
                    badge,
                    p.teal,
                    person.draft_truncated,
                    wc_tip,
                ));
            }
        }
    }

    // Fallback to legacy `live_draft` when neither typed channel is populated yet.
    let mut thinking_fallback: Option<(String, String)> = None;
    if reasoning_clean.is_none() && outward.is_none() {
        if let Some(raw_legacy) = person
            .live_draft
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let (hint, body) = sanitize_live_voice_prose(raw_legacy);
            let text = if body.is_empty() {
                hint.clone().unwrap_or_else(|| raw_legacy.to_owned())
            } else {
                body
            };
            let is_reply_like = person.active_phase_detail.as_deref().is_some_and(|d| {
                matches!(d, "Streaming response" | "Composing" | "To Peer")
            });
            if let Some(h) = hint {
                let h_low = h.to_ascii_lowercase();
                if h_low.contains("invitation") || (stepping_in && h_low.contains("peer")) {
                    outward = Some((text, "Invitation".to_owned(), p.amber, false, None));
                } else if h_low.contains("peer") {
                    let (lbl, tone) = peer_target_badge(&h);
                    outward = Some((text, lbl, tone, false, None));
                } else {
                    thinking_fallback = Some((h.to_ascii_uppercase(), text));
                }
            } else if is_reply_like {
                let (lbl, tone) = if stepping_in {
                    ("Invitation".to_owned(), p.amber)
                } else if person.active_phase_detail.as_deref() == Some("To Peer") {
                    peer_target_badge("To Room")
                } else {
                    (reply_recipient_label.to_owned(), hue)
                };
                outward = Some((text, lbl, tone, person.draft_truncated, None));
            } else {
                thinking_fallback = Some((
                    if stepping_in {
                        "INVITATION"
                    } else {
                        "THINKING"
                    }
                    .to_owned(),
                    text,
                ));
            }
        }
    }

    let thinking = reasoning_clean.or(thinking_fallback);
    if thinking.is_none() && outward.is_none() {
        return false;
    }

    match (thinking, outward) {
        (Some((think_hdr, think)), Some((speech, recip_lbl, recip_tone, truncated, recip_tip)))
            if well_h >= 72.0_f32 =>
        {
            let split_gap = 3.0_f32;
            let think_h = if expanded {
                ((well_h - split_gap) * 0.36_f32).clamp(44.0_f32, 240.0_f32)
            } else {
                ((well_h - split_gap) * 0.38_f32).clamp(32.0_f32, 110.0_f32)
            };
            let speech_h = (well_h - split_gap - think_h).max(32.0_f32);
            ui.spacing_mut().item_spacing.y = split_gap;
            paint_borderless_live_channel_inner(
                ui,
                ("live-thinking", &person.id),
                Some(person.call_id.as_deref()),
                !expanded,
                &think,
                LiveChannelKind::Thinking {
                    eyebrow: &think_hdr,
                    compressed: true,
                },
                time,
                well_w,
                think_h,
                false,
                p,
                dark,
            );
            paint_borderless_live_channel_inner(
                ui,
                ("live-speech", &person.id),
                Some(person.call_id.as_deref()),
                !expanded,
                &speech,
                LiveChannelKind::Speech {
                    recipient_label: &recip_lbl,
                    recipient_tone: recip_tone,
                    recipient_tooltip: recip_tip.as_deref(),
                    truncated_tail: truncated,
                },
                time,
                well_w,
                speech_h,
                true,
                p,
                dark,
            );
        }
        (_, Some((speech, recip_lbl, recip_tone, truncated, recip_tip))) => {
            paint_borderless_live_channel_inner(
                ui,
                ("live-speech", &person.id),
                Some(person.call_id.as_deref()),
                !expanded,
                &speech,
                LiveChannelKind::Speech {
                    recipient_label: &recip_lbl,
                    recipient_tone: recip_tone,
                    recipient_tooltip: recip_tip.as_deref(),
                    truncated_tail: truncated,
                },
                time,
                well_w,
                well_h,
                true,
                p,
                dark,
            );
        }
        (Some((think_hdr, think)), None) => {
            paint_borderless_live_channel_inner(
                ui,
                ("live-thinking", &person.id),
                Some(person.call_id.as_deref()),
                !expanded,
                &think,
                LiveChannelKind::Thinking {
                    eyebrow: &think_hdr,
                    compressed: false,
                },
                time,
                well_w,
                well_h,
                true,
                p,
                dark,
            );
        }
        (None, None) => unreachable!(),
    }
    true
}

const COMPRESSED_LIVE_TAIL_CHARS: usize = 520;
const COMPACT_LIVE_TAIL_CHARS: usize = 900;
const SW_GL_EXPANDED_LIVE_TAIL_CHARS: usize = 1600;

fn clean_live_tail_slice(text: &str, max_chars: usize) -> &str {
    if text.len() <= max_chars {
        return text;
    }
    let mut start_byte = text.len();
    let mut seen = 0usize;
    for (idx, _) in text.char_indices().rev() {
        start_byte = idx;
        seen += 1;
        if seen >= max_chars {
            break;
        }
    }
    if start_byte == 0 {
        return text;
    }
    let tail = &text[start_byte..];
    let max_skip = tail.len() / 4;
    if let Some(rel) = tail.find("\n\n") {
        if rel <= max_skip {
            let after = tail[rel + 2..].trim_start_matches(['\n', '\r']);
            if !after.is_empty() {
                return after;
            }
        }
    }
    if let Some(rel) = tail.find('\n') {
        if rel <= max_skip / 2 {
            let after = tail[rel + 1..].trim_start_matches(['\n', '\r']);
            if !after.is_empty() {
                return after;
            }
        }
    }
    if let Some(rel) = tail.find(char::is_whitespace) {
        let after = tail[rel..].trim_start();
        if !after.is_empty() {
            return after;
        }
    }
    tail
}

#[allow(clippy::too_many_arguments)]
fn paint_borderless_live_channel_inner(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash,
    track_call_id: Option<Option<&str>>,
    compact_docked: bool,
    text: &str,
    channel: LiveChannelKind<'_>,
    time: f64,
    well_w: f32,
    well_h: f32,
    show_caret: bool,
    p: theme::Palette,
    dark: bool,
) {
    let breath = 0.45_f32 + 0.55_f32 * design::organic_breath(time, 3.6_f64, 0.0_f64);
    let (bg_fill, spine_tone, font_size, base_style, text_col, caret_tone) = match &channel {
        LiveChannelKind::Thinking { compressed, .. } => {
            let bg = p
                .panel
                .lerp_to_gamma(p.purple, if dark { 0.095_f32 } else { 0.055_f32 });
            let ink = p
                .text
                .lerp_to_gamma(p.muted, if dark { 0.14_f32 } else { 0.10_f32 });
            let sz = if *compressed {
                theme::SMALL_TEXT
            } else {
                theme::BODY_TEXT
            };
            (
                bg,
                p.purple,
                sz,
                ProseBaseStyle::EditorialItalic,
                ink,
                p.purple,
            )
        }
        LiveChannelKind::Speech { recipient_tone, .. } => {
            let bg = if dark {
                p.panel.lerp_to_gamma(p.text, 0.042_f32)
            } else {
                Color32::from_rgb(255, 253, 248)
            };
            (
                bg,
                *recipient_tone,
                theme::SMALL_TEXT,
                ProseBaseStyle::Upright,
                p.text,
                *recipient_tone,
            )
        }
    };

    let compressed_thinking = matches!(
        channel,
        LiveChannelKind::Thinking {
            compressed: true,
            ..
        }
    );
    let pad = Margin {
        left: 9,
        right: 6,
        top: 2,
        bottom: 2,
    };
    let inner_w = (well_w - f32::from(pad.left + pad.right)).max(80.0_f32);
    let inner_h = (well_h - f32::from(pad.top + pad.bottom)).max(12.0_f32);
    let hdr_h = if compressed_thinking && well_h <= 48.0_f32 {
        11.0_f32
    } else {
        13.0_f32
    };
    let hdr_gap = if compressed_thinking && well_h <= 48.0_f32 {
        1.5_f32
    } else {
        2.0_f32
    };
    let show_hdr = inner_h >= 28.0_f32;
    let raw_scroll_h = if show_hdr {
        (inner_h - hdr_h - hdr_gap).max(12.0_f32)
    } else {
        inner_h
    };
    // Snap scroll height to exact whole multiples of row_height to eliminate mid-glyph top clipping!
    let sample_font = match base_style {
        ProseBaseStyle::EditorialItalic => design::display_italic_font_for("Ag", font_size),
        ProseBaseStyle::Upright => FontId::proportional(font_size),
    };
    let line_h = ui
        .ctx()
        .fonts_mut(|f| f.row_height(&sample_font))
        .max(13.0_f32);
    let scroll_h = if raw_scroll_h >= line_h {
        ((raw_scroll_h / line_h).floor().max(1.0_f32) * line_h).min(raw_scroll_h)
    } else {
        raw_scroll_h
    };
    let caret_col = phosphor_caret_color(caret_tone, time, p);
    let well_stroke = if !dark && matches!(channel, LiveChannelKind::Thinking { .. }) {
        Stroke::new(0.75_f32, p.border_for(p.purple))
    } else {
        Stroke::NONE
    };

    let frame_resp = egui::Frame::new()
        .fill(bg_fill)
        .stroke(well_stroke)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(pad)
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.set_width(inner_w);
                ui.set_min_height(inner_h);
                ui.set_max_height(inner_h);
                ui.spacing_mut().item_spacing.y = hdr_gap;

                if show_hdr {
                    ui.allocate_ui_with_layout(
                        vec2(inner_w, hdr_h),
                        egui::Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.set_width(inner_w);
                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                            match &channel {
                                LiveChannelKind::Thinking { eyebrow, .. } => {
                                    let ink = p.ink_on(p.purple, bg_fill);
                                    ui.add(
                                        egui::Label::new(
                                            design::mono_bold(*eyebrow, 8.8_f32)
                                                .extra_letter_spacing(0.6_f32)
                                                .color(ink),
                                        )
                                        .extend()
                                        .selectable(false),
                                    );
                                }
                                LiveChannelKind::Speech {
                                    recipient_label,
                                    recipient_tone,
                                    recipient_tooltip,
                                    truncated_tail,
                                } => {
                                    let display_recipient = if *recipient_label == "Stepping in" {
                                        "Invitation"
                                    } else {
                                        *recipient_label
                                    };
                                    let pill_fill = widgets::dual_wash(p, dark, *recipient_tone);
                                    let pill_ink = p.ink_on(*recipient_tone, pill_fill);
                                    let max_pill_text_w = (inner_w - 10.0_f32).max(40.0_f32);
                                    let pg = WidgetText::from(
                                        design::mono_bold(display_recipient, 8.8_f32)
                                            .color(pill_ink),
                                    )
                                    .into_galley(
                                        ui,
                                        Some(TextWrapMode::Truncate),
                                        max_pill_text_w,
                                        TextStyle::Small,
                                    );
                                    let psz = pg.size();
                                    let pw = (psz.x.min(max_pill_text_w).ceil() + 8.0_f32)
                                        .min(inner_w);
                                    let (pr, pill_resp) = ui.allocate_exact_size(
                                        vec2(pw, 13.0_f32),
                                        Sense::hover(),
                                    );
                                    ui.painter().rect_filled(pr, CornerRadius::same(4), pill_fill);
                                    ui.painter()
                                        .with_clip_rect(pr.intersect(ui.clip_rect()))
                                        .galley(
                                            pos2(
                                                pr.center().x - psz.x.min(max_pill_text_w) * 0.5_f32,
                                                pr.center().y - psz.y * 0.5_f32,
                                            ),
                                            pg,
                                            pill_ink,
                                        );
                                    if let Some(tip) = *recipient_tooltip {
                                        pill_resp.on_hover_text(tip);
                                    }

                                    if *truncated_tail {
                                        let tail_w =
                                            measure_mono_text_w(ui, "· Live tail", 8.8_f32);
                                        if ui.available_width() >= tail_w {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new("· Live tail")
                                                        .monospace()
                                                        .size(8.8_f32)
                                                        .color(p.muted),
                                                )
                                                .extend()
                                                .selectable(false),
                                            )
                                            .on_hover_text(
                                                "Showing the latest 4 KB tail of the live reply draft.",
                                            );
                                        }
                                    }
                                }
                            }
                        },
                    );
                }

                let text_w = inner_w.max(80.0_f32);
                let caret_w = 4.5_f32;
                let caret_gap = 2.5_f32;
                let wrap_w = if show_caret {
                    (text_w - caret_w - caret_gap - 1.0_f32).max(60.0_f32)
                } else {
                    text_w
                };
                let salt_id = egui::Id::new(id_salt);
                let follow_id = ui.make_persistent_id(salt_id).with("live-channel-follow");
                if let Some(cid_opt) = track_call_id {
                    let call_slot_id = ui
                        .make_persistent_id(salt_id)
                        .with("live-channel-call-id");
                    let call_hash = {
                        let mut h = DefaultHasher::new();
                        cid_opt.hash(&mut h);
                        h.finish()
                    };
                    if ui.ctx().data(|d| d.get_temp::<u64>(call_slot_id)) != Some(call_hash) {
                        ui.ctx().data_mut(|d| {
                            d.insert_temp(call_slot_id, call_hash);
                            d.insert_temp(follow_id, true);
                        });
                    }
                }
                let following_live = ui
                    .ctx()
                    .data(|d| d.get_temp::<bool>(follow_id))
                    .unwrap_or(true);
                let trimmed_text = text.trim_end();
                let live_tail_cap = if !following_live {
                    usize::MAX
                } else if well_h <= 110.0_f32 {
                    COMPRESSED_LIVE_TAIL_CHARS
                } else if compact_docked || well_h <= 260.0_f32 {
                    COMPACT_LIVE_TAIL_CHARS
                } else if design::is_software_gl() {
                    SW_GL_EXPANDED_LIVE_TAIL_CHARS
                } else {
                    usize::MAX
                };
                let display_text = if live_tail_cap != usize::MAX
                    && trimmed_text.len() > live_tail_cap
                {
                    clean_live_tail_slice(trimmed_text, live_tail_cap)
                } else {
                    trimmed_text
                };
                let slot_id_hash = {
                    let mut h = DefaultHasher::new();
                    ui.make_persistent_id(salt_id).hash(&mut h);
                    h.finish()
                };
                let galley = inline_markdown_galley_for_slot(
                    ui,
                    slot_id_hash,
                    display_text,
                    font_size,
                    base_style,
                    text_col,
                    bg_fill,
                    wrap_w,
                    p,
                    dark,
                );
                let content_h = galley.size().y;

                let paint_galley = |ui: &mut Ui, galley: Arc<egui::Galley>| {
                    ui.set_width(text_w);
                    let resp = ui.add(egui::Label::new(Arc::clone(&galley)).selectable(true));
                    if show_caret {
                        let galley_pos = resp.rect.left_top();
                        let caret_rect = if let Some(last_row) = galley.rows.last() {
                            let row_r = last_row.rect().translate(galley_pos.to_vec2());
                            let caret_h = (row_r.height() * 0.78_f32)
                                .clamp(9.0_f32, font_size.max(10.0_f32));
                            let cx =
                                (row_r.right() + caret_gap).min(galley_pos.x + text_w - caret_w);
                            let cy = row_r.center().y - caret_h * 0.5_f32;
                            Rect::from_min_size(pos2(cx, cy), vec2(caret_w, caret_h))
                        } else {
                            let caret_h = (font_size * 0.9_f32).clamp(9.0_f32, 14.0_f32);
                            Rect::from_min_size(galley_pos, vec2(caret_w, caret_h))
                        };
                        if ui.is_rect_visible(caret_rect) {
                            ui.painter()
                                .rect_filled(caret_rect, CornerRadius::same(1), caret_col);
                        }
                    }
                };

                if content_h <= raw_scroll_h {
                    ui.ctx().data_mut(|d| {
                        d.remove_temp::<bool>(follow_id);
                    });
                    ui.allocate_ui_with_layout(
                        vec2(inner_w, raw_scroll_h),
                        egui::Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_width(text_w);
                            ui.set_min_height(raw_scroll_h);
                            ui.set_max_height(raw_scroll_h);
                            ui.set_clip_rect(ui.clip_rect().intersect(ui.max_rect().expand(1.0_f32)));
                            paint_galley(ui, galley);
                        },
                    );
                } else {
                    let target_offset = (content_h - scroll_h).max(0.0_f32);
                    let mut scroll = egui::ScrollArea::vertical()
                        .id_salt(salt_id)
                        .min_scrolled_height(scroll_h)
                        .max_height(scroll_h)
                        .auto_shrink([false, scroll_h <= 0.5_f32]);
                    if well_h <= 48.0_f32 {
                        scroll = scroll.scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                        );
                    }
                    if following_live {
                        scroll = scroll.vertical_scroll_offset(target_offset);
                    }
                    let scroll_out = scroll.show(ui, |ui| {
                        paint_galley(ui, galley);
                    });
                    let actual_max =
                        (scroll_out.content_size.y - scroll_out.inner_rect.height()).max(0.0_f32);
                    let at_bottom = actual_max <= 0.5_f32
                        || scroll_out.state.offset.y
                            >= actual_max - 2.0_f32.min(actual_max * 0.5_f32);
                    ui.ctx().data_mut(|d| d.insert_temp(follow_id, at_bottom));
                    if scroll_out.state.offset.y > 1.0_f32 {
                        let max_fade_h = if well_h <= 48.0_f32 {
                            6.0_f32
                        } else {
                            18.0_f32
                        };
                        paint_top_scroll_fade(ui, scroll_out.inner_rect, bg_fill, max_fade_h);
                    }
                }
            });
        })
        .response;

    // 2.5px left breathing spine (borderless flattened plane!)
    let r = frame_resp.rect;
    let spine_r = Rect::from_min_max(
        pos2(r.left() + 1.5_f32, r.top() + 3.0_f32),
        pos2(r.left() + 4.0_f32, r.bottom() - 3.0_f32),
    );
    if spine_r.height() >= 6.0_f32 {
        let spine_alpha = match channel {
            LiveChannelKind::Thinking { .. } => 0.45_f32 + 0.45_f32 * breath,
            LiveChannelKind::Speech { .. } => 0.85_f32,
        };
        ui.painter().rect_filled(
            spine_r,
            CornerRadius::same(2),
            p.ink_on(spine_tone, bg_fill).gamma_multiply(spine_alpha),
        );
    }
}

/// Calm contemplating well shown during brief live transitions before live reasoning
/// or speech tokens stream (eliminates clashing `PREVIOUS` + `Streaming decision` chrome!).
#[allow(clippy::too_many_arguments)]
pub(in crate::desktop::neural::stage) fn paint_contemplating_live_well(
    ui: &mut Ui,
    person: &PersonaNow,
    last_response: Option<&TurnResponseSummary>,
    hue: Color32,
    time: f64,
    well_w: f32,
    well_h: f32,
    p: theme::Palette,
    dark: bool,
) {
    let breath = 0.45_f32 + 0.55_f32 * design::organic_breath(time, 3.6_f64, 0.0_f64);
    let is_considering_invite = person.epoch != 0
        && person
            .active_phase_detail
            .as_deref()
            .is_some_and(|d| d.eq_ignore_ascii_case("Considering invitation"));
    let accent_tone = if person.active_workcell.is_some() {
        TEAL
    } else if is_considering_invite {
        p.amber
    } else {
        p.purple
    };
    let bg_fill = p
        .panel
        .lerp_to_gamma(accent_tone, if dark { 0.08_f32 } else { 0.045_f32 });
    let pad = Margin {
        left: 9,
        right: 6,
        top: 3,
        bottom: 3,
    };
    let inner_w = (well_w - f32::from(pad.left + pad.right)).max(80.0_f32);
    let inner_h = (well_h - f32::from(pad.top + pad.bottom)).max(14.0_f32);
    let ink = p.ink_on(accent_tone, bg_fill);

    let (eyebrow, phrase) = if person.epoch == 0 {
        (
            "CONTEMPLATING",
            "Forging initial 18→12 character compass behind the birth curtain…",
        )
    } else if let Some(wc) = person.active_workcell.as_ref() {
        let phrase = if wc.status.trim().is_empty() {
            "Running delegated ACP workcell…"
        } else {
            "Delegated ACP workcell in progress…"
        };
        ("ACP WORKCELL", phrase)
    } else if is_considering_invite {
        ("INVITATION", "Weighing the invitation…")
    } else if person.tool.is_some() {
        ("CONTEMPLATING", "Carrying out studio craft operation…")
    } else if person.call_stage == "probe" {
        ("CONTEMPLATING", "Appraising room climate & inclinations…")
    } else {
        ("CONTEMPLATING", "Weighing what peers raised…")
    };

    let well_stroke = if !dark {
        Stroke::new(0.75_f32, p.border_for(accent_tone))
    } else {
        Stroke::NONE
    };

    let frame_resp = egui::Frame::new()
        .fill(bg_fill)
        .stroke(well_stroke)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(pad)
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.set_width(inner_w);
                ui.set_min_height(inner_h);
                ui.set_max_height(inner_h);
                ui.spacing_mut().item_spacing.y = 3.0_f32;

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                    let (dot_r, _) =
                        ui.allocate_exact_size(vec2(7.0_f32, 7.0_f32), Sense::hover());
                    ui.painter().circle_filled(
                        dot_r.center(),
                        3.4_f32,
                        ink.gamma_multiply(0.24_f32 * breath),
                    );
                    ui.painter().circle_filled(dot_r.center(), 2.0_f32, ink);
                    if let Some(wc) = person.active_workcell.as_ref() {
                        let raw_badge = wc.badge_label();
                        let badge = if raw_badge.trim().is_empty() {
                            "ACP Workcell".to_owned()
                        } else {
                            raw_badge
                        };
                        let pill_fill = widgets::dual_wash(p, dark, TEAL);
                        let pill_ink = p.ink_on(TEAL, pill_fill);
                        let max_wc_w = (inner_w - 18.0_f32).max(40.0_f32);
                        let pg = WidgetText::from(
                            design::mono_bold(&badge, 8.8_f32).color(pill_ink),
                        )
                        .into_galley(
                            ui,
                            Some(TextWrapMode::Truncate),
                            max_wc_w,
                            TextStyle::Small,
                        );
                        let psz = pg.size();
                        let pw = (psz.x.min(max_wc_w).ceil() + 8.0_f32).min(inner_w - 12.0_f32);
                        let (pr, presp) =
                            ui.allocate_exact_size(vec2(pw, 13.5_f32), Sense::hover());
                        ui.painter().rect_filled(pr, CornerRadius::same(4), pill_fill);
                        ui.painter()
                            .with_clip_rect(pr.intersect(ui.clip_rect()))
                            .galley(
                                pos2(
                                    pr.center().x - psz.x.min(max_wc_w) * 0.5_f32,
                                    pr.center().y - psz.y * 0.5_f32,
                                ),
                                pg,
                                pill_ink,
                            );
                        presp.on_hover_text(format_workcell_hover_tooltip(wc));
                    } else {
                        ui.add(
                            egui::Label::new(
                                design::mono_bold(eyebrow, 8.8_f32)
                                    .extra_letter_spacing(0.6_f32)
                                    .color(ink),
                            )
                            .extend()
                            .selectable(false),
                        );
                    }
                });

                ui.add(
                    egui::Label::new(
                        design::italic(phrase, theme::SMALL_TEXT)
                            .color(p.text.lerp_to_gamma(p.muted, 0.16_f32)),
                    )
                    .wrap()
                    .selectable(false),
                );

                // Optional subdued prior excerpt under a whisper-quiet hairline when tall enough.
                if inner_h >= 64.0_f32 {
                    if let Some(prior) = last_response.and_then(|r| {
                        r.reply
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .or_else(|| {
                                let h = r.headline.trim();
                                (!h.is_empty()).then_some(h)
                            })
                    }) {
                        ui.add_space(2.0_f32);
                        let (sep_r, _) =
                            ui.allocate_exact_size(vec2(inner_w, 1.0_f32), Sense::hover());
                        ui.painter().line_segment(
                            [
                                pos2(sep_r.left(), sep_r.center().y),
                                pos2(sep_r.right(), sep_r.center().y),
                            ],
                            Stroke::new(0.6_f32, p.hairline),
                        );
                        let prior_snip = clip_words(prior, 90);
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("Prior: {prior_snip}"))
                                    .size(10.2_f32)
                                    .color(p.muted),
                            )
                            .truncate()
                            .selectable(false),
                        );
                    }
                }
            });
        })
        .response;

    let r = frame_resp.rect;
    let spine_r = Rect::from_min_max(
        pos2(r.left() + 1.5_f32, r.top() + 3.0_f32),
        pos2(r.left() + 4.0_f32, r.bottom() - 3.0_f32),
    );
    if spine_r.height() >= 6.0_f32 {
        let spine_tone = if is_considering_invite { p.amber } else { hue };
        ui.painter().rect_filled(
            spine_r,
            CornerRadius::same(2),
            p.ink_on(spine_tone, bg_fill)
                .gamma_multiply(0.42_f32 + 0.45_f32 * breath),
        );
    }
}

enum ResponseWellClick {
    None,
    OpenPersonaFlow,
    InspectRelay(u64),
}

fn is_room_lifecycle_badge(badge: &str) -> bool {
    let b = badge.trim();
    b.eq_ignore_ascii_case("joined")
        || b.eq_ignore_ascii_case("invite")
        || b.eq_ignore_ascii_case("invited")
        || b.eq_ignore_ascii_case("declined")
}

/// Find the most recent outgoing peer/team relay (`Message | Review | Handoff | Agreement`)
/// from `persona_id` when its latest turn had `reply: null` (or no `last_response` yet),
/// stopping at any earlier direct reply to the user so stale pre-reply chatter isn't resurfaced.
fn latest_outgoing_peer_relay<'a>(
    view: &View<'a>,
    persona_id: &str,
    scope_work: Option<&str>,
    last_response: Option<&TurnResponseSummary>,
) -> Option<&'a FlowRelay> {
    let has_user_reply = last_response
        .and_then(|resp| resp.reply.as_deref())
        .is_some_and(|r| !r.trim().is_empty());
    if has_user_reply {
        return None;
    }
    let last_inv = last_response.map(|r| r.invocation_id.as_str());
    let mut outgoing_seen = 0usize;
    for &idx in view.flow.persona_relay_indices(persona_id).iter().rev() {
        let Some(relay) = view.flow.relays.get(idx) else {
            continue;
        };
        if relay.from_is_operator || relay.from_actor != persona_id {
            continue;
        }
        if let Some(wid) = scope_work {
            if relay.work_id != wid {
                continue;
            }
        }
        if !relay.is_self_loop
            && relay.kind == FlowRelayKind::Message
            && matches!(relay.to, RelayTarget::User)
        {
            break;
        }
        let same_turn = last_inv.is_some_and(|inv| {
            relay
                .response
                .as_ref()
                .is_some_and(|r| r.invocation_id == inv)
        });
        if !same_turn && outgoing_seen >= 12 {
            break;
        }
        outgoing_seen += 1;
        if !relay.is_self_loop
            && !is_room_lifecycle_badge(&relay.kind_badge)
            && matches!(
                relay.kind,
                FlowRelayKind::Message
                    | FlowRelayKind::Review
                    | FlowRelayKind::Handoff
                    | FlowRelayKind::Agreement
            )
            && matches!(relay.to, RelayTarget::Peer(_) | RelayTarget::Team(_))
            && (!relay.body_preview.trim().is_empty() || !relay.headline.trim().is_empty())
        {
            return Some(relay);
        }
    }
    None
}

fn peer_relay_excerpt(relay: &FlowRelay, root: &std::path::Path, expanded: bool) -> String {
    let clean = |s: &str| sanitize_plain_single_line_preview(&strip_workspace_prefixes(s, root));
    let full = expanded
        .then(|| {
            relay
                .full_body
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .flatten();
    let raw_body = full.unwrap_or(relay.body_preview.trim());
    let body = clean(raw_body);
    let head = clean(relay.headline.trim());
    let combined = match relay.kind {
        FlowRelayKind::Review | FlowRelayKind::Agreement => {
            if !head.is_empty()
                && !body.is_empty()
                && !head.eq_ignore_ascii_case("package review")
                && !body.contains(&head)
                && !head.contains(&body)
            {
                format!("{head} — {body}")
            } else if !body.is_empty() {
                body
            } else {
                head
            }
        }
        _ => {
            if !body.is_empty() {
                body
            } else {
                head
            }
        }
    };
    document::excerpt(&combined, if expanded { 1200 } else { 220 })
}

#[allow(clippy::too_many_arguments)]
fn paint_response_or_stance_well(
    ui: &mut Ui,
    view: &View,
    person: &PersonaNow,
    last_response: Option<&TurnResponseSummary>,
    recent_peer_relay: Option<&FlowRelay>,
    hue: Color32,
    well_w: f32,
    well_h: f32,
    expanded: bool,
    p: theme::Palette,
    dark: bool,
) -> ResponseWellClick {
    let well_fill = if dark { p.plinth } else { p.field };
    let well_margin = Margin {
        left: 9,
        right: 6,
        top: 2,
        bottom: 2,
    };
    let inner_w = (well_w - f32::from(well_margin.left + well_margin.right)).max(90.0_f32);
    let inner_h = (well_h - f32::from(well_margin.top + well_margin.bottom)).max(0.0_f32);
    let hdr_h = 14.0_f32;
    let hdr_gap = 2.0_f32;
    let bottom_inset = 1.0_f32;
    let show_hdr = inner_h >= 26.0_f32;
    let scroll_h = if show_hdr {
        (inner_h - hdr_h - hdr_gap - bottom_inset).max(0.0_f32)
    } else {
        (inner_h - bottom_inset).max(0.0_f32)
    };

    let mut click_action = ResponseWellClick::None;
    let is_live = person.state.is_live();

    let peer_preview: Option<(&FlowRelay, String)> = recent_peer_relay.and_then(|relay| {
        let ex = peer_relay_excerpt(relay, view.root, expanded);
        (!ex.is_empty()).then_some((relay, ex))
    });

    let resp_primary = last_response
        .and_then(|resp| {
            resp.reply
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    let h = resp.headline.trim();
                    (!h.is_empty()).then_some(h)
                })
                .or_else(|| {
                    let r = resp.work_reason.trim();
                    (!r.is_empty()).then_some(r)
                })
        })
        .filter(|body| {
            !peer_preview
                .as_ref()
                .is_some_and(|(_, ex)| ex.trim().eq_ignore_ascii_case(body.trim()))
        });
    let resp_sub: Option<String> = last_response.and_then(|resp| {
        let primary = resp_primary
            .or_else(|| peer_preview.as_ref().map(|(_, ex)| ex.as_str()))
            .unwrap_or("");
        let cont = resp.continuation_detail.trim();
        let reason = resp.work_reason.trim();
        if !cont.is_empty() && cont != primary && !primary.contains(cont) {
            Some(format!("Next: {cont}"))
        } else if !reason.is_empty() && reason != primary && !primary.contains(reason) {
            Some(reason.to_owned())
        } else {
            None
        }
    });

    let well_frame_resp = egui::Frame::new()
        .fill(well_fill)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(well_margin)
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.set_width(inner_w);
                ui.set_min_height(inner_h);
                ui.set_max_height(inner_h);
                ui.spacing_mut().item_spacing.y = hdr_gap;

                if show_hdr {
                    let resp_hdr_spec = last_response.map(|resp| {
                        let title_col = p.ink_on(hue, well_fill);
                        let full_title = if is_live {
                            "PREVIOUS RESPONSE"
                        } else {
                            "LAST RESPONSE"
                        };
                        let short_title = if is_live {
                            "PREVIOUS"
                        } else {
                            "RESPONSE"
                        };
                        let short_title_g = WidgetText::from(
                            design::mono_bold(short_title, 9.2_f32)
                                .extra_letter_spacing(0.5_f32)
                                .color(title_col),
                        )
                        .into_galley(
                            ui,
                            Some(TextWrapMode::Extend),
                            f32::INFINITY,
                            TextStyle::Small,
                        );
                        let short_title_w = short_title_g.size().x.ceil();

                        let ts = if resp.updated > 0 {
                            resp.updated
                        } else {
                            resp.created
                        };
                        let ts_galley = (ts > 0).then(|| {
                            WidgetText::from(
                                RichText::new(format!("· {}", clock(ts)))
                                    .monospace()
                                    .size(9.2_f32)
                                    .color(p.muted),
                            )
                            .into_galley(
                                ui,
                                Some(TextWrapMode::Extend),
                                f32::INFINITY,
                                TextStyle::Small,
                            )
                        });
                        let ts_slot = ts_galley
                            .as_ref()
                            .map_or(0.0_f32, |g| g.size().x.ceil() + 5.0_f32);

                        // Pass `None` for completed historical turns so 12h-old replies never
                        // get retroactively stamped `[Paused]`!
                        let st_spec = resolve_work_status_chip(resp.work_status.as_str(), None, p)
                            .map(|(st_label, st_tone)| {
                            let sf = widgets::dual_wash(p, dark, st_tone);
                            let si = p.ink_on(st_tone, sf);
                            let sg = WidgetText::from(
                                design::mono_bold(st_label, 8.8_f32).color(si),
                            )
                            .into_galley(
                                ui,
                                Some(TextWrapMode::Extend),
                                f32::INFINITY,
                                TextStyle::Small,
                            );
                            let pw = sg.size().x.ceil() + 7.0_f32;
                            (st_label, st_tone, sf, si, sg, pw)
                        });
                        let pill_slot = st_spec
                            .as_ref()
                            .map_or(0.0_f32, |(_, _, _, _, _, pw)| *pw + 5.0_f32);
                        (
                            full_title,
                            title_col,
                            short_title_g,
                            short_title_w,
                            ts_slot,
                            pill_slot,
                            ts_galley,
                            st_spec,
                        )
                    });
                    let det_full_w = measure_mono_text_w(ui, "Details ↗", 9.2_f32) + 10.0_f32;
                    let compact_det = if let Some((_, _, _, short_title_w, ts_slot, pill_slot, _, _)) =
                        &resp_hdr_spec
                    {
                        *short_title_w + *ts_slot + *pill_slot > inner_w - det_full_w - 8.0_f32
                    } else {
                        inner_w < 210.0_f32
                    };

                    // Lay out `"Details ↗"` (or compact `"↗"` when tight so `HH:MM` stays visible
                    // beside `Paused`) FIRST (right-to-left) and strictly clip left header content.
                    ui.allocate_ui_with_layout(
                        vec2(inner_w, hdr_h),
                        egui::Layout::right_to_left(Align::Center),
                        |ui| {
                            ui.set_width(inner_w);
                            ui.spacing_mut().item_spacing.x = 0.0_f32;
                            let det_lbl = if compact_det { "↗" } else { "Details ↗" };
                            let det_btn = ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(det_lbl)
                                            .monospace()
                                            .size(9.2_f32)
                                            .color(p.muted),
                                    )
                                    .small()
                                    .frame(false)
                                    .min_size(vec2(
                                        if compact_det { 16.0_f32 } else { 0.0_f32 },
                                        hdr_h,
                                    )),
                                )
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_ui(|ui| {
                                    ui.label(format!(
                                        "Inspect {}'s commands, responses & handoffs in Flow & Outputs",
                                        person.label
                                    ));
                                });
                            if det_btn.clicked() {
                                click_action = ResponseWellClick::OpenPersonaFlow;
                            }
                            ui.add_space(if compact_det { 4.0_f32 } else { 8.0_f32 });

                            let left_w = ui.available_width().max(0.0_f32);
                            ui.allocate_ui_with_layout(
                                vec2(left_w, hdr_h),
                                egui::Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.set_max_width(left_w);
                                    ui.set_clip_rect(ui.clip_rect().intersect(ui.max_rect()));
                                    ui.spacing_mut().item_spacing.x = 5.0_f32;

                                    if let Some((
                                        full_title,
                                        title_col,
                                        short_title_g,
                                        _short_title_w,
                                        ts_slot,
                                        pill_slot,
                                        ts_galley,
                                        st_spec,
                                    )) = resp_hdr_spec
                                    {
                                        let title_g = if inner_w >= 270.0_f32 {
                                            let full_g = WidgetText::from(
                                                design::mono_bold(full_title, 9.2_f32)
                                                    .extra_letter_spacing(0.5_f32)
                                                    .color(title_col),
                                            )
                                            .into_galley(
                                                ui,
                                                Some(TextWrapMode::Extend),
                                                f32::INFINITY,
                                                TextStyle::Small,
                                            );
                                            if full_g.size().x.ceil() + ts_slot + pill_slot
                                                <= left_w + 0.5_f32
                                            {
                                                full_g
                                            } else {
                                                short_title_g
                                            }
                                        } else {
                                            short_title_g
                                        };

                                        let title_sz = title_g.size();
                                        let title_w = title_sz.x.ceil();
                                        let show_ts = ts_galley.is_some()
                                            && title_w + ts_slot + pill_slot <= left_w + 0.5_f32;

                                        let title_alloc_w = title_w.min(left_w).max(1.0_f32);
                                        let (tr, _) = ui.allocate_exact_size(
                                            vec2(title_alloc_w, hdr_h),
                                            Sense::hover(),
                                        );
                                        ui.painter().galley(
                                            pos2(
                                                tr.left(),
                                                tr.center().y - title_sz.y * 0.5_f32,
                                            ),
                                            title_g,
                                            title_col,
                                        );

                                        if show_ts {
                                            if let Some(tg) = ts_galley {
                                                let tsz = tg.size();
                                                let (tsr, _) = ui.allocate_exact_size(
                                                    vec2(tsz.x.ceil(), hdr_h),
                                                    Sense::hover(),
                                                );
                                                ui.painter().galley(
                                                    pos2(
                                                        tsr.left(),
                                                        tsr.center().y - tsz.y * 0.5_f32,
                                                    ),
                                                    tg,
                                                    p.muted,
                                                );
                                            }
                                        }

                                        if let Some((st_label, st_tone, sf, si, sg, pw)) = st_spec {
                                            let rem_for_pill = ui.available_width();
                                            if rem_for_pill >= 24.0_f32 {
                                                let (draw_g, draw_pw) =
                                                    if pw <= rem_for_pill + 0.5_f32 {
                                                        (sg, pw)
                                                    } else {
                                                        let max_tw =
                                                            (rem_for_pill - 7.0_f32).max(12.0_f32);
                                                        let tg = WidgetText::from(
                                                            design::mono_bold(st_label, 8.8_f32)
                                                                .color(si),
                                                        )
                                                        .into_galley(
                                                            ui,
                                                            Some(TextWrapMode::Truncate),
                                                            max_tw,
                                                            TextStyle::Small,
                                                        );
                                                        let tw = (tg.size().x.min(max_tw).ceil()
                                                            + 7.0_f32)
                                                            .min(rem_for_pill);
                                                        (tg, tw)
                                                    };
                                                let ssz = draw_g.size();
                                                let (sr, _) = ui.allocate_exact_size(
                                                    vec2(draw_pw, 13.5_f32),
                                                    Sense::hover(),
                                                );
                                                let pill_painter = ui
                                                    .painter()
                                                    .with_clip_rect(ui.clip_rect().intersect(sr));
                                                pill_painter.rect(
                                                    sr,
                                                    CornerRadius::same(4),
                                                    sf,
                                                    Stroke::new(
                                                        0.65_f32,
                                                        widgets::dual_border(p, dark, st_tone),
                                                    ),
                                                    StrokeKind::Inside,
                                                );
                                                pill_painter.galley(
                                                    pos2(
                                                        sr.center().x
                                                            - ssz.x
                                                                .min((draw_pw - 6.0_f32).max(0.0_f32))
                                                                * 0.5_f32,
                                                        sr.center().y - ssz.y * 0.5_f32,
                                                    ),
                                                    draw_g,
                                                    si,
                                                );
                                            }
                                        }
                                    } else if is_live {
                                        let phase_hdr = match MindPhase::from_persona(person) {
                                            Some(MindPhase::Deciding) => "DECIDING",
                                            Some(MindPhase::Composing) => "COMPOSING",
                                            Some(MindPhase::Acting) => "ACTING",
                                            None => "LIVE TURN",
                                        };
                                        ui.add(
                                            egui::Label::new(
                                                design::mono_bold(phase_hdr, 9.2_f32)
                                                    .extra_letter_spacing(0.5_f32)
                                                    .color(p.ink_on(hue, well_fill)),
                                            )
                                            .extend()
                                            .selectable(false),
                                        );
                                        let (meta_lbl, meta_tone) = match person.eval_basis.as_str() {
                                            "Contextual" => ("Contextual", TEAL),
                                            "Baseline" => ("Baseline", p.amber),
                                            _ => ("Live", TEAL),
                                        };
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(format!("· {meta_lbl}"))
                                                    .monospace()
                                                    .size(9.2_f32)
                                                    .color(p.ink_on(meta_tone, well_fill)),
                                            )
                                            .truncate()
                                            .selectable(false),
                                        );
                                    } else if person.state == NowState::Uncertain {
                                        ui.add(
                                            egui::Label::new(
                                                design::mono_bold("UNCERTAIN", 9.2_f32)
                                                    .extra_letter_spacing(0.5_f32)
                                                    .color(p.ink_on(CORAL, well_fill)),
                                            )
                                            .extend()
                                            .selectable(false),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new("· Unverified outcome")
                                                    .monospace()
                                                    .size(9.2_f32)
                                                    .color(p.ink_on(CORAL, well_fill)),
                                            )
                                            .truncate()
                                            .selectable(false),
                                        );
                                    } else if let Some((relay, _)) = peer_preview.as_ref() {
                                        let (badge_txt, badge_tone) = relay_badge_spec(relay, p);
                                        let hdr_lbl = if relay.kind == FlowRelayKind::Message
                                            && badge_txt == "MSG"
                                        {
                                            "PEER RELAY".to_owned()
                                        } else {
                                            badge_txt
                                        };
                                        ui.add(
                                            egui::Label::new(
                                                design::mono_bold(hdr_lbl, 9.2_f32)
                                                    .extra_letter_spacing(0.5_f32)
                                                    .color(p.ink_on(badge_tone, well_fill)),
                                            )
                                            .extend()
                                            .selectable(false),
                                        );
                                        if relay.created > 0 {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(format!(
                                                        "· {}",
                                                        clock(relay.created)
                                                    ))
                                                    .monospace()
                                                    .size(9.2_f32)
                                                    .color(p.muted),
                                                )
                                                .truncate()
                                                .selectable(false),
                                            );
                                        }
                                    } else {
                                        let has_eval = matches!(
                                            person.eval_basis.as_str(),
                                            "Contextual" | "Baseline"
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                design::mono_bold(
                                                    if has_eval { "STANCE" } else { "STATUS" },
                                                    9.2_f32,
                                                )
                                                .extra_letter_spacing(0.5_f32)
                                                .color(p.ink_on(hue, well_fill)),
                                            )
                                            .extend()
                                            .selectable(false),
                                        );
                                        let (basis_lbl, basis_tone) = match person.eval_basis.as_str()
                                        {
                                            "Contextual" => ("Contextual", TEAL),
                                            "Baseline" => ("Baseline", p.amber),
                                            _ => (person.state.label(), state_color(person.state, p)),
                                        };
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(format!("· {basis_lbl}"))
                                                    .monospace()
                                                    .size(9.2_f32)
                                                    .color(p.ink_on(basis_tone, well_fill)),
                                            )
                                            .truncate()
                                            .selectable(false),
                                        );
                                    }
                                },
                            );
                        },
                    );
                }

                if scroll_h >= 12.0_f32 {
                    let item_gap = 3.0_f32;
                    let mut well_scroll = egui::ScrollArea::vertical()
                        .id_salt(("theater-thought", &person.id))
                        .min_scrolled_height(scroll_h)
                        .max_height(scroll_h)
                        .auto_shrink([false, false]);
                    if !expanded {
                        well_scroll = well_scroll.vertical_scroll_offset(0.0_f32);
                    }
                    well_scroll.show(ui, |ui| {
                        let wrap_w = inner_w.min(ui.available_width().max(100.0_f32));
                        ui.set_width(wrap_w);
                        ui.spacing_mut().item_spacing.y = item_gap;

                        let mut remaining_h = scroll_h;

                        // Active live phase callout when acting/thinking before streaming tokens
                        if is_live {
                            if let Some(phase_txt) = person
                                .active_phase_detail
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                let phase_tone = if person.tool_queued { p.amber } else { TEAL };
                                let pr = ui.add(
                                    egui::Label::new(
                                        design::mono_bold(phase_txt, 9.8_f32)
                                            .color(p.ink_on(phase_tone, well_fill)),
                                    )
                                    .wrap()
                                    .selectable(true),
                                );
                                remaining_h = (remaining_h - pr.rect.height() - item_gap).max(0.0_f32);
                            }
                        }

                        let mut peer_preview_shown = false;
                        if let Some((relay, excerpt)) = peer_preview.as_ref() {
                            let relay = *relay;
                            if expanded || remaining_h >= 14.0_f32 {
                                let (target_label, target_tone) = match &relay.to {
                                    RelayTarget::Peer(pid) => {
                                        (clip(view.model.label(pid), 18), view.color(pid))
                                    }
                                    RelayTarget::Team(_) => ("Room".to_owned(), p.blue),
                                    RelayTarget::User => ("You".to_owned(), p.accent),
                                    RelayTarget::Operator(op) => (clip(op, 18), p.accent),
                                    RelayTarget::Workcell(lbl) => (clip(lbl, 18), p.teal),
                                    RelayTarget::Runtime => ("Runtime".to_owned(), p.muted),
                                    RelayTarget::SelfLoop { .. } => ("Self".to_owned(), p.amber),
                                };
                                let (badge_txt, badge_tone) = relay_badge_spec(relay, p);
                                let accent_tone = if relay.problem {
                                    p.coral
                                } else {
                                    target_tone
                                };
                                let strip_fill = widgets::dual_wash(p, dark, accent_tone);
                                let target_ink = p.ink_on(target_tone, strip_fill);
                                let badge_ink = p.ink_on(badge_tone, strip_fill);
                                let pad_y = if expanded { 3.0_f32 } else { 2.0_f32 };
                                let text_w = (wrap_w - 13.0_f32).max(60.0_f32);

                                let mut job = egui::text::LayoutJob::default();
                                job.wrap.max_width = text_w;
                                let display_excerpt = if expanded {
                                    excerpt.clone()
                                } else {
                                    let line_h = ui
                                        .ctx()
                                        .fonts_mut(|f| {
                                            f.row_height(&FontId::proportional(11.0_f32))
                                        })
                                        .max(13.5_f32);
                                    let max_rows = if resp_primary.is_some()
                                        && remaining_h
                                            >= line_h * 3.0_f32 + pad_y * 2.0_f32 + item_gap
                                    {
                                        2usize
                                    } else {
                                        ((remaining_h - pad_y * 2.0_f32) / line_h)
                                            .floor()
                                            .clamp(1.0_f32, 3.0_f32)
                                            as usize
                                    };
                                    job.wrap.max_rows = max_rows;
                                    job.wrap.overflow_character = Some('…');
                                    // Word-boundary cap so docked peer excerpts never end in `integrit…`.
                                    let approx_chars = ((text_w / 6.2_f32) * max_rows as f32)
                                        .floor()
                                        .clamp(24.0_f32, 180.0_f32)
                                        as usize;
                                    clip_words(excerpt, approx_chars)
                                };
                                job.append(
                                    &format!("→ {target_label}"),
                                    0.0_f32,
                                    egui::TextFormat {
                                        font_id: FontId::new(10.8_f32, theme::font_semibold()),
                                        color: target_ink,
                                        ..Default::default()
                                    },
                                );
                                if relay.kind != FlowRelayKind::Message || relay.problem {
                                    job.append(
                                        " · ",
                                        0.0_f32,
                                        egui::TextFormat {
                                            font_id: FontId::proportional(10.5_f32),
                                            color: p.muted,
                                            ..Default::default()
                                        },
                                    );
                                    job.append(
                                        &badge_txt,
                                        0.0_f32,
                                        egui::TextFormat {
                                            font_id: FontId::new(9.4_f32, theme::font_mono_bold()),
                                            color: badge_ink,
                                            ..Default::default()
                                        },
                                    );
                                }
                                job.append(
                                    &format!(": {display_excerpt}"),
                                    0.0_f32,
                                    egui::TextFormat {
                                        font_id: FontId::proportional(11.0_f32),
                                        color: p.text,
                                        ..Default::default()
                                    },
                                );

                                let galley = ui.painter().layout_job(job);
                                let strip_h = (galley.size().y + pad_y * 2.0_f32).max(17.0_f32);
                                let (strip_r, strip_resp) =
                                    ui.allocate_exact_size(vec2(wrap_w, strip_h), Sense::click());
                                if ui.is_rect_visible(strip_r) {
                                    let hovered = strip_resp.hovered();
                                    let draw_fill = if hovered {
                                        strip_fill.lerp_to_gamma(
                                            accent_tone,
                                            if dark { 0.12_f32 } else { 0.07_f32 },
                                        )
                                    } else {
                                        strip_fill
                                    };
                                    let painter = ui
                                        .painter()
                                        .with_clip_rect(ui.clip_rect().intersect(strip_r));
                                    // Flattened: borderless tinted wash + 2px directional left spine (no 3rd-level box stroke!).
                                    painter.rect_filled(strip_r, CornerRadius::same(4), draw_fill);
                                    painter.rect_filled(
                                        Rect::from_min_max(
                                            pos2(strip_r.left() + 1.0_f32, strip_r.top() + 2.5_f32),
                                            pos2(
                                                strip_r.left() + 3.0_f32,
                                                strip_r.bottom() - 2.5_f32,
                                            ),
                                        ),
                                        CornerRadius::same(1),
                                        p.ink_on(accent_tone, draw_fill),
                                    );
                                    painter.galley(
                                        pos2(strip_r.left() + 6.5_f32, strip_r.top() + pad_y),
                                        galley,
                                        p.text,
                                    );
                                }
                                if strip_resp
                                    .on_hover_cursor(CursorIcon::PointingHand)
                                    .on_hover_ui(|ui| {
                                        let mut tip = format!("→ {target_label} · {badge_txt}");
                                        if relay.created > 0 {
                                            tip.push_str(&format!(" · {} UTC", clock(relay.created)));
                                        }
                                        let full_tip = peer_relay_excerpt(relay, view.root, true);
                                        if !full_tip.is_empty() {
                                            tip.push_str(&format!("\n{full_tip}"));
                                        }
                                        tip.push_str("\nClick to inspect in Flow & Outputs");
                                        ui.label(tip);
                                    })
                                    .clicked()
                                {
                                    click_action = ResponseWellClick::InspectRelay(relay.id);
                                }
                                remaining_h = (remaining_h - strip_h - item_gap).max(0.0_f32);
                                peer_preview_shown = true;
                            }
                        }

                        let stance_quote = person
                            .stance
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty());

                        if let Some(body) = resp_primary {
                            let body_col = if is_live || peer_preview_shown {
                                p.text.lerp_to_gamma(p.muted, 0.22_f32)
                            } else {
                                p.text
                            };
                            let distinct_stance =
                                stance_quote.filter(|&q| q != body && !body.contains(q));
                            if expanded {
                                let clean_body = repair_midword_truncation(body);
                                let galley = inline_markdown_galley(
                                    ui,
                                    &clean_body,
                                    11.8_f32,
                                    ProseBaseStyle::Upright,
                                    body_col,
                                    well_fill,
                                    wrap_w,
                                    p,
                                    dark,
                                );
                                ui.add(egui::Label::new(galley).selectable(true));

                                if let Some(ref sub) = resp_sub {
                                    let clean_sub = repair_midword_truncation(sub);
                                    let sub_galley = inline_markdown_galley(
                                        ui,
                                        &clean_sub,
                                        10.5_f32,
                                        ProseBaseStyle::Upright,
                                        p.muted,
                                        well_fill,
                                        wrap_w,
                                        p,
                                        dark,
                                    );
                                    ui.add(egui::Label::new(sub_galley).selectable(true));
                                }

                                if let Some(quote) = distinct_stance {
                                    let clean_quote = document::excerpt(quote, 2000);
                                    if !clean_quote.is_empty() {
                                        ui.add_space(2.0_f32);
                                        let (sep_r, _) = ui.allocate_exact_size(
                                            vec2(wrap_w, 1.0_f32),
                                            Sense::hover(),
                                        );
                                        ui.painter().line_segment(
                                            [
                                                pos2(sep_r.left(), sep_r.center().y),
                                                pos2(sep_r.right(), sep_r.center().y),
                                            ],
                                            Stroke::new(0.65_f32, p.hairline),
                                        );
                                        let quote_col = p.text.lerp_to_gamma(
                                            p.muted,
                                            if dark { 0.24_f32 } else { 0.18_f32 },
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                design::mono_bold("STANCE", 8.6_f32)
                                                    .extra_letter_spacing(0.5_f32)
                                                    .color(p.muted),
                                            )
                                            .selectable(false),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                design::italic(
                                                    format!("“{clean_quote}”"),
                                                    theme::SMALL_TEXT,
                                                )
                                                .color(quote_col),
                                            )
                                            .wrap()
                                            .selectable(true),
                                        );
                                    }
                                }
                            } else if remaining_h >= 12.0_f32 {
                                let body_line_h = ui
                                    .ctx()
                                    .fonts_mut(|f| f.row_height(&FontId::proportional(11.8_f32)))
                                    .max(14.5_f32);
                                let sub_line_h = ui
                                    .ctx()
                                    .fonts_mut(|f| f.row_height(&FontId::proportional(10.5_f32)))
                                    .max(13.0_f32);
                                let reserve_sub = resp_sub.is_some()
                                    && remaining_h
                                        >= body_line_h * 2.0_f32 + item_gap + sub_line_h + 1.0_f32;
                                let (max_body_rows, max_body_h) = if reserve_sub {
                                    let budget_h =
                                        (remaining_h - item_gap - sub_line_h).max(body_line_h);
                                    let rows = ((budget_h / body_line_h).floor() as usize).clamp(2, 4);
                                    (rows, budget_h)
                                } else {
                                    let rows =
                                        ((remaining_h / body_line_h).floor() as usize).max(1);
                                    (rows, remaining_h.max(body_line_h))
                                };
                                let (body_job, measured_h) = fit_docked_prose_job(
                                    ui,
                                    body,
                                    11.8_f32,
                                    body_col,
                                    well_fill,
                                    wrap_w,
                                    max_body_rows,
                                    max_body_h,
                                    p,
                                    dark,
                                );
                                let body_resp =
                                    ui.add(egui::Label::new(body_job).wrap().selectable(true));
                                let mut used_h = body_resp.rect.height().max(measured_h);

                                if let Some(ref sub) = resp_sub {
                                    let sub_avail = remaining_h - used_h - item_gap;
                                    if sub_avail >= sub_line_h + 0.5_f32 {
                                        let max_sub_rows =
                                            ((sub_avail / sub_line_h).floor() as usize).max(1);
                                        let (sub_job, sub_h) = fit_docked_prose_job(
                                            ui,
                                            sub,
                                            10.5_f32,
                                            p.muted,
                                            well_fill,
                                            wrap_w,
                                            max_sub_rows,
                                            sub_avail,
                                            p,
                                            dark,
                                        );
                                        let sr = ui.add(
                                            egui::Label::new(sub_job).wrap().selectable(true),
                                        );
                                        used_h += item_gap + sr.rect.height().max(sub_h);
                                    }
                                }

                                let stance_avail = remaining_h - used_h - item_gap;
                                if let Some(quote) = distinct_stance.filter(|_| stance_avail >= 20.0_f32)
                                {
                                    let clean_quote = document::excerpt(quote, 140);
                                    if !clean_quote.is_empty() {
                                        let quote_col = p.text.lerp_to_gamma(
                                            p.muted,
                                            if dark { 0.28_f32 } else { 0.22_f32 },
                                        );
                                        let qg = WidgetText::from(
                                            design::italic(format!("“{clean_quote}”"), 10.8_f32)
                                                .color(quote_col),
                                        )
                                        .into_galley(
                                            ui,
                                            Some(TextWrapMode::Truncate),
                                            wrap_w,
                                            TextStyle::Small,
                                        );
                                        if qg.size().y <= stance_avail + 0.5_f32 {
                                            ui.add(egui::Label::new(qg).selectable(true));
                                        }
                                    }
                                }
                            }
                        } else {
                            let fallback_line = [
                                (!person.doing.trim().is_empty()).then_some(person.doing.trim()),
                                person
                                    .waiting_on
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty()),
                                person
                                    .last_line
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty()),
                            ]
                            .into_iter()
                            .flatten()
                            .find(|&line| {
                                !peer_preview
                                    .as_ref()
                                    .is_some_and(|(_, ex)| ex.trim().eq_ignore_ascii_case(line))
                            });

                            if let Some(doing) = fallback_line {
                                let fb_col = if peer_preview_shown {
                                    p.text.lerp_to_gamma(p.muted, 0.22_f32)
                                } else {
                                    p.text
                                };
                                if expanded {
                                    let clean_fb = repair_midword_truncation(doing);
                                    let galley = inline_markdown_galley(
                                        ui,
                                        &clean_fb,
                                        11.8_f32,
                                        ProseBaseStyle::Upright,
                                        fb_col,
                                        well_fill,
                                        wrap_w,
                                        p,
                                        dark,
                                    );
                                    ui.add(egui::Label::new(galley).selectable(true));
                                } else if remaining_h >= 12.0_f32 {
                                    let fb_line_h = ui
                                        .ctx()
                                        .fonts_mut(|f| f.row_height(&FontId::proportional(11.8_f32)))
                                        .max(14.5_f32);
                                    let max_rows =
                                        ((remaining_h / fb_line_h).floor() as usize).max(1);
                                    let (job, used_h) = fit_docked_prose_job(
                                        ui,
                                        doing,
                                        11.8_f32,
                                        fb_col,
                                        well_fill,
                                        wrap_w,
                                        max_rows,
                                        remaining_h.max(fb_line_h),
                                        p,
                                        dark,
                                    );
                                    let r = ui.add(egui::Label::new(job).wrap().selectable(true));
                                    remaining_h = (remaining_h
                                        - r.rect.height().max(used_h)
                                        - item_gap)
                                        .max(0.0_f32);
                                }
                            }

                            if let Some(quote) = stance_quote {
                                if expanded || remaining_h >= 16.0_f32 {
                                    let quote_col = p.text.lerp_to_gamma(
                                        p.muted,
                                        if dark { 0.18_f32 } else { 0.12_f32 },
                                    );
                                    let clean_quote =
                                        document::excerpt(quote, if expanded { 2000 } else { 220 });
                                    if !clean_quote.is_empty() {
                                        let full_rt = design::italic(
                                            format!("“{clean_quote}”"),
                                            theme::BODY_TEXT,
                                        )
                                        .color(quote_col);
                                        if expanded {
                                            ui.add(
                                                egui::Label::new(full_rt).wrap().selectable(true),
                                            );
                                        } else {
                                            let full_g = WidgetText::from(full_rt.clone())
                                                .into_galley(
                                                    ui,
                                                    Some(TextWrapMode::Wrap),
                                                    wrap_w,
                                                    TextStyle::Body,
                                                );
                                            if full_g.size().y <= remaining_h + 0.5_f32 {
                                                ui.add(
                                                    egui::Label::new(full_rt)
                                                        .wrap()
                                                        .selectable(true),
                                                );
                                            } else {
                                                let words: Vec<&str> =
                                                    clean_quote.split_whitespace().collect();
                                                let mut fitted_rt = full_rt;
                                                if words.len() > 1 {
                                                    let mut lo = 1usize;
                                                    let mut hi = words.len() - 1;
                                                    while lo <= hi {
                                                        let mid = lo + (hi - lo) / 2;
                                                        let joined = words[..mid].join(" ");
                                                        let trimmed = joined.trim_end_matches([
                                                            '…', ',', ';', ':', '.', '—', '–', '-',
                                                            '(', '[', '"', '\'', ' ',
                                                        ]);
                                                        let cand = if trimmed.is_empty() {
                                                            format!("“{}…”", joined.trim_end())
                                                        } else {
                                                            format!("“{trimmed}…”")
                                                        };
                                                        let rt =
                                                            design::italic(cand, theme::BODY_TEXT)
                                                                .color(quote_col);
                                                        let g = WidgetText::from(rt.clone())
                                                            .into_galley(
                                                                ui,
                                                                Some(TextWrapMode::Wrap),
                                                                wrap_w,
                                                                TextStyle::Body,
                                                            );
                                                        if g.size().y <= remaining_h + 0.5_f32 {
                                                            fitted_rt = rt;
                                                            lo = mid + 1;
                                                        } else {
                                                            hi = mid.saturating_sub(1);
                                                        }
                                                    }
                                                }
                                                ui.add(
                                                    egui::Label::new(fitted_rt)
                                                        .wrap()
                                                        .selectable(true),
                                                );
                                            }
                                        }
                                    }
                                }
                            } else if fallback_line.is_none() && !peer_preview_shown {
                                let has_phase_callout = is_live
                                    && person
                                        .active_phase_detail
                                        .as_deref()
                                        .is_some_and(|s| !s.trim().is_empty());
                                if !has_phase_callout {
                                    let placeholder = if is_live {
                                        "Preparing turn…"
                                    } else {
                                        "Quiet on the Stage"
                                    };
                                    ui.add(
                                        egui::Label::new(
                                            design::italic(placeholder, 11.2_f32).color(p.muted),
                                        )
                                        .wrap()
                                        .selectable(false),
                                    );
                                }
                            }
                        }
                    });
                }
            });
        })
        .response;

    // Subtle 2px left spine replacing outer well stroke (`p.purple` for Stance, `hue` for Response).
    let wr = well_frame_resp.rect;
    let spine_tone = if last_response.is_none() && peer_preview.is_none() {
        p.purple
    } else {
        hue
    };
    let well_spine = Rect::from_min_max(
        pos2(wr.left() + 1.5_f32, wr.top() + 3.0_f32),
        pos2(wr.left() + 3.5_f32, wr.bottom() - 3.0_f32),
    );
    if well_spine.height() >= 6.0_f32 {
        ui.painter().rect_filled(
            well_spine,
            CornerRadius::same(1),
            p.ink_on(spine_tone, well_fill).gamma_multiply(0.42_f32),
        );
    }

    click_action
}

#[allow(clippy::too_many_arguments)]
fn paint_persona_command_strip(
    ui: &mut Ui,
    cmd: &CommandRunSummary,
    root: &std::path::Path,
    strip_w: f32,
    strip_h: f32,
    show_delta_toggle: bool,
    p: theme::Palette,
    dark: bool,
) -> (bool, bool) {
    let predicted = Rect::from_min_size(ui.cursor().min, vec2(strip_w, strip_h));
    let hovered = ui.is_enabled() && ui.rect_contains_pointer(predicted);
    let stripe_tone = if cmd.is_live {
        if cmd.live_state == "uncertain" {
            CORAL
        } else if cmd.live_state == "pending" {
            p.amber
        } else {
            TEAL
        }
    } else if cmd.success && !cmd.problem {
        theme::GREEN
    } else {
        CORAL
    };
    let fill = if hovered {
        p.hover
    } else if dark {
        p.plinth
    } else {
        p.field
    };
    let stroke_w = if hovered { 0.95_f32 } else { 0.75_f32 };
    let border_col = if hovered {
        p.border_for(stripe_tone)
    } else if cmd.problem {
        p.border_for(CORAL).gamma_multiply(0.75_f32)
    } else {
        p.hairline
    };

    let (rect, resp) = ui.allocate_exact_size(vec2(strip_w, strip_h), Sense::click());
    if !ui.is_rect_visible(rect) {
        return (false, false);
    }

    let flat_single_line = strip_h <= 24.0_f32;
    let mut flipped = false;
    let mut toggle_rect: Option<Rect> = None;

    {
        let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
        if flat_single_line {
            if hovered {
                painter.rect_filled(rect, CornerRadius::same(4), p.hover.gamma_multiply(0.65_f32));
            }
            painter.line_segment(
                [pos2(rect.left(), rect.top() + 0.5_f32), pos2(rect.right(), rect.top() + 0.5_f32)],
                Stroke::new(0.75_f32, p.hairline),
            );
            let stripe_rect = Rect::from_min_max(
                pos2(rect.left() + 1.0_f32, rect.top() + 4.0_f32),
                pos2(rect.left() + 3.5_f32, rect.bottom() - 3.0_f32),
            );
            painter.rect_filled(stripe_rect, CornerRadius::same(1), p.ink(stripe_tone));
        } else {
            painter.rect(
                rect,
                CornerRadius::same(6),
                fill,
                Stroke::new(stroke_w, border_col),
                StrokeKind::Inside,
            );
            // 2.5px left vertical semantic stripe
            let stripe_rect = Rect::from_min_max(
                pos2(rect.left() + 1.5_f32, rect.top() + 3.0_f32),
                pos2(rect.left() + 4.0_f32, rect.bottom() - 3.0_f32),
            );
            painter.rect_filled(stripe_rect, CornerRadius::same(2), p.ink(stripe_tone));
        }

        let content_l = rect.left() + if flat_single_line { 8.0_f32 } else { 9.0_f32 };
        let content_r = rect.right() - if flat_single_line { 4.0_f32 } else { 6.0_f32 };
        let line1_cy = if flat_single_line {
            rect.center().y + 0.5_f32
        } else {
            rect.top() + 9.5_f32
        };
        let line2_cy = rect.bottom() - 8.5_f32;

        // Right-side elements on Line 1: hover-only `↗` (flat) or `↗`, optional `Δ` toggle, optional elapsed, status pill
        let mut cursor_r = content_r;

        if !flat_single_line || hovered {
            let arrow_col = if hovered {
                p.ink_on(stripe_tone, fill)
            } else {
                p.muted
            };
            let arrow_g = WidgetText::from(
                RichText::new("↗")
                    .monospace()
                    .size(9.5_f32)
                    .color(arrow_col),
            )
            .into_galley(
                ui,
                Some(TextWrapMode::Extend),
                f32::INFINITY,
                TextStyle::Small,
            );
            let arrow_sz = arrow_g.size();
            cursor_r -= arrow_sz.x;
            painter.galley(
                pos2(cursor_r, line1_cy - arrow_sz.y * 0.5_f32),
                arrow_g,
                arrow_col,
            );
            cursor_r -= 4.0_f32;
        }

        if show_delta_toggle {
            let tg_w = 24.0_f32;
            let tg_h = 14.0_f32;
            let tg_r = Rect::from_min_size(
                pos2(cursor_r - tg_w, line1_cy - tg_h * 0.5_f32),
                vec2(tg_w, tg_h),
            );
            let hit_w = tg_w.max(24.0_f32);
            let hit_h = tg_h.max(20.0_f32);
            let hit_x = (tg_r.center().x - hit_w * 0.5_f32)
                .clamp(rect.left(), (rect.right() - hit_w).max(rect.left()));
            let hit_y = (tg_r.center().y - hit_h * 0.5_f32)
                .clamp(rect.top(), (rect.bottom() - hit_h).max(rect.top()));
            let tg_hit = Rect::from_min_size(pos2(hit_x, hit_y), vec2(hit_w, hit_h));
            let tg_hov = ui.rect_contains_pointer(tg_hit);
            let tg_fill = if tg_hov {
                widgets::dual_wash(p, dark, p.amber)
            } else {
                fill.lerp_to_gamma(p.amber, if dark { 0.14_f32 } else { 0.09_f32 })
            };
            let tg_border = if tg_hov {
                widgets::dual_border(p, dark, p.amber)
            } else {
                widgets::dual_border(p, dark, p.amber).gamma_multiply(0.75_f32)
            };
            let tg_ink = if tg_hov {
                p.ink_on(p.amber, tg_fill)
            } else {
                p.ink_on(p.amber, tg_fill).gamma_multiply(0.92_f32)
            };
            painter.rect(
                tg_r,
                CornerRadius::same(6),
                tg_fill,
                Stroke::new(0.85_f32, tg_border),
                StrokeKind::Inside,
            );
            let tg_g = WidgetText::from(design::mono_bold("Δ", 9.0_f32).color(tg_ink))
                .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
            let tgsz = tg_g.size();
            painter.galley(
                pos2(
                    tg_r.center().x - tgsz.x * 0.5_f32,
                    tg_r.center().y - tgsz.y * 0.5_f32,
                ),
                tg_g,
                tg_ink,
            );
            toggle_rect = Some(tg_hit);
            cursor_r = tg_r.left() - 4.0_f32;
        }

        if let Some(ms) = cmd.elapsed_ms.filter(|_| strip_w >= 270.0_f32) {
            let dur = format_duration_ms(ms);
            let dur_g = WidgetText::from(
                RichText::new(&dur)
                    .monospace()
                    .size(9.0_f32)
                    .color(p.muted),
            )
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
            let dsz = dur_g.size();
            cursor_r -= dsz.x;
            painter.galley(pos2(cursor_r, line1_cy - dsz.y * 0.5_f32), dur_g, p.muted);
            cursor_r -= 4.0_f32;
        }

        let (badge_txt, badge_tone) = command_status_pill_spec(cmd, p);
        let badge_fill = widgets::dual_wash(p, dark, badge_tone);
        let badge_ink = p.ink_on(badge_tone, badge_fill);
        let badge_g = WidgetText::from(design::mono_bold(&badge_txt, 9.0_f32).color(badge_ink))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
        let bsz = badge_g.size();
        let bw = bsz.x + 8.0_f32;
        let br = Rect::from_min_size(pos2(cursor_r - bw, line1_cy - 6.5_f32), vec2(bw, 13.0_f32));
        painter.rect(
            br,
            CornerRadius::same(4),
            badge_fill,
            Stroke::new(0.7_f32, widgets::dual_border(p, dark, badge_tone)),
            StrokeKind::Inside,
        );
        painter.galley(
            pos2(br.center().x - bsz.x * 0.5_f32, br.center().y - bsz.y * 0.5_f32),
            badge_g,
            badge_ink,
        );
        cursor_r = br.left() - 6.0_f32;

        // Left Line 1: `$ <command_line>`
        let cmd_max_w = (cursor_r - content_l).max(36.0_f32);
        let cmd_clean = strip_workspace_prefixes(&cmd.command_line, root);
        let cmd_txt = format!("$ {cmd_clean}");
        let cmd_g = WidgetText::from(design::mono_bold(&cmd_txt, 10.0_f32).color(p.text))
            .into_galley(ui, Some(TextWrapMode::Truncate), cmd_max_w, TextStyle::Small);
        let csz = cmd_g.size();
        painter.galley(
            pos2(content_l, line1_cy - csz.y * 0.5_f32),
            cmd_g,
            p.text,
        );

        // Line 2 (Expanded only): 1-line clipped real stderr / stdout / output files
        if !flat_single_line {
            let line2_w = (content_r - content_l).max(40.0_f32);
            let (out_txt, out_col) = command_output_preview_line(cmd, root, fill, p);
            let out_g = WidgetText::from(
                RichText::new(&out_txt)
                    .monospace()
                    .size(9.6_f32)
                    .color(out_col),
            )
            .into_galley(ui, Some(TextWrapMode::Truncate), line2_w, TextStyle::Small);
            let osz = out_g.size();
            painter.galley(
                pos2(content_l, line2_cy - osz.y * 0.5_f32),
                out_g,
                out_col,
            );
        }
    }

    if let Some(tg_r) = toggle_rect {
        let tg_resp = ui
            .interact(
                tg_r,
                ui.id().with(("mind-card-cmd-toggle-delta", cmd.id)),
                Sense::click(),
            )
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text("Switch strip to latest visual file change (Δ)");
        if tg_resp.clicked() {
            flipped = true;
        }
    }

    let clicked = resp
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_ui(|ui| {
            let mut tip = format!("$ {}", cmd.command_line);
            if let Some(code) = cmd.exit_code {
                tip.push_str(&format!("\nExit {code}"));
            } else if cmd.is_live {
                if cmd.live_state == "uncertain" {
                    tip.push_str("\nUncertain outcome");
                } else {
                    tip.push_str(&format!("\nLive ({})", cmd.live_state));
                }
            }
            if let Some(ms) = cmd.elapsed_ms {
                tip.push_str(&format!(" · {}", format_duration_ms(ms)));
            }
            if !cmd.stderr_preview.trim().is_empty() {
                tip.push_str(&format!(
                    "\nstderr: {}",
                    meaningful_output_preview(&cmd.stderr_preview, 140)
                ));
            } else if !cmd.stdout_preview.trim().is_empty() {
                tip.push_str(&format!(
                    "\nstdout: {}",
                    meaningful_output_preview(&cmd.stdout_preview, 140)
                ));
            }
            tip.push_str("\nClick to inspect command & output in Flow & Outputs");
            ui.label(tip);
        })
        .clicked()
        && !flipped;
    (clicked, flipped)
}

fn compact_stat_count(n: usize) -> String {
    if n >= 10_000 {
        format!("{}k", n / 1000)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f32 / 1000.0_f32)
    } else {
        n.to_string()
    }
}

fn compact_byte_stat(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1}M", bytes as f64 / 1_048_576.0_f64)
    } else if bytes >= 1024 {
        format!("{:.0}K", bytes as f64 / 1024.0_f64)
    } else {
        format!("{bytes}B")
    }
}

/// Crisp Semantic Delta Stat Plaque for non-visual files inside compact Mind Card strips:
/// format badge (`MD`, `PY`, `ZIP`, `JSON`) + signed delta stat (`+111 −19`, `+3 −2`, `+7`)
/// + 2px proportional emerald/coral bar along the bottom edge.
fn paint_semantic_delta_stat_plaque(
    ui: &Ui,
    rect: Rect,
    rev: &FileRevision,
    delta: Option<&DeltaResult>,
    p: theme::Palette,
    dark: bool,
) {
    if !ui.is_rect_visible(rect) {
        return;
    }
    let (fmt_tag, fmt_tone) = short_format_badge(&rev.current.path);
    let plaque_bg = if dark {
        p.plinth.lerp_to_gamma(fmt_tone, 0.08_f32)
    } else {
        p.panel.lerp_to_gamma(fmt_tone, 0.06_f32)
    };
    let border_col = p
        .border_for(fmt_tone)
        .gamma_multiply(if dark { 0.62_f32 } else { 0.55_f32 });
    let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
    painter.rect(
        rect,
        CornerRadius::same(4),
        plaque_bg,
        Stroke::new(0.75_f32, border_col),
        StrokeKind::Inside,
    );

    // Derive semantic add/remove counts and compact stat segments from real delta or revision telemetry.
    let mut add_weight: usize = 0;
    let mut del_weight: usize = 0;
    let mut add_str: Option<String> = None;
    let mut del_str: Option<String> = None;
    let mut neutral_str: Option<(String, Color32)> = None;

    if let Some(d) = delta {
        match &d.visual {
            DeltaVisual::Code(c) if c.added_lines > 0 || c.removed_lines > 0 => {
                add_weight = c.added_lines;
                del_weight = c.removed_lines;
                if c.added_lines > 0 {
                    add_str = Some(format!("+{}", compact_stat_count(c.added_lines)));
                }
                if c.removed_lines > 0 {
                    del_str = Some(format!("−{}", compact_stat_count(c.removed_lines)));
                }
            }
            DeltaVisual::Document(doc) if doc.added_lines > 0 || doc.removed_lines > 0 => {
                add_weight = doc.added_lines;
                del_weight = doc.removed_lines;
                if doc.added_lines > 0 {
                    add_str = Some(format!("+{}", compact_stat_count(doc.added_lines)));
                }
                if doc.removed_lines > 0 {
                    del_str = Some(format!("−{}", compact_stat_count(doc.removed_lines)));
                }
            }
            DeltaVisual::Archive(a)
                if !a.added.is_empty() || !a.removed.is_empty() || !a.modified.is_empty() =>
            {
                let added_n = a.added.len().saturating_add(a.modified.len());
                let removed_n = a.removed.len();
                add_weight = added_n;
                del_weight = removed_n;
                if added_n > 0 {
                    add_str = Some(format!("+{added_n}"));
                }
                if removed_n > 0 {
                    del_str = Some(format!("−{removed_n}"));
                }
            }
            DeltaVisual::Metrics(m)
                if m.added_keys > 0 || m.removed_keys > 0 || m.modified_keys > 0 =>
            {
                add_weight = m.added_keys.saturating_add(m.modified_keys);
                del_weight = m.removed_keys;
                if m.added_keys > 0 {
                    add_str = Some(format!("+{}", compact_stat_count(m.added_keys)));
                }
                if m.removed_keys > 0 {
                    del_str = Some(format!("−{}", compact_stat_count(m.removed_keys)));
                }
                if add_str.is_none() && del_str.is_none() && m.modified_keys > 0 {
                    neutral_str = Some((format!("~{}", compact_stat_count(m.modified_keys)), p.amber));
                }
            }
            DeltaVisual::RichPreview(r) => {
                if let Some(h) = r
                    .secondary_hunks
                    .as_ref()
                    .filter(|h| h.added_lines > 0 || h.removed_lines > 0)
                {
                    add_weight = h.added_lines;
                    del_weight = h.removed_lines;
                    if h.added_lines > 0 {
                        add_str = Some(format!("+{}", compact_stat_count(h.added_lines)));
                    }
                    if h.removed_lines > 0 {
                        del_str = Some(format!("−{}", compact_stat_count(h.removed_lines)));
                    }
                } else if let Some(a) = r
                    .secondary_archive
                    .as_ref()
                    .filter(|a| !a.added.is_empty() || !a.removed.is_empty() || !a.modified.is_empty())
                {
                    let added_n = a.added.len().saturating_add(a.modified.len());
                    let removed_n = a.removed.len();
                    add_weight = added_n;
                    del_weight = removed_n;
                    if added_n > 0 {
                        add_str = Some(format!("+{added_n}"));
                    }
                    if removed_n > 0 {
                        del_str = Some(format!("−{removed_n}"));
                    }
                }
            }
            _ => {}
        }
    }

    if add_str.is_none() && del_str.is_none() && neutral_str.is_none() {
        if let Some(bd) = rev.byte_delta() {
            if bd > 0 {
                add_weight = 1;
                add_str = Some(format!("+{}", compact_byte_stat(bd.unsigned_abs())));
            } else if bd < 0 {
                del_weight = 1;
                del_str = Some(format!("−{}", compact_byte_stat(bd.unsigned_abs())));
            }
        }
    }
    if add_str.is_none() && del_str.is_none() && neutral_str.is_none() {
        match rev.change_kind {
            ChangeKind::Created | ChangeKind::PathRecreated => {
                add_weight = 1;
                neutral_str = Some(("NEW".to_owned(), theme::GREEN));
            }
            ChangeKind::Retired => {
                del_weight = 1;
                neutral_str = Some(("DEL".to_owned(), CORAL));
            }
            _ => {
                neutral_str = Some(("Δ".to_owned(), fmt_tone));
            }
        }
    }

    let pad_x = 3.5_f32;
    let max_text_w = (rect.width() - pad_x * 2.0_f32).max(12.0_f32);
    let fmt_ink = p.ink_on(fmt_tone, plaque_bg);
    let green_ink = p.ink_on(theme::GREEN, plaque_bg);
    let coral_ink = p.ink_on(CORAL, plaque_bg);

    // Line 1 (top half): crisp format badge (`MD`, `PY`, `ZIP`, `JSON`)
    let tag_g = WidgetText::from(design::mono_bold(&fmt_tag, 8.5_f32).color(fmt_ink))
        .into_galley(ui, Some(TextWrapMode::Truncate), max_text_w, TextStyle::Small);
    let tag_y = rect.top() + 1.5_f32;
    painter.galley(pos2(rect.left() + pad_x, tag_y), tag_g, fmt_ink);

    // Line 2 (lower half above 2px bar): crisp signed delta stat (`+111 −19`)
    let mut stat_job = egui::text::LayoutJob::default();
    stat_job.wrap = egui::text::TextWrapping {
        max_width: max_text_w,
        max_rows: 1,
        break_anywhere: false,
        overflow_character: Some('…'),
    };
    let stat_font = FontId::new(8.2_f32, theme::font_mono_bold());
    if add_str.is_some() || del_str.is_some() {
        if let Some(ref a) = add_str {
            stat_job.append(
                a,
                0.0_f32,
                egui::TextFormat {
                    font_id: stat_font.clone(),
                    color: green_ink,
                    ..Default::default()
                },
            );
        }
        if add_str.is_some() && del_str.is_some() {
            stat_job.append(
                " ",
                0.0_f32,
                egui::TextFormat {
                    font_id: stat_font.clone(),
                    color: p.muted,
                    ..Default::default()
                },
            );
        }
        if let Some(ref d) = del_str {
            stat_job.append(
                d,
                0.0_f32,
                egui::TextFormat {
                    font_id: stat_font,
                    color: coral_ink,
                    ..Default::default()
                },
            );
        }
    } else if let Some((ref txt, tone)) = neutral_str {
        stat_job.append(
            txt,
            0.0_f32,
            egui::TextFormat {
                font_id: stat_font,
                color: p.ink_on(tone, plaque_bg),
                ..Default::default()
            },
        );
    }
    let stat_g = ui.painter().layout_job(stat_job);
    let stat_y = (rect.bottom() - 3.0_f32 - stat_g.size().y).max(rect.top() + 9.5_f32);
    painter.galley(pos2(rect.left() + pad_x, stat_y), stat_g, p.text);

    // Bottom 2px proportional emerald / coral split bar
    let bar_y0 = rect.bottom() - 2.5_f32;
    let bar_y1 = rect.bottom() - 0.5_f32;
    let bar_x0 = rect.left() + 2.5_f32;
    let bar_x1 = rect.right() - 2.5_f32;
    let bar_w = (bar_x1 - bar_x0).max(0.0_f32);
    if bar_w >= 4.0_f32 {
        let total = add_weight.saturating_add(del_weight);
        if total > 0 {
            if add_weight > 0 && del_weight > 0 {
                let green_w = ((bar_w * (add_weight as f32 / total as f32)).round())
                    .clamp(3.0_f32, (bar_w - 3.0_f32).max(3.0_f32));
                painter.rect_filled(
                    Rect::from_min_max(pos2(bar_x0, bar_y0), pos2(bar_x0 + green_w - 0.5_f32, bar_y1)),
                    CornerRadius::same(1),
                    green_ink,
                );
                painter.rect_filled(
                    Rect::from_min_max(pos2(bar_x0 + green_w + 0.5_f32, bar_y0), pos2(bar_x1, bar_y1)),
                    CornerRadius::same(1),
                    coral_ink,
                );
            } else if add_weight > 0 {
                painter.rect_filled(
                    Rect::from_min_max(pos2(bar_x0, bar_y0), pos2(bar_x1, bar_y1)),
                    CornerRadius::same(1),
                    green_ink,
                );
            } else {
                painter.rect_filled(
                    Rect::from_min_max(pos2(bar_x0, bar_y0), pos2(bar_x1, bar_y1)),
                    CornerRadius::same(1),
                    coral_ink,
                );
            }
        } else {
            painter.rect_filled(
                Rect::from_min_max(pos2(bar_x0, bar_y0), pos2(bar_x1, bar_y1)),
                CornerRadius::same(1),
                fmt_ink.gamma_multiply(0.45_f32),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_persona_latest_change_strip(
    ui: &mut Ui,
    rev: &FileRevision,
    delta: Option<&DeltaResult>,
    delta_service: &mut DeltaService,
    hue: Color32,
    strip_w: f32,
    strip_h: f32,
    show_cmd_toggle: bool,
    p: theme::Palette,
    dark: bool,
) -> (bool, bool) {
    let badge = rev.rev_badge();
    let headline = revision_headline_text(rev, delta);
    let flat_single_line = strip_h <= 24.0_f32;

    if flat_single_line {
        let (rect, resp) = ui.allocate_exact_size(vec2(strip_w, strip_h), Sense::click());
        if !ui.is_rect_visible(rect) {
            return (false, false);
        }
        let hovered = resp.hovered();
        let mut cmd_toggle_rect: Option<Rect> = None;
        let fill = if hovered {
            p.hover.gamma_multiply(0.65_f32)
        } else {
            Color32::TRANSPARENT
        };

        {
            let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
            if hovered {
                painter.rect_filled(rect, CornerRadius::same(4), fill);
            }
            painter.line_segment(
                [pos2(rect.left(), rect.top() + 0.5_f32), pos2(rect.right(), rect.top() + 0.5_f32)],
                Stroke::new(0.75_f32, p.hairline),
            );
            let cy = rect.center().y + 0.5_f32;
            let mut cursor_l = rect.left() + 1.0_f32;
            let mut cursor_r = rect.right() - 2.0_f32;

            // Left: mini thumb for visual deltas OR crisp inline horizontal `[MD]` format badge!
            if is_visual_delta(delta) {
                let thumb_r = Rect::from_min_size(pos2(cursor_l, cy - 8.0_f32), vec2(24.0_f32, 16.0_f32));
                delta::ui::paint_delta_mini_thumb(
                    ui,
                    thumb_r,
                    rev,
                    delta,
                    delta_service,
                    hue,
                    p,
                    dark,
                );
                cursor_l = thumb_r.right() + 5.0_f32;
            } else {
                let (fmt_tag, fmt_tone) = short_format_badge(&rev.current.path);
                let pill_fill = widgets::dual_wash(p, dark, fmt_tone);
                let pill_ink = p.ink_on(fmt_tone, pill_fill);
                let fg = WidgetText::from(design::mono_bold(&fmt_tag, 8.6_f32).color(pill_ink))
                    .into_galley(
                        ui,
                        Some(TextWrapMode::Extend),
                        f32::INFINITY,
                        TextStyle::Small,
                    );
                let fsz = fg.size();
                let fw = (fsz.x.ceil() + 7.0_f32).max(20.0_f32);
                let fr = Rect::from_min_size(pos2(cursor_l, cy - 6.5_f32), vec2(fw, 13.0_f32));
                painter.rect_filled(fr, CornerRadius::same(4), pill_fill);
                painter.galley(
                    pos2(fr.center().x - fsz.x * 0.5_f32, fr.center().y - fsz.y * 0.5_f32),
                    fg,
                    pill_ink,
                );
                cursor_l = fr.right() + 5.0_f32;
            }

            // Right: hover-only `↗`, optional `[Cmd]` toggle, inline signed `+53` / `−12` stat
            if hovered {
                let arrow_col = p.ink_on(hue, p.panel);
                let ag = WidgetText::from(
                    RichText::new("↗")
                        .monospace()
                        .size(9.5_f32)
                        .color(arrow_col),
                )
                .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
                let asz = ag.size();
                cursor_r -= asz.x;
                painter.galley(pos2(cursor_r, cy - asz.y * 0.5_f32), ag, arrow_col);
                cursor_r -= 4.0_f32;
            }

            if show_cmd_toggle {
                let tg_w = 27.0_f32;
                let tg_h = 14.0_f32;
                let tg_r = Rect::from_min_size(
                    pos2(cursor_r - tg_w, cy - tg_h * 0.5_f32),
                    vec2(tg_w, tg_h),
                );
                let tg_hov = ui.rect_contains_pointer(tg_r.expand(2.0_f32));
                let tg_fill = if tg_hov {
                    widgets::dual_wash(p, dark, p.blue)
                } else {
                    p.panel
                        .lerp_to_gamma(p.blue, if dark { 0.14_f32 } else { 0.09_f32 })
                };
                let tg_ink = p.ink_on(p.blue, tg_fill);
                painter.rect(
                    tg_r,
                    CornerRadius::same(5),
                    tg_fill,
                    Stroke::new(0.75_f32, widgets::dual_border(p, dark, p.blue)),
                    StrokeKind::Inside,
                );
                let tg_g = WidgetText::from(design::mono_bold("Cmd", 8.4_f32).color(tg_ink))
                    .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
                let tsz = tg_g.size();
                painter.galley(
                    pos2(tg_r.center().x - tsz.x * 0.5_f32, tg_r.center().y - tsz.y * 0.5_f32),
                    tg_g,
                    tg_ink,
                );
                cmd_toggle_rect = Some(tg_r.expand(2.0_f32));
                cursor_r = tg_r.left() - 5.0_f32;
            }

            // Inline signed delta stat (`+53`, `+12 −4`, `v2`)
            let stat_spec: Option<(String, Color32)> = delta.and_then(|d| match &d.visual {
                DeltaVisual::Code(c) if c.added_lines > 0 || c.removed_lines > 0 => {
                    let s = match (c.added_lines > 0, c.removed_lines > 0) {
                        (true, true) => format!(
                            "+{} −{}",
                            compact_stat_count(c.added_lines),
                            compact_stat_count(c.removed_lines)
                        ),
                        (true, false) => format!("+{}", compact_stat_count(c.added_lines)),
                        (false, true) => format!("−{}", compact_stat_count(c.removed_lines)),
                        (false, false) => unreachable!(),
                    };
                    let tone = if c.added_lines >= c.removed_lines {
                        theme::GREEN
                    } else {
                        CORAL
                    };
                    Some((s, tone))
                }
                DeltaVisual::Document(doc) if doc.added_lines > 0 || doc.removed_lines > 0 => {
                    let s = match (doc.added_lines > 0, doc.removed_lines > 0) {
                        (true, true) => format!(
                            "+{} −{}",
                            compact_stat_count(doc.added_lines),
                            compact_stat_count(doc.removed_lines)
                        ),
                        (true, false) => format!("+{}", compact_stat_count(doc.added_lines)),
                        (false, true) => format!("−{}", compact_stat_count(doc.removed_lines)),
                        (false, false) => unreachable!(),
                    };
                    let tone = if doc.added_lines >= doc.removed_lines {
                        theme::GREEN
                    } else {
                        CORAL
                    };
                    Some((s, tone))
                }
                _ => None,
            })
            .or_else(|| {
                rev.byte_delta().and_then(|bd| {
                    if bd > 0 {
                        Some((format!("+{}", compact_byte_stat(bd.unsigned_abs())), theme::GREEN))
                    } else if bd < 0 {
                        Some((format!("−{}", compact_byte_stat(bd.unsigned_abs())), CORAL))
                    } else {
                        Some((badge.clone(), p.muted))
                    }
                })
            });

            if let Some((ref st_txt, st_tone)) = stat_spec {
                let st_ink = p.ink_on(st_tone, p.panel);
                let sg = WidgetText::from(design::mono_bold(st_txt, 9.0_f32).color(st_ink))
                    .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
                let ssz = sg.size();
                if cursor_r - ssz.x - 6.0_f32 > cursor_l + 40.0_f32 {
                    cursor_r -= ssz.x;
                    painter.galley(pos2(cursor_r, cy - ssz.y * 0.5_f32), sg, st_ink);
                    cursor_r -= 6.0_f32;
                }
            }

            // Middle: cleanly elided filename (token-boundary aware!)
            let name_max_w = (cursor_r - cursor_l).max(24.0_f32);
            let char_cap = ((name_max_w / 6.2_f32).floor() as usize).clamp(10, 40);
            let elided = super::elide_filename_middle_chars(rev.short_name(), char_cap);
            let ng = WidgetText::from(design::semibold(&elided, 10.4_f32).color(p.text))
                .into_galley(ui, Some(TextWrapMode::Truncate), name_max_w, TextStyle::Small);
            let nsz = ng.size();
            painter.galley(pos2(cursor_l, cy - nsz.y * 0.5_f32), ng, p.text);
        }

        let mut flipped = false;
        if let Some(tg_r) = cmd_toggle_rect {
            let tg_resp = ui
                .interact(
                    tg_r,
                    ui.id().with(("mind-card-delta-toggle-cmd", rev.id)),
                    Sense::click(),
                )
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text("Switch strip to latest command output");
            if tg_resp.clicked() {
                flipped = true;
            }
        }
        let strip_clicked = resp
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_ui(|ui| {
                ui.label(format!(
                    "Latest change: {} ({badge})\n{headline}\nClick to inspect diff on Stage",
                    rev.current.path
                ));
            })
            .clicked();
        return (strip_clicked && !flipped, flipped);
    }

    let predicted = Rect::from_min_size(ui.cursor().min, vec2(strip_w, strip_h));
    let hovered = ui.is_enabled() && ui.rect_contains_pointer(predicted);
    let fill = if hovered {
        p.hover
    } else if dark {
        p.plinth
    } else {
        p.field
    };
    let stroke_w = if hovered { 0.95_f32 } else { 0.75_f32 };
    let stroke = if hovered {
        Stroke::new(stroke_w, p.border_for(hue))
    } else {
        Stroke::new(stroke_w, p.hairline)
    };
    let pad = Margin::symmetric(4, 2);
    let inner_w = (strip_w - f32::from(pad.left + pad.right) - stroke_w * 2.0_f32).max(80.0_f32);
    let inner_h = (strip_h - f32::from(pad.top + pad.bottom) - stroke_w * 2.0_f32).max(22.0_f32);
    let thumb_h = inner_h.min(24.0_f32);
    let visual_thumb = is_visual_delta(delta);
    let plaque_w = if visual_thumb {
        44.0_f32
    } else if strip_w < 230.0_f32 {
        48.0_f32
    } else {
        58.0_f32
    };
    let mut cmd_toggle_rect: Option<Rect> = None;

    let frame_resp = egui::Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(pad)
        .show(ui, |ui| {
            ui.allocate_ui_with_layout(
                vec2(inner_w, inner_h),
                egui::Layout::left_to_right(Align::Center),
                |ui| {
                    ui.set_width(inner_w);
                    ui.set_min_height(inner_h);
                    ui.set_max_height(inner_h);
                    ui.spacing_mut().item_spacing.x = 6.0_f32;

                    // Miniature visual thumbnail ONLY for true visual files; Semantic Delta Stat Plaque otherwise.
                    let (thumb_r, _) =
                        ui.allocate_exact_size(vec2(plaque_w, thumb_h), Sense::hover());
                    if visual_thumb {
                        delta::ui::paint_delta_mini_thumb(
                            ui,
                            thumb_r,
                            rev,
                            delta,
                            delta_service,
                            hue,
                            p,
                            dark,
                        );
                    } else {
                        paint_semantic_delta_stat_plaque(ui, thumb_r, rev, delta, p, dark);
                    }

                    // Right two-line summary painted directly inside exact rect
                    let text_w = (inner_w - plaque_w - 6.0_f32).max(40.0_f32);
                    let (text_r, _) =
                        ui.allocate_exact_size(vec2(text_w, inner_h), Sense::hover());
                    if ui.is_rect_visible(text_r) {
                        let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(text_r));
                        let top_cy = text_r.top() + inner_h * 0.27_f32;
                        let bot_cy = text_r.top() + inner_h * 0.76_f32;

                        let arrow_col = if hovered { p.ink_on(hue, fill) } else { p.muted };
                        let arrow_g = WidgetText::from(
                            RichText::new("↗")
                                .monospace()
                                .size(9.5_f32)
                                .color(arrow_col),
                        )
                        .into_galley(
                            ui,
                            Some(TextWrapMode::Extend),
                            f32::INFINITY,
                            TextStyle::Small,
                        );
                        let arrow_sz = arrow_g.size();
                        let arrow_x = (text_r.right() - arrow_sz.x).max(text_r.left());
                        let mut right_bound = arrow_x;

                        if show_cmd_toggle {
                            let tg_w = if text_w < 130.0_f32 {
                                25.0_f32
                            } else {
                                29.0_f32
                            };
                            let tg_h = 14.0_f32;
                            let tg_top = (top_cy - tg_h * 0.5_f32).max(text_r.top());
                            let tg_r = Rect::from_min_size(
                                pos2(right_bound - tg_w - 4.0_f32, tg_top),
                                vec2(tg_w, tg_h),
                            );
                            let hit_w = tg_w.max(24.0_f32);
                            let hit_h = tg_h.max(22.0_f32);
                            let hit_x = (tg_r.center().x - hit_w * 0.5_f32)
                                .clamp(text_r.left(), (text_r.right() - hit_w).max(text_r.left()));
                            let hit_min_y = text_r.top() - 2.0_f32;
                            let hit_max_y = (text_r.bottom() + 2.0_f32 - hit_h).max(hit_min_y);
                            let hit_y =
                                (tg_r.center().y - hit_h * 0.5_f32).clamp(hit_min_y, hit_max_y);
                            let tg_hit =
                                Rect::from_min_size(pos2(hit_x, hit_y), vec2(hit_w, hit_h));
                            let tg_hov = ui.rect_contains_pointer(tg_hit);
                            let tg_fill = if tg_hov {
                                widgets::dual_wash(p, dark, p.blue)
                            } else {
                                fill.lerp_to_gamma(p.blue, if dark { 0.14_f32 } else { 0.09_f32 })
                            };
                            let tg_border = if tg_hov {
                                widgets::dual_border(p, dark, p.blue)
                            } else {
                                widgets::dual_border(p, dark, p.blue).gamma_multiply(0.75_f32)
                            };
                            let tg_ink = if tg_hov {
                                p.ink_on(p.blue, tg_fill)
                            } else {
                                p.ink_on(p.blue, tg_fill).gamma_multiply(0.92_f32)
                            };
                            painter.rect(
                                tg_r,
                                CornerRadius::same(6),
                                tg_fill,
                                Stroke::new(0.85_f32, tg_border),
                                StrokeKind::Inside,
                            );
                            let tg_g = WidgetText::from(design::mono_bold("Cmd", 8.6_f32).color(tg_ink))
                                .into_galley(
                                    ui,
                                    Some(TextWrapMode::Extend),
                                    f32::INFINITY,
                                    TextStyle::Small,
                                );
                            let tgsz = tg_g.size();
                            painter.galley(
                                pos2(
                                    tg_r.center().x - tgsz.x * 0.5_f32,
                                    tg_r.center().y - tgsz.y * 0.5_f32,
                                ),
                                tg_g,
                                tg_ink,
                            );
                            cmd_toggle_rect = Some(tg_hit);
                            right_bound = tg_r.left() - 3.0_f32;
                        }

                        let badge_col = p.ink_on(hue, fill);
                        let badge_g = WidgetText::from(
                            RichText::new(&badge)
                                .monospace()
                                .size(9.2_f32)
                                .color(badge_col),
                        )
                        .into_galley(
                            ui,
                            Some(TextWrapMode::Extend),
                            f32::INFINITY,
                            TextStyle::Small,
                        );
                        let badge_sz = badge_g.size();
                        let show_inline_badge =
                            right_bound - text_r.left() - badge_sz.x - 8.0_f32 >= 84.0_f32;
                        let name_max_w = if show_inline_badge {
                            (right_bound - text_r.left() - badge_sz.x - 8.0_f32).max(20.0_f32)
                        } else {
                            (right_bound - text_r.left() - 4.0_f32).max(20.0_f32)
                        };
                        let fitted_name = theme::elide_filename_to_width(
                            ui,
                            rev.short_name(),
                            name_max_w,
                            |s| design::semibold(s, 10.5_f32).color(p.text),
                        );
                        let name_g = WidgetText::from(
                            design::semibold(fitted_name.as_ref(), 10.5_f32).color(p.text),
                        )
                        .into_galley(
                            ui,
                            Some(TextWrapMode::Truncate),
                            name_max_w,
                            TextStyle::Small,
                        );
                        let name_sz = name_g.size();

                        painter.galley(
                            pos2(text_r.left(), top_cy - name_sz.y * 0.5_f32),
                            name_g,
                            p.text,
                        );
                        let badge_x = text_r.left() + name_sz.x.min(name_max_w) + 4.0_f32;
                        if show_inline_badge && badge_x + badge_sz.x <= right_bound - 2.0_f32 {
                            painter.galley(
                                pos2(badge_x, top_cy - badge_sz.y * 0.5_f32),
                                badge_g,
                                badge_col,
                            );
                        }
                        painter.galley(
                            pos2(arrow_x, top_cy - arrow_sz.y * 0.5_f32),
                            arrow_g,
                            arrow_col,
                        );

                        let head_g = WidgetText::from(
                            RichText::new(&headline).size(10.0_f32).color(p.muted),
                        )
                        .into_galley(
                            ui,
                            Some(TextWrapMode::Truncate),
                            text_w,
                            TextStyle::Small,
                        );
                        let head_sz = head_g.size();
                        painter.galley(
                            pos2(text_r.left(), bot_cy - head_sz.y * 0.5_f32),
                            head_g,
                            p.muted,
                        );
                    }
                },
            );
        })
        .response;

    let strip_id = ui
        .id()
        .with(("mind-card-latest-change", rev.id, &rev.current.blob_digest));
    let strip_clicked = ui
        .interact(frame_resp.rect, strip_id, Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_ui(|ui| {
            ui.label(format!(
                "Latest visual change: {} ({badge})\n{headline}\nClick to open interactive diff on Stage Canvas",
                rev.current.path
            ));
        })
        .clicked();

    let mut flipped = false;
    if let Some(tg_r) = cmd_toggle_rect {
        let tg_resp = ui
            .interact(
                tg_r,
                ui.id().with(("mind-card-delta-toggle-cmd", rev.id)),
                Sense::click(),
            )
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text("Switch strip to latest command output");
        if tg_resp.clicked() {
            flipped = true;
        }
    }

    (strip_clicked && !flipped, flipped)
}

fn format_resting_count_candidates(person: &PersonaNow, rev_count: usize) -> Vec<String> {
    // Uniform compact format across sibling cards (`9t · 1Δ`, `20t`, `18t · 3Δ`).
    let mut out: Vec<String> = Vec::with_capacity(2);
    if person.turn > 0 && rev_count > 0 {
        out.push(format!("{}t · {rev_count}Δ", person.turn));
        out.push(format!("{}t", person.turn));
    } else if person.turn > 0 {
        out.push(format!("{}t", person.turn));
    } else if rev_count > 0 {
        out.push(format!("{rev_count}Δ"));
    } else if !person.deliveries.is_empty() {
        out.push(format!("{}d", person.deliveries.len()));
    }
    out
}

fn measure_mono_text_w(ui: &Ui, text: &str, size: f32) -> f32 {
    WidgetText::from(RichText::new(text).monospace().size(size))
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
        .size()
        .x
        .ceil()
}

fn paint_throughput_chip(
    ui: &mut Ui,
    tp: &str,
    is_live_rate: bool,
    stream_bytes: u64,
    observed_at: Option<i64>,
    p: theme::Palette,
    dark: bool,
) {
    let tp_fill = if is_live_rate {
        widgets::dual_wash(p, dark, TEAL)
    } else if dark {
        p.plinth
    } else {
        p.field
    };
    let tp_ink = p.ink_on(TEAL, tp_fill);
    let tp_border = if is_live_rate {
        p.border_for(TEAL)
    } else {
        p.hairline
    };
    let rt = if is_live_rate {
        design::mono_bold(tp, 9.5_f32).color(tp_ink)
    } else {
        RichText::new(tp).monospace().size(9.5_f32).color(tp_ink)
    };
    let g = WidgetText::from(rt).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    let sz = g.size();
    let (tr, tresp) = ui.allocate_exact_size(vec2(sz.x.ceil() + 8.0_f32, 16.0_f32), Sense::hover());
    ui.painter().rect(
        tr,
        CornerRadius::same(5),
        tp_fill,
        Stroke::new(0.7_f32, tp_border),
        StrokeKind::Inside,
    );
    ui.painter().galley(
        pos2(tr.center().x - sz.x * 0.5_f32, tr.center().y - sz.y * 0.5_f32),
        g,
        tp_ink,
    );
    let tp_owned = tp.to_owned();
    tresp.on_hover_ui(move |ui| {
        let mut tip = if stream_bytes > 0 {
            format!("Live stream throughput · {tp_owned} ({} total)", format_bytes(stream_bytes))
        } else {
            format!("Live stream throughput · {tp_owned}")
        };
        if let Some(ts) = observed_at {
            tip.push_str(&format!("\nLast token observed at {} UTC", clock(ts)));
        }
        ui.label(tip);
    });
}

/// Crisp miniature `10×10px` vector glyph for the active `MindPhase`.
fn paint_phase_vector_glyph(painter: &egui::Painter, rect: Rect, phase: MindPhase, color: Color32) {
    let c = rect.center();
    let r = (rect.width().min(rect.height()) * 0.42_f32).max(2.8_f32);
    match phase {
        MindPhase::Deciding => {
            let a = pos2(c.x, c.y - r * 0.85_f32);
            let b = pos2(c.x - r * 0.85_f32, c.y + r * 0.65_f32);
            let d = pos2(c.x + r * 0.85_f32, c.y + r * 0.65_f32);
            let wire = Stroke::new(0.85_f32, color.gamma_multiply(0.75_f32));
            painter.line_segment([a, b], wire);
            painter.line_segment([b, d], wire);
            painter.line_segment([d, a], wire);
            painter.circle_filled(a, 1.35_f32, color);
            painter.circle_filled(b, 1.35_f32, color);
            painter.circle_filled(d, 1.35_f32, color);
        }
        MindPhase::Composing => {
            let tip = pos2(c.x - r * 0.85_f32, c.y + r * 0.85_f32);
            let top = pos2(c.x + r * 0.75_f32, c.y - r * 0.75_f32);
            painter.line_segment([tip, top], Stroke::new(1.3_f32, color));
            painter.line_segment(
                [
                    pos2(c.x - r * 0.9_f32, c.y + r * 0.9_f32),
                    pos2(c.x + r * 0.85_f32, c.y + r * 0.9_f32),
                ],
                Stroke::new(0.95_f32, color.gamma_multiply(0.72_f32)),
            );
        }
        MindPhase::Acting => {
            painter.circle_stroke(c, r * 0.62_f32, Stroke::new(1.1_f32, color));
            for (dx, dy) in [(0.0_f32, -1.0_f32), (1.0, 0.0), (0.0, 1.0), (-1.0, 0.0)] {
                painter.line_segment(
                    [
                        pos2(c.x + dx * r * 0.65_f32, c.y + dy * r * 0.65_f32),
                        pos2(c.x + dx * r * 1.05_f32, c.y + dy * r * 1.05_f32),
                    ],
                    Stroke::new(1.1_f32, color),
                );
            }
        }
    }
}

/// Adaptive inline 3-stage DecisionV5 phase stepper for Row 1 of a Living Mind Card.
/// Renders `Decide — Compose — Act` when width permits, stepping down smoothly
/// to glowing linked phase dots + active label pill when tighter.
#[allow(clippy::too_many_arguments)]
fn paint_inline_phase_stepper(
    ui: &mut Ui,
    person: &PersonaNow,
    hue: Color32,
    time: f64,
    max_w: f32,
    selected: bool,
    p: theme::Palette,
    dark: bool,
) {
    let Some(active) = MindPhase::from_persona(person) else {
        return;
    };
    let active_idx = Some(active.index());
    let active_tone = active.tone(hue, p);
    let ink = p.ink(active_tone);
    let breath = if time > 0.0_f64 {
        0.55_f32 + 0.45_f32 * (((time * 3.4_f64).sin() as f32) * 0.5_f32 + 0.5_f32)
    } else {
        0.85_f32
    };
    let active_line_col = ink.gamma_multiply(if dark && selected {
        0.74_f32
    } else if dark {
        0.54_f32
    } else {
        0.46_f32
    });
    let inactive_line_col = if dark && selected {
        p.muted
            .lerp_to_gamma(ink, 0.35_f32)
            .gamma_multiply(0.74_f32)
    } else if dark {
        p.border.lerp_to_gamma(p.muted, 0.22_f32)
    } else {
        p.hairline
    };
    let conn_stroke_w = if dark && selected { 1.15_f32 } else { 0.95_f32 };

    let show_glyph = max_w >= 64.0_f32;
    let glyph_reserve = if show_glyph { 13.0_f32 } else { 0.0_f32 };
    let stepper_max_w = (max_w - glyph_reserve).max(24.0_f32);

    if show_glyph {
        let (gr, gresp) = ui.allocate_exact_size(vec2(10.0_f32, 14.0_f32), Sense::hover());
        paint_phase_vector_glyph(ui.painter(), gr, active, ink);
        gresp.on_hover_ui(move |ui| {
            ui.label(format!(
                "Phase: {} (Decide → Compose → Act)",
                active.label()
            ));
        });
    }

    let galleys: Vec<_> = MindPhase::ALL
        .iter()
        .enumerate()
        .map(|(i, ph)| {
            let rt = if active_idx == Some(i) {
                design::mono_bold(ph.short_label(), 9.2_f32)
            } else {
                RichText::new(ph.short_label()).monospace().size(9.2_f32)
            };
            WidgetText::from(rt).into_galley(
                ui,
                Some(TextWrapMode::Extend),
                f32::INFINITY,
                TextStyle::Small,
            )
        })
        .collect();

    let full_widths: Vec<f32> = galleys
        .iter()
        .enumerate()
        .map(|(i, g)| {
            if active_idx == Some(i) {
                g.size().x + 15.0_f32
            } else {
                g.size().x + 9.0_f32
            }
        })
        .collect();
    let total_full_nodes: f32 = full_widths.iter().sum();
    let full_min_w = total_full_nodes + 12.0_f32;

    if stepper_max_w >= full_min_w {
        let conn_w = ((stepper_max_w - total_full_nodes) / 2.0_f32).clamp(6.0_f32, 12.0_f32);
        let used_w = (total_full_nodes + conn_w * 2.0_f32).min(stepper_max_w);
        let (rect, resp) = ui.allocate_exact_size(vec2(used_w, 18.0_f32), Sense::hover());
        let painter = ui
            .painter()
            .with_clip_rect(ui.clip_rect().intersect(rect.expand(1.0_f32)));
        let cy = rect.center().y;
        let mut x = rect.left();

        for (i, galley) in galleys.into_iter().enumerate() {
            let is_active = active_idx == Some(i);
            let is_past = active_idx.is_some_and(|a| i < a);
            let w = full_widths[i];

            if i > 0 {
                let line_col = if is_active || is_past {
                    active_line_col
                } else {
                    inactive_line_col
                };
                painter.line_segment(
                    [pos2(x + 1.5_f32, cy), pos2(x + conn_w - 1.5_f32, cy)],
                    Stroke::new(conn_stroke_w, line_col),
                );
                x += conn_w;
            }

            let gsz = galley.size();
            if is_active {
                let fill = p.wash(active_tone);
                let pill_ink = p.ink_on(active_tone, fill);
                let pr = Rect::from_min_size(pos2(x, cy - 8.0_f32), vec2(w, 16.0_f32));
                painter.rect_filled(pr, CornerRadius::same(8), fill);
                painter.rect_stroke(
                    pr,
                    CornerRadius::same(8),
                    Stroke::new(0.85_f32, p.border_for(active_tone)),
                    StrokeKind::Inside,
                );
                let dc = pos2(pr.left() + 6.0_f32, cy);
                painter.circle_filled(dc, 3.5_f32, pill_ink.gamma_multiply(0.24_f32 * breath));
                painter.circle_filled(dc, 2.0_f32, pill_ink);
                painter.galley(
                    pos2(pr.left() + 10.5_f32, cy - gsz.y * 0.5_f32),
                    galley,
                    pill_ink,
                );
            } else {
                let dc = pos2(x + 3.0_f32, cy);
                let text_col = if is_past {
                    p.muted.lerp_to_gamma(ink, 0.35_f32)
                } else if dark && selected {
                    p.muted
                        .lerp_to_gamma(ink, 0.22_f32)
                        .gamma_multiply(0.86_f32)
                } else {
                    p.muted.gamma_multiply(0.80_f32)
                };
                if is_past {
                    painter.circle_filled(dc, 2.1_f32, ink.gamma_multiply(0.60_f32));
                } else {
                    painter.circle_stroke(dc, 2.0_f32, Stroke::new(0.85_f32, text_col));
                }
                painter.galley(pos2(x + 7.5_f32, cy - gsz.y * 0.5_f32), galley, text_col);
            }
            x += w;
        }
        resp.on_hover_ui(move |ui| {
            ui.label(format!(
                "Phase: {} (Decide → Compose → Act)",
                active.label()
            ));
        });
        return;
    }

    // Compact mode: 3 linked glowing dots, expanding the active stage into a pill when space allows.
    let active_pill_w = active_idx.map(|i| galleys[i].size().x + 15.0_f32);
    let compact_conn = 7.0_f32;
    let dot_slot = 6.0_f32;
    let show_active_pill = active_pill_w
        .is_some_and(|pw| pw + dot_slot * 2.0_f32 + compact_conn * 2.0_f32 + 2.0_f32 <= stepper_max_w);
    let used_w = if show_active_pill {
        (active_pill_w.unwrap_or(0.0_f32)
            + dot_slot * 2.0_f32
            + compact_conn * 2.0_f32
            + 2.0_f32)
            .min(stepper_max_w)
    } else {
        (dot_slot * 3.0_f32 + compact_conn * 2.0_f32 + 4.0_f32).min(stepper_max_w)
    };

    let (rect, resp) = ui.allocate_exact_size(vec2(used_w, 18.0_f32), Sense::hover());
    let painter = ui
        .painter()
        .with_clip_rect(ui.clip_rect().intersect(rect.expand(1.0_f32)));
    let cy = rect.center().y;
    let mut x = rect.left() + 1.0_f32;

    for (i, galley) in galleys.into_iter().enumerate() {
        let is_active = active_idx == Some(i);
        let is_past = active_idx.is_some_and(|a| i < a);
        if i > 0 {
            let line_col = if is_active || is_past {
                active_line_col
            } else {
                inactive_line_col
            };
            painter.line_segment(
                [pos2(x, cy), pos2(x + compact_conn, cy)],
                Stroke::new(conn_stroke_w, line_col),
            );
            x += compact_conn;
        }

        if is_active && show_active_pill {
            let fill = p.wash(active_tone);
            let pill_ink = p.ink_on(active_tone, fill);
            let gsz = galley.size();
            let pw = gsz.x + 15.0_f32;
            let pr = Rect::from_min_size(pos2(x, cy - 8.0_f32), vec2(pw, 16.0_f32));
            painter.rect(
                pr,
                CornerRadius::same(8),
                fill,
                Stroke::new(0.85_f32, p.border_for(active_tone)),
                StrokeKind::Inside,
            );
            let dc = pos2(pr.left() + 6.0_f32, cy);
            painter.circle_filled(dc, 3.5_f32, pill_ink.gamma_multiply(0.24_f32 * breath));
            painter.circle_filled(dc, 2.0_f32, pill_ink);
            painter.galley(
                pos2(pr.left() + 10.5_f32, cy - gsz.y * 0.5_f32),
                galley,
                pill_ink,
            );
            x += pw;
        } else {
            let c = pos2(x + dot_slot * 0.5_f32, cy);
            if is_active {
                painter.circle_filled(c, 4.0_f32, ink.gamma_multiply(0.28_f32 * breath));
                painter.circle_filled(c, 2.4_f32, ink);
            } else if is_past {
                painter.circle_filled(c, 2.2_f32, ink.gamma_multiply(0.58_f32));
            } else {
                let ring_col = if dark && selected {
                    p.muted
                        .lerp_to_gamma(ink, 0.28_f32)
                        .gamma_multiply(0.78_f32)
                } else {
                    p.muted.gamma_multiply(0.62_f32)
                };
                painter.circle_stroke(
                    c,
                    2.1_f32,
                    Stroke::new(if dark && selected { 0.95_f32 } else { 0.85_f32 }, ring_col),
                );
            }
            x += dot_slot;
        }
    }
    resp.on_hover_ui(move |ui| {
        ui.label(format!(
            "Phase: {} (Decide → Compose → Act)",
            active.label()
        ));
    });
}

/// Strictly single-line tool/phase chip + clickable recent tool breadcrumb trail for Row 2.
#[allow(clippy::too_many_arguments)]
fn paint_inline_tool_trail(
    ui: &mut Ui,
    active_chip: Option<(&str, &str)>,
    recent_tools: &[String],
    max_w: f32,
    row_h: f32,
    tone: Color32,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let h = row_h.max(14.0_f32);
    let mut clicked = false;
    ui.allocate_ui_with_layout(
        vec2(max_w, h),
        egui::Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_width(max_w);
            ui.set_min_height(h);
            ui.set_max_height(h);
            ui.spacing_mut().item_spacing.x = 5.0_f32;

            if let Some((label, hover_tip)) = active_chip {
                let fill = widgets::dual_wash(p, dark, tone);
                let ink = p.ink_on(tone, fill);
                let chip_max_text = (ui.available_width() - 12.0_f32).max(24.0_f32);
                let g = WidgetText::from(design::mono_bold(label, 9.5_f32).color(ink))
                    .into_galley(
                        ui,
                        Some(TextWrapMode::Truncate),
                        chip_max_text,
                        TextStyle::Small,
                    );
                let sz = g.size();
                let chip_w = (sz.x.min(chip_max_text).ceil() + 10.0_f32).min(ui.available_width());
                let (r, resp) =
                    ui.allocate_exact_size(vec2(chip_w, h.min(16.0_f32)), Sense::click());
                ui.painter().rect(
                    r,
                    CornerRadius::same(7),
                    fill,
                    Stroke::new(0.75_f32, p.border_for(tone)),
                    StrokeKind::Inside,
                );
                ui.painter().galley(
                    pos2(
                        r.center().x - sz.x.min(chip_max_text) * 0.5_f32,
                        r.center().y - sz.y * 0.5_f32,
                    ),
                    g,
                    ink,
                );
                if resp
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text(hover_tip)
                    .clicked()
                {
                    clicked = true;
                }
            }

            if !recent_tools.is_empty() {
                let rem = ui.available_width();
                if rem >= 28.0_f32 {
                    let trail = recent_tools.join(" › ");
                    let tg = WidgetText::from(
                        RichText::new(&trail)
                            .monospace()
                            .size(9.5_f32)
                            .color(p.muted),
                    )
                    .into_galley(ui, Some(TextWrapMode::Truncate), rem, TextStyle::Small);
                    let tsz = tg.size();
                    let (tr, tresp) = ui.allocate_exact_size(
                        vec2(tsz.x.min(rem).ceil(), 15.0_f32),
                        Sense::click(),
                    );
                    let text_col = if tresp.hovered() { p.text } else { p.muted };
                    ui.painter().galley(
                        pos2(tr.left(), tr.center().y - tsz.y * 0.5_f32),
                        tg,
                        text_col,
                    );
                    if tresp
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_ui(|ui| {
                            ui.label(format!(
                                "Recent tools: {trail}\nClick to inspect in Flow & Outputs"
                            ));
                        })
                        .clicked()
                    {
                        clicked = true;
                    }
                }
            }
        },
    );
    clicked
}

fn paint_passing_pill(
    ui: &mut Ui,
    view: &View,
    target: &RelayTarget,
    snippet: Option<&str>,
    created: Option<i64>,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let (label, tone) = match target {
        RelayTarget::Peer(peer_id) => {
            let name = clip(view.model.label(peer_id), 14);
            (format!("→ {name}"), view.color(peer_id))
        }
        RelayTarget::SelfLoop { streak, .. } => {
            let lbl = if *streak >= 2 {
                format!("↻ Self ×{streak}")
            } else {
                "↻ Self".to_owned()
            };
            (lbl, p.amber)
        }
        RelayTarget::Team(_) => ("→ Room".to_owned(), p.blue),
        RelayTarget::User | RelayTarget::Operator(_) => ("→ You".to_owned(), p.accent),
        RelayTarget::Workcell(lbl) => (format!("→ {}", clip(lbl, 14)), p.teal),
        RelayTarget::Runtime => ("→ Runtime".to_owned(), p.muted),
    };

    let fill = widgets::dual_wash(p, dark, tone);
    let border = widgets::dual_border(p, dark, tone);
    let ink = p.ink_on(tone, fill);
    let g = WidgetText::from(design::mono_bold(&label, 9.5_f32).color(ink))
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
    let sz = g.size();
    let pw = (sz.x.ceil() + 12.0_f32).min(136.0_f32);
    let (r, resp) = ui.allocate_exact_size(vec2(pw, 18.0_f32), Sense::click());
    if ui.is_rect_visible(r) {
        let hovered = resp.hovered();
        let draw_fill = if hovered {
            fill.lerp_to_gamma(tone, if dark { 0.14_f32 } else { 0.08_f32 })
        } else {
            fill
        };
        let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(r));
        painter.rect(
            r,
            CornerRadius::same(9),
            draw_fill,
            Stroke::new(if hovered { 1.1_f32 } else { 0.8_f32 }, border),
            StrokeKind::Inside,
        );
        painter.galley(
            pos2(r.center().x - sz.x * 0.5_f32, r.center().y - sz.y * 0.5_f32),
            g,
            ink,
        );
    }

    resp.on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_ui(|ui| {
            let mut tip = format!("Passed {label}");
            if let Some(ts) = created.filter(|&t| t > 0) {
                tip.push_str(&format!(" · {} UTC", clock(ts)));
            }
            if let Some(sn) = snippet.map(str::trim).filter(|s| !s.is_empty()) {
                tip.push_str(&format!("\n{}", document::excerpt(sn, 140)));
            }
            tip.push_str("\nClick to inspect in Flow & Outputs");
            ui.label(tip);
        })
        .clicked()
}

fn vad_mood_tag(v: f32, a: f32, d: f32, hue: Color32, p: theme::Palette) -> (&'static str, Color32) {
    if v >= 0.25_f32 && a >= 0.20_f32 {
        ("Energized", theme::GREEN)
    } else if v >= 0.25_f32 && a <= -0.15_f32 {
        ("Serene", TEAL)
    } else if v >= 0.20_f32 {
        ("Steady", theme::GREEN)
    } else if v <= -0.25_f32 && a >= 0.20_f32 {
        ("Tense", CORAL)
    } else if v <= -0.25_f32 {
        ("Strained", CORAL)
    } else if a >= 0.35_f32 {
        ("Alert", p.amber)
    } else if d >= 0.30_f32 {
        ("Assertive", hue)
    } else if d <= -0.30_f32 {
        ("Deferential", p.muted)
    } else {
        ("Composed", p.muted)
    }
}

fn paint_inline_vad_gauges(
    ui: &mut Ui,
    vad: [f32; 3],
    hue: Color32,
    has_drives: bool,
    p: theme::Palette,
    dark: bool,
) {
    let [v, a, d] = vad;
    if !(v.is_finite() && a.is_finite() && d.is_finite()) {
        return;
    }
    let v = v.clamp(-1.0_f32, 1.0_f32);
    let a = a.clamp(-1.0_f32, 1.0_f32);
    let d = d.clamp(-1.0_f32, 1.0_f32);

    let avail = ui.available_width();
    let show_full_vad = (!has_drives && avail >= 140.0_f32) || avail >= 270.0_f32;
    if show_full_vad {
        let items = [
            ("Val", v, if v >= 0.0_f32 { theme::GREEN } else { CORAL }),
            ("Aro", a, if a >= 0.0_f32 { p.amber } else { TEAL }),
            ("Dom", d, hue),
        ];
        let mut job = egui::text::LayoutJob::default();
        let lbl_fmt = egui::TextFormat {
            font_id: FontId::monospace(9.0_f32),
            color: p.muted,
            ..Default::default()
        };
        for (i, (tag, val, tone)) in items.iter().enumerate() {
            if i > 0 {
                job.append("  ", 0.0_f32, lbl_fmt.clone());
            }
            job.append(tag, 0.0_f32, lbl_fmt.clone());
            job.append(
                &format!(" {val:+.1}"),
                0.0_f32,
                egui::TextFormat {
                    font_id: FontId::new(9.2_f32, theme::font_mono_bold()),
                    color: p.ink(*tone),
                    ..Default::default()
                },
            );
        }
        let g = ui.painter().layout_job(job);
        let gsz = g.size();
        let (rect, resp) = ui.allocate_exact_size(vec2(gsz.x.ceil() + 2.0_f32, 16.0_f32), Sense::hover());
        ui.painter().galley(
            pos2(rect.left(), rect.center().y - gsz.y * 0.5_f32),
            g,
            p.text,
        );
        resp.on_hover_ui(move |ui| {
            ui.label(format!("Valence: {v:+.2} · Arousal: {a:+.2} · Dominance: {d:+.2}"));
        });
    } else {
        let (mood_lbl, mood_tone) = vad_mood_tag(v, a, d, hue, p);
        let fill = if mood_tone == p.muted {
            if dark { p.plinth } else { p.field }
        } else {
            widgets::dual_wash(p, dark, mood_tone)
        };
        let border = if mood_tone == p.muted {
            p.hairline
        } else {
            widgets::dual_border(p, dark, mood_tone)
        };
        let ink = p.ink_on(mood_tone, fill);
        let g = WidgetText::from(design::mono_bold(mood_lbl, 9.0_f32).color(ink))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
        let sz = g.size();
        let (r, resp) = ui.allocate_exact_size(vec2(sz.x.ceil() + 10.0_f32, 16.0_f32), Sense::hover());
        ui.painter().rect(
            r,
            CornerRadius::same(5),
            fill,
            Stroke::new(0.7_f32, border),
            StrokeKind::Inside,
        );
        ui.painter().galley(
            pos2(r.center().x - sz.x * 0.5_f32, r.center().y - sz.y * 0.5_f32),
            g,
            ink,
        );
        resp.on_hover_ui(move |ui| {
            ui.label(format!(
                "{mood_lbl} · Valence {v:+.2} · Arousal {a:+.2} · Dominance {d:+.2}"
            ));
        });
    }
}

fn paint_top_shift_drives(
    ui: &mut Ui,
    person: &PersonaNow,
    hue: Color32,
    p: theme::Palette,
    dark: bool,
) {
    if person.top_drives.is_empty() {
        return;
    }
    let total_avail = (ui.available_width() - 4.0_f32).max(0.0_f32);
    if total_avail < 68.0_f32 {
        return;
    }
    // Prefer the top 2 drives with genuine contextual shifts; fall back to top 2 baseline drives.
    let mut ranked: Vec<&DriveChip> = person.top_drives.iter().collect();
    let has_shifts = ranked
        .iter()
        .any(|d| d.delta.is_finite() && d.delta.abs() >= 0.015_f32);
    if has_shifts {
        ranked.sort_by(|a, b| b.delta.abs().total_cmp(&a.delta.abs()));
    }
    let items: Vec<&DriveChip> = ranked.into_iter().take(2).collect();
    let pad_x = 5.0_f32;
    let item_gap = ui.spacing().item_spacing.x;

    struct MeasuredDrive<'a> {
        drive: &'a DriveChip,
        name: &'a str,
        is_shift: bool,
        head_txt: String,
        suffix_g: Arc<egui::Galley>,
        suffix_w: f32,
        full_head_g: Arc<egui::Galley>,
        full_head_w: f32,
        full_pill_w: f32,
        pill_fill: Color32,
        pill_border: Color32,
        text_col: Color32,
    }

    let measured: Vec<MeasuredDrive<'_>> = items
        .into_iter()
        .map(|drive| {
            let name = if drive.label.trim().is_empty() {
                drive.id.as_str()
            } else {
                drive.label.as_str()
            };
            let is_shift =
                has_shifts && drive.delta.is_finite() && drive.delta.abs() >= 0.015_f32;
            let (prefix, suffix, pill_fill, pill_border, text_col) = if is_shift {
                let arrow = if drive.delta > 0.0_f32 { "▴ " } else { "▾ " };
                let tone = if drive.delta > 0.0_f32 { TEAL } else { CORAL };
                let fill = widgets::dual_wash(p, dark, tone);
                let border = widgets::dual_border(p, dark, tone);
                let ink = p.ink_on(tone, fill);
                (arrow, format!(" {:+.2}", drive.delta), fill, border, ink)
            } else {
                let fill = if dark { p.plinth } else { p.field };
                let ink = p.muted.lerp_to_gamma(p.ink_on(hue, fill), 0.25_f32);
                ("", format!(" {:+.2}", drive.value), fill, p.hairline, ink)
            };

            let suffix_g = WidgetText::from(if is_shift {
                design::mono_bold(&suffix, 9.2_f32).color(text_col)
            } else {
                RichText::new(&suffix).monospace().size(9.2_f32).color(text_col)
            })
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
            let suffix_w = suffix_g.size().x.ceil();

            let clean_name = name.trim().trim_end_matches(['…', '.', ' ']);
            let head_txt = format!("{prefix}{clean_name}");
            let full_head_g = WidgetText::from(if is_shift {
                design::mono_bold(&head_txt, 9.2_f32).color(text_col)
            } else {
                RichText::new(&head_txt).monospace().size(9.2_f32).color(text_col)
            })
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
            let full_head_w = full_head_g.size().x.ceil();
            let full_pill_w = pad_x * 2.0_f32 + full_head_w + suffix_w;

            MeasuredDrive {
                drive,
                name,
                is_shift,
                head_txt,
                suffix_g,
                suffix_w,
                full_head_g,
                full_head_w,
                full_pill_w,
                pill_fill,
                pill_border,
                text_col,
            }
        })
        .collect();

    // Show a 2nd drive chip ONLY when BOTH fit completely untruncated at their exact measured widths.
    let show_count = if measured.len() >= 2
        && measured[0].full_pill_w + item_gap + measured[1].full_pill_w <= total_avail + 0.5_f32
    {
        2
    } else {
        1
    };

    for m in measured.into_iter().take(show_count) {
        let avail = (ui.available_width() - 2.0_f32).max(0.0_f32);
        if avail < 52.0_f32 {
            break;
        }
        let (head_g, head_w, pill_w) = if m.full_pill_w <= avail + 0.5_f32 {
            (m.full_head_g, m.full_head_w, m.full_pill_w.min(avail))
        } else {
            let name_budget = (avail - pad_x * 2.0_f32 - m.suffix_w).max(24.0_f32);
            let trunc_g = WidgetText::from(if m.is_shift {
                design::mono_bold(&m.head_txt, 9.2_f32).color(m.text_col)
            } else {
                RichText::new(&m.head_txt).monospace().size(9.2_f32).color(m.text_col)
            })
            .into_galley(ui, Some(TextWrapMode::Truncate), name_budget, TextStyle::Small);
            let tw = trunc_g.size().x.min(name_budget).ceil();
            let pw = (pad_x * 2.0_f32 + tw + m.suffix_w).min(avail);
            (trunc_g, tw, pw)
        };

        let (r, resp) = ui.allocate_exact_size(vec2(pill_w, 16.0_f32), Sense::hover());
        let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(r));
        painter.rect(
            r,
            CornerRadius::same(5),
            m.pill_fill,
            Stroke::new(0.7_f32, m.pill_border),
            StrokeKind::Inside,
        );
        let cy = r.center().y;
        painter.galley(
            pos2(r.left() + pad_x, cy - head_g.size().y * 0.5_f32),
            head_g,
            m.text_col,
        );
        painter.galley(
            pos2(r.left() + pad_x + head_w, cy - m.suffix_g.size().y * 0.5_f32),
            m.suffix_g,
            m.text_col,
        );

        let name = m.name;
        let drive_val = m.drive.value;
        let drive_delta = m.drive.delta;
        resp.on_hover_ui(move |ui| {
            if drive_delta.abs() >= 0.015_f32 {
                ui.label(format!(
                    "{name}: {drive_val:+.2} (shift {drive_delta:+.2} from baseline)"
                ));
            } else {
                ui.label(format!("{name}: {drive_val:+.2} (baseline)"));
            }
        });
    }
}

fn revision_change_magnitude(rev: &FileRevision, delta_service: &mut DeltaService) -> f32 {
    if let Some(d) = delta_service.get_for_rev(rev) {
        match &d.visual {
            DeltaVisual::Code(c) if c.added_lines + c.removed_lines > 0 => {
                return ((c.added_lines + c.removed_lines) as f32).ln_1p() + 0.5_f32;
            }
            DeltaVisual::Document(doc) if doc.added_lines + doc.removed_lines > 0 => {
                return ((doc.added_lines + doc.removed_lines) as f32).ln_1p() + 0.5_f32;
            }
            DeltaVisual::Archive(a) => {
                let n = a.added.len() + a.removed.len() + a.modified.len();
                if n > 0 {
                    return ((n as f32) * 4.0_f32).ln_1p() + 0.5_f32;
                }
            }
            DeltaVisual::Metrics(m) => {
                let n = m.added_keys + m.removed_keys + m.modified_keys;
                if n > 0 {
                    return ((n as f32) * 3.0_f32).ln_1p() + 0.5_f32;
                }
            }
            DeltaVisual::Image(img) => {
                if let Some(pct) = img.changed_pct {
                    return (pct.max(0.0_f32) * 10.0_f32).ln_1p() + 0.5_f32;
                }
            }
            _ => {}
        }
    }
    if let Some(bd) = rev.byte_delta() {
        let abs_b = bd.unsigned_abs();
        if abs_b > 0 {
            return (abs_b as f32).ln_1p() * 0.75_f32 + 0.35_f32;
        }
    }
    if let RevisionSource::Workspace {
        replacements: Some(reps),
        ..
    } = rev.source
    {
        if reps > 0 {
            return ((reps as f32) * 6.0_f32).ln_1p() + 0.4_f32;
        }
    }
    if let Some(bytes) = rev.current.bytes.filter(|&b| b > 0) {
        return (bytes as f32).ln_1p() * 0.45_f32 + 0.25_f32;
    }
    0.5_f32
}

/// Interactive magnitude-encoded change-density rail painted beneath the Delta Sequence
/// filmstrip (cached `Vec<DeltaBinStat>` on `StreamMonitorState`, real change magnitude bar
/// heights, visible filmstrip viewport bracket, and dynamic per-bin hover preview).
#[allow(clippy::too_many_arguments)]
fn paint_delta_density_rail(
    ui: &mut Ui,
    view: &View,
    state: &mut StreamMonitorState,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    slice: &DeltaViewSlice<'_>,
    active_rev_id: Option<u64>,
    newest_first: bool,
    viewport_frac: Option<(f32, f32)>,
    width: f32,
    height: f32,
    p: theme::Palette,
    dark: bool,
) -> Option<(u64, String)> {
    let total = slice.len();
    if total == 0 {
        return None;
    }
    let (rect, resp) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    if !ui.is_rect_visible(rect) {
        return None;
    }

    let cache_valid = state.delta_density_cache.as_ref().is_some_and(|c| {
        c.ledger_gen == ledger.generation
            && c.revisions_len == ledger.revisions.len()
            && c.scope_work.as_deref() == view.scope_work
            && c.persona_filter == state.persona_filter
            && c.newest_first == newest_first
    });
    if !cache_valid {
        let bins = total.min(48).max(1);
        let mut stats: Vec<DeltaBinStat> = Vec::with_capacity(bins);
        let mut max_magnitude = 0.0_f32;
        let mut min_magnitude = f32::INFINITY;
        for b in 0..bins {
            let start = (b * total) / bins;
            let end = (((b + 1) * total) / bins).max(start + 1).min(total);
            let mut created = 0usize;
            let mut modified = 0usize;
            let mut retired = 0usize;
            let mut sum_mag = 0.0_f32;
            let mut best_mag = -1.0_f32;
            let mut rep_disp_idx = start;
            let mut rep_step_no = start + 1;
            let mut rep_rev_id = 0u64;
            for idx in start..end {
                if let Some((step_no, rev)) = slice.get_display(idx, newest_first) {
                    let mag = revision_change_magnitude(rev, delta_service);
                    sum_mag += mag;
                    if mag > best_mag {
                        best_mag = mag;
                        rep_disp_idx = idx;
                        rep_step_no = step_no;
                        rep_rev_id = rev.id;
                    }
                    match rev.change_kind {
                        ChangeKind::Created | ChangeKind::PathRecreated => created += 1,
                        ChangeKind::Retired => retired += 1,
                        ChangeKind::Modified | ChangeKind::MetadataOnly => modified += 1,
                    }
                }
            }
            let count = end.saturating_sub(start);
            if sum_mag > max_magnitude {
                max_magnitude = sum_mag;
            }
            if sum_mag < min_magnitude {
                min_magnitude = sum_mag;
            }
            stats.push(DeltaBinStat {
                start,
                count,
                created,
                modified,
                retired,
                magnitude: sum_mag,
                rep_disp_idx,
                rep_step_no,
                rep_rev_id,
            });
        }
        if !min_magnitude.is_finite() {
            min_magnitude = 0.0_f32;
        }
        state.delta_density_cache = Some(DeltaDensityCache {
            ledger_gen: ledger.generation,
            revisions_len: ledger.revisions.len(),
            scope_work: view.scope_work.map(str::to_owned),
            persona_filter: state.persona_filter.clone(),
            newest_first,
            bins: stats,
            max_magnitude: max_magnitude.max(0.01_f32),
            min_magnitude,
        });
    }

    let Some(cache) = state.delta_density_cache.as_ref() else {
        return None;
    };
    let stats = &cache.bins;
    let bins = stats.len();
    if bins == 0 {
        return None;
    }

    let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
    let track_bg = if dark { p.plinth } else { p.field };
    painter.rect(
        rect,
        CornerRadius::same(4),
        track_bg,
        Stroke::new(0.6_f32, p.hairline),
        StrokeKind::Inside,
    );

    let inner = rect.shrink2(vec2(4.0_f32, 2.0_f32));
    if inner.width() <= 4.0_f32 || inner.height() <= 2.0_f32 {
        return None;
    }
    let step = inner.width() / bins as f32;
    let bar_w = (step - 1.4_f32).clamp(1.6_f32, 14.0_f32);

    // Visible filmstrip viewport bracket behind the bars
    if let Some((f0, f1)) = viewport_frac {
        if f1 - f0 < 0.995_f32 {
            let vx0 = inner.left() + f0 * inner.width();
            let vx1 = (inner.left() + f1 * inner.width()).max(vx0 + 6.0_f32).min(inner.right());
            let vp_rect = Rect::from_min_max(pos2(vx0, rect.top() + 1.0_f32), pos2(vx1, rect.bottom() - 1.0_f32));
            let vp_col = p.accent.gamma_multiply(if dark { 0.16_f32 } else { 0.13_f32 });
            let vp_edge = p.ink_on(p.accent, track_bg).gamma_multiply(0.65_f32);
            painter.rect_filled(vp_rect, CornerRadius::same(2), vp_col);
            painter.rect_stroke(
                vp_rect,
                CornerRadius::same(2),
                Stroke::new(0.85_f32, vp_edge),
                StrokeKind::Inside,
            );
        }
    }

    // Active bin lookup in O(1) via slice position
    let active_bin = active_rev_id
        .and_then(|id| slice.position_chrono_by_id(id))
        .map(|chrono_idx| {
            let disp_idx = if newest_first {
                total.saturating_sub(1).saturating_sub(chrono_idx)
            } else {
                chrono_idx
            };
            ((disp_idx * bins) / total).min(bins.saturating_sub(1))
        });

    let hovered_bin = resp.hover_pos().map(|pos| {
        let t = ((pos.x - inner.left()) / inner.width()).clamp(0.0_f32, 0.9999_f32);
        ((t * bins as f32) as usize).min(bins.saturating_sub(1))
    });

    let mag_span = cache.max_magnitude - cache.min_magnitude;
    for (b, st) in stats.iter().enumerate() {
        let is_active = active_bin == Some(b);
        let is_hovered = hovered_bin == Some(b);
        let tone = if st.retired > 0 && st.retired >= st.created && st.retired >= st.modified {
            CORAL
        } else if st.created >= st.modified && st.created > 0 {
            theme::GREEN
        } else {
            p.amber
        };
        let norm = if mag_span > 0.02_f32 {
            let floor = cache.min_magnitude * 0.5_f32;
            let denom = (cache.max_magnitude - floor).max(0.01_f32);
            (0.20_f32 + 0.80_f32 * ((st.magnitude - floor) / denom)).clamp(0.20_f32, 1.0_f32)
        } else {
            0.60_f32
        };
        let bh = (inner.height() * norm).max(2.0_f32);
        let cx = inner.left() + (b as f32 + 0.5_f32) * step;
        let bar = Rect::from_min_max(
            pos2(cx - bar_w * 0.5_f32, inner.bottom() - bh),
            pos2(cx + bar_w * 0.5_f32, inner.bottom()),
        );
        let col = if is_active || is_hovered {
            p.ink(tone)
        } else {
            p.ink(tone).gamma_multiply(if dark { 0.62_f32 } else { 0.56_f32 })
        };
        painter.rect_filled(bar, CornerRadius::same(1), col);
        if is_active {
            painter.rect_stroke(
                bar.expand(0.6_f32),
                CornerRadius::same(1),
                Stroke::new(1.0_f32, p.text),
                StrokeKind::Outside,
            );
        }
    }

    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let clicked_pick = if resp.clicked() {
        resp.interact_pointer_pos().and_then(|pos| {
            let t = ((pos.x - inner.left()) / inner.width()).clamp(0.0_f32, 0.9999_f32);
            let b = ((t * bins as f32) as usize).min(bins.saturating_sub(1));
            stats.get(b).and_then(|st| {
                slice
                    .get_display(st.rep_disp_idx, newest_first)
                    .or_else(|| slice.get_display(st.start, newest_first))
                    .map(|(_, rev)| (rev.id, rev.persona_id.clone()))
            })
        })
    } else {
        None
    };

    // Per-bin dynamic hover preview (`#step · filename · persona`)
    if let Some(st) = hovered_bin.and_then(|b| stats.get(b)) {
        let rep_rev = ledger
            .revision_by_id(st.rep_rev_id)
            .or_else(|| slice.get_display(st.start, newest_first).map(|(_, r)| r));
        let step_no = st.rep_step_no;
        let bin_count = st.count;
        resp.on_hover_ui(move |ui| {
            if let Some(rev) = rep_rev {
                let persona_lbl = if rev.persona_id.is_empty() {
                    "Workspace"
                } else {
                    view.model.label(&rev.persona_id)
                };
                let extra = if bin_count > 1 {
                    format!(" (+{} more in bin)", bin_count.saturating_sub(1))
                } else {
                    String::new()
                };
                let delta_hint = rev
                    .byte_delta()
                    .map(|bd| {
                        let sign = if bd > 0 { "+" } else if bd < 0 { "−" } else { "" };
                        format!(" · {sign}{}", compact_byte_stat(bd.unsigned_abs()))
                    })
                    .unwrap_or_default();
                ui.label(format!(
                    "#{step_no} · {} · {persona_lbl}{delta_hint}{extra}\nClick to jump to revision",
                    rev.short_name()
                ));
            } else {
                ui.label(format!(
                    "Change density across {total} revisions · Click to jump"
                ));
            }
        });
    } else {
        resp.on_hover_ui(move |ui| {
            ui.label(format!(
                "Change magnitude across {total} revisions (green = created, amber = modified, coral = retired) · Click to jump"
            ));
        });
    }

    clicked_pick
}

fn measure_mini_rejection_chip_width(ui: &Ui, count: u32) -> f32 {
    let label = format!("!{count}");
    WidgetText::from(design::mono_bold(label, 9.2_f32))
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
        .size()
        .x
        .ceil()
        + 10.0_f32
}

fn paint_mini_rejection_chip(
    ui: &mut Ui,
    count: u32,
    p: theme::Palette,
    dark: bool,
) -> Rect {
    let fill = widgets::dual_wash(p, dark, CORAL);
    let ink = p.ink_on(CORAL, fill);
    let label = format!("!{count}");
    let g = WidgetText::from(design::mono_bold(label, 9.2_f32).color(ink))
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
    let sz = g.size();
    let (r, _) = ui.allocate_exact_size(vec2(sz.x + 10.0_f32, 15.0_f32), Sense::hover());
    ui.painter().rect(
        r,
        CornerRadius::same(7),
        fill,
        Stroke::new(0.8_f32, widgets::dual_border(p, dark, CORAL)),
        StrokeKind::Inside,
    );
    ui.painter().galley(
        pos2(r.center().x - sz.x * 0.5_f32, r.center().y - sz.y * 0.5_f32),
        g,
        ink,
    );
    r
}
