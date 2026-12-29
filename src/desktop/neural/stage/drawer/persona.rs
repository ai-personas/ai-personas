//! `Focus::Persona` tabbed living-persona inspector, command terminal, peer
//! relay explorer, visual deltas filmstrip, compact radar, and top drives.
use super::{
    clickable_card, compact_action_button,
    composer::direct_inline_composer,
    count_label, dedup_timeline_indices, delivery_card, delta_pill_button, delta_rev_headline,
    drawer_message_markdown, drawer_scroll_body, editorial_card, format_elapsed_ms,
    hairline_divider, heading, heading_with_link, humanize_token, humanize_tool_name,
    live_dock_action_label, micro_source_tag, mono_badge, non_empty, outcome_row,
    request_bottom_panel_convergence, revision_source_description, revision_source_tag,
    sanitize_diagnostic_text, secondary_link,
    section, section_with_meta, status_pill, subtle_expand_button, timeline_entry_index,
    timeline_list, work_chip, workcell_hover_tooltip, workcell_status_tone,
    workcell_surface_name, DirectionalPeerRow, DrawerOutputStreamTab, DrawerPassFilter,
    MindPeersCache, PersonaActivityCache, PersonaChapter, State, CORAL, TEAL,
};
use super::super::{
    canvas::StageDeltaView,
    chip, clock,
    model::{
        clip, outcome_is_withdrawn, EntryKind, NeedKind, Node, NowState, PersonaNow, StageModel,
        WorkcellSummary,
    },
    state_color,
    stream::{self, StreamMonitorState},
    Action, Actions, Focus, Tool, View,
};
use super::super::super::widgets::{
    dual_border, dual_wash, paint_dashed_circle, palette_is_dark, radar_zero_dashes,
    RADAR_ZERO_RATIO,
};
use crate::desktop::{
    delta::{
        service::{DeltaService, Priority},
        ui::{paint_delta_inspector, paint_delta_mini_thumb, InspectMode},
        CodeHunkLine, DefaultInspectMode, DeltaResult, DeltaVisual, FileRevision,
        FileRevisionLedger, RevisionSource,
    },
    design, document,
    flow::{
        CommandRunSummary, FlowDetail, FlowRelay, FlowRelayKind, NextTurnReaction,
        PersonaFlowSummary, RelayTarget, TurnResponseSummary,
    },
    fmt::{format_bytes, short_path_leaf},
    theme,
};
use eframe::egui::{self, pos2, vec2, Color32, FontId, Pos2, RichText, Sense, Stroke, Ui};
use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

// ---------------------------------------------------------------------------
// 2. Focus::Persona(id) — Living Persona Inspector & Direct Channel
// ---------------------------------------------------------------------------

/// Filter out runtime / appraisal / continuation bookkeeping strings (such as
/// `"Context reset after accepting peer invitation."`) so they never appear
/// inside the persona hero quote block or italic stance quotes.
fn is_runtime_bookkeeping_quote(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    let bare = lower.trim_end_matches(['.', '!', '…', ' ']);
    if matches!(
        bare,
        "" | "keep"
            | "baseline"
            | "pending"
            | "none"
            | "n/a"
            | "idle"
            | "waiting"
            | "ready"
            | "stopped"
            | "no change"
            | "no_change"
    ) {
        return true;
    }
    const PREFIXES: &[&str] = &[
        "context reset",
        "reset context",
        "resetting context",
        "reset to baseline",
        "resetting to baseline",
        "reset contextual",
        "resetting contextual",
        "reset appraisal",
        "resetting appraisal",
        "baseline appraisal",
        "using baseline",
        "use baseline",
        "staying on baseline",
        "keep baseline",
        "keeping baseline",
        "default baseline",
        "baseline only",
        "initial baseline",
        "baseline weather",
        "no contextual",
        "keeping current weather",
        "keep current weather",
        "keeping current appraisal",
        "keep current appraisal",
        "no shift needed",
        "no appraisal shift",
        "no weather shift",
        "context cleared",
        "clearing context",
        "context initialized",
        "context refreshed",
        "refreshing appraisal",
        "appraisal refresh",
        "consider the invitation",
        "consider the new invitation",
        "accepting invitation",
        "accepted invitation",
        "accepting peer invitation",
        "accepted peer invitation",
        "waiting for invitation",
        "scheduling paused",
        "scheduling canceled",
        "control changed",
        "initial activation",
        "character initialized",
        "character bootstrap",
        "bootstrapping",
    ];
    if PREFIXES.iter().any(|pref| lower.starts_with(pref)) {
        return true;
    }
    const SUBSTRINGS: &[&str] = &[
        "context reset",
        "reset to baseline",
        "resetting to baseline",
        "contextual weather",
        "baseline character",
        "slot-4",
        "appraisal_selected",
        "appraisal_use",
        "next_context",
        "peer_request_cursors",
        "peer_publication_bases",
        "after accepting peer invitation",
        "after accepting invitation",
        "contributing round ",
        "finished round ",
        "; awaiting ",
        "awaiting peer",
        "round reflections",
    ];
    if SUBSTRINGS.iter().any(|sub| lower.contains(sub)) {
        return true;
    }
    lower.contains("round ")
        && (lower.contains("reflection")
            || lower.contains("awaiting")
            || lower.contains("contributing"))
}

/// True only for genuine peer-to-peer / room / self-loop exchanges — excludes deliveries
/// or replies addressed solely to the human (`→ You | DELIV`), operators, or runtime.
fn is_peer_exchange_relay(relay: &FlowRelay, person_id: &str) -> bool {
    if relay.is_self_loop {
        return true;
    }
    let is_persona_actor = |actor: &str, from_is_operator: bool| -> bool {
        !from_is_operator
            && !actor.is_empty()
            && actor != "*"
            && actor != "runtime"
            && !actor.eq_ignore_ascii_case("user")
            && !actor.starts_with("operator:")
    };
    if relay.from_actor == person_id {
        !relay.from_is_operator
            && relay.kind != FlowRelayKind::Delivery
            && (matches!(&relay.to, RelayTarget::Peer(t) if is_persona_actor(t, false) && t != person_id)
                || matches!(&relay.to, RelayTarget::Team(_)))
    } else {
        is_persona_actor(&relay.from_actor, relay.from_is_operator)
            && relay.kind != FlowRelayKind::Delivery
            && (matches!(&relay.to, RelayTarget::Peer(t) if t == person_id)
                || matches!(&relay.to, RelayTarget::Team(_)))
    }
}

fn alnum_prefix_matches(a: &str, b: &str, chars: usize) -> bool {
    let mut ia = a
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase());
    let mut ib = b
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase());
    let mut matched = 0usize;
    while matched < chars {
        match (ia.next(), ib.next()) {
            (Some(ca), Some(cb)) if ca == cb => matched += 1,
            (None, _) | (_, None) => return matched >= 8,
            _ => return false,
        }
    }
    true
}

/// Resolve the richest available pause reason for a paused persona (upgrading
/// from the 200-char clipped `pause_reason` to the latest matching
/// `runner_failure` / `control_changed` `full_text` when available so both the
/// root-cause summary and the `"Details ▸"` toggle see the full diagnostics).
fn resolve_raw_pause_reason<'a>(model: &'a StageModel, person: &'a PersonaNow) -> Option<&'a str> {
    if !matches!(person.state, NowState::Paused | NowState::Canceled) {
        return None;
    }
    let base = person
        .pause_reason
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty());
    if let Some(seqs) = model.recent_by_persona.get(&person.id) {
        for &seq in seqs.iter().take(12) {
            let Some(entry) = model.entry(seq) else {
                continue;
            };
            if !matches!(entry.kind.as_str(), "runner_failure" | "control_changed") {
                continue;
            }
            let ft = entry.full_text.trim();
            if ft.is_empty() {
                continue;
            }
            let matches_base = match base {
                None => entry.kind == "runner_failure",
                Some(b) => ft.len() > b.len() && alnum_prefix_matches(b, ft, 16),
            };
            if matches_base {
                return Some(ft);
            }
        }
    }
    Some(base.unwrap_or(if person.state == NowState::Canceled {
        "Scheduling canceled"
    } else {
        "Scheduling paused"
    }))
}

fn resolve_paused_scope(model: &StageModel, person: &PersonaNow) -> String {
    let is_paused = |scope: &str| {
        model
            .need(scope)
            .is_some_and(|n| n.kind == NeedKind::Paused)
    };
    let persona_scope = format!("persona:{}", person.id);
    if is_paused(&persona_scope) {
        return persona_scope;
    }
    if let Some(w) = person.work.as_deref() {
        let work_scope = format!("work:{w}");
        if is_paused(&work_scope) {
            return work_scope;
        }
    }
    for w in &person.works {
        let work_scope = format!("work:{w}");
        if is_paused(&work_scope) {
            return work_scope;
        }
    }
    if is_paused("global") {
        return "global".to_owned();
    }
    if is_paused("admission") {
        return "admission".to_owned();
    }
    persona_scope
}

fn paint_dashed_pill_border(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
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

fn paint_persona_epoch_badge(
    ui: &mut Ui,
    epoch: u64,
    _hue: Color32,
    p: theme::Palette,
    dark: bool,
) {
    let is_seed = epoch == 0;
    let lbl = if is_seed {
        "E0 · Seed".to_owned()
    } else {
        format!("E{epoch}")
    };
    let (tone, fill) = if is_seed {
        (p.muted, p.field)
    } else if epoch == 1 {
        (TEAL, dual_wash(p, dark, TEAL))
    } else {
        (p.amber, dual_wash(p, dark, p.amber))
    };
    let ink = p.ink_on(tone, fill);
    let galley = egui::WidgetText::from(design::mono_bold(&lbl, 10.0_f32).color(ink))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        );
    let sz = galley.size();
    let (rect, resp) = ui.allocate_exact_size(
        vec2((sz.x + 9.0_f32).ceil(), (sz.y + 3.0_f32).max(16.0_f32).ceil()),
        Sense::hover(),
    );
    if is_seed {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(5), fill);
        paint_dashed_pill_border(ui.painter(), rect, ink.gamma_multiply(0.55_f32));
    } else {
        ui.painter().rect(
            rect,
            egui::CornerRadius::same(5),
            fill,
            Stroke::new(0.75_f32, ink.gamma_multiply(0.32_f32)),
            egui::StrokeKind::Inside,
        );
    }
    ui.painter().galley(
        pos2(
            rect.center().x - sz.x * 0.5_f32,
            rect.center().y - sz.y * 0.5_f32,
        ),
        galley,
        ink,
    );
    let tip = if is_seed {
        "Unborn seed (Epoch 0) — compass not yet adopted".to_owned()
    } else if epoch == 1 {
        "Epoch 1 — initial adopted compass".to_owned()
    } else {
        format!("Epoch {epoch} — revised compass")
    };
    resp.on_hover_text(tip);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn persona(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    stream: &StreamMonitorState,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    delta_view: &mut StageDeltaView,
    id: &str,
    focus: &mut Focus,
    actions: &mut Actions,
) {
    let model = view.model;
    let Some(person) = model.persona_for_scope(id, view.scope_work) else {
        heading(ui, "Persona", None, None, id, focus, actions, true);
        ui.weak("Persona not found in this workspace.");
        return;
    };

    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let hue = view.color(id);
    let tone = state_color(person.state, p);
    let trace = stream.trace(id);
    let ui_now = ui.ctx().input(|i| i.time);
    let time = if stream.is_animating(model, ui_now) {
        ui_now
    } else {
        0.0_f64
    };

    let raw_pause_reason = resolve_raw_pause_reason(model, person);
    let routine_pause_ribbon: Option<(String, &str)> = raw_pause_reason.and_then(|raw| {
        if person.state == NowState::Uncertain {
            return None;
        }
        let (clean, had_noise) = sanitize_diagnostic_text(raw);
        let text = if clean.is_empty() {
            if person.state == NowState::Canceled {
                "Scheduling canceled".to_owned()
            } else {
                "Scheduling paused".to_owned()
            }
        } else {
            clean
        };
        if !had_noise && !text.contains('\n') && text.chars().count() <= 96 {
            Some((text, raw))
        } else {
            None
        }
    });

    // Pin the entire top header + chapter tab strip inside a width-locked block
    // so switching between tabs never shifts drawer width or header height.
    let header_w = ui
        .available_width()
        .min(ui.clip_rect().width())
        .max(80.0_f32);
    let prev_chapter = state.persona_chapter;
    ui.allocate_ui_with_layout(
        vec2(header_w, 0.0_f32),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.set_width(header_w);
            ui.set_max_width(header_w);

            // Top eyebrow + clickable work breadcrumb + borderless clear/collapse controls
            let work_crumb = person.work.as_deref().map(|wid| model.work_title(wid));
            let work_crumb_focus = person.work.as_deref().map(|wid| Focus::Work(wid.to_owned()));
            heading_with_link(
                ui,
                "Persona",
                Some(hue),
                work_crumb,
                work_crumb_focus,
                "",
                focus,
                actions,
                true,
            );

            // Hero: 54px Optical Astrolabe + Name + Epoch + Route/Model + Status + Pause/Resume/Wake
            ui.horizontal(|ui| {
                let (sigil_rect, _) =
                    ui.allocate_exact_size(vec2(54.0_f32, 54.0_f32), Sense::hover());
                view.paint_sigil(ui, sigil_rect, id);
                ui.add_space(4.0_f32);
                let hero_meta_w = ui
                    .available_width()
                    .min((ui.clip_rect().right() - ui.cursor().left()).max(40.0_f32))
                    .max(40.0_f32);
                ui.vertical(|ui| {
                    ui.set_width(hero_meta_w);
                    ui.set_max_width(hero_meta_w);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(6.0_f32, 2.0_f32);
                        ui.add(
                            egui::Label::new(
                                design::semibold(&person.label, theme::HEADING_TEXT).color(p.text),
                            )
                            .wrap(),
                        );
                        paint_persona_epoch_badge(ui, person.epoch, hue, p, dark);
                    });
                    let route = person.provider_route.trim();
                    let model_id = person.model.trim();
                    if !route.is_empty() || !model_id.is_empty() {
                        let (route_label, route_tone) = match route {
                            "Local LLM" => ("Local LLM", Some(p.green)),
                            "Google Colab CLI" | "Google Colab" => ("Google Colab", Some(p.blue)),
                            other => (other, None),
                        };
                        let mut job = egui::text::LayoutJob::default();
                        let meta_font = FontId::proportional(10.5_f32);
                        if !route_label.is_empty() {
                            let route_col = match route_tone {
                                Some(tone) => p.ink_on(tone, p.panel),
                                None => p.muted_subtle(),
                            };
                            job.append(
                                route_label,
                                0.0_f32,
                                egui::TextFormat {
                                    font_id: meta_font.clone(),
                                    color: route_col,
                                    ..Default::default()
                                },
                            );
                        }
                        if !route_label.is_empty() && !model_id.is_empty() {
                            job.append(
                                " · ",
                                0.0_f32,
                                egui::TextFormat {
                                    font_id: meta_font.clone(),
                                    color: p.muted_subtle(),
                                    ..Default::default()
                                },
                            );
                        }
                        if !model_id.is_empty() {
                            job.append(
                                model_id,
                                0.0_f32,
                                egui::TextFormat {
                                    font_id: meta_font,
                                    color: p.muted_subtle(),
                                    ..Default::default()
                                },
                            );
                        }
                        ui.add(egui::Label::new(job).truncate()).on_hover_ui(|ui| {
                            match (!route_label.is_empty(), !model_id.is_empty()) {
                                (true, true) => {
                                    ui.label(format!("{route_label} · {model_id}"));
                                }
                                (true, false) => {
                                    ui.label(route_label);
                                }
                                (false, true) => {
                                    ui.label(model_id);
                                }
                                (false, false) => {}
                            }
                        });
                    }
                    ui.add_space(3.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(6.0_f32, 4.0_f32);
                        let pill_rect = ui
                            .scope(|ui| {
                                if person.state == NowState::Retired {
                                    let label =
                                        format!("{} {}", person.state.icon(), person.state.label());
                                    status_pill(ui, &label, tone, false);
                                } else if person.state.is_live() {
                                    let (live_lbl, live_tone): (String, Color32) = if let Some(detail) =
                                        person.active_phase_detail.as_deref().and_then(non_empty)
                                    {
                                        if detail.eq_ignore_ascii_case("Considering invitation")
                                            || detail.eq_ignore_ascii_case("Stepping in")
                                            || person.tool.as_deref() == Some("peer.respond")
                                        {
                                            ("Stepping in".to_owned(), p.amber)
                                        } else if detail.eq_ignore_ascii_case("To Peer") {
                                            if let Some(tgt) = person
                                                .live_peer_target
                                                .as_deref()
                                                .and_then(non_empty)
                                            {
                                                if tgt == "*" {
                                                    ("→ Room".to_owned(), p.amber)
                                                } else if tgt.eq_ignore_ascii_case("user") {
                                                    ("→ You".to_owned(), p.accent)
                                                } else {
                                                    (
                                                        format!(
                                                            "→ {}",
                                                            clip(model.label(tgt), 14)
                                                        ),
                                                        view.color(tgt),
                                                    )
                                                }
                                            } else {
                                                ("To Peer".to_owned(), p.blue)
                                            }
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
                                        } else if person.state == NowState::Acting
                                            || detail.starts_with("Running")
                                        {
                                            (detail.to_owned(), TEAL)
                                        } else {
                                            (detail.to_owned(), tone)
                                        }
                                    } else if person.state == NowState::Thinking {
                                        ("Thinking".to_owned(), p.purple)
                                    } else {
                                        (person.state.label().to_owned(), tone)
                                    };
                                    status_pill(ui, &live_lbl, live_tone, true);
                                } else {
                                    status_pill(
                                        ui,
                                        person.state.label(),
                                        tone,
                                        false,
                                    );
                                }
                            })
                            .response
                            .rect;
                        if let Some(tip) = person.state.tooltip().or_else(|| {
                            matches!(person.state, NowState::Paused | NowState::Canceled)
                                .then_some(raw_pause_reason)
                                .flatten()
                        }) {
                            ui.interact(
                                pill_rect,
                                ui.make_persistent_id(("persona-state-pill", id)),
                                Sense::hover(),
                            )
                            .on_hover_text(tip);
                        }
                        if matches!(person.state, NowState::Paused | NowState::Canceled) {
                            let scope = resolve_paused_scope(model, person);
                            let resp =
                                compact_action_button(ui, "Resume", theme::GREEN, !view.busy)
                                    .on_hover_ui(|ui| {
                                        ui.label(format!("Re-enable scheduling for {scope}"));
                                    });
                            if resp.clicked() {
                                actions.push(Action::Enable(scope));
                            }
                            if person.state == NowState::Paused
                                && compact_action_button(ui, "Cancel", CORAL, !view.busy)
                                    .on_hover_text("Cancel scheduling and abort in-flight work")
                                    .clicked()
                            {
                                actions.push(Action::CancelPersona(id.to_owned()));
                            }
                        } else if person.live
                            || matches!(
                                person.state,
                                NowState::Thinking | NowState::Acting | NowState::Ready
                            )
                        {
                            if compact_action_button(ui, "Pause", p.amber, !view.busy)
                                .on_hover_text("Pause scheduling for this persona")
                                .clicked()
                            {
                                actions.push(Action::PausePersona(id.to_owned()));
                            }
                            if compact_action_button(ui, "Cancel", CORAL, !view.busy)
                                .on_hover_text("Cancel scheduling and abort in-flight work")
                                .clicked()
                            {
                                actions.push(Action::CancelPersona(id.to_owned()));
                            }
                        } else if matches!(person.state, NowState::Waiting | NowState::Stopped)
                            && compact_action_button(ui, "Wake", TEAL, !view.busy).clicked()
                        {
                            actions.push(Action::ResumePersona);
                        }
                    });
                });
            });

            // Single canonical 1-2 line hero appraisal / stance voice line (never duplicated
            // in tabs, and never quoting runtime bookkeeping strings).
            if let Some(quote) = person
                .stance
                .as_deref()
                .and_then(non_empty)
                .filter(|q| !is_runtime_bookkeeping_quote(q))
            {
                ui.add_space(6.0_f32);
                paint_hero_stance_line(ui, quote, hue, p);
            }

            // Crisp 1-line hero ribbon for routine operator pauses (calm amber on pause,
            // coral only on explicit cancel) reclaiming ~68px of body height across tabs.
            if let Some((ref ribbon_text, raw_reason)) = routine_pause_ribbon {
                ui.add_space(5.0_f32);
                let r_tone = if person.state == NowState::Canceled {
                    CORAL
                } else {
                    p.amber
                };
                let r_fill = p
                    .canvas
                    .lerp_to_gamma(r_tone, if dark { 0.10_f32 } else { 0.055_f32 });
                let r_ink = p.ink_on(r_tone, r_fill);
                let tag = if person.state == NowState::Canceled {
                    "CANCELED"
                } else {
                    "PAUSED"
                };
                let frame_resp = egui::Frame::new()
                    .fill(r_fill)
                    .stroke(Stroke::NONE)
                    .corner_radius(4)
                    .inner_margin(egui::Margin {
                        left: 9,
                        right: 7,
                        top: 3,
                        bottom: 3,
                    })
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                            ui.add(
                                egui::Label::new(
                                    design::mono_bold(tag, 9.2_f32)
                                        .extra_letter_spacing(0.6_f32)
                                        .color(r_ink),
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
                                    RichText::new(ribbon_text)
                                        .size(11.0_f32)
                                        .color(p.text),
                                )
                                .truncate()
                                .selectable(false),
                            );
                        });
                    })
                    .response;
                let r = frame_resp.rect;
                let spine = egui::Rect::from_min_max(
                    pos2(r.left() + 1.0_f32, r.top() + 2.0_f32),
                    pos2(r.left() + 3.0_f32, r.bottom() - 2.0_f32),
                );
                ui.painter()
                    .rect_filled(spine, egui::CornerRadius::same(1), r_ink);
                frame_resp.on_hover_text(raw_reason.trim());
            }

            // 3-Chapter Full-Width Tab Bar (`Voice & Now | Work & Deltas | Mind & Peers`)
            let eff_work = view.scope_work.or(person.work.as_deref());
            let delta_count = scoped_persona_revision_count(ledger, id, eff_work);
            let outcomes_count = person.outcomes.len();
            let deliveries_count = person.deliveries.len();
            let peers_count = cached_mind_peers(view, person, state).peers.len();
            ui.add_space(7.0_f32);
            paint_persona_chapter_bar(
                ui,
                id,
                &mut state.persona_chapter,
                delta_count,
                outcomes_count,
                deliveries_count,
                peers_count,
                hue,
                p,
                dark,
            );
        },
    );
    if state.persona_chapter != prev_chapter {
        delta_service.bump_viewport_epoch();
    }

    // Bottom-pinned direct inline composer footer mounted STRICTLY on `Voice & Now`;
    // non-chat sub-tabs (`Work & Deltas`, `Mind & Peers`) collapse the DM bar so
    // 100% of vertical height goes to deltas, outcomes, and mind/peer cards.
    if state.persona_chapter == PersonaChapter::VoiceNow {
        let target_work = person
            .work
            .as_deref()
            .filter(|wid| model.work(wid).is_some_and(|w| w.is_open()))
            .or_else(|| {
                person
                    .works
                    .iter()
                    .map(String::as_str)
                    .find(|wid| model.work(wid).is_some_and(|w| w.is_open()))
            });
        let avail_before_composer = ui.available_rect_before_wrap();
        let est_composer_h = if person.state == NowState::Retired {
            60.0_f32
        } else if target_work.is_some() {
            66.0_f32
                + if person.state == NowState::Stopped {
                    58.0_f32
                } else if matches!(person.state, NowState::Paused | NowState::Canceled) {
                    18.0_f32
                } else {
                    0.0_f32
                }
        } else {
            116.0_f32
        };
        let composer_panel =
            egui::TopBottomPanel::bottom("drawer-persona-composer")
                .resizable(false)
                .default_height(est_composer_h)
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
                    ui.add_space(4.0_f32);
                    if person.state == NowState::Retired {
                        editorial_card(ui, None, |ui| {
                            ui.label(
                                RichText::new("Retired persona — read-only historical record")
                                    .size(11.5_f32)
                                    .color(p.muted),
                            );
                        });
                    } else if let Some(work_id) = target_work {
                        direct_inline_composer(
                            ui,
                            view,
                            state,
                            work_id,
                            id,
                            &person.label,
                            person.state,
                            actions,
                        );
                    } else {
                        let first_open_work = view
                            .scope_work
                            .and_then(|wid| model.work(wid))
                            .filter(|w| w.is_open())
                            .or_else(|| model.works.iter().find(|w| w.is_open()));
                        editorial_card(ui, None, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(
                                        "Quiet in the studio hallway — not invited to an open work yet.",
                                    )
                                    .size(11.5_f32)
                                    .color(p.muted),
                                )
                                .wrap(),
                            );
                            ui.add_space(6.0_f32);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = vec2(6.0_f32, 4.0_f32);
                                if let Some(open_w) = first_open_work {
                                    let title_raw =
                                        if open_w.title.trim().is_empty() && open_w.is_social() {
                                            "Evening Tea"
                                        } else if open_w.title.trim().is_empty() {
                                            open_w.id.as_str()
                                        } else {
                                            open_w.title.as_str()
                                        };
                                    let invite_label = format!(
                                        "Invite {} to {}…",
                                        clip(&person.label, 18),
                                        clip(title_raw, 22),
                                    );
                                    let invite_tip =
                                        format!("Invite {} to join “{title_raw}”", person.label);
                                    ui.add_enabled_ui(!view.busy, |ui| {
                                        if theme::primary_btn(ui, &invite_label)
                                            .on_hover_text(invite_tip)
                                            .clicked()
                                        {
                                            actions.push(Action::InviteToWork {
                                                work: Some(open_w.id.clone()),
                                                persona: Some(person.id.clone()),
                                            });
                                        }
                                    });
                                }
                                if compact_action_button(
                                    ui,
                                    "Start Evening Tea…",
                                    p.amber,
                                    !view.busy,
                                )
                                .on_hover_text("Start an Evening Tea conversation in the studio")
                                .clicked()
                                {
                                    actions.push(Action::NewConversation);
                                }
                            });
                        });
                    }
                });
        request_bottom_panel_convergence(
            ui.ctx(),
            egui::Id::new("drawer-persona-composer-conv"),
            composer_panel.response.rect,
            avail_before_composer,
        );
    }

    let banner_pause_reason = if routine_pause_ribbon.is_some()
        || state.persona_chapter != PersonaChapter::VoiceNow
    {
        None
    } else {
        raw_pause_reason
    };

    // Active tab body owns its own strictly bounded vertical ScrollArea between the
    // pinned top header + chapter tabs and the bottom-pinned composer footer (on Voice & Now),
    // with the unified 28px 4-stop opaque fade above `More`.
    drawer_scroll_body(
        ui,
        ("stage-persona-tab-body", id, state.persona_chapter as u8),
        2,
        16,
        |ui| {
            paint_persona_alert_banner(
                ui,
                model,
                person,
                banner_pause_reason,
                &mut state.pause_details_expanded_persona,
                focus,
                actions,
                p,
                dark,
            );
            match state.persona_chapter {
            PersonaChapter::VoiceNow => paint_persona_chapter_voice_now(
                ui,
                view,
                state,
                stream,
                person,
                hue,
                tone,
                trace,
                time,
                focus,
                actions,
                p,
                dark,
            ),
            PersonaChapter::WorkDeltas => paint_persona_chapter_work_deltas(
                ui,
                view,
                state,
                ledger,
                delta_service,
                delta_view,
                person,
                hue,
                focus,
                actions,
                p,
                dark,
            ),
            PersonaChapter::MindPeers => paint_persona_chapter_mind_peers(
                ui,
                view,
                state,
                person,
                hue,
                focus,
                actions,
                p,
                dark,
            ),
        }},
    );
}

/// One calm left-spined contextual strip merging Paused, Rejected Decisions,
/// and Open Attention Requests without stacked coral boxes.
#[allow(clippy::too_many_arguments)]
fn paint_persona_alert_banner(
    ui: &mut Ui,
    model: &StageModel,
    person: &PersonaNow,
    shown_pause_reason: Option<&str>,
    pause_details_expanded: &mut Option<String>,
    focus: &mut Focus,
    actions: &mut Actions,
    p: theme::Palette,
    dark: bool,
) {
    let open_request = model
        .needs
        .iter()
        .find(|n| n.kind == NeedKind::Request && n.persona.as_deref() == Some(person.id.as_str()));
    let has_uncertain = person.state == NowState::Uncertain;
    let has_rejections = person.consecutive_rejections > 0;
    if !has_uncertain && shown_pause_reason.is_none() && !has_rejections && open_request.is_none() {
        return;
    }

    let is_canceled_pause = shown_pause_reason.is_some() && person.state == NowState::Canceled;
    let strip_tone = if has_uncertain || is_canceled_pause || has_rejections {
        CORAL
    } else {
        p.amber
    };
    let fill = p
        .canvas
        .lerp_to_gamma(strip_tone, if dark { 0.11_f32 } else { 0.06_f32 });
    let strip_ink = p.ink_on(strip_tone, fill);
    let mut toggle_details = false;

    ui.add_space(7.0_f32);
    let resp = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::NONE)
        .corner_radius(6)
        .inner_margin(egui::Margin {
            left: 11,
            right: 9,
            top: 7,
            bottom: 7,
        })
        .show(ui, |ui| {
            let banner_w = ui
                .available_width()
                .min((ui.clip_rect().right() - ui.cursor().left()).max(40.0_f32))
                .max(40.0_f32);
            ui.set_width(banner_w);
            ui.set_max_width(banner_w);
            ui.spacing_mut().item_spacing.y = 3.0_f32;
            let mut painted_block = false;

            if has_uncertain {
                painted_block = true;
                ui.add(
                    egui::Label::new(
                        design::mono_bold("UNCERTAIN OUTCOME", 10.0_f32)
                            .extra_letter_spacing(0.8_f32)
                            .color(strip_ink),
                    )
                    .selectable(false),
                );
                let detail = if person.doing.trim().is_empty() {
                    "An outbox tool effect or interrupted model call finished in an uncertain state; verify before re-running."
                } else {
                    person.doing.trim()
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(detail)
                            .size(11.5_f32)
                            .color(p.text),
                    )
                    .wrap(),
                );
            }

            if let Some(raw_reason) = shown_pause_reason {
                if painted_block {
                    ui.add_space(3.0_f32);
                }
                painted_block = true;
                let (clean_full, had_noise) = sanitize_diagnostic_text(raw_reason);
                let clean_src = if clean_full.is_empty() {
                    "Scheduling paused"
                } else {
                    clean_full.as_str()
                };
                let summary = document::excerpt(clean_src, 138);
                let has_details =
                    had_noise || clean_src != summary || raw_reason.trim() != summary;
                let details_open =
                    has_details && pause_details_expanded.as_deref() == Some(person.id.as_str());

                egui::Sides::new()
                    .height(16.0_f32)
                    .spacing(6.0_f32)
                    .shrink_left()
                    .show(
                        ui,
                        |ui| {
                            let held_tag = if person.state == NowState::Canceled {
                                "CANCELED"
                            } else {
                                "PAUSED"
                            };
                            ui.add(
                                egui::Label::new(
                                    design::mono_bold(held_tag, 10.0_f32)
                                        .extra_letter_spacing(0.8_f32)
                                        .color(strip_ink),
                                )
                                .selectable(false),
                            );
                        },
                        |ui| {
                            if has_details {
                                let lbl = if details_open {
                                    "Details ▾"
                                } else {
                                    "Details ▸"
                                };
                                let btn = egui::Button::new(
                                    RichText::new(lbl)
                                        .monospace()
                                        .size(9.5_f32)
                                        .color(p.muted),
                                )
                                .fill(Color32::TRANSPARENT)
                                .stroke(Stroke::NONE)
                                .frame(false);
                                if ui
                                    .add(btn)
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(if details_open {
                                        "Hide raw diagnostic output"
                                    } else {
                                        "Show raw diagnostic output"
                                    })
                                    .clicked()
                                {
                                    toggle_details = true;
                                }
                            }
                        },
                    );
                ui.add(
                    egui::Label::new(RichText::new(&summary).size(11.6_f32).color(p.text))
                        .wrap()
                        .selectable(true),
                );
                if details_open {
                    ui.add_space(3.0_f32);
                    let diag_fill = if dark { p.plinth } else { p.field };
                    egui::Frame::new()
                        .fill(diag_fill)
                        .stroke(Stroke::new(0.75_f32, p.hairline))
                        .corner_radius(4)
                        .inner_margin(egui::Margin::symmetric(7, 5))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.visuals_mut().clip_rect_margin = 0.0_f32;
                            egui::ScrollArea::both()
                                .id_salt(("persona-pause-diag", &person.id))
                                .max_height(110.0_f32)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(raw_reason.trim())
                                                .monospace()
                                                .size(9.8_f32)
                                                .color(p.muted),
                                        )
                                        .wrap_mode(egui::TextWrapMode::Extend)
                                        .selectable(true),
                                    );
                                    ui.add_space(6.0_f32);
                                });
                        });
                }
            }

            if has_rejections {
                if painted_block {
                    hairline_divider(ui);
                }
                painted_block = true;
                let rej_ink = p.ink_on(CORAL, fill);
                let count_heading = if person.consecutive_rejections == 1 {
                    "1 REJECTED DECISION".to_owned()
                } else {
                    format!("{} CONSECUTIVE REJECTED DECISIONS", person.consecutive_rejections)
                };
                ui.add(
                    egui::Label::new(
                        design::mono_bold(&count_heading, 10.0_f32)
                            .extra_letter_spacing(0.8_f32)
                            .color(rej_ink),
                    )
                    .selectable(false),
                );
                if let Some(reason) = person
                    .last_rejection_reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|r| !r.is_empty())
                {
                    drawer_message_markdown(ui, reason, 11.5_f32);
                }
                if let Some(seq) = person.last_rejection_seq {
                    ui.add_space(2.0_f32);
                    if compact_action_button(ui, "Inspect rejection", CORAL, true)
                        .on_hover_ui(|ui| {
                            ui.label(format!("Inspect rejected response at event #{seq}"));
                        })
                        .clicked()
                    {
                        actions.push(Action::OpenRejection(seq));
                    }
                }
            }

            if let Some(req) = open_request {
                if painted_block {
                    hairline_divider(ui);
                }
                let attn_ink = p.ink_on(p.amber, fill);
                egui::Sides::new()
                    .height(18.0_f32)
                    .spacing(6.0_f32)
                    .shrink_left()
                    .show(
                        ui,
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    design::mono_bold("NEEDS YOUR REPLY", 10.0_f32)
                                        .extra_letter_spacing(0.8_f32)
                                        .color(attn_ink),
                                )
                                .selectable(false),
                            );
                        },
                        |ui| {
                            if secondary_link(ui, "Respond →")
                                .on_hover_text("Open this human request to reply")
                                .clicked()
                            {
                                *focus = Focus::Request(req.reference.clone());
                            }
                        },
                    );
                if !req.title.trim().is_empty() {
                    let req_title = document::excerpt(&req.title, 120);
                    ui.add(
                        egui::Label::new(RichText::new(req_title).size(11.5_f32).color(p.text))
                            .wrap(),
                    );
                }
            }
        })
        .response;

    let r = resp.rect;
    let spine = egui::Rect::from_min_max(
        pos2(r.left() + 1.0_f32, r.top() + 3.0_f32),
        pos2(r.left() + 3.5_f32, r.bottom() - 3.0_f32),
    );
    ui.painter()
        .rect_filled(spine, egui::CornerRadius::same(1), strip_ink);

    if toggle_details {
        if pause_details_expanded.as_deref() == Some(person.id.as_str()) {
            *pause_details_expanded = None;
        } else {
            *pause_details_expanded = Some(person.id.clone());
        }
    }
}

/// Clean, full-width clickable chapter tabs for the Living Persona Dossier
/// with persistent hit rects and high-contrast active styling in dark & light themes.
#[allow(clippy::too_many_arguments)]
fn paint_persona_chapter_bar(
    ui: &mut Ui,
    persona_id: &str,
    chapter: &mut PersonaChapter,
    delta_count: usize,
    outcomes_count: usize,
    deliveries_count: usize,
    peers_count: usize,
    hue: Color32,
    p: theme::Palette,
    dark: bool,
) {
    let bar_w = ui.available_width().max(120.0_f32);
    let bar_h = 30.0_f32;
    let tab_gap = 4.0_f32;

    let count_for = |tab: PersonaChapter, with_counts: bool| -> Option<String> {
        if !with_counts {
            return None;
        }
        match tab {
            PersonaChapter::VoiceNow => None,
            PersonaChapter::WorkDeltas => (delta_count > 0).then(|| format!("({delta_count})")),
            PersonaChapter::MindPeers => (peers_count > 0).then(|| format!("({peers_count})")),
        }
    };
    let measure_tabs = |ui: &Ui, label_size: f32, with_counts: bool| -> [f32; 3] {
        let mut widths = [0.0_f32; 3];
        for (idx, tab) in PersonaChapter::ALL.iter().copied().enumerate() {
            let lbl_g = egui::WidgetText::from(design::semibold(tab.label(), label_size))
                .into_galley(
                    ui,
                    Some(egui::TextWrapMode::Extend),
                    f32::INFINITY,
                    egui::FontSelection::Default,
                );
            let cnt_w = count_for(tab, with_counts).map_or(0.0_f32, |txt| {
                let cg = egui::WidgetText::from(design::mono_bold(txt, 10.0_f32)).into_galley(
                    ui,
                    Some(egui::TextWrapMode::Extend),
                    f32::INFINITY,
                    egui::FontSelection::Default,
                );
                cg.size().x + 3.0_f32
            });
            widths[idx] = (lbl_g.size().x + cnt_w + 10.0_f32).ceil();
        }
        widths
    };

    let usable_w = (bar_w - tab_gap * 2.0_f32).max(90.0_f32);
    let (label_size, show_counts, nat_widths) = [
        (12.0_f32, true),
        (11.4_f32, true),
        (11.8_f32, false),
        (11.0_f32, false),
        (10.2_f32, false),
    ]
    .into_iter()
    .find_map(|(sz, cnt)| {
        let ws = measure_tabs(ui, sz, cnt);
        let sum: f32 = ws.iter().sum();
        (sum <= usable_w).then_some((sz, cnt, ws))
    })
    .unwrap_or_else(|| {
        let ws = measure_tabs(ui, 10.2_f32, false);
        (10.2_f32, false, ws)
    });

    let nat_sum: f32 = nat_widths.iter().sum::<f32>().max(1.0_f32);
    let mut slot_widths = [0.0_f32; 3];
    if nat_sum <= usable_w {
        let extra = (usable_w - nat_sum) / 3.0_f32;
        slot_widths[0] = (nat_widths[0] + extra).floor();
        slot_widths[1] = (nat_widths[1] + extra).floor();
        slot_widths[2] = (usable_w - slot_widths[0] - slot_widths[1]).max(24.0_f32);
    } else {
        let scale = usable_w / nat_sum;
        slot_widths[0] = (nat_widths[0] * scale).floor().max(24.0_f32);
        slot_widths[1] = (nat_widths[1] * scale).floor().max(24.0_f32);
        slot_widths[2] = (usable_w - slot_widths[0] - slot_widths[1]).max(24.0_f32);
    }

    // Reserve exact bar space with zero parent Sense so each tab owns its full click rect.
    let (_, bar_rect) = ui.allocate_space(vec2(bar_w, bar_h));
    let bar_clip = bar_rect.intersect(ui.clip_rect());

    // Paint subtle full-width base hairline BEFORE tabs so the active accent bar sits on top.
    ui.painter().with_clip_rect(bar_clip).line_segment(
        [
            pos2(bar_rect.left(), bar_rect.bottom() - 0.5_f32),
            pos2(bar_rect.right(), bar_rect.bottom() - 0.5_f32),
        ],
        Stroke::new(0.85_f32, if dark { p.hairline } else { p.border }),
    );

    let top_corners = egui::CornerRadius {
        nw: 5,
        ne: 5,
        sw: 0,
        se: 0,
    };
    let active_fill = dual_wash(p, dark, hue);
    let active_accent = p.ink_on(hue, active_fill);
    let active_text = p.ink_on(p.text, active_fill);
    let active_border = dual_border(p, dark, hue);

    let mut cur_x = bar_rect.left();
    for (idx, tab) in PersonaChapter::ALL.iter().copied().enumerate() {
        let w = slot_widths[idx];
        let right_x = if idx == 2 {
            bar_rect.right()
        } else {
            (cur_x + w).min(bar_rect.right())
        };
        let tab_rect = egui::Rect::from_min_max(
            pos2(cur_x, bar_rect.top()),
            pos2(right_x.max(cur_x + 1.0_f32), bar_rect.bottom()),
        );
        cur_x = right_x + tab_gap;

        let active = *chapter == tab;
        let tab_id = ui.make_persistent_id(("persona-chapter-tab", persona_id, tab as u8));
        let resp = ui
            .interact(tab_rect, tab_id, Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        let hovered = resp.hovered() || resp.has_focus();

        let tab_clip = tab_rect.intersect(bar_clip);
        let painter = ui.painter().with_clip_rect(tab_clip);

        if active {
            let fill_rect = egui::Rect::from_min_max(
                tab_rect.min,
                pos2(tab_rect.right(), tab_rect.bottom() - 1.0_f32),
            );
            painter.rect_filled(fill_rect, top_corners, active_fill);
            painter.rect_stroke(
                fill_rect,
                top_corners,
                Stroke::new(
                    0.75_f32,
                    active_border.gamma_multiply(if dark { 0.45_f32 } else { 0.55_f32 }),
                ),
                egui::StrokeKind::Inside,
            );
            let indicator_rect = egui::Rect::from_min_max(
                pos2(tab_rect.left() + 1.0_f32, tab_rect.bottom() - 2.5_f32),
                pos2(tab_rect.right() - 1.0_f32, tab_rect.bottom()),
            );
            painter.rect_filled(indicator_rect, egui::CornerRadius::same(1), active_accent);
        } else if hovered {
            let hover_rect = egui::Rect::from_min_max(
                tab_rect.min,
                pos2(tab_rect.right(), tab_rect.bottom() - 1.0_f32),
            );
            painter.rect_filled(hover_rect, top_corners, p.hover);
            painter.line_segment(
                [
                    pos2(tab_rect.left() + 2.0_f32, tab_rect.bottom() - 1.0_f32),
                    pos2(tab_rect.right() - 2.0_f32, tab_rect.bottom() - 1.0_f32),
                ],
                Stroke::new(1.5_f32, p.border),
            );
        }

        let count_text = count_for(tab, show_counts);
        let label_text = tab.label();
        let draw_col = if active {
            active_text
        } else if hovered {
            p.text
        } else {
            p.muted
        };
        let count_col = if active {
            active_accent
        } else if hovered {
            p.muted
        } else {
            p.muted_subtle()
        };

        let count_g = count_text.as_deref().map(|txt| {
            let rt = if active {
                design::mono_bold(txt, 10.0_f32).color(count_col)
            } else {
                RichText::new(txt)
                    .monospace()
                    .size(10.0_f32)
                    .color(count_col)
            };
            egui::WidgetText::from(rt).into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::FontSelection::Default,
            )
        });
        let count_w = count_g.as_ref().map_or(0.0_f32, |g| g.size().x + 3.0_f32);
        let max_lbl_w = (tab_rect.width() - count_w - 6.0_f32).max(16.0_f32);
        let label_rich = if active {
            design::semibold(label_text, label_size).color(draw_col)
        } else {
            design::medium(label_text, label_size).color(draw_col)
        };
        let label_g = egui::WidgetText::from(label_rich).into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            max_lbl_w,
            egui::FontSelection::Default,
        );
        let label_w = label_g.size().x;
        let content_w = label_w + count_w;
        let start_x = (tab_rect.center().x - content_w * 0.5_f32).max(tab_rect.left() + 3.0_f32);
        let text_cy = tab_rect.center().y - 1.0_f32;

        painter.galley(
            pos2(start_x, text_cy - label_g.size().y * 0.5_f32),
            label_g,
            draw_col,
        );
        if let Some(cg) = count_g {
            painter.galley(
                pos2(
                    start_x + label_w + 3.0_f32,
                    text_cy - cg.size().y * 0.5_f32 + 0.5_f32,
                ),
                cg,
                count_col,
            );
        }

        let resp = if resp.hovered()
            && tab == PersonaChapter::WorkDeltas
            && (delta_count > 0 || outcomes_count > 0 || deliveries_count > 0)
        {
            let mut tip_parts = Vec::with_capacity(3);
            if delta_count > 0 {
                tip_parts.push(count_label(delta_count, "delta", "deltas"));
            }
            if outcomes_count > 0 {
                tip_parts.push(count_label(outcomes_count, "outcome", "outcomes"));
            }
            if deliveries_count > 0 {
                tip_parts.push(count_label(deliveries_count, "delivery", "deliveries"));
            }
            let tip = tip_parts.join(" · ");
            resp.on_hover_text(tip)
        } else {
            resp
        };
        resp.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::WidgetType::SelectableLabel,
                true,
                active,
                label_text,
            )
        });
        if resp.clicked() && !active {
            *chapter = tab;
            ui.ctx().request_repaint();
        }
    }

    ui.add_space(4.0_f32);
}

fn paint_persona_workcell_entry(
    ui: &mut Ui,
    wc: &WorkcellSummary,
    tag: &str,
    owner_label: &str,
    p: theme::Palette,
) {
    let st_tone = workcell_status_tone(wc, p);
    let surface = workcell_surface_name(wc);
    let status_lbl = non_empty(&wc.status)
        .map(humanize_token)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if wc.is_active {
                "Active".to_owned()
            } else {
                "Completed".to_owned()
            }
        });
    let tag_tone = if wc.is_active { TEAL } else { p.muted };

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(5.0_f32, 2.5_f32);
        let (dot_r, _) = ui.allocate_exact_size(vec2(8.0_f32, 14.0_f32), Sense::hover());
        let dot_col = p.ink(st_tone);
        if wc.is_active {
            ui.painter().circle_filled(
                dot_r.center(),
                3.6_f32,
                dot_col.gamma_multiply(0.24_f32),
            );
        }
        ui.painter().circle_filled(dot_r.center(), 2.2_f32, dot_col);
        mono_badge(ui, tag, tag_tone);
        let surf_resp = ui.add(
            egui::Label::new(
                design::semibold(surface, 12.0_f32)
                    .color(if wc.is_active { p.ink(TEAL) } else { p.text }),
            )
            .selectable(false),
        );
        if surf_resp.hovered() {
            surf_resp.on_hover_text(workcell_hover_tooltip(wc, Some(owner_label)));
        }
        status_pill(ui, &status_lbl, st_tone, wc.is_active);
    });

    let model_name = wc.model_name.as_deref().and_then(non_empty);
    let model_id = wc.model_id.as_deref().and_then(non_empty);
    let display_model = wc.display_model().and_then(non_empty);
    if model_name.is_some() || model_id.is_some() || display_model.is_some() {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(5.0_f32, 2.0_f32);
            match (model_name, model_id) {
                (Some(name), Some(mid)) if !name.eq_ignore_ascii_case(mid) => {
                    ui.add(
                        egui::Label::new(design::semibold(name, 11.5_f32).color(p.text)).wrap(),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(mid)
                                .monospace()
                                .size(theme::CAPTION_TEXT)
                                .color(p.muted),
                        )
                        .wrap(),
                    );
                }
                (Some(name), _) => {
                    ui.add(
                        egui::Label::new(design::semibold(name, 11.5_f32).color(p.text)).wrap(),
                    );
                }
                (None, Some(mid)) => {
                    ui.add(
                        egui::Label::new(
                            RichText::new(mid)
                                .monospace()
                                .size(theme::CAPTION_TEXT)
                                .color(p.text),
                        )
                        .wrap(),
                    );
                }
                (None, None) => {
                    if let Some(dm) = display_model {
                        ui.add(
                            egui::Label::new(design::semibold(dm, 11.5_f32).color(p.text)).wrap(),
                        );
                    }
                }
            }
        });
    }

    let tid = non_empty(&wc.task_id);
    if tid.is_some() || wc.updated > 0 {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(5.0_f32, 2.0_f32);
            if let Some(id_str) = tid {
                ui.add(
                    egui::Label::new(
                        RichText::new(id_str)
                            .monospace()
                            .size(10.0_f32)
                            .color(p.muted_subtle()),
                    )
                    .wrap(),
                );
            }
            if wc.updated > 0 {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("· {} UTC", clock(wc.updated)))
                            .monospace()
                            .size(10.0_f32)
                            .color(p.muted_subtle()),
                    )
                    .selectable(false),
                );
            }
        });
    }

    if let Some(title) = wc.brief_title.as_deref().and_then(non_empty) {
        ui.add(
            egui::Label::new(RichText::new(title).size(11.5_f32).color(p.muted)).wrap(),
        );
    }
}

fn paint_persona_model_and_workcells_section(
    ui: &mut Ui,
    view: &View,
    person: &PersonaNow,
    hue: Color32,
    p: theme::Palette,
) {
    let model = view.model;
    let active_wc = person.active_workcell.as_ref();
    let active_tid = active_wc.and_then(|w| non_empty(&w.task_id));

    // Collect recent completed ACP workcells for this persona (deduplicated by task_id).
    let mut recent_wcs: Vec<&WorkcellSummary> = Vec::new();
    let mut seen_tids: Vec<&str> = Vec::new();
    if let Some(tid) = active_tid {
        seen_tids.push(tid);
    }
    if let Some(rwc) = person.recent_workcell.as_ref() {
        let tid = non_empty(&rwc.task_id);
        if tid.is_none_or(|t| !seen_tids.contains(&t)) {
            if let Some(t) = tid {
                seen_tids.push(t);
            }
            recent_wcs.push(rwc);
        }
    }
    let eff_work = view.scope_work.or(person.work.as_deref());
    for w in model.works.iter() {
        if eff_work.is_some_and(|wid| w.id != wid) {
            continue;
        }
        for wc in &w.delegated_tasks {
            if wc.is_active || wc.actor != person.id {
                continue;
            }
            let tid = non_empty(&wc.task_id);
            if tid.is_some_and(|t| seen_tids.contains(&t)) {
                continue;
            }
            if let Some(t) = tid {
                seen_tids.push(t);
            }
            recent_wcs.push(wc);
            if recent_wcs.len() >= 3 {
                break;
            }
        }
        if recent_wcs.len() >= 3 {
            break;
        }
    }

    let meta = if active_wc.is_some() {
        Some("1 active ACP".to_owned())
    } else if !recent_wcs.is_empty() {
        Some(count_label(recent_wcs.len(), "recent ACP", "recent ACP"))
    } else {
        None
    };

    section_with_meta(ui, "Model & delegated workcells", meta.as_deref());
    editorial_card(ui, active_wc.map(|_| TEAL), |ui| {
        ui.spacing_mut().item_spacing.y = 4.0_f32;

        // Primary DirectWire model (full ID + provider mode)
        let route = non_empty(&person.provider_route);
        let configured_model = non_empty(&person.model);
        let active_call_model = person.active_call_model.as_deref().and_then(non_empty);
        let primary_model = active_call_model.or(configured_model);

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(5.0_f32, 2.5_f32);
            mono_badge(ui, "DIRECTWIRE", hue);
            if let Some(r) = route {
                let r_tone = match r {
                    "Local LLM" => p.green,
                    "Google Colab CLI" | "Google Colab" => p.blue,
                    _ => p.muted,
                };
                mono_badge(ui, r, r_tone);
            }
        });
        if let Some(m) = primary_model {
            ui.add(
                egui::Label::new(
                    RichText::new(m)
                        .monospace()
                        .size(11.5_f32)
                        .color(p.text),
                )
                .wrap(),
            );
            if let (Some(am), Some(cm)) = (active_call_model, configured_model) {
                if !am.eq_ignore_ascii_case(cm) {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Configured: {cm}"))
                                .monospace()
                                .size(theme::CAPTION_TEXT)
                                .color(p.muted),
                        )
                        .wrap(),
                    );
                }
            }
        } else {
            ui.label(
                RichText::new("Default configured DirectWire model")
                    .size(11.5_f32)
                    .color(p.muted),
            );
        }

        if let Some(wc) = active_wc {
            hairline_divider(ui);
            paint_persona_workcell_entry(ui, wc, "ACTIVE ACP", &person.label, p);
        }

        for rwc in &recent_wcs {
            hairline_divider(ui);
            paint_persona_workcell_entry(ui, rwc, "RECENT ACP", &person.label, p);
        }

        if active_wc.is_none() && recent_wcs.is_empty() {
            ui.add(
                egui::Label::new(
                    RichText::new("No delegated ACP workcells recorded for this persona.")
                        .size(theme::CAPTION_TEXT)
                        .color(p.muted_subtle()),
                )
                .wrap()
                .selectable(false),
            );
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn paint_persona_chapter_voice_now(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    stream: &StreamMonitorState,
    person: &PersonaNow,
    hue: Color32,
    tone: Color32,
    trace: Option<&stream::PersonaStreamTrace>,
    time: f64,
    focus: &mut Focus,
    actions: &mut Actions,
    p: theme::Palette,
    dark: bool,
) {
    let id = person.id.as_str();

    paint_persona_model_and_workcells_section(ui, view, person, hue, p);

    let active_tool = person.tool.as_deref().and_then(non_empty);
    let phase_detail = person.active_phase_detail.as_deref().and_then(non_empty);
    let tool_target = person.tool_target.as_deref().and_then(non_empty);
    let live_draft = person
        .live_draft
        .as_deref()
        .filter(|t| person.state.is_live() && !t.trim().is_empty());

    // When paused, the PAUSED reason card already lives cleanly in the pinned
    // top header above the tab strip. Only show a compact supplemental card here
    // if there are next steps, a distinct waiting/draft note, or the Live Dock link.
    let dock_action = live_dock_action_label(stream);
    let hero_stance = person
        .stance
        .as_deref()
        .and_then(non_empty)
        .filter(|q| !is_runtime_bookkeeping_quote(q));
    if matches!(person.state, NowState::Paused | NowState::Canceled) {
        let pause_ref = person.pause_reason.as_deref().map(str::trim).unwrap_or("");
        let distinct_waiting = person.waiting_on.as_deref().and_then(non_empty).filter(|w| {
            !w.eq_ignore_ascii_case(pause_ref) && !w.eq_ignore_ascii_case(person.doing.trim())
        });
        let distinct_draft = person.draft.as_deref().and_then(non_empty).filter(|d| {
            !is_runtime_bookkeeping_quote(d)
                && !d.eq_ignore_ascii_case(pause_ref)
                && !d.eq_ignore_ascii_case(person.doing.trim())
                && hero_stance.is_none_or(|st| !d.eq_ignore_ascii_case(st))
        });
        let next_step = person.next_step.as_deref().and_then(non_empty);
        let remaining_steps: Vec<&str> = person
            .remaining
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        let has_context = !remaining_steps.is_empty()
            || next_step.is_some()
            || distinct_waiting.is_some()
            || distinct_draft.is_some()
            || dock_action.is_some();
        if has_context {
            let meta = person
                .last_created
                .filter(|&ts| ts > 0)
                .map(|ts| format!("{} UTC", clock(ts)));
            section_with_meta(ui, "Next steps", meta.as_deref());
            editorial_card(ui, None, |ui| {
                if let Some(draft) = distinct_draft {
                    let draft_excerpt = document::excerpt(draft, 200);
                    ui.add(
                        egui::Label::new(
                            design::italic(format!("“{draft_excerpt}”"), 11.8_f32).color(p.muted),
                        )
                        .wrap(),
                    );
                }
                if let Some(wait) = distinct_waiting {
                    let wait_excerpt = document::excerpt(wait, 180);
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Waiting on · {wait_excerpt}"))
                                .size(11.5_f32)
                                .color(p.muted),
                        )
                        .wrap(),
                    );
                }
                if !remaining_steps.is_empty() {
                    if remaining_steps.len() <= 3 {
                        let list = remaining_steps
                            .iter()
                            .map(|s| format!("- {s}"))
                            .collect::<Vec<_>>()
                            .join("\n");
                        drawer_message_markdown(ui, &list, 11.8_f32);
                    } else {
                        let title = format!("Next steps ({})", remaining_steps.len());
                        egui::CollapsingHeader::new(
                            RichText::new(title)
                                .monospace()
                                .size(10.5_f32)
                                .color(p.muted),
                        )
                        .id_salt(("persona-next-steps", id, true))
                        .default_open(false)
                        .show(ui, |ui| {
                            let list = remaining_steps
                                .iter()
                                .map(|s| format!("- {s}"))
                                .collect::<Vec<_>>()
                                .join("\n");
                            drawer_message_markdown(ui, &list, 11.8_f32);
                        });
                    }
                } else if let Some(next) = next_step {
                    let next_excerpt = document::excerpt(next, 180);
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Next · {next_excerpt}"))
                                .size(11.5_f32)
                                .color(p.muted),
                        )
                        .wrap(),
                    );
                }
                if let Some((dock_label, dock_tip)) = dock_action {
                    ui.add_space(4.0_f32);
                    if compact_action_button(ui, dock_label, hue, true)
                        .on_hover_text(dock_tip)
                        .clicked()
                    {
                        actions.push(Action::OpenMindStream);
                    }
                }
            });
        }
    } else {
        // Doing Right Now — elapsed + throughput once in the section header metadata
        let doing_meta = if person.state.is_live() {
            let elapsed = stream::format_elapsed(person.call_started_at);
            let tp = stream::throughput_summary(person, trace);
            match (elapsed, tp) {
                (Some(el), Some(s)) => Some(format!("{el} · {s}")),
                (Some(el), None) => Some(el),
                (None, Some(s)) => Some(s),
                (None, None) => person
                    .last_created
                    .filter(|&ts| ts > 0)
                    .map(|ts| format!("{} UTC", clock(ts))),
            }
        } else {
            person
                .last_created
                .filter(|&ts| ts > 0)
                .map(|ts| format!("{} UTC", clock(ts)))
        };
        section_with_meta(ui, "Doing right now", doing_meta.as_deref());
        editorial_card(ui, Some(tone), |ui| {
            let doing_text = if !person.doing.trim().is_empty() {
                person.doing.as_str()
            } else if let Some(wait) =
                person.waiting_on.as_deref().filter(|s| !s.trim().is_empty())
            {
                wait
            } else if person.state == NowState::Retired {
                "Retired"
            } else {
                "Idle"
            };

            if person.state.is_live() {
                // 4-Stage Mind Phase Stepper
                stream::paint_phase_stepper(ui, person, hue, time, p, dark);
                ui.add_space(4.0_f32);

                // Live phase detail + live target cue (`✧ Stepping in` / `✎ → Room` / `✎ → You` / `✎ → <Peer>`)
                let is_stepping_in = phase_detail.is_some_and(|d| {
                    d.eq_ignore_ascii_case("Considering invitation")
                        || d.eq_ignore_ascii_case("Stepping in")
                }) || person.tool.as_deref() == Some("peer.respond");
                let is_social_work = person
                    .work
                    .as_deref()
                    .or(view.scope_work)
                    .and_then(|wid| view.model.work(wid))
                    .is_some_and(|w| w.is_social());
                let live_target_badge: Option<(String, Color32)> = if is_stepping_in {
                    Some(("✧ Stepping in".to_owned(), p.amber))
                } else if person
                    .live_reply
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                    || phase_detail.is_some_and(|d| {
                        d.eq_ignore_ascii_case("Composing")
                            || d.eq_ignore_ascii_case("Streaming response")
                    })
                {
                    if is_social_work {
                        Some(("✎ → Room".to_owned(), p.amber))
                    } else {
                        Some(("✎ → You".to_owned(), p.accent))
                    }
                } else if let Some(peer_tgt) =
                    person.live_peer_target.as_deref().and_then(non_empty)
                {
                    if peer_tgt.eq_ignore_ascii_case("user") {
                        Some(("✎ → You".to_owned(), p.accent))
                    } else if peer_tgt == "*" {
                        Some(("✎ → Room".to_owned(), p.amber))
                    } else {
                        Some((
                            format!("✎ → {}", clip(view.model.label(peer_tgt), 16)),
                            view.color(peer_tgt),
                        ))
                    }
                } else {
                    None
                };
                if phase_detail.is_some() || live_target_badge.is_some() || tool_target.is_some() {
                    let phase_tone = if person.tool_queued {
                        p.amber
                    } else if person.state == NowState::Acting {
                        TEAL
                    } else {
                        hue
                    };
                    if phase_detail.is_some() || live_target_badge.is_some() {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(5.0_f32, 2.0_f32);
                            if let Some(detail) = phase_detail {
                                let (dot_r, _) =
                                    ui.allocate_exact_size(vec2(7.0_f32, 7.0_f32), Sense::hover());
                                let dot_col = p.ink(phase_tone);
                                ui.painter().circle_filled(
                                    dot_r.center(),
                                    3.4_f32,
                                    dot_col.gamma_multiply(0.24_f32),
                                );
                                ui.painter().circle_filled(dot_r.center(), 2.0_f32, dot_col);
                                ui.add(
                                    egui::Label::new(
                                        design::semibold(detail, 12.0_f32).color(p.text),
                                    )
                                    .wrap(),
                                );
                            }
                            if let Some((ref badge_lbl, badge_tone)) = live_target_badge {
                                mini_mono_pill(ui, badge_lbl, badge_tone, 16.0_f32);
                            }
                        });
                    }
                    if let Some(target) = tool_target {
                        ui.add_space(3.0_f32);
                        let target_resp = egui::Frame::new()
                            .fill(p.field)
                            .stroke(Stroke::NONE)
                            .corner_radius(4)
                            .inner_margin(egui::Margin {
                                left: 9,
                                right: 7,
                                top: 3,
                                bottom: 3,
                            })
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                                    let tag =
                                        if person.tool_queued { "QUEUED" } else { "TARGET" };
                                    ui.label(
                                        design::mono_bold(tag, 9.5_f32).color(p.ink(phase_tone)),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(target)
                                                .monospace()
                                                .size(10.5_f32)
                                                .color(p.muted),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(target);
                                });
                            })
                            .response;
                        let tr = target_resp.rect;
                        let spine = egui::Rect::from_min_max(
                            pos2(tr.left() + 1.0_f32, tr.top() + 2.0_f32),
                            pos2(tr.left() + 3.0_f32, tr.bottom() - 2.0_f32),
                        );
                        ui.painter().rect_filled(
                            spine,
                            egui::CornerRadius::same(1),
                            p.ink(phase_tone),
                        );
                    }
                    ui.add_space(4.0_f32);
                }

                // 28-bar Real-Time Neural Cadence Waveform (bars only — KB/s lives once in header)
                let wave_w = ui.available_width().max(110.0_f32);
                stream::paint_cadence_wave_bars_only(
                    ui, trace, person, hue, time, wave_w, 20.0_f32, p, dark,
                );
                ui.add_space(6.0_f32);
            }

            let live_reasoning = person
                .live_reasoning
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let live_reply_text = person
                .live_reply
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let live_peer_text = person
                .live_peer_text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let live_speech: Option<(&str, Color32)> = if let Some(reply) = live_reply_text {
                Some((reply, hue))
            } else if let Some(peer_msg) = live_peer_text {
                let peer_col = person
                    .live_peer_target
                    .as_deref()
                    .and_then(non_empty)
                    .map(|tgt| {
                        if tgt == "*" {
                            p.amber
                        } else if tgt.eq_ignore_ascii_case("user") {
                            p.accent
                        } else {
                            view.color(tgt)
                        }
                    })
                    .unwrap_or(p.blue);
                Some((peer_msg, peer_col))
            } else {
                None
            };

            let live_speech = live_speech.or_else(|| {
                if person.call_stage == "workcell" {
                    live_draft.and_then(|d| {
                        let dup = live_reasoning.is_some_and(|r| r.trim() == d.trim());
                        (!dup).then_some((d, p.teal))
                    })
                } else {
                    None
                }
            });

            if live_reasoning.is_some() || live_speech.is_some() {
                if let Some(reasoning) = live_reasoning {
                    let well_fill = if dark { p.plinth } else { p.field };
                    let amethyst = p.purple;
                    let border_col = p
                        .border_for(amethyst)
                        .gamma_multiply(if dark { 0.65_f32 } else { 0.55_f32 });
                    let badge_ink = p.ink_on(amethyst, p.wash(amethyst));
                    let max_r_h = if live_speech.is_some() {
                        130.0_f32
                    } else {
                        220.0_f32
                    };
                    egui::Frame::new()
                        .fill(well_fill)
                        .stroke(Stroke::new(0.85_f32, border_col))
                        .corner_radius(7)
                        .inner_margin(egui::Margin::symmetric(9, 5))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 3.0_f32;
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                let (dot_r, _) = ui.allocate_exact_size(
                                    vec2(6.0_f32, 6.0_f32),
                                    Sense::hover(),
                                );
                                ui.painter()
                                    .circle_filled(dot_r.center(), 2.2_f32, badge_ink);
                                ui.label(
                                    design::mono_bold("THINKING", 9.5_f32).color(badge_ink),
                                );
                            });
                            let salt_id = egui::Id::new(("drawer-persona-live-reasoning", id));
                            let follow_id = ui.make_persistent_id(salt_id).with("follow");
                            let text_w = ui.available_width().max(60.0_f32);
                            let reasoning_col =
                                p.ink_on(amethyst, well_fill).gamma_multiply(0.86_f32);
                            let galley = egui::WidgetText::from(
                                design::italic(reasoning, 11.6_f32).color(reasoning_col),
                            )
                            .into_galley(
                                ui,
                                Some(egui::TextWrapMode::Wrap),
                                text_w,
                                egui::TextStyle::Body,
                            );
                            let content_h = galley.size().y;
                            let following_live = ui
                                .ctx()
                                .data(|d| d.get_temp::<bool>(follow_id))
                                .unwrap_or(true);
                            let target_offset = (content_h - max_r_h).max(0.0_f32);
                            let mut scroll = egui::ScrollArea::vertical()
                                .id_salt(salt_id)
                                .max_height(max_r_h)
                                .auto_shrink([false, true]);
                            if following_live && target_offset > 0.0_f32 {
                                scroll = scroll.vertical_scroll_offset(target_offset);
                            }
                            let scroll_out = scroll.show(ui, |ui| {
                                ui.set_width(text_w);
                                ui.add(egui::Label::new(galley));
                            });
                            let actual_max = (scroll_out.content_size.y
                                - scroll_out.inner_rect.height())
                            .max(0.0_f32);
                            let at_bottom = actual_max <= 0.5_f32
                                || scroll_out.state.offset.y
                                    >= actual_max - 2.0_f32.min(actual_max * 0.5_f32);
                            ui.ctx().data_mut(|d| d.insert_temp(follow_id, at_bottom));
                        });
                    if live_speech.is_some() {
                        ui.add_space(5.0_f32);
                    }
                }
                if let Some((speech, speech_hue)) = live_speech {
                    stream::paint_streaming_draft_well(
                        ui,
                        ("drawer-persona-live-speech", id),
                        speech,
                        person.draft_truncated,
                        speech_hue,
                        time,
                        0.0_f32,
                        if live_reasoning.is_some() {
                            240.0_f32
                        } else {
                            280.0_f32
                        },
                        p,
                        dark,
                    );
                }
            } else if let Some(full_draft) = live_draft {
                stream::paint_streaming_draft_well(
                    ui,
                    ("drawer-persona-live-draft", id),
                    full_draft,
                    person.draft_truncated,
                    hue,
                    time,
                    0.0_f32,
                    280.0_f32,
                    p,
                    dark,
                );
            } else {
                let redundant_doing = doing_text.is_empty()
                    || (person.state.is_live()
                        && phase_detail
                            .is_some_and(|d| d.eq_ignore_ascii_case(doing_text.trim())));
                if !redundant_doing {
                    drawer_message_markdown(ui, doing_text, 12.2_f32);
                }
                if let Some(draft) = person.draft.as_deref().filter(|d| {
                    let dt = d.trim();
                    !dt.is_empty()
                        && !is_runtime_bookkeeping_quote(dt)
                        && dt != doing_text.trim()
                        && dt != person.doing.trim()
                        && hero_stance.is_none_or(|st| !dt.eq_ignore_ascii_case(st))
                }) {
                    ui.add_space(4.0_f32);
                    let draft_excerpt = document::excerpt(draft.trim(), 220);
                    ui.add(
                        egui::Label::new(
                            design::italic(format!("“{draft_excerpt}”"), 11.8_f32).color(p.muted),
                        )
                        .wrap(),
                    );
                }
            }

            let show_tool_trail = active_tool.is_some()
                || ((person.state.is_live() || person.state == NowState::Ready)
                    && !person.recent_tools.is_empty());
            if show_tool_trail {
                let active_human = active_tool.map(humanize_tool_name);
                let recent_human: Vec<String> = person
                    .recent_tools
                    .iter()
                    .map(|t| humanize_tool_name(t))
                    .collect();
                ui.add_space(5.0_f32);
                stream::paint_tool_trail(ui, active_human.as_deref(), &recent_human, TEAL, p, dark);
            }
            if let Some(wait) = person.waiting_on.as_deref().filter(|w| {
                let wt = w.trim();
                !wt.is_empty() && wt != doing_text.trim() && wt != person.doing.trim()
            }) {
                ui.add_space(4.0_f32);
                let wait_excerpt = document::excerpt(wait, 180);
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("Waiting on · {wait_excerpt}"))
                            .size(11.5_f32)
                            .color(p.muted),
                    )
                    .wrap(),
                );
            }
            if let Some((dock_label, dock_tip)) = dock_action {
                ui.add_space(5.0_f32);
                if compact_action_button(ui, dock_label, hue, true)
                    .on_hover_text(dock_tip)
                    .clicked()
                {
                    actions.push(Action::OpenMindStream);
                }
            }
            let remaining_steps: Vec<&str> = person
                .remaining
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect();
            if !remaining_steps.is_empty() {
                ui.add_space(6.0_f32);
                if remaining_steps.len() <= 3 {
                    ui.label(
                        RichText::new("Next steps")
                            .monospace()
                            .size(10.0_f32)
                            .color(p.muted),
                    );
                    let list = remaining_steps
                        .iter()
                        .map(|s| format!("- {s}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    drawer_message_markdown(ui, &list, 11.8_f32);
                } else {
                    let stopped_or_idle = matches!(
                        person.state,
                        NowState::Stopped
                            | NowState::Idle
                            | NowState::Declined
                            | NowState::Departed
                            | NowState::Retired
                    );
                    let title = format!("Next steps ({})", remaining_steps.len());
                    egui::CollapsingHeader::new(
                        RichText::new(title)
                            .monospace()
                            .size(10.5_f32)
                            .color(p.muted),
                    )
                    .id_salt(("persona-next-steps", id, stopped_or_idle))
                    .default_open(false)
                    .show(ui, |ui| {
                        let list = remaining_steps
                            .iter()
                            .map(|s| format!("- {s}"))
                            .collect::<Vec<_>>()
                            .join("\n");
                        drawer_message_markdown(ui, &list, 11.8_f32);
                    });
                }
            } else if let Some(next) =
                person.next_step.as_deref().filter(|s| !s.trim().is_empty())
            {
                ui.add_space(4.0_f32);
                let next_excerpt = document::excerpt(next, 180);
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("Next · {next_excerpt}"))
                            .size(11.5_f32)
                            .color(p.muted),
                    )
                    .wrap(),
                );
            }
        });
    }

    // In-Place Last Response & Command Output (rendered markdown + terminal + ↻ Next turn)
    let painted_substantive =
        paint_persona_last_response_and_output(ui, view, person, hue, state, actions, p, dark);
    if !person.state.is_live() && !painted_substantive {
        paint_persona_idle_voice_fallback(ui, view, person, hue, focus, actions, p);
    }
}

fn paint_persona_idle_voice_fallback(
    ui: &mut Ui,
    view: &View,
    person: &PersonaNow,
    hue: Color32,
    focus: &mut Focus,
    actions: &mut Actions,
    p: theme::Palette,
) {
    let model = view.model;
    let eff_work = view.scope_work.or(person.work.as_deref());
    let hero_stance = person
        .stance
        .as_deref()
        .and_then(non_empty)
        .filter(|q| !is_runtime_bookkeeping_quote(q));
    let is_already_shown = |text: &str| {
        let t = text.trim();
        t.is_empty()
            || is_runtime_bookkeeping_quote(t)
            || hero_stance.is_some_and(|st| t.eq_ignore_ascii_case(st))
            || (!person.doing.trim().is_empty() && t.eq_ignore_ascii_case(person.doing.trim()))
            || person
                .waiting_on
                .as_deref()
                .map(str::trim)
                .is_some_and(|w| !w.is_empty() && t.eq_ignore_ascii_case(w))
    };

    let find_relay = |scoped_only: bool, outbound: bool| {
        view.flow
            .persona_relay_indices(&person.id)
            .iter()
            .rev()
            .filter_map(|&idx| view.flow.relays.get(idx))
            .filter(|r| !scoped_only || eff_work.is_none_or(|wid| r.work_id == wid))
            .filter(|r| {
                !r.is_self_loop
                    && !r.from_is_operator
                    && r.kind != FlowRelayKind::Command
                    && if outbound {
                        r.from_actor == person.id
                    } else {
                        r.from_actor != person.id && is_peer_exchange_relay(r, &person.id)
                    }
            })
            .find(|r| {
                let body = r
                    .full_body
                    .as_deref()
                    .and_then(non_empty)
                    .or_else(|| non_empty(&r.body_preview))
                    .or_else(|| non_empty(&r.headline));
                body.is_some_and(|b| !is_already_shown(b))
            })
    };
    let latest_relay = find_relay(true, true).or_else(|| find_relay(false, true));

    let find_dialogue = |scoped_only: bool| {
        model.recent_by_persona.get(&person.id).and_then(|seqs| {
            seqs.iter()
                .filter_map(|&seq| model.entry(seq))
                .filter(|e| !scoped_only || eff_work.is_none_or(|wid| e.work == wid))
                .filter(|e| {
                    e.actor == person.id && e.kind_group == EntryKind::Dialogue && !e.is_quiet()
                })
                .find(|e| {
                    let body = non_empty(&e.full_text).or_else(|| non_empty(&e.summary));
                    body.is_some_and(|b| !is_already_shown(b))
                })
        })
    };
    let latest_entry = find_dialogue(true).or_else(|| find_dialogue(false));

    enum VoiceSnippet<'a> {
        Relay(&'a FlowRelay, bool),
        Dialogue(&'a super::super::model::Entry),
    }
    let chosen_voice: Option<VoiceSnippet<'_>> = match (latest_relay, latest_entry) {
        (Some(r), Some(e)) => {
            if e.created > r.created {
                Some(VoiceSnippet::Dialogue(e))
            } else {
                Some(VoiceSnippet::Relay(r, true))
            }
        }
        (Some(r), None) => Some(VoiceSnippet::Relay(r, true)),
        (None, Some(e)) => Some(VoiceSnippet::Dialogue(e)),
        (None, None) => find_relay(true, false)
            .or_else(|| find_relay(false, false))
            .map(|r| VoiceSnippet::Relay(r, false)),
    };

    let mut painted_voice_chars = 0usize;
    if let Some(voice) = chosen_voice {
        match voice {
            VoiceSnippet::Relay(relay, is_outbound) => {
                let body_raw = relay
                    .full_body
                    .as_deref()
                    .and_then(non_empty)
                    .or_else(|| non_empty(&relay.body_preview))
                    .or_else(|| non_empty(&relay.headline))
                    .unwrap_or("");
                let (cleaned, had_noise) = sanitize_diagnostic_text(body_raw);
                let body_src = if had_noise && !cleaned.is_empty() {
                    cleaned.as_str()
                } else {
                    body_raw
                };
                let (excerpt, _) = preview_response_prose(body_src, 5, 320);
                if !excerpt.is_empty() {
                    painted_voice_chars = excerpt.chars().count();
                    let section_title = if is_outbound {
                        "Latest voice"
                    } else {
                        "Latest exchange"
                    };
                    let eyebrow = if is_outbound {
                        match relay.kind {
                            FlowRelayKind::Delivery => "LATEST DELIVERY NOTE",
                            FlowRelayKind::Review => "LATEST REVIEW",
                            _ => "LATEST MESSAGE",
                        }
                    } else {
                        "RECEIVED EXCHANGE"
                    };
                    let (dir_lbl, dir_tone) = if is_outbound {
                        let is_social = model.work(&relay.work_id).is_some_and(|w| w.is_social());
                        if is_social
                            && (matches!(relay.to, RelayTarget::Team(_))
                                || (relay.kind == FlowRelayKind::Message
                                    && relay.kind_badge.eq_ignore_ascii_case("reply")
                                    && matches!(relay.to, RelayTarget::User)))
                        {
                            ("→ Room".to_owned(), p.amber)
                        } else {
                            relay_target_badge(&relay.to, view, p)
                        }
                    } else {
                        (
                            format!("← {}", clip(model.label(&relay.from_actor), 16)),
                            view.color(&relay.from_actor),
                        )
                    };
                    let card_tone = if is_outbound { hue } else { dir_tone };
                    ui.add_space(12.0_f32);
                    egui::Sides::new()
                        .height(22.0_f32)
                        .spacing(6.0_f32)
                        .shrink_left()
                        .show(
                            ui,
                            |ui| {
                                design::quiet_section_label(ui, section_title);
                            },
                            |ui| {
                                if delta_pill_button(ui, "Flow ↗", p.blue, true, true)
                                    .on_hover_text("Inspect this exchange in Flow & Outputs")
                                    .clicked()
                                {
                                    actions.push(Action::InspectFlowRelay {
                                        relay_id: relay.id,
                                        expand: false,
                                    });
                                }
                            },
                        );
                    ui.add_space(4.0_f32);
                    editorial_card(ui, Some(card_tone), |ui| {
                        ui.spacing_mut().item_spacing.y = 5.0_f32;
                        egui::Sides::new()
                            .height(18.0_f32)
                            .spacing(6.0_f32)
                            .shrink_left()
                            .show(
                                ui,
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                                    ui.add(
                                        egui::Label::new(
                                            design::mono_bold(eyebrow, 9.5_f32)
                                                .color(p.ink(card_tone)),
                                        )
                                        .truncate(),
                                    );
                                    mini_mono_pill(ui, &dir_lbl, dir_tone, 16.0_f32);
                                },
                                |ui| {
                                    if relay.created > 0 {
                                        ui.label(
                                            RichText::new(format!("{} UTC", clock(relay.created)))
                                                .monospace()
                                                .size(9.5_f32)
                                                .color(p.muted),
                                        );
                                    }
                                },
                            );
                        drawer_message_markdown(ui, &excerpt, 12.0_f32);
                    });
                }
            }
            VoiceSnippet::Dialogue(entry) => {
                let body_raw = non_empty(&entry.full_text)
                    .or_else(|| non_empty(&entry.summary))
                    .unwrap_or("");
                let (cleaned, had_noise) = sanitize_diagnostic_text(body_raw);
                let body_src = if had_noise && !cleaned.is_empty() {
                    cleaned.as_str()
                } else {
                    body_raw
                };
                let (excerpt, _) = preview_response_prose(body_src, 5, 320);
                if !excerpt.is_empty() {
                    painted_voice_chars = excerpt.chars().count();
                    let is_social = model.work(&entry.work).is_some_and(|w| w.is_social());
                    let tgt = entry.target.trim();
                    let tgt_pill: Option<(String, Color32)> =
                        if tgt.is_empty() || tgt == entry.actor {
                            None
                        } else if tgt == "*"
                            || (is_social
                                && entry.kind == "reply"
                                && tgt.eq_ignore_ascii_case("user"))
                        {
                            Some(("→ Room".to_owned(), p.amber))
                        } else if tgt.eq_ignore_ascii_case("user") {
                            Some(("→ You".to_owned(), p.blue))
                        } else if model.persona(tgt).is_some() {
                            Some((
                                format!("→ {}", clip(model.label(tgt), 16)),
                                view.color(tgt),
                            ))
                        } else {
                            None
                        };
                    ui.add_space(12.0_f32);
                    egui::Sides::new()
                        .height(22.0_f32)
                        .spacing(6.0_f32)
                        .shrink_left()
                        .show(
                            ui,
                            |ui| {
                                design::quiet_section_label(ui, "Latest voice");
                            },
                            |ui| {
                                if secondary_link(ui, "Activity ↗")
                                    .on_hover_text("Open Activity board")
                                    .clicked()
                                {
                                    actions.push(Action::OpenTool(Tool::Activity));
                                }
                            },
                        );
                    ui.add_space(4.0_f32);
                    editorial_card(ui, Some(hue), |ui| {
                        ui.spacing_mut().item_spacing.y = 5.0_f32;
                        egui::Sides::new()
                            .height(18.0_f32)
                            .spacing(6.0_f32)
                            .shrink_left()
                            .show(
                                ui,
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                                    ui.add(
                                        egui::Label::new(
                                            design::mono_bold("LATEST VOICE", 9.5_f32)
                                                .color(p.ink(hue)),
                                        )
                                        .truncate(),
                                    );
                                    if let Some((ref lbl, col)) = tgt_pill {
                                        mini_mono_pill(ui, lbl, col, 16.0_f32);
                                    }
                                },
                                |ui| {
                                    if entry.created > 0 {
                                        ui.label(
                                            RichText::new(format!("{} UTC", clock(entry.created)))
                                                .monospace()
                                                .size(9.5_f32)
                                                .color(p.muted),
                                        );
                                    }
                                },
                            );
                        drawer_message_markdown(ui, &excerpt, 12.0_f32);
                    });
                }
            }
        }
    }

    if painted_voice_chars < 140 {
        let latest_delivery = person
            .deliveries
            .iter()
            .filter_map(|r| model.delivery(r).map(|d| (r.as_str(), d)))
            .max_by_key(|(_, d)| d.issued_seq.unwrap_or(-1))
            .map(|(r, _)| r);
        if let Some(del_ref) = latest_delivery {
            section(ui, "Latest delivery");
            delivery_card(ui, view, del_ref, focus, actions, false);
        } else if painted_voice_chars == 0 {
            let latest_outcome = person
                .outcomes
                .iter()
                .find(|r| model.outcome(r).is_some_and(|o| !outcome_is_withdrawn(o)))
                .map(String::as_str);
            if let Some(out_ref) = latest_outcome {
                section(ui, "Active outcome");
                outcome_row(ui, view, out_ref, focus, false, true);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_persona_chapter_work_deltas(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    delta_view: &mut StageDeltaView,
    person: &PersonaNow,
    hue: Color32,
    focus: &mut Focus,
    actions: &mut Actions,
    p: theme::Palette,
    dark: bool,
) {
    let model = view.model;
    let id = person.id.as_str();
    let eff_work = view.scope_work.or(person.work.as_deref());

    // In-Place Visual Delta Sequence (chronological filmstrip + preview-first inspector)
    paint_persona_visual_deltas(
        ui,
        person,
        eff_work,
        hue,
        state,
        ledger,
        delta_service,
        delta_view,
        actions,
        p,
        dark,
    );

    // Owned Outcomes & Deliveries (use calm social note when exclusively in Evening Tea with none)
    let owned_outcomes: Vec<&str> = person
        .outcomes
        .iter()
        .map(String::as_str)
        .filter(|r| model.outcome(r).is_some())
        .collect();
    let owned_deliveries: Vec<&str> = person
        .deliveries
        .iter()
        .map(String::as_str)
        .filter(|r| model.delivery(r).is_some())
        .collect();
    let persona_only_social = match eff_work {
        Some(wid) => model.work(wid).is_some_and(|w| w.is_social()),
        None => {
            !person.works.is_empty()
                && person
                    .works
                    .iter()
                    .all(|wid| model.work(wid).is_some_and(|w| w.is_social()))
        }
    };

    if persona_only_social
        && owned_outcomes.is_empty()
        && owned_deliveries.is_empty()
        && scoped_persona_revision_count(ledger, id, eff_work) == 0
    {
        section(ui, "Evening Tea");
        editorial_card(ui, None, |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Conversing in an Evening Tea room — no file changes or deliverables.",
                    )
                    .size(12.0_f32)
                    .color(p.muted),
                )
                .wrap(),
            );
        });
    } else {
        // Owned Outcomes
        section_with_meta(
            ui,
            "Owned outcomes",
            (!owned_outcomes.is_empty())
                .then(|| format!("{}", owned_outcomes.len()))
                .as_deref(),
        );
        if owned_outcomes.is_empty() {
            editorial_card(ui, None, |ui| {
                ui.label(
                    RichText::new("No owned outcomes yet.")
                        .size(12.0_f32)
                        .color(p.muted),
                );
            });
        } else {
            let truncate_outcomes =
                owned_outcomes.len() > 8 && state.show_all_outcomes_persona != id;
            let visible_outcomes = if truncate_outcomes {
                &owned_outcomes[..8]
            } else {
                owned_outcomes.as_slice()
            };
            for r in visible_outcomes {
                outcome_row(ui, view, r, focus, false, false);
            }
            if truncate_outcomes {
                let label = format!("Show all {} outcomes", owned_outcomes.len());
                if subtle_expand_button(ui, &label).clicked() {
                    state.show_all_outcomes_persona = id.to_owned();
                }
            }
        }

        // Deliveries
        section_with_meta(
            ui,
            "Deliveries",
            (!owned_deliveries.is_empty())
                .then(|| format!("{}", owned_deliveries.len()))
                .as_deref(),
        );
        if owned_deliveries.is_empty() {
            editorial_card(ui, None, |ui| {
                ui.label(
                    RichText::new("No deliveries yet.")
                        .size(12.0_f32)
                        .color(p.muted),
                );
            });
        } else {
            let truncate_deliveries =
                owned_deliveries.len() > 8 && state.show_all_deliveries_persona != id;
            let visible_deliveries = if truncate_deliveries {
                &owned_deliveries[..8]
            } else {
                owned_deliveries.as_slice()
            };
            for r in visible_deliveries {
                delivery_card(ui, view, r, focus, actions, false);
            }
            if truncate_deliveries {
                let label = format!("Show all {} deliveries", owned_deliveries.len());
                if subtle_expand_button(ui, &label).clicked() {
                    state.show_all_deliveries_persona = id.to_owned();
                }
            }
        }
    }

    // Also on (secondary works)
    if person.works.len() > 1 {
        section(ui, "Also on");
        ui.horizontal_wrapped(|ui| {
            for w in person
                .works
                .iter()
                .filter(|w| Some(w.as_str()) != person.work.as_deref())
            {
                work_chip(ui, model, w, focus);
            }
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_persona_chapter_mind_peers(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    person: &PersonaNow,
    hue: Color32,
    focus: &mut Focus,
    actions: &mut Actions,
    p: theme::Palette,
    dark: bool,
) {
    let id = person.id.as_str();

    // Living Mind (Character Radar + Bipolar Drives + VAD; stance voice line
    // already renders cleanly in the pinned Persona hero above the tab strip)
    let is_contextual = person.eval_basis == "Contextual";
    let (basis_label, basis_tone) = match person.eval_basis.as_str() {
        "Contextual" => ("Contextual appraisal", TEAL),
        "Baseline" => ("Baseline only", p.amber),
        _ => ("Pending", p.muted),
    };
    section(ui, "Living mind");
    editorial_card(ui, None, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0_f32, 3.0_f32);
            mono_badge(ui, basis_label, basis_tone);
            if person.epoch == 0 {
                paint_persona_epoch_badge(ui, 0, hue, p, dark);
            } else if person.epoch == 1 {
                mono_badge(ui, "Epoch 1", TEAL);
            } else {
                let epoch_tag = format!("Epoch {}", person.epoch);
                mono_badge(ui, &epoch_tag, p.amber);
            }
        });
        ui.add_space(6.0_f32);

        let vad_channels = person
            .vad_channels
            .or_else(|| person.vad.map(|[v, a, d]| [Some(v), Some(a), Some(d)]));
        let has_radar = !person.radar_live.is_empty() || !person.radar_base.is_empty();
        let has_drives = !person.top_drives.is_empty();
        let has_any_mind = has_radar || has_drives || vad_channels.is_some();

        if !has_any_mind {
            let msg = if person.epoch == 0 {
                "Unborn seed (E0) — compass has not been adopted yet. Open Character Lab to inspect Seed & Origin or Life & Bonds."
            } else if person.eval_basis == "Pending" {
                "Character appraisal pending — baseline not yet initialized."
            } else {
                "No character radar or drive telemetry recorded yet."
            };
            ui.add(
                egui::Label::new(RichText::new(msg).size(12.0_f32).color(p.muted)).wrap(),
            );
        }

        if has_radar || has_drives {
            let side_by_side = has_radar && has_drives && ui.available_width() >= 304.0_f32;
            if side_by_side {
                ui.horizontal(|ui| {
                    paint_compact_radar(
                        ui,
                        &person.radar_live,
                        &person.radar_base,
                        is_contextual,
                        hue,
                        p,
                    );
                    ui.add_space(6.0_f32);
                    ui.vertical(|ui| {
                        ui.set_width(ui.available_width().max(90.0_f32));
                        paint_top_drives(ui, person, hue, p);
                    });
                });
            } else {
                if has_radar {
                    ui.horizontal(|ui| {
                        paint_compact_radar(
                            ui,
                            &person.radar_live,
                            &person.radar_base,
                            is_contextual,
                            hue,
                            p,
                        );
                    });
                }
                if has_radar && has_drives {
                    ui.add_space(6.0_f32);
                }
                if has_drives {
                    paint_top_drives(ui, person, hue, p);
                }
            }
        }

        if let Some(channels) = vad_channels {
            if has_radar || has_drives {
                hairline_divider(ui);
            }
            paint_vad_strip(ui, channels, hue, p);
            if let Some(caption) = vad_trim_caption(Some(channels), is_contextual) {
                ui.add_space(3.0_f32);
                ui.label(
                    RichText::new(caption)
                        .monospace()
                        .size(9.5_f32)
                        .color(p.muted_subtle()),
                );
            }
        } else if !is_contextual && (has_radar || has_drives) {
            hairline_divider(ui);
            ui.label(
                RichText::new("Resting trim (unobserved)")
                    .monospace()
                    .size(9.5_f32)
                    .color(p.muted_subtle()),
            );
        }

        // Single crisp hairline maturity line: proof rung / open questions / Homeostasis RFCs.
        let cached_proof = super::super::super::character::peek_cached_canonical_proof(
            ui.ctx(),
            view.root,
            id,
            person.epoch,
        );
        let proof_cue: Option<(String, bool)> = cached_proof
            .as_ref()
            .filter(|_| person.epoch > 1)
            .map(|pr| (pr.stage_summary(person.epoch), pr.has_failure()))
            .or_else(|| {
                person
                    .proof_badge
                    .as_ref()
                    .map(|lbl| (lbl.clone(), person.proof_regressed))
            });
        if proof_cue.is_some()
            || person.open_dev_questions > 0
            || person.homeostasis_rfc_count > 0
        {
            hairline_divider(ui);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0_f32, 2.0_f32);
                let mut drew_any = false;
                if let Some((ref cue_lbl, regressed)) = proof_cue {
                    let tone = if regressed {
                        CORAL
                    } else if cue_lbl.starts_with('R') {
                        TEAL
                    } else {
                        p.amber
                    };
                    if ui
                        .add(
                            egui::Button::new(
                                design::mono_bold(cue_lbl.as_str(), 10.0_f32).color(p.ink(tone)),
                            )
                            .frame(false),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Open Six-Rung Proof Staircase in Character Lab")
                        .clicked()
                    {
                        actions.push(Action::OpenTool(Tool::Character));
                    }
                    drew_any = true;
                }
                if person.open_dev_questions > 0 {
                    if drew_any {
                        ui.label(RichText::new("·").size(10.0_f32).color(p.muted));
                    }
                    let q_lbl = if person.open_dev_questions == 1 {
                        "1 open Q".to_owned()
                    } else {
                        format!("{} open Qs", person.open_dev_questions)
                    };
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(q_lbl)
                                    .monospace()
                                    .size(10.0_f32)
                                    .color(p.muted),
                            )
                            .frame(false),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Inspect open development questions in Character Lab")
                        .clicked()
                    {
                        actions.push(Action::OpenTool(Tool::Character));
                    }
                    drew_any = true;
                }
                if person.homeostasis_rfc_count > 0 {
                    if drew_any {
                        ui.label(RichText::new("·").size(10.0_f32).color(p.muted));
                    }
                    let rfc_lbl = if person.homeostasis_rfc_count == 1 {
                        "1 RFC".to_owned()
                    } else {
                        format!("{} RFCs", person.homeostasis_rfc_count)
                    };
                    if ui
                        .add(
                            egui::Button::new(
                                design::mono_bold(rfc_lbl, 10.0_f32).color(p.ink(p.amber)),
                            )
                            .frame(false),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Inspect Homeostasis organ evolution RFCs in Character Lab")
                        .clicked()
                    {
                        actions.push(Action::OpenTool(Tool::Character));
                    }
                }
            });
        }

        hairline_divider(ui);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(8.0_f32, 3.0_f32);
            if secondary_link(ui, "Character Lab ↗").clicked() {
                actions.push(Action::OpenTool(Tool::Character));
            }
            ui.label(RichText::new("·").color(p.muted));
            if secondary_link(ui, "Profile ↗").clicked() {
                actions.push(Action::OpenTool(Tool::Profile));
            }
        });
    });

    // Passed With Peers (directional peer relay ledger + deduplicated directional filter)
    let displayed_relays =
        paint_persona_passed_with_peers(ui, view, person, hue, state, focus, actions, p, dark);

    // Recent Activity (last 25 non-quiet events, excluding relays already displayed above)
    let eff_work = view.scope_work.or(person.work.as_deref());
    let show_all_passes = state.show_all_passes_persona.as_deref() == Some(id);
    let pass_filter = state.pass_filter;
    let activity_cache_hit = state.persona_activity_cache.as_ref().is_some_and(|c| {
        c.timeline_gen == view.model.timeline_generation
            && c.timeline_len == view.model.timeline.len()
            && c.flow_gen == view.flow.generation
            && c.persona_id == id
            && c.scope_work.as_deref() == eff_work
            && c.pass_filter == pass_filter
            && c.show_all_passes == show_all_passes
    });
    if !activity_cache_hit {
        let mut shown_relay_seqs: HashSet<i64> = HashSet::new();
        if displayed_relays > 0 {
            let peer_scope = view.scope_work;
            let persona_relays = view.flow.persona_relay_indices(id);
            let mut taken = 0usize;
            for &r_idx in persona_relays.iter().rev() {
                let Some(relay) = view.flow.relays.get(r_idx) else {
                    continue;
                };
                if peer_scope.is_some_and(|wid| relay.work_id != wid)
                    || !is_peer_exchange_relay(relay, id)
                {
                    continue;
                }
                let matches_filter = match pass_filter {
                    DrawerPassFilter::All => true,
                    DrawerPassFilter::Sent => !relay.is_self_loop && relay.from_actor == id,
                    DrawerPassFilter::Recv => !relay.is_self_loop && relay.from_actor != id,
                    DrawerPassFilter::SelfLoop => relay.is_self_loop,
                };
                if !matches_filter {
                    continue;
                }
                if let Some(seq) = relay.seq {
                    shown_relay_seqs.insert(seq);
                }
                taken += 1;
                if !show_all_passes && taken >= 5 {
                    break;
                }
            }
        }
        let mut raw_indices: Vec<usize> = view
            .model
            .recent_by_persona
            .get(id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .filter(|&&seq| !shown_relay_seqs.contains(&seq))
            .filter_map(|&seq| view.model.entry(seq))
            .filter(|e| !e.is_quiet() && eff_work.is_none_or(|wid| e.work == wid))
            .take(50)
            .filter_map(|e| timeline_entry_index(view.model, e))
            .collect();
        if raw_indices.is_empty() {
            if let Some(wid) = eff_work {
                let is_accepted_member = view
                    .model
                    .work(wid)
                    .is_some_and(|w| w.members.iter().any(|m| m == id));
                raw_indices = view
                    .model
                    .recent_by_work
                    .get(wid)
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
                    .iter()
                    .filter(|&&seq| !shown_relay_seqs.contains(&seq))
                    .filter_map(|&seq| view.model.entry(seq))
                    .filter(|e| {
                        !e.is_quiet()
                            && (e.actor == id
                                || e.target == id
                                || (is_accepted_member
                                    && e.kind == "user_message"
                                    && e.target == "*")
                                || e.links
                                    .iter()
                                    .any(|l| matches!(l, Node::Persona(pid) if pid == id)))
                    })
                    .take(50)
                    .filter_map(|e| timeline_entry_index(view.model, e))
                    .collect();
            }
        }
        let indices = dedup_timeline_indices(view.model, raw_indices, 25);
        state.persona_activity_cache = Some(PersonaActivityCache {
            timeline_gen: view.model.timeline_generation,
            timeline_len: view.model.timeline.len(),
            flow_gen: view.flow.generation,
            persona_id: id.to_owned(),
            scope_work: eff_work.map(str::to_owned),
            pass_filter,
            show_all_passes,
            indices,
        });
    }
    let recent_indices = state
        .persona_activity_cache
        .as_ref()
        .map_or(&[][..], |c| c.indices.as_slice());
    let has_recent = recent_indices
        .iter()
        .any(|&i| i < view.model.timeline.len());
    if has_recent || displayed_relays == 0 {
        section(ui, "Recent activity");
        timeline_list(ui, view, recent_indices, focus);
    }
}

pub(super) fn mini_mono_pill(ui: &mut Ui, text: &str, tone: Color32, max_h: f32) -> egui::Response {
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let fill = dual_wash(p, dark, tone);
    let border = dual_border(p, dark, tone);
    let ink = p.ink_on(tone, fill);
    let rich = design::mono_bold(text, 9.5_f32).color(ink);
    let budget_w = if ui.layout().main_wrap() {
        ui.max_rect()
            .width()
            .min(ui.clip_rect().width())
            .max(38.0_f32)
    } else {
        ui.available_width()
            .min((ui.clip_rect().right() - ui.cursor().left()).max(38.0_f32))
            .max(38.0_f32)
    };
    let max_w = (budget_w - 10.0_f32).max(24.0_f32);
    let galley = egui::WidgetText::from(rich).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        max_w,
        egui::FontSelection::Default,
    );
    let size = vec2(
        (galley.size().x + 9.0_f32).ceil(),
        (galley.size().y + 3.0_f32).ceil().min(max_h),
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect(
        rect,
        4,
        fill,
        Stroke::new(0.75_f32, border),
        egui::StrokeKind::Inside,
    );
    ui.painter().galley(
        pos2(rect.left() + 4.5_f32, rect.center().y - galley.size().y * 0.5_f32),
        galley,
        ink,
    );
    resp
}

fn micro_toggle_pill(
    ui: &mut Ui,
    label: &str,
    active: bool,
    tone: Color32,
    tint_inactive: bool,
) -> egui::Response {
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let (fill, ink) = if active {
        let f = dual_wash(p, dark, tone);
        (f, p.ink_on(tone, f))
    } else if tint_inactive {
        (Color32::TRANSPARENT, p.ink(tone))
    } else {
        (Color32::TRANSPARENT, p.muted)
    };
    let rt = if active || tint_inactive {
        design::mono_bold(label, 9.5_f32).color(ink)
    } else {
        RichText::new(label).monospace().size(9.5_f32).color(ink)
    };
    let btn = egui::Button::new(rt)
        .fill(fill)
        .stroke(Stroke::NONE)
        .corner_radius(4)
        .min_size(vec2(0.0_f32, 18.0_f32))
        .wrap_mode(egui::TextWrapMode::Extend);
    ui.scope(|ui| {
        ui.spacing_mut().button_padding = vec2(5.5_f32, 1.5_f32);
        ui.spacing_mut().interact_size = vec2(0.0_f32, 18.0_f32);
        ui.add(btn)
    })
    .inner
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub(super) fn relay_target_badge(target: &RelayTarget, view: &View, p: theme::Palette) -> (String, Color32) {
    match target {
        RelayTarget::Peer(pid) => (
            format!("→ {}", clip(view.model.label(pid), 16)),
            view.color(pid),
        ),
        RelayTarget::SelfLoop { streak, .. } => {
            if *streak > 1 {
                (format!("↻ Self ×{streak}"), p.amber)
            } else {
                ("↻ Self".to_owned(), p.amber)
            }
        }
        RelayTarget::User => ("→ You".to_owned(), p.blue),
        RelayTarget::Team(scope) => {
            let trimmed = scope.trim();
            if trimmed.is_empty() || trimmed == "*" || trimmed.starts_with("work-") {
                ("→ Team".to_owned(), TEAL)
            } else {
                (format!("→ Team ({})", clip(trimmed, 12)), TEAL)
            }
        }
        RelayTarget::Operator(name) => {
            let clean = name.strip_prefix("operator:").unwrap_or(name).trim();
            if clean.is_empty() || clean.eq_ignore_ascii_case("user") {
                ("→ You".to_owned(), p.blue)
            } else {
                (format!("→ {}", clip(clean, 14)), p.blue)
            }
        }
        RelayTarget::Workcell(label) => (format!("→ {}", clip(label, 14)), TEAL),
        RelayTarget::Runtime => ("→ Runtime".to_owned(), p.muted),
    }
}

pub(super) fn relay_kind_badge(relay: &FlowRelay, p: theme::Palette) -> (String, Color32) {
    let raw = relay.kind_badge.trim();
    let lower = raw.to_ascii_lowercase();
    let verdict_lower = relay
        .verdict
        .as_deref()
        .map(|v| v.trim().to_ascii_lowercase());

    match relay.kind {
        FlowRelayKind::Handoff => match lower.as_str() {
            "invite" => ("INVITE".to_owned(), p.amber),
            "joined" => ("JOINED".to_owned(), p.green),
            "declined" => (
                "DECLINED".to_owned(),
                if relay.problem { p.coral } else { p.muted },
            ),
            "proposal" => ("PROPOSAL".to_owned(), p.blue),
            "handoff ✓" => ("HANDOFF ✓".to_owned(), p.green),
            "handoff ✗" => ("HANDOFF ✗".to_owned(), p.coral),
            "human req" | "req packet" | "amended" => (raw.to_ascii_uppercase(), p.amber),
            "resumed" => ("RESUMED".to_owned(), TEAL),
            "" => (
                "HANDOFF".to_owned(),
                if relay.problem { p.coral } else { p.blue },
            ),
            _ => (
                raw.to_ascii_uppercase(),
                if relay.problem { p.coral } else { p.blue },
            ),
        },
        FlowRelayKind::Agreement => match lower.as_str() {
            "endorsed" => ("ENDORSED".to_owned(), p.green),
            "dissented" => ("DISSENTED".to_owned(), p.coral),
            "withdrew" => ("WITHDREW".to_owned(), p.muted),
            "agreement" | "proposal" => ("PROPOSAL".to_owned(), Color32::from_rgb(142, 152, 232)),
            "" => (
                "AGREE".to_owned(),
                if relay.problem {
                    p.coral
                } else {
                    Color32::from_rgb(142, 152, 232)
                },
            ),
            _ => (
                raw.to_ascii_uppercase(),
                if relay.problem {
                    p.coral
                } else {
                    Color32::from_rgb(142, 152, 232)
                },
            ),
        },
        FlowRelayKind::Review => {
            if matches!(verdict_lower.as_deref(), Some("inconclusive")) || lower == "inconclusive" {
                ("INCONCLUSIVE".to_owned(), p.amber)
            } else if matches!(verdict_lower.as_deref(), Some("concern"))
                || lower == "concern"
                || lower == "concern !"
            {
                ("CONCERN !".to_owned(), p.coral)
            } else if lower.starts_with("review") {
                if relay.problem {
                    ("CONCERN !".to_owned(), p.coral)
                } else {
                    ("REVIEW ✓".to_owned(), p.green)
                }
            } else if !raw.is_empty() {
                (
                    raw.to_ascii_uppercase(),
                    if relay.problem { p.coral } else { p.green },
                )
            } else if relay.problem {
                ("CONCERN !".to_owned(), p.coral)
            } else {
                ("REVIEW ✓".to_owned(), p.green)
            }
        }
        FlowRelayKind::Message => {
            let lbl = match lower.as_str() {
                "" | "message" => "MSG".to_owned(),
                _ => raw.to_ascii_uppercase(),
            };
            (lbl, if relay.problem { p.coral } else { TEAL })
        }
        FlowRelayKind::FileHandoff => {
            let lbl = match lower.as_str() {
                "" | "file" | "sharedinmessage" => "FILE".to_owned(),
                "stagedforrun" => "STAGED".to_owned(),
                _ => raw.to_ascii_uppercase(),
            };
            (lbl, if relay.problem { p.coral } else { p.amber })
        }
        FlowRelayKind::Command => (
            "CMD".to_owned(),
            if relay.problem { p.coral } else { p.green },
        ),
        FlowRelayKind::Delivery => (
            "DELIV".to_owned(),
            if relay.problem { p.coral } else { p.purple },
        ),
        FlowRelayKind::Workcell => {
            let lbl = match lower.as_str() {
                "consult" | "consultation" => "CONSULT".to_owned(),
                "" => "WORKCELL".to_owned(),
                _ => raw.to_ascii_uppercase(),
            };
            (lbl, if relay.problem { p.coral } else { TEAL })
        }
    }
}

fn paint_next_turn_callout(ui: &mut Ui, rx: &NextTurnReaction, p: theme::Palette, dark: bool) {
    let strip_fill = p
        .canvas
        .lerp_to_gamma(p.amber, if dark { 0.10_f32 } else { 0.055_f32 });
    let amber_ink = p.ink_on(p.amber, strip_fill);

    let turn_prefix = if rx.turn_no > 0 {
        format!("↻ Consumed in Turn #{}", rx.turn_no)
    } else {
        "↻ Consumed in next turn".to_owned()
    };
    let status_part = non_empty(&rx.work_status)
        .map(|st| {
            let label = stream::humanize_work_status(st);
            if label.contains('_') {
                format!(" · [{}]", label.replace('_', " "))
            } else {
                format!(" · [{label}]")
            }
        })
        .unwrap_or_default();
    let reason = non_empty(&rx.work_reason)
        .or_else(|| non_empty(&rx.continuation_detail))
        .unwrap_or("");

    let header_txt = format!("{turn_prefix}{status_part}");

    let frame_resp = egui::Frame::new()
        .fill(strip_fill)
        .stroke(Stroke::NONE)
        .corner_radius(5)
        .inner_margin(egui::Margin {
            left: 10,
            right: 8,
            top: 5,
            bottom: 5,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 2.0_f32;
            ui.add(
                egui::Label::new(design::mono_bold(&header_txt, 9.8_f32).color(amber_ink))
                    .wrap()
                    .selectable(true),
            );
            if !reason.is_empty() {
                drawer_message_markdown(ui, reason, 11.2_f32);
            }
        })
        .response;

    let r = frame_resp.rect;
    let spine = egui::Rect::from_min_max(
        pos2(r.left() + 1.0_f32, r.top() + 3.0_f32),
        pos2(r.left() + 3.5_f32, r.bottom() - 3.0_f32),
    );
    ui.painter()
        .rect_filled(spine, egui::CornerRadius::same(1), amber_ink);

    if !rx.next_tools.is_empty() || rx.accepted_at > 0 {
        frame_resp.on_hover_ui(|ui| {
            if rx.accepted_at > 0 {
                ui.label(format!("Accepted at {} UTC", clock(rx.accepted_at)));
            }
            if !rx.next_tools.is_empty() {
                ui.label(format!("Next tools: {}", rx.next_tools.join(" › ")));
            }
        });
    }
}

/// Slice terminal text cleanly at whole-line boundaries for compact preview
/// without creating a nested scroll container or clipping mid-line.
fn preview_terminal_lines(text: &str, max_lines: usize, max_chars: usize) -> (String, usize) {
    let trimmed = text.trim_end();
    if trimmed.is_empty() {
        return (String::new(), 0);
    }
    let all_lines: Vec<&str> = trimmed.lines().collect();
    let total = all_lines.len();
    let mut out = String::new();
    let mut kept = 0usize;
    let mut chars = 0usize;
    for line in &all_lines {
        if kept >= max_lines {
            break;
        }
        let line_chars = line.chars().count();
        if kept > 0 && chars + 1 + line_chars > max_chars {
            break;
        }
        if kept > 0 {
            out.push('\n');
            chars += 1;
        }
        if chars + line_chars > max_chars {
            let room = max_chars.saturating_sub(chars).max(24);
            let cut: String = line.chars().take(room).collect();
            out.push_str(cut.trim_end());
            out.push('…');
            kept += 1;
            break;
        }
        out.push_str(line);
        chars += line_chars;
        kept += 1;
    }
    (out, total.saturating_sub(kept))
}

/// Clean bounded prose preview for `LAST RESPONSE` so compact mode never slices
/// the tops or bottoms of wrapped lines at a hard pixel boundary.
fn preview_response_prose(text: &str, max_lines: usize, max_chars: usize) -> (String, bool) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return (String::new(), false);
    }
    let mut out = String::new();
    let mut char_count = 0usize;
    let mut truncated = false;
    for (line_count, raw_line) in trimmed.lines().enumerate() {
        if line_count >= max_lines {
            truncated = true;
            break;
        }
        if line_count > 0 {
            out.push('\n');
            char_count += 1;
        }
        let line_chars = raw_line.chars().count();
        if char_count + line_chars > max_chars {
            let room = max_chars.saturating_sub(char_count);
            if room >= 12 {
                let mut cut: String = raw_line.chars().take(room).collect();
                if let Some(sp) = cut.rfind(char::is_whitespace) {
                    if sp >= cut.len() / 2 {
                        cut.truncate(sp);
                    }
                }
                out.push_str(cut.trim_end());
                out.push('…');
            } else if !out.ends_with('…') {
                out.push('…');
            }
            truncated = true;
            break;
        }
        out.push_str(raw_line);
        char_count += line_chars;
    }
    (out, truncated)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_command_terminal_card(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    id_scope: &str,
    cmd: &CommandRunSummary,
    stepper: Option<(usize, usize)>,
    actions: &mut Actions,
    p: theme::Palette,
    dark: bool,
) -> Option<usize> {
    let term_fill = if dark { p.plinth } else { p.field };
    let stripe_tone = if cmd.is_live {
        TEAL
    } else if cmd.problem || !cmd.success {
        CORAL
    } else {
        theme::GREEN
    };
    let status_badge = if cmd.is_live {
        "RUN".to_owned()
    } else if cmd.timed_out {
        "TIMEOUT".to_owned()
    } else if cmd.cancelled {
        "CANCEL".to_owned()
    } else if let Some(code) = cmd.exit_code {
        if code == 0 && !cmd.problem {
            "✓ 0".to_owned()
        } else {
            format!("✗ {code}")
        }
    } else if cmd.problem || !cmd.success {
        "✗ ERR".to_owned()
    } else {
        "✓ OK".to_owned()
    };

    let prog = non_empty(&cmd.program)
        .or_else(|| non_empty(&cmd.tool))
        .or_else(|| non_empty(&cmd.command_line))
        .unwrap_or("command");
    let cmd_line = cmd.command_line.trim();
    let elapsed_txt = format_elapsed_ms(cmd.elapsed_ms).or_else(|| {
        (cmd.created > 0).then(|| clock(cmd.created))
    });

    // Lazy full stream hydration (zero blank flash — falls back to preview immediately)
    let detail_key = cmd.detail_key();
    let has_stream_objects = cmd.stdout_object.is_some()
        || cmd.stderr_object.is_some()
        || !cmd.receipt_digest.is_empty();
    let wants_hydration = has_stream_objects
        && (state.cmd_expanded
            || (!cmd.stdout_complete && cmd.stdout_object.is_some())
            || (!cmd.stderr_complete && cmd.stderr_object.is_some()));
    let cached_detail = view.flow_details.peek(&detail_key);
    let detail_loading = view.flow_details.is_loading(&detail_key);
    if wants_hydration && cached_detail.is_none() && !detail_loading {
        actions.push(Action::RequestFlowDetail(detail_key.clone()));
    }

    let (
        hydrated_cmd_line,
        stdout_text,
        stdout_bytes,
        stdout_truncated,
        stderr_text,
        stderr_bytes,
        stderr_truncated,
    ) = match cached_detail.map(Arc::as_ref) {
        Some(FlowDetail::CommandStreams {
            full_command_line,
            stdout_text,
            stdout_total_bytes,
            stdout_truncated,
            stderr_text,
            stderr_total_bytes,
            stderr_truncated,
            ..
        }) => (
            non_empty(full_command_line).unwrap_or(cmd_line),
            if stdout_text.is_empty() && !cmd.stdout_preview.is_empty() {
                cmd.stdout_preview.as_str()
            } else {
                stdout_text.as_str()
            },
            (*stdout_total_bytes).max(cmd.stdout_bytes),
            *stdout_truncated,
            if stderr_text.is_empty() && !cmd.stderr_preview.is_empty() {
                cmd.stderr_preview.as_str()
            } else {
                stderr_text.as_str()
            },
            (*stderr_total_bytes).max(cmd.stderr_bytes),
            *stderr_truncated,
        ),
        _ => (
            cmd_line,
            cmd.stdout_preview.as_str(),
            cmd.stdout_bytes,
            !cmd.stdout_complete,
            cmd.stderr_preview.as_str(),
            cmd.stderr_bytes,
            !cmd.stderr_complete,
        ),
    };

    let mut next_step_idx: Option<usize> = None;

    let frame = egui::Frame::new()
        .fill(term_fill)
        .stroke(Stroke::new(0.9_f32, p.border))
        .corner_radius(7)
        .inner_margin(egui::Margin {
            left: 11,
            right: 9,
            top: 7,
            bottom: 7,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 4.0_f32;

            // Header: `$ <program>` left; `[✓ 0]` + elapsed right
            egui::Sides::new()
                .height(18.0_f32)
                .spacing(6.0_f32)
                .shrink_left()
                .show(
                    ui,
                    |ui| {
                        let tip_cmd = non_empty(hydrated_cmd_line).unwrap_or(prog);
                        ui.add(
                            egui::Label::new(
                                design::mono_bold(format!("$ {prog}"), 10.5_f32).color(p.text),
                            )
                            .truncate(),
                        )
                        .on_hover_ui(|ui| {
                            if let Some(cwd) = non_empty(&cmd.working_directory) {
                                ui.label(format!("$ {tip_cmd}\ncwd: {cwd}"));
                            } else if let Some(mode) = non_empty(&cmd.directory_mode) {
                                ui.label(format!("$ {tip_cmd}\ncwd: {mode}"));
                            } else {
                                ui.label(format!("$ {tip_cmd}"));
                            }
                        });
                    },
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 5.0_f32;
                        // Right-to-left order: elapsed rightmost, status badge to its left
                        if let Some(el) = elapsed_txt.as_deref() {
                            ui.label(
                                RichText::new(el)
                                    .monospace()
                                    .size(9.5_f32)
                                    .color(p.muted),
                            );
                        }
                        mini_mono_pill(ui, &status_badge, stripe_tone, 16.0_f32);
                    },
                );

            // Args / full command line (when distinct from program name)
            if !hydrated_cmd_line.is_empty() && hydrated_cmd_line != prog {
                ui.add(
                    egui::Label::new(
                        RichText::new(hydrated_cmd_line)
                            .monospace()
                            .size(9.8_f32)
                            .color(p.muted),
                    )
                    .truncate(),
                )
                .on_hover_text(hydrated_cmd_line);
            }

            // Stream toggle bar (`All · stdout (X B) · stderr (Y B)` | `Copy` `Expand`)
            let avail_w = ui.available_width();
            let compact_tabs = avail_w < 360.0_f32;
            let stdout_lbl = if compact_tabs {
                format!("out {}", format_bytes(stdout_bytes))
            } else {
                format!("stdout ({})", format_bytes(stdout_bytes))
            };
            let stderr_lbl = if compact_tabs {
                format!("err {}", format_bytes(stderr_bytes))
            } else {
                format!("stderr ({})", format_bytes(stderr_bytes))
            };
            let mut copy_clicked = false;
            let mut toggle_expand = false;
            let cmd_expanded = state.cmd_expanded;

            egui::Sides::new()
                .height(20.0_f32)
                .spacing(4.0_f32)
                .shrink_left()
                .show(
                    ui,
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0_f32;
                        if micro_toggle_pill(
                            ui,
                            "All",
                            state.cmd_stream_tab == DrawerOutputStreamTab::All,
                            p.blue,
                            false,
                        )
                        .on_hover_text("Show combined stdout and stderr")
                        .clicked()
                        {
                            state.cmd_stream_tab = DrawerOutputStreamTab::All;
                        }
                        if micro_toggle_pill(
                            ui,
                            &stdout_lbl,
                            state.cmd_stream_tab == DrawerOutputStreamTab::Stdout,
                            TEAL,
                            false,
                        )
                        .on_hover_ui(|ui| {
                            ui.label(format!("stdout ({})", format_bytes(stdout_bytes)));
                        })
                        .clicked()
                        {
                            state.cmd_stream_tab = DrawerOutputStreamTab::Stdout;
                        }
                        let has_err = stderr_bytes > 0 || !stderr_text.trim().is_empty();
                        if micro_toggle_pill(
                            ui,
                            &stderr_lbl,
                            state.cmd_stream_tab == DrawerOutputStreamTab::Stderr,
                            if has_err { CORAL } else { p.muted },
                            has_err,
                        )
                        .on_hover_ui(|ui| {
                            ui.label(format!("stderr ({})", format_bytes(stderr_bytes)));
                        })
                        .clicked()
                        {
                            state.cmd_stream_tab = DrawerOutputStreamTab::Stderr;
                        }
                    },
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0_f32;
                        // Right-to-left order: Expand/Compact rightmost, Copy to its left
                        let exp_lbl = if cmd_expanded { "Compact" } else { "Expand" };
                        if micro_toggle_pill(ui, exp_lbl, cmd_expanded, p.blue, false)
                            .on_hover_text(if cmd_expanded {
                                "Collapse terminal output well"
                            } else {
                                "Expand terminal output and load full stream"
                            })
                            .clicked()
                        {
                            toggle_expand = true;
                        }
                        if micro_toggle_pill(ui, "Copy", false, p.muted, false)
                            .on_hover_text("Copy visible command output to clipboard")
                            .clicked()
                        {
                            copy_clicked = true;
                        }
                    },
                );

            if toggle_expand {
                state.cmd_expanded = !state.cmd_expanded;
            }
            if copy_clicked {
                let payload = match state.cmd_stream_tab {
                    DrawerOutputStreamTab::Stdout => stdout_text.to_owned(),
                    DrawerOutputStreamTab::Stderr => stderr_text.to_owned(),
                    DrawerOutputStreamTab::All => {
                        let mut parts = Vec::new();
                        if !hydrated_cmd_line.is_empty() {
                            parts.push(format!("$ {hydrated_cmd_line}"));
                        }
                        if let Some(err) = cmd.error.as_deref().and_then(non_empty) {
                            parts.push(format!("error: {err}"));
                        }
                        if !stdout_text.trim().is_empty() {
                            parts.push(stdout_text.trim_end().to_owned());
                        }
                        if !stderr_text.trim().is_empty() {
                            parts.push(format!("[stderr]\n{}", stderr_text.trim_end()));
                        }
                        parts.join("\n")
                    }
                };
                ui.ctx().copy_text(payload);
            }

            // Monospace output well: compact mode renders whole bounded lines
            // directly (no nested vertical ScrollArea stealing mouse-wheel scroll
            // or pushing the `$ cmd` / `Bench ↗` footer off the bottom edge);
            // expanded mode uses a clean whole-line-height ScrollArea.
            let well_fill = if dark {
                Color32::from_rgb(17, 19, 22)
            } else {
                p.canvas
            };
            let mono_line_h = ui
                .ctx()
                .fonts_mut(|f| f.row_height(&FontId::monospace(10.5_f32)))
                .max(11.0_f32);
            let show_stdout = matches!(
                state.cmd_stream_tab,
                DrawerOutputStreamTab::All | DrawerOutputStreamTab::Stdout
            ) && !stdout_text.trim().is_empty();
            let show_stderr = matches!(
                state.cmd_stream_tab,
                DrawerOutputStreamTab::All | DrawerOutputStreamTab::Stderr
            ) && !stderr_text.trim().is_empty();
            let err_line = cmd.error.as_deref().and_then(non_empty);

            let (rule_r, _) =
                ui.allocate_exact_size(vec2(ui.available_width(), 1.0_f32), Sense::hover());
            ui.painter().line_segment(
                [
                    pos2(rule_r.left(), rule_r.center().y),
                    pos2(rule_r.right(), rule_r.center().y),
                ],
                Stroke::new(0.75_f32, if dark { p.hairline } else { p.border }),
            );

            let paint_well_contents = |ui: &mut Ui, compact_preview: bool| {
                ui.set_width(ui.available_width());
                let err_ink = p.ink_on(CORAL, well_fill);
                let mut painted_any = false;
                let mut hidden_preview_lines = 0usize;

                if let Some(err) = err_line {
                    painted_any = true;
                    ui.add(
                        egui::Label::new(
                            design::mono_bold(format!("error: {err}"), 10.5_f32).color(err_ink),
                        )
                        .wrap()
                        .selectable(true),
                    );
                }

                if show_stdout {
                    if painted_any {
                        ui.add_space(4.0_f32);
                    }
                    painted_any = true;
                    let (shown, hidden) = if compact_preview {
                        let line_budget = if show_stderr { 3 } else { 5 };
                        preview_terminal_lines(stdout_text, line_budget, 320)
                    } else {
                        (stdout_text.trim_end().to_owned(), 0)
                    };
                    hidden_preview_lines = hidden_preview_lines.saturating_add(hidden);
                    ui.add(
                        egui::Label::new(
                            RichText::new(shown)
                                .monospace()
                                .size(10.5_f32)
                                .color(p.text),
                        )
                        .wrap()
                        .selectable(true),
                    );
                }

                if show_stderr {
                    if painted_any {
                        ui.add_space(4.0_f32);
                    }
                    painted_any = true;
                    let (shown, hidden) = if compact_preview {
                        let line_budget = if show_stdout { 3 } else { 5 };
                        preview_terminal_lines(stderr_text, line_budget, 320)
                    } else {
                        (stderr_text.trim_end().to_owned(), 0)
                    };
                    hidden_preview_lines = hidden_preview_lines.saturating_add(hidden);
                    let bar_resp = ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0_f32;
                        ui.add_space(7.0_f32);
                        ui.vertical(|ui| {
                            ui.set_width(ui.available_width().max(60.0_f32));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(shown)
                                        .monospace()
                                        .size(10.5_f32)
                                        .color(err_ink),
                                )
                                .wrap()
                                .selectable(true),
                            );
                        });
                    });
                    let br = bar_resp.response.rect;
                    ui.painter().line_segment(
                        [
                            pos2(br.left() + 1.5_f32, br.top() + 1.0_f32),
                            pos2(br.left() + 1.5_f32, br.bottom() - 1.0_f32),
                        ],
                        Stroke::new(2.0_f32, err_ink),
                    );
                }

                if !painted_any {
                    let placeholder = if cmd.is_live {
                        "Command running — awaiting output…"
                    } else if detail_loading {
                        "Loading command output…"
                    } else {
                        match state.cmd_stream_tab {
                            DrawerOutputStreamTab::All => "No stdout or stderr captured.",
                            DrawerOutputStreamTab::Stdout => "No stdout output.",
                            DrawerOutputStreamTab::Stderr => "No stderr output.",
                        }
                    };
                    ui.label(
                        RichText::new(placeholder)
                            .monospace()
                            .size(10.2_f32)
                            .color(p.muted),
                    );
                } else if detail_loading {
                    ui.add_space(3.0_f32);
                    ui.label(
                        RichText::new("… loading full stream")
                            .monospace()
                            .size(9.5_f32)
                            .color(p.muted),
                    );
                } else if compact_preview && hidden_preview_lines > 0 {
                    ui.add_space(3.0_f32);
                    ui.label(
                        RichText::new(format!(
                            "… +{} more {} (Expand to inspect)",
                            hidden_preview_lines,
                            if hidden_preview_lines == 1 {
                                "line"
                            } else {
                                "lines"
                            }
                        ))
                        .monospace()
                        .size(9.5_f32)
                        .color(p.muted),
                    );
                } else {
                    let trunc_note = match state.cmd_stream_tab {
                        DrawerOutputStreamTab::Stdout if stdout_truncated => Some(format!(
                            "… stdout truncated ({})",
                            format_bytes(stdout_bytes)
                        )),
                        DrawerOutputStreamTab::Stderr if stderr_truncated => Some(format!(
                            "… stderr truncated ({})",
                            format_bytes(stderr_bytes)
                        )),
                        DrawerOutputStreamTab::All
                            if stdout_truncated || stderr_truncated =>
                        {
                            Some("… output preview truncated".to_owned())
                        }
                        _ => None,
                    };
                    if let Some(note) = trunc_note {
                        ui.add_space(3.0_f32);
                        ui.label(
                            RichText::new(note)
                                .monospace()
                                .size(9.5_f32)
                                .color(p.muted),
                        );
                    }
                }
            };

            egui::Frame::new()
                .fill(well_fill)
                .stroke(Stroke::new(0.75_f32, p.hairline))
                .corner_radius(5)
                .inner_margin(egui::Margin {
                    left: 7,
                    right: 7,
                    top: 5,
                    bottom: 6,
                })
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.visuals_mut().clip_rect_margin = 0.0_f32;
                    if state.cmd_expanded {
                        let expanded_max_h = (mono_line_h * 14.0_f32).ceil() + 2.0_f32;
                        egui::ScrollArea::vertical()
                            .id_salt((
                                "drawer-cmd-well",
                                id_scope,
                                cmd.id,
                                state.cmd_stream_tab as u8,
                            ))
                            .max_height(expanded_max_h)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                paint_well_contents(ui, false);
                                ui.add_space(6.0_f32);
                            });
                    } else {
                        paint_well_contents(ui, true);
                    }
                });

            // Output file chips (up to 4 basenames)
            if !cmd.outputs.is_empty() {
                ui.scope(|ui| {
                    ui.spacing_mut().interact_size.y = 16.0_f32;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(4.0_f32, 3.0_f32);
                        for path in cmd.outputs.iter().take(4) {
                            let leaf = short_path_leaf(path);
                            mini_mono_pill(ui, &clip(leaf, 24), p.amber, 16.0_f32)
                                .on_hover_text(path.as_str());
                        }
                        if cmd.outputs.len() > 4 {
                            let extra = cmd.outputs.len().saturating_sub(4);
                            ui.label(
                                RichText::new(format!("+{extra} more"))
                                    .monospace()
                                    .size(9.5_f32)
                                    .color(p.muted),
                            );
                        }
                    });
                });
            }

            // ↻ Next Turn callout strip
            if let Some(rx) = cmd.next_turn.as_ref() {
                paint_next_turn_callout(ui, rx, p, dark);
            }

            // Footer: `◀ 1/K ▶` stepper on left; `Flow ↗` + `Bench ↗` on right
            egui::Sides::new()
                .height(20.0_f32)
                .spacing(4.0_f32)
                .shrink_left()
                .show(
                    ui,
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0_f32;
                        if let Some((idx, total)) = stepper.filter(|&(_, k)| k > 1) {
                            let can_newer = idx > 0;
                            let can_older = idx.saturating_add(1) < total;
                            if delta_pill_button(ui, "◀", p.muted, false, can_newer)
                                .on_hover_text("Newer command")
                                .clicked()
                            {
                                next_step_idx = Some(idx.saturating_sub(1));
                            }
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("{}/{total}", idx.saturating_add(1)))
                                        .monospace()
                                        .size(10.0_f32)
                                        .color(p.text),
                                )
                                .extend(),
                            );
                            if delta_pill_button(ui, "▶", p.muted, false, can_older)
                                .on_hover_text("Older command")
                                .clicked()
                            {
                                next_step_idx = Some(idx.saturating_add(1));
                            }
                        } else if cmd.created > 0 {
                            ui.label(
                                RichText::new(format!("{} UTC", clock(cmd.created)))
                                    .monospace()
                                    .size(9.5_f32)
                                    .color(p.muted),
                            );
                        }
                    },
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0_f32;
                        if !cmd.receipt_handle.trim().is_empty()
                            && delta_pill_button(ui, "Bench ↗", p.muted, false, true)
                                .on_hover_text("Open command receipt in Command Bench")
                                .clicked()
                        {
                            actions.push(Action::OpenCommandReceipt(cmd.receipt_handle.clone()));
                        }
                    },
                );
        });

    // Crisp 3px left semantic stripe inside recessed terminal frame
    let rect = frame.response.rect;
    let stripe_rect = egui::Rect::from_min_max(
        pos2(rect.left() + 1.0_f32, rect.top() + 3.0_f32),
        pos2(rect.left() + 4.0_f32, rect.bottom() - 3.0_f32),
    );
    ui.painter().rect_filled(
        stripe_rect,
        egui::CornerRadius::same(2),
        p.ink_on(stripe_tone, term_fill),
    );

    next_step_idx
}

#[allow(clippy::too_many_arguments)]
fn paint_persona_last_response_and_output(
    ui: &mut Ui,
    view: &View,
    person: &PersonaNow,
    hue: Color32,
    state: &mut State,
    actions: &mut Actions,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let eff_work = view.scope_work.or(person.work.as_deref());
    let flow_persona: Option<&PersonaFlowSummary> =
        view.flow.persona_for_scope(&person.id, eff_work);
    let last_response: Option<&TurnResponseSummary> =
        flow_persona.and_then(|fp| fp.last_response.as_deref());

    let mut commands: Vec<&CommandRunSummary> = Vec::new();
    if let Some(fp) = flow_persona {
        if let Some(live) = fp.live_command.as_deref() {
            commands.push(live);
        }
        for cmd in &fp.recent_commands {
            if !commands.iter().any(|existing| existing.id == cmd.id) {
                commands.push(cmd.as_ref());
            }
        }
        if commands.is_empty() {
            if let Some(last) = fp.last_command.as_deref() {
                commands.push(last);
            }
        }
    }

    if last_response.is_none() && commands.is_empty() {
        return false;
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum TurnCardKind {
        Reply,
        PeerMessage,
        WaitingOn,
        Status,
    }

    struct PreparedTurnCard<'a> {
        kind: TurnCardKind,
        primary_text: &'a str,
        distinct_cont: Option<&'a str>,
        working_note: Option<&'a str>,
        distinct_stance_effect: Option<&'a str>,
        reply_to: Option<&'a str>,
        maintenance_summary: Option<&'a str>,
        next_model_summary: Option<&'a str>,
        appraisal_choice: Option<&'a str>,
        has_v4_details: bool,
        compact_primary: String,
        primary_clipped: bool,
        has_expandable: bool,
        is_expanded: bool,
        resp_ts: i64,
        matched_target: Option<(&'a RelayTarget, Option<u64>, Option<&'a str>)>,
    }

    static USER_RELAY_TARGET: RelayTarget = RelayTarget::User;

    let prepared_card: Option<PreparedTurnCard<'_>> = last_response.and_then(|resp| {
        let is_expanded = state.response_expanded_persona.as_deref() == Some(person.id.as_str());
        let resp_detail = if is_expanded && !resp.response_digest.is_empty() {
            let dk = resp.detail_key();
            let cached = view.flow_details.peek(&dk);
            if cached.is_none() && !view.flow_details.is_loading(&dk) {
                actions.push(Action::RequestFlowDetail(dk));
            }
            cached
        } else {
            None
        };

        let (
            work_reason_txt,
            cont_detail,
            working_note,
            stance_effect,
            reply_to,
            maintenance_summary,
            next_model_summary,
            appraisal_choice,
        ) = match resp_detail.map(Arc::as_ref) {
            Some(FlowDetail::TurnResponse {
                work_reason,
                continuation_detail,
                stance_effect,
                reply_to,
                maintenance_summary,
                next_model_summary,
                appraisal_choice,
                working_note,
                ..
            }) => (
                non_empty(work_reason).or_else(|| non_empty(&resp.work_reason)),
                non_empty(continuation_detail).or_else(|| non_empty(&resp.continuation_detail)),
                working_note
                    .as_deref()
                    .and_then(non_empty)
                    .or_else(|| resp.working_note.as_deref().and_then(non_empty)),
                stance_effect
                    .as_deref()
                    .and_then(non_empty)
                    .or_else(|| resp.stance_effect.as_deref().and_then(non_empty)),
                reply_to
                    .as_deref()
                    .and_then(non_empty)
                    .or_else(|| resp.reply_to.as_deref().and_then(non_empty)),
                maintenance_summary
                    .as_deref()
                    .and_then(non_empty)
                    .or_else(|| resp.maintenance_summary.as_deref().and_then(non_empty)),
                next_model_summary
                    .as_deref()
                    .and_then(non_empty)
                    .or_else(|| resp.next_model_summary.as_deref().and_then(non_empty)),
                appraisal_choice
                    .as_deref()
                    .and_then(non_empty)
                    .or_else(|| resp.appraisal_choice.as_deref().and_then(non_empty)),
            ),
            _ => (
                non_empty(&resp.work_reason),
                non_empty(&resp.continuation_detail),
                resp.working_note.as_deref().and_then(non_empty),
                resp.stance_effect.as_deref().and_then(non_empty),
                resp.reply_to.as_deref().and_then(non_empty),
                resp.maintenance_summary.as_deref().and_then(non_empty),
                resp.next_model_summary.as_deref().and_then(non_empty),
                resp.appraisal_choice.as_deref().and_then(non_empty),
            ),
        };

        let resp_ts = if resp.updated > 0 {
            resp.updated
        } else {
            resp.created
        };

        let same_turn_msg_relay: Option<&FlowRelay> = view
            .flow
            .persona_relay_indices(&person.id)
            .iter()
            .rev()
            .filter_map(|&idx| view.flow.relays.get(idx))
            .filter(|relay| eff_work.is_none_or(|wid| relay.work_id == wid))
            .take(24)
            .find(|relay| {
                !relay.is_self_loop
                    && !relay.from_is_operator
                    && relay.from_actor == person.id
                    && relay.kind == FlowRelayKind::Message
                    && relay
                        .response
                        .as_ref()
                        .is_some_and(|r| r.invocation_id == resp.invocation_id)
                    && (relay.full_body.as_deref().and_then(non_empty).is_some()
                        || non_empty(&relay.body_preview).is_some()
                        || non_empty(&relay.headline).is_some())
            });

        fn non_bookkeeping(opt: Option<&str>) -> Option<&str> {
            opt.filter(|s| !is_runtime_bookkeeping_quote(s))
        }

        let actual_reply = resp.reply.as_deref().and_then(non_empty);

        let (kind, primary_text, matched_target) = if let Some(reply_txt) = actual_reply {
            let target = if let Some(r) = same_turn_msg_relay.filter(|r| {
                matches!(
                    r.to,
                    RelayTarget::User | RelayTarget::Operator(_) | RelayTarget::Team(_)
                )
            }) {
                Some((
                    &r.to,
                    Some(r.id),
                    non_empty(&r.body_preview).or_else(|| non_empty(&r.headline)),
                ))
            } else if let Some(fp) = flow_persona {
                let ts_close = fp
                    .last_passed_created
                    .is_some_and(|ts| resp_ts > 0 && (ts - resp_ts).abs() <= 3);
                match fp.last_passed_to.as_ref() {
                    Some(t @ RelayTarget::User) if ts_close => Some((
                        t,
                        fp.last_passed_relay_id,
                        fp.last_passed_snippet.as_deref().and_then(non_empty),
                    )),
                    _ => Some((&USER_RELAY_TARGET, None, None)),
                }
            } else {
                Some((&USER_RELAY_TARGET, None, None))
            };
            (TurnCardKind::Reply, reply_txt, target)
        } else if let Some(msg_relay) = same_turn_msg_relay {
            let msg_body = msg_relay
                .full_body
                .as_deref()
                .and_then(non_empty)
                .or_else(|| non_empty(&msg_relay.body_preview))
                .or_else(|| non_empty(&msg_relay.headline))
                .unwrap_or("");
            let tip = non_empty(&msg_relay.body_preview).or_else(|| non_empty(&msg_relay.headline));
            (
                TurnCardKind::PeerMessage,
                msg_body,
                Some((&msg_relay.to, Some(msg_relay.id), tip)),
            )
        } else {
            // No actual reply or message sent on this turn — label honestly as WAITING ON or STATUS
            // and never attach a stale `→ You` target badge from an earlier turn.
            let is_waiting = resp.continuation_kind.eq_ignore_ascii_case("wait")
                || resp.work_status.eq_ignore_ascii_case("waiting")
                || person.state == NowState::Waiting;
            if is_waiting {
                let wait_body = non_bookkeeping(cont_detail)
                    .or_else(|| non_bookkeeping(work_reason_txt))
                    .or_else(|| non_bookkeeping(person.waiting_on.as_deref().and_then(non_empty)))
                    .or_else(|| non_bookkeeping(non_empty(&resp.headline)))
                    .unwrap_or("");
                (TurnCardKind::WaitingOn, wait_body, None)
            } else {
                let status_body = non_bookkeeping(work_reason_txt)
                    .or_else(|| non_bookkeeping(cont_detail))
                    .or_else(|| non_bookkeeping(non_empty(&resp.headline)))
                    .unwrap_or("");
                (TurnCardKind::Status, status_body, None)
            }
        };

        let distinct_cont = cont_detail.filter(|cd| {
            *cd != primary_text
                && !primary_text.contains(*cd)
                && !is_runtime_bookkeeping_quote(cd)
        });
        let hero_stance_ref = person
            .stance
            .as_deref()
            .and_then(non_empty)
            .filter(|q| !is_runtime_bookkeeping_quote(q));
        let distinct_stance_effect = stance_effect.filter(|se| {
            !is_runtime_bookkeeping_quote(se)
                && hero_stance_ref.is_none_or(|hs| !se.eq_ignore_ascii_case(hs))
        });
        let effective_reply_to =
            matches!(kind, TurnCardKind::Reply | TurnCardKind::PeerMessage)
                .then_some(reply_to)
                .flatten();
        let has_v4_details = appraisal_choice.is_some()
            || maintenance_summary.is_some()
            || next_model_summary.is_some();
        let (compact_primary, primary_clipped) = preview_response_prose(primary_text, 4, 240);
        let has_expandable = is_expanded
            || primary_clipped
            || distinct_cont.is_some()
            || working_note.is_some()
            || effective_reply_to.is_some()
            || has_v4_details
            || distinct_stance_effect.is_some();

        if primary_text.is_empty() && !has_expandable {
            return None;
        }
        // Deduplicate `Voice & Now` repeated `waiting_on` card when the exact same wait line
        // already appears directly above inside `Doing right now` / `Next steps`.
        if kind == TurnCardKind::WaitingOn && !has_v4_details && working_note.is_none() {
            let matches_doing = !person.doing.trim().is_empty()
                && primary_text.trim().eq_ignore_ascii_case(person.doing.trim());
            let matches_waiting = person
                .waiting_on
                .as_deref()
                .map(str::trim)
                .is_some_and(|w| !w.is_empty() && primary_text.trim().eq_ignore_ascii_case(w));
            if matches_doing || matches_waiting {
                return None;
            }
        }

        Some(PreparedTurnCard {
            kind,
            primary_text,
            distinct_cont,
            working_note,
            distinct_stance_effect,
            reply_to: effective_reply_to,
            maintenance_summary,
            next_model_summary,
            appraisal_choice,
            has_v4_details,
            compact_primary,
            primary_clipped,
            has_expandable,
            is_expanded,
            resp_ts,
            matched_target,
        })
    });

    if prepared_card.is_none() && commands.is_empty() {
        return false;
    }

    let painted_substantive = !commands.is_empty()
        || matches!(
            prepared_card.as_ref().map(|c| c.kind),
            Some(TurnCardKind::Reply | TurnCardKind::PeerMessage)
        );

    let section_heading = match (prepared_card.as_ref().map(|c| c.kind), commands.is_empty()) {
        (Some(TurnCardKind::Reply | TurnCardKind::PeerMessage), false) => "Last response & output",
        (Some(TurnCardKind::Reply | TurnCardKind::PeerMessage), true) => "Last response",
        (Some(TurnCardKind::WaitingOn | TurnCardKind::Status), false) => "Status & output",
        (Some(TurnCardKind::WaitingOn | TurnCardKind::Status), true) => "Latest status",
        (None, false) => "Command output",
        (None, true) => return false,
    };

    let total_cmds = commands.len();
    let cmd_idx = state
        .cmd_index_by_persona
        .get(&person.id)
        .copied()
        .unwrap_or(0)
        .min(total_cmds.saturating_sub(1));
    let selected_cmd = commands.get(cmd_idx).copied();

    // Section Header (`Sides::new().height(22.0).shrink_left()`) — single `Flow ↗` action
    ui.add_space(12.0_f32);
    egui::Sides::new()
        .height(22.0_f32)
        .spacing(6.0_f32)
        .shrink_left()
        .show(
            ui,
            |ui| {
                design::quiet_section_label(ui, section_heading);
            },
            |ui| {
                let flow_tip = if selected_cmd.is_some() {
                    "Inspect this command & response in Flow & Outputs"
                } else {
                    "Open Flow & Outputs in the Bottom Dock"
                };
                if delta_pill_button(ui, "Flow ↗", p.blue, true, true)
                    .on_hover_text(flow_tip)
                    .clicked()
                {
                    if let Some(cmd) = selected_cmd {
                        actions.push(Action::InspectFlowRelay {
                            relay_id: cmd.id,
                            expand: true,
                        });
                    } else {
                        actions.push(Action::OpenDockMode(stream::DockMode::FlowAndOutputs));
                    }
                }
            },
        );
    ui.add_space(4.0_f32);

    // Card 1 — Last Response / Message / Waiting On / Status (strictly honest labeling)
    let has_card_1 = prepared_card.is_some();
    if let Some(card) = prepared_card {
        let (label_eyebrow, card_tone) = match card.kind {
            TurnCardKind::Reply => (
                if person.state.is_live() {
                    "PREVIOUS RESPONSE"
                } else {
                    "LAST RESPONSE"
                },
                hue,
            ),
            TurnCardKind::PeerMessage => (
                if person.state.is_live() {
                    "PREVIOUS MESSAGE"
                } else {
                    "LAST MESSAGE"
                },
                hue,
            ),
            TurnCardKind::WaitingOn => ("WAITING ON", p.amber),
            TurnCardKind::Status => ("STATUS", p.muted),
        };
        let eyebrow_col = if card.kind == TurnCardKind::Status {
            p.muted
        } else {
            p.ink(card_tone)
        };
        let mut toggle_resp_expand = false;

        editorial_card(ui, Some(card_tone), |ui| {
            ui.spacing_mut().item_spacing.y = 5.0_f32;
            egui::Sides::new()
                .height(18.0_f32)
                .spacing(6.0_f32)
                .shrink_left()
                .show(
                    ui,
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 5.0_f32;
                        ui.add(
                            egui::Label::new(
                                design::mono_bold(label_eyebrow, 9.5_f32).color(eyebrow_col),
                            )
                            .truncate(),
                        );
                        if !person.state.is_live() {
                            if let Some((target, opt_rid, opt_tip)) = card.matched_target {
                                let (pill_lbl, pill_tone) = relay_target_badge(target, view, p);
                                let pill_resp = mini_mono_pill(ui, &pill_lbl, pill_tone, 16.0_f32);
                                let tip = opt_tip.unwrap_or("Latest message");
                                if let Some(rid) = opt_rid {
                                    let click_resp = ui
                                        .interact(
                                            pill_resp.rect,
                                            ui.make_persistent_id((
                                                "resp-pass-pill",
                                                &person.id,
                                                rid,
                                            )),
                                            Sense::click(),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_ui(|ui| {
                                            ui.label(format!("{tip}\nClick to inspect in Flow"));
                                        });
                                    if click_resp.clicked() {
                                        actions.push(Action::InspectFlowRelay {
                                            relay_id: rid,
                                            expand: false,
                                        });
                                    }
                                } else {
                                    pill_resp.on_hover_text(tip);
                                }
                            }
                        }
                    },
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        ui.spacing_mut().interact_size = vec2(0.0_f32, 18.0_f32);
                        // Right-to-left order: Expand/Compact rightmost, HH:MM UTC to its left
                        if card.has_expandable {
                            let link_lbl = if card.is_expanded {
                                "Compact"
                            } else {
                                "Expand"
                            };
                            let btn = egui::Button::new(
                                RichText::new(link_lbl)
                                    .monospace()
                                    .size(9.5_f32)
                                    .color(p.ink(p.blue)),
                            )
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::NONE)
                            .min_size(vec2(0.0_f32, 16.0_f32))
                            .frame(false);
                            if ui
                                .add(btn)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                toggle_resp_expand = true;
                            }
                        }
                        if card.resp_ts > 0 {
                            ui.label(
                                RichText::new(format!("{} UTC", clock(card.resp_ts)))
                                    .monospace()
                                    .size(9.5_f32)
                                    .color(p.muted),
                            );
                        }
                    },
                );

            // Render cleanly inside the Persona tab body's single vertical
            // ScrollArea (no nested 112px ScrollArea clipping tops of prose lines
            // or stealing mouse-wheel scroll events).
            ui.spacing_mut().item_spacing.y = 4.0_f32;
            if card.is_expanded {
                if let Some(rt) = card.reply_to {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("In reply to {rt}"))
                                .monospace()
                                .size(9.5_f32)
                                .color(p.muted),
                        )
                        .wrap()
                        .selectable(true),
                    );
                }
                if !card.primary_text.is_empty() {
                    drawer_message_markdown(ui, card.primary_text, 12.0_f32);
                }
                if let Some(cd) = card.distinct_cont {
                    drawer_message_markdown(ui, cd, 11.2_f32);
                }
                if let Some(wn) = card.working_note {
                    hairline_divider(ui);
                    design::quiet_section_label(ui, "Working note");
                    drawer_message_markdown(ui, wn, 11.2_f32);
                }
                if card.has_v4_details {
                    hairline_divider(ui);
                    if let Some(app) = card.appraisal_choice {
                        design::quiet_section_label(ui, "Appraisal");
                        ui.add(
                            egui::Label::new(RichText::new(app).size(11.2_f32).color(p.text))
                                .wrap()
                                .selectable(true),
                        );
                    }
                    if let Some(maint) = card.maintenance_summary {
                        design::quiet_section_label(ui, "Maintenance");
                        ui.add(
                            egui::Label::new(RichText::new(maint).size(11.2_f32).color(p.text))
                                .wrap()
                                .selectable(true),
                        );
                    }
                    if let Some(nm) = card.next_model_summary {
                        design::quiet_section_label(ui, "Next model");
                        ui.add(
                            egui::Label::new(
                                RichText::new(nm)
                                    .monospace()
                                    .size(10.5_f32)
                                    .color(p.muted),
                            )
                            .wrap()
                            .selectable(true),
                        );
                    }
                } else if let Some(se) = card.distinct_stance_effect {
                    hairline_divider(ui);
                    design::quiet_section_label(ui, "Stance effect");
                    ui.add(
                        egui::Label::new(design::italic(se, 11.5_f32).color(p.muted))
                            .wrap()
                            .selectable(true),
                    );
                }
            } else {
                if !card.compact_primary.is_empty() {
                    drawer_message_markdown(ui, &card.compact_primary, 12.0_f32);
                }
                if !card.primary_clipped {
                    if let Some(cd) = card.distinct_cont {
                        let (compact_cd, _) = preview_response_prose(cd, 2, 130);
                        if !compact_cd.is_empty() {
                            drawer_message_markdown(ui, &compact_cd, 11.2_f32);
                        }
                    }
                }
            }
        });

        if toggle_resp_expand {
            if card.is_expanded {
                state.response_expanded_persona = None;
            } else {
                state.response_expanded_persona = Some(person.id.clone());
            }
        }
    }

    // Card 2 — Last Command Output (Real Terminal + Stepper + ↻ Next Turn)
    if let Some(cmd) = selected_cmd {
        if has_card_1 {
            ui.add_space(4.0_f32);
        }
        if let Some(new_idx) = paint_command_terminal_card(
            ui,
            view,
            state,
            &person.id,
            cmd,
            Some((cmd_idx, total_cmds)),
            actions,
            p,
            dark,
        ) {
            state.cmd_index_by_persona.insert(person.id.clone(), new_idx);
        }
    }
    painted_substantive
}

fn cached_mind_peers(
    view: &View,
    person: &PersonaNow,
    state: &mut State,
) -> Arc<MindPeersCache> {
    // Respect `All works` continuity (`view.scope_work == None`) across all rooms including
    // Evening Tea; only filter to a single work when the operator explicitly scoped Stage.
    let peer_scope = view.scope_work;
    if let Some(cached) = state.mind_peers_cache.as_ref() {
        if cached.records_gen == view.model.records_generation
            && cached.timeline_gen == view.model.timeline_generation
            && cached.flow_gen == view.flow.generation
            && cached.persona_id == person.id
            && cached.scope_work.as_deref() == peer_scope
        {
            return Arc::clone(cached);
        }
    }

    let persona_relays = view.flow.persona_relay_indices(&person.id);
    let scoped_peers = peer_scope
        .and_then(|wid| view.model.persona_in_work(&person.id, wid))
        .map_or_else(
            || {
                view.model
                    .persona(&person.id)
                    .map_or(person.peers.as_slice(), |p| p.peers.as_slice())
            },
            |p| p.peers.as_slice(),
        );

    let mut snippet_by_peer: BTreeMap<&str, &str> = BTreeMap::new();
    for peer in scoped_peers {
        if peer.peer == person.id {
            continue;
        }
        if let Some(snippet) = peer
            .last_outbound
            .as_deref()
            .and_then(non_empty)
            .or_else(|| peer.last_snippet.as_deref().and_then(non_empty))
        {
            snippet_by_peer.insert(peer.peer.as_str(), snippet);
        }
    }

    let is_persona_actor = |actor: &str, from_is_operator: bool| -> bool {
        !from_is_operator
            && !actor.is_empty()
            && actor != "*"
            && actor != "runtime"
            && !actor.eq_ignore_ascii_case("user")
            && !actor.starts_with("operator:")
    };

    // Derive BOTH per-peer chip counts (`→sent ←recv`) AND filter totals (`All`,
    // `Sent →`, `Recv ←`, `↻ Self`) strictly from the single canonical relay list
    // so chip counts and totals ALWAYS reconcile 100%.
    let mut peer_map: BTreeMap<String, DirectionalPeerRow> = BTreeMap::new();
    let mut total_relays = 0usize;
    let mut sent_relays = 0usize;
    let mut recv_relays = 0usize;
    let mut self_relays = 0usize;
    for &idx in persona_relays {
        let Some(relay) = view.flow.relays.get(idx) else {
            continue;
        };
        if peer_scope.is_some_and(|wid| relay.work_id != wid)
            || !is_peer_exchange_relay(relay, &person.id)
        {
            continue;
        }
        total_relays = total_relays.saturating_add(1);
        let relay_snip = non_empty(&relay.body_preview).or_else(|| non_empty(&relay.headline));
        if relay.is_self_loop {
            self_relays = self_relays.saturating_add(1);
        } else if relay.from_actor == person.id {
            sent_relays = sent_relays.saturating_add(1);
            if let Some(peer) = relay.to.peer_id() {
                if is_persona_actor(peer, false) && peer != person.id {
                    let entry = peer_map
                        .entry(peer.to_owned())
                        .or_insert_with(|| DirectionalPeerRow {
                            id: peer.to_owned(),
                            sent: 0,
                            recv: 0,
                            fallback_total: 0,
                            snippet: snippet_by_peer.get(peer).map(|s| (*s).to_owned()),
                        });
                    entry.sent = entry.sent.saturating_add(1);
                    entry.fallback_total = entry.fallback_total.saturating_add(1);
                    if let Some(s) = relay_snip {
                        entry.snippet = Some(s.to_owned());
                    }
                }
            }
        } else {
            recv_relays = recv_relays.saturating_add(1);
            if is_persona_actor(&relay.from_actor, relay.from_is_operator)
                && relay.from_actor != person.id
            {
                let pid = relay.from_actor.as_str();
                let entry = peer_map
                    .entry(pid.to_owned())
                    .or_insert_with(|| DirectionalPeerRow {
                        id: pid.to_owned(),
                        sent: 0,
                        recv: 0,
                        fallback_total: 0,
                        snippet: snippet_by_peer.get(pid).map(|s| (*s).to_owned()),
                    });
                entry.recv = entry.recv.saturating_add(1);
                entry.fallback_total = entry.fallback_total.saturating_add(1);
                if entry.snippet.is_none() {
                    if let Some(s) = relay_snip {
                        entry.snippet = Some(s.to_owned());
                    }
                }
            }
        }
    }

    let mut peers: Vec<DirectionalPeerRow> = peer_map.into_values().collect();
    peers.sort_by(|a, b| {
        let ta = a.sent.saturating_add(a.recv).max(a.fallback_total);
        let tb = b.sent.saturating_add(b.recv).max(b.fallback_total);
        tb.cmp(&ta).then_with(|| a.id.cmp(&b.id))
    });

    let mut summary_parts = Vec::with_capacity(3);
    summary_parts.push(count_label(peers.len(), "peer", "peers"));
    summary_parts.push(count_label(total_relays, "relay", "relays"));
    if self_relays > 0 {
        summary_parts.push(format!("↻ {self_relays} self"));
    }
    let summary_text = summary_parts.join(" · ");

    let mut compact_parts = Vec::with_capacity(3);
    compact_parts.push(count_label(peers.len(), "peer", "peers"));
    compact_parts.push(count_label(total_relays, "relay", "relays"));
    if self_relays > 0 {
        compact_parts.push(format!("↻{self_relays}"));
    }
    let compact_summary = compact_parts.join(" · ");

    let full_hdr = format!("PASSED WITH PEERS · {summary_text}");
    let compact_hdr = format!("PASSED WITH PEERS · {compact_summary}");

    let built = Arc::new(MindPeersCache {
        records_gen: view.model.records_generation,
        timeline_gen: view.model.timeline_generation,
        flow_gen: view.flow.generation,
        persona_id: person.id.clone(),
        scope_work: peer_scope.map(str::to_owned),
        peers,
        total_relays,
        sent_relays,
        recv_relays,
        self_relays,
        summary_text,
        full_hdr,
        compact_hdr,
    });
    state.mind_peers_cache = Some(Arc::clone(&built));
    built
}

#[allow(clippy::too_many_arguments)]
fn paint_persona_passed_with_peers(
    ui: &mut Ui,
    view: &View,
    person: &PersonaNow,
    hue: Color32,
    state: &mut State,
    focus: &mut Focus,
    actions: &mut Actions,
    p: theme::Palette,
    _dark: bool,
) -> usize {
    let model = view.model;
    let peer_scope = view.scope_work;
    let flow_persona = view.flow.persona_for_scope(&person.id, peer_scope);
    let persona_relays = view.flow.persona_relay_indices(&person.id);

    let cached = cached_mind_peers(view, person, state);
    if cached.peers.is_empty() && cached.total_relays == 0 {
        return 0;
    }
    let peers = &cached.peers;
    let total_relays = cached.total_relays;
    let sent_relays = cached.sent_relays;
    let recv_relays = cached.recv_relays;
    let self_relays = cached.self_relays;
    let self_streak = flow_persona.map_or(0, |fp| fp.self_iteration_streak);

    // Measure header widths explicitly so the self-relay badge (`↻N` / `↻ N self`)
    // never collapses to `↻...` against the right-side `Relay ↗` button.
    ui.add_space(12.0_f32);
    let avail_w = ui.available_width();
    let relay_btn_w = egui::WidgetText::from(design::semibold("Relay ↗", 10.5_f32))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        )
        .size()
        .x
        .ceil()
        + 16.0_f32;
    let left_budget = (avail_w - relay_btn_w - 8.0_f32).max(0.0_f32);

    let full_w = egui::WidgetText::from(
        RichText::new(&cached.full_hdr)
            .monospace()
            .size(10.0_f32)
            .extra_letter_spacing(0.6_f32),
    )
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    )
    .size()
    .x;
    let compact_w = egui::WidgetText::from(
        RichText::new(&cached.compact_hdr)
            .monospace()
            .size(10.0_f32)
            .extra_letter_spacing(0.4_f32),
    )
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    )
    .size()
    .x;

    let (hdr_text, hdr_spacing, show_second_line): (&str, f32, bool) = if full_w <= left_budget {
        (cached.full_hdr.as_str(), 0.6_f32, false)
    } else if compact_w <= left_budget {
        (cached.compact_hdr.as_str(), 0.4_f32, false)
    } else {
        ("PASSED WITH PEERS", 1.2_f32, true)
    };

    egui::Sides::new()
        .height(22.0_f32)
        .spacing(6.0_f32)
        .shrink_left()
        .show(
            ui,
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                ui.add(
                    egui::Label::new(
                        RichText::new(hdr_text)
                            .monospace()
                            .size(10.0_f32)
                            .color(p.muted)
                            .extra_letter_spacing(hdr_spacing),
                    )
                    .truncate(),
                );
            },
            |ui| {
                if delta_pill_button(ui, "Relay ↗", p.blue, true, true)
                    .on_hover_text("Open Flow & Outputs relay timeline in Bottom Dock")
                    .clicked()
                {
                    actions.push(Action::OpenDockMode(stream::DockMode::FlowAndOutputs));
                }
            },
        );
    if show_second_line {
        ui.add(
            egui::Label::new(
                RichText::new(&cached.summary_text)
                    .monospace()
                    .size(9.5_f32)
                    .color(p.muted),
            )
            .wrap(),
        );
    }
    ui.add_space(4.0_f32);

    // Directional peer chip strip (self-loop filtering lives solely in the directional bar below)
    let direct_sent: usize = peers.iter().map(|dp| dp.sent as usize).sum();
    let team_sent = sent_relays.saturating_sub(direct_sent);
    if !peers.is_empty() || team_sent > 0 {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0_f32, 5.0_f32);
            for dp in peers {
                let peer_label = model.label(&dp.id);
                let chip_text = if dp.sent > 0 || dp.recv > 0 {
                    format!("{peer_label}  →{} ←{}", dp.sent, dp.recv)
                } else {
                    format!("{peer_label} ×{}", dp.fallback_total)
                };
                let resp = chip(ui, &chip_text, view.color(&dp.id), false).on_hover_ui(|ui| {
                    ui.label(format!(
                        "{peer_label}: sent {}, received {}",
                        dp.sent, dp.recv
                    ));
                    if let Some(snip) = dp.snippet.as_deref() {
                        ui.label(snip);
                    }
                    ui.weak("Click to focus");
                });
                if resp.clicked() {
                    *focus = Focus::Persona(dp.id.clone());
                }
            }
            if team_sent > 0 {
                let team_chip = format!("Team  →{team_sent}");
                let resp = chip(ui, &team_chip, TEAL, false).on_hover_ui(|ui| {
                    ui.label(format!("Team / room broadcasts: sent {team_sent}"));
                    ui.weak("Click to filter Sent relays");
                });
                if resp.clicked() {
                    state.pass_filter = DrawerPassFilter::Sent;
                }
            }
        });
        ui.add_space(5.0_f32);
    }

    if total_relays == 0 {
        return 0;
    }

    // Filter micro-row (`All | Sent → | Recv ← | ↻ Self`)
    ui.scope(|ui| {
        ui.spacing_mut().interact_size.y = 18.0_f32;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(4.0_f32, 3.0_f32);
            let all_lbl = format!("All ({total_relays})");
            let sent_lbl = if sent_relays > 0 {
                format!("Sent → ({sent_relays})")
            } else {
                "Sent →".to_owned()
            };
            let recv_lbl = if recv_relays > 0 {
                format!("Recv ← ({recv_relays})")
            } else {
                "Recv ←".to_owned()
            };
            let self_lbl = if self_streak >= 2 && self_relays > 0 {
                format!("↻ Self ({self_relays} · ×{self_streak})")
            } else if self_relays > 0 {
                format!("↻ Self ({self_relays})")
            } else {
                "↻ Self".to_owned()
            };
            if micro_toggle_pill(
                ui,
                &all_lbl,
                state.pass_filter == DrawerPassFilter::All,
                p.blue,
                false,
            )
            .clicked()
            {
                state.pass_filter = DrawerPassFilter::All;
            }
            if micro_toggle_pill(
                ui,
                &sent_lbl,
                state.pass_filter == DrawerPassFilter::Sent,
                hue,
                false,
            )
            .clicked()
            {
                state.pass_filter = DrawerPassFilter::Sent;
            }
            if micro_toggle_pill(
                ui,
                &recv_lbl,
                state.pass_filter == DrawerPassFilter::Recv,
                TEAL,
                false,
            )
            .clicked()
            {
                state.pass_filter = DrawerPassFilter::Recv;
            }
            if micro_toggle_pill(
                ui,
                &self_lbl,
                state.pass_filter == DrawerPassFilter::SelfLoop,
                p.amber,
                false,
            )
            .clicked()
            {
                state.pass_filter = DrawerPassFilter::SelfLoop;
            }
        });
    });
    ui.add_space(5.0_f32);

    // Newest-first filtered peer relays (5 visible by default, inline "Show all N" toggle)
    let filtered: Vec<&FlowRelay> = persona_relays
        .iter()
        .rev()
        .filter_map(|&idx| view.flow.relays.get(idx))
        .filter(|relay| {
            peer_scope.is_none_or(|wid| relay.work_id == wid)
                && is_peer_exchange_relay(relay, &person.id)
        })
        .filter(|relay| match state.pass_filter {
            DrawerPassFilter::All => true,
            DrawerPassFilter::Sent => !relay.is_self_loop && relay.from_actor == person.id,
            DrawerPassFilter::Recv => !relay.is_self_loop && relay.from_actor != person.id,
            DrawerPassFilter::SelfLoop => relay.is_self_loop,
        })
        .collect();

    if filtered.is_empty() {
        ui.label(
            RichText::new("No relays match this filter.")
                .size(11.5_f32)
                .color(p.muted),
        );
        return 0;
    }

    let show_all = state.show_all_passes_persona.as_deref() == Some(person.id.as_str());
    let visible_len = if show_all {
        filtered.len()
    } else {
        filtered.len().min(5)
    };

    for &relay in filtered.iter().take(visible_len) {
        let (dir_lbl, dir_tone) = if relay.is_self_loop {
            ("↻ Self".to_owned(), p.amber)
        } else if relay.from_actor == person.id {
            relay_target_badge(&relay.to, view, p)
        } else if relay.from_is_operator || relay.from_actor.eq_ignore_ascii_case("user") {
            ("← You".to_owned(), p.blue)
        } else {
            (
                format!("← {}", clip(model.label(&relay.from_actor), 16)),
                view.color(&relay.from_actor),
            )
        };
        let (kind_lbl, kind_tone) = relay_kind_badge(relay, p);
        let card_tone = if relay.problem {
            Some(CORAL)
        } else {
            Some(dir_tone)
        };

        let head = non_empty(&relay.headline)
            .or_else(|| non_empty(&relay.body_preview))
            .unwrap_or("");
        let preview = non_empty(&relay.body_preview)
            .filter(|bp| *bp != head && !head.contains(*bp));

        let resp = clickable_card(
            ui,
            ("drawer-pass-relay", person.id.as_str(), relay.id),
            card_tone,
            false,
            |ui| {
                ui.spacing_mut().item_spacing.y = 3.0_f32;
                egui::Sides::new()
                    .height(16.0_f32)
                    .spacing(4.0_f32)
                    .shrink_left()
                    .show(
                        ui,
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0_f32;
                            mini_mono_pill(ui, &dir_lbl, dir_tone, 15.0_f32);
                            mini_mono_pill(ui, &kind_lbl, kind_tone, 15.0_f32);
                        },
                        |ui| {
                            if relay.created > 0 {
                                ui.label(
                                    RichText::new(clock(relay.created))
                                        .monospace()
                                        .size(9.5_f32)
                                        .color(p.muted),
                                );
                            }
                        },
                    );

                if !head.is_empty() {
                    let head_excerpt = document::excerpt(head, 128);
                    ui.add(
                        egui::Label::new(
                            RichText::new(head_excerpt).size(11.5_f32).color(p.text),
                        )
                        .wrap()
                        .selectable(false),
                    );
                }
                if let Some(bp) = preview {
                    let bp_excerpt = document::excerpt(bp, 110);
                    ui.add(
                        egui::Label::new(
                            RichText::new(bp_excerpt).size(10.5_f32).color(p.muted),
                        )
                        .wrap()
                        .selectable(false),
                    );
                }
                if let Some(first_file) = relay.file_paths.first() {
                    ui.scope(|ui| {
                        ui.spacing_mut().interact_size.y = 16.0_f32;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0_f32;
                            let leaf = short_path_leaf(first_file);
                            mini_mono_pill(ui, &clip(leaf, 28), p.amber, 15.0_f32);
                            if relay.file_paths.len() > 1 {
                                let extra = relay.file_paths.len().saturating_sub(1);
                                ui.label(
                                    RichText::new(format!("+{extra}"))
                                        .monospace()
                                        .size(9.5_f32)
                                        .color(p.muted),
                                );
                            }
                        });
                    });
                }
            },
        );
        let resp = resp.on_hover_ui(|ui| {
            ui.label(format!("{dir_lbl} · {kind_lbl}"));
            if !head.is_empty() {
                ui.label(head);
            }
            if !relay.file_paths.is_empty() {
                ui.label(format!("Files: {}", relay.file_paths.join(", ")));
            }
            ui.weak("Click to inspect in Flow & Outputs");
        });
        if resp.clicked() {
            actions.push(Action::InspectFlowRelay {
                relay_id: relay.id,
                expand: false,
            });
        }
        ui.add_space(4.0_f32);
    }

    if filtered.len() > 5 {
        let toggle_lbl = if show_all {
            "Show newest 5".to_owned()
        } else {
            format!("Show all {}", filtered.len())
        };
        if subtle_expand_button(ui, &toggle_lbl).clicked() {
            if show_all {
                state.show_all_passes_persona = None;
            } else {
                state.show_all_passes_persona = Some(person.id.clone());
            }
        }
    }

    visible_len
}

fn scoped_persona_revision_indices(
    ledger: &FileRevisionLedger,
    persona_id: &str,
    eff_work: Option<&str>,
) -> Vec<usize> {
    let Some(all) = ledger.by_persona.get(persona_id) else {
        return Vec::new();
    };
    match eff_work {
        Some(wid) => all
            .iter()
            .copied()
            .filter(|&ri| ledger.revisions.get(ri).is_some_and(|r| r.work_id == wid))
            .collect(),
        None => all.clone(),
    }
}

fn scoped_persona_revision_count(
    ledger: &FileRevisionLedger,
    persona_id: &str,
    eff_work: Option<&str>,
) -> usize {
    let Some(all) = ledger.by_persona.get(persona_id) else {
        return 0;
    };
    match eff_work {
        Some(wid) => all
            .iter()
            .filter(|&&ri| ledger.revisions.get(ri).is_some_and(|r| r.work_id == wid))
            .count(),
        None => all.len(),
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_persona_visual_deltas(
    ui: &mut Ui,
    person: &PersonaNow,
    eff_work: Option<&str>,
    hue: Color32,
    state: &mut State,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    delta_view: &mut StageDeltaView,
    actions: &mut Actions,
    p: theme::Palette,
    dark: bool,
) {
    let rev_indices = scoped_persona_revision_indices(ledger, &person.id, eff_work);
    if rev_indices.is_empty() {
        return;
    }
    let rev_at = |i: usize| -> Option<&FileRevision> {
        rev_indices.get(i).and_then(|&ri| ledger.revisions.get(ri))
    };

    let total_revs = rev_indices.len();
    let newest_idx = total_revs.saturating_sub(1);
    let selected_idx = if delta_view.follow_live {
        newest_idx
    } else {
        delta_view
            .selected_rev_id
            .and_then(|sel_id| {
                rev_indices
                    .iter()
                    .rposition(|&ri| ledger.revisions.get(ri).is_some_and(|r| r.id == sel_id))
            })
            .unwrap_or(newest_idx)
    };
    let Some(selected_rev) = rev_at(selected_idx) else {
        return;
    };
    let step_num = selected_idx.saturating_add(1);

    let expanded_for_persona = delta_view.expanded
        && (delta_view.persona_filter.as_deref() == Some(person.id.as_str())
            || delta_view.selected_rev_id.is_some_and(|sid| {
                ledger.revision_by_id(sid).is_some_and(|r| {
                    r.persona_id == person.id
                        && eff_work.is_none_or(|wid| r.work_id == wid)
                })
            }));

    let first_is_workspace = matches!(selected_rev.source, RevisionSource::Workspace { .. });
    let has_mixed_sources = rev_indices.iter().any(|&ri| {
        ledger
            .revisions
            .get(ri)
            .is_some_and(|r| matches!(r.source, RevisionSource::Workspace { .. }) != first_is_workspace)
    });

    // Section header (height-bounded Sides)
    ui.add_space(12.0_f32);
    let narrow_hdr = ui.available_width() < 275.0_f32;
    egui::Sides::new()
        .height(22.0_f32)
        .spacing(6.0_f32)
        .shrink_left()
        .show(
            ui,
            |ui| {
                ui.spacing_mut().item_spacing.x = 5.0_f32;
                if person.state.is_live() {
                    let (dot_r, _) =
                        ui.allocate_exact_size(vec2(8.0_f32, 8.0_f32), Sense::hover());
                    let dot_ink = p.ink(TEAL);
                    ui.painter().circle_filled(
                        dot_r.center(),
                        3.8_f32,
                        dot_ink.gamma_multiply(0.24_f32),
                    );
                    ui.painter().circle_filled(dot_r.center(), 2.2_f32, dot_ink);
                }
                design::quiet_section_label(ui, &format!("Visual deltas · {total_revs}"));
                if has_mixed_sources {
                    let (sel_src_tag, sel_src_tone) = revision_source_tag(selected_rev, p);
                    micro_source_tag(ui, sel_src_tag, sel_src_tone);
                }
            },
            |ui| {
                let expand_lbl = if narrow_hdr {
                    "Stage ↗"
                } else {
                    "Expand on Stage ↗"
                };
                if !expanded_for_persona
                    && delta_pill_button(ui, expand_lbl, TEAL, false, true)
                        .on_hover_text("Expand this visual diff sequence onto the Stage Canvas")
                        .clicked()
                {
                    delta_view.open_revision(selected_rev.id, Some(person.id.clone()), true);
                }
            },
        );
    ui.add_space(4.0_f32);

    if expanded_for_persona {
        // Sleek 34px banner while Stage Canvas owns the expanded diff viewport
        let banner_fill = dual_wash(p, dark, TEAL);
        let banner_border = dual_border(p, dark, TEAL);
        let banner_ink = p.ink_on(TEAL, banner_fill);
        egui::Frame::new()
            .fill(banner_fill)
            .stroke(Stroke::new(0.9_f32, banner_border))
            .corner_radius(7)
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::Sides::new()
                    .height(22.0_f32)
                    .spacing(6.0_f32)
                    .shrink_left()
                    .show(
                        ui,
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    design::semibold(
                                        format!(
                                            "Inspecting step {step_num}/{total_revs} on Stage Canvas"
                                        ),
                                        11.5_f32,
                                    )
                                    .color(banner_ink),
                                )
                                .truncate(),
                            );
                        },
                        |ui| {
                            if delta_pill_button(ui, "↙ Collapse", TEAL, true, true)
                                .on_hover_text("Return visual diff inspector into Focus Drawer")
                                .clicked()
                            {
                                delta_view.collapse();
                            }
                        },
                    );
            });
        return;
    }

    // 1. Virtualized Chronological Filmstrip — skipped when `total_revs <= 1` to reclaim 98px!
    let should_scroll_to_active = state.last_delta_scroll_rev != Some(selected_rev.id);
    if should_scroll_to_active {
        state.last_delta_scroll_rev = Some(selected_rev.id);
    }

    let target_lo = selected_idx.saturating_sub(3);
    let target_hi = selected_idx.saturating_add(2).min(newest_idx);
    delta_service.request(selected_rev.delta_key(), Priority::Interactive);
    if total_revs > 1 {
    for idx in (target_lo..=target_hi).rev() {
        if idx != selected_idx {
            if let Some(rev) = rev_at(idx) {
                delta_service.request(rev.delta_key(), Priority::Visible);
            }
        }
    }

    const CARD_W: f32 = 112.0_f32;
    const CARD_H: f32 = 88.0_f32;
    const CARD_GAP: f32 = 6.0_f32;
    let stride = CARD_W + CARD_GAP;
    let total_w = (total_revs as f32) * CARD_W + (total_revs.saturating_sub(1) as f32) * CARD_GAP;

    egui::ScrollArea::horizontal()
        .id_salt(("drawer-delta-strip", person.id.as_str(), eff_work))
        .max_height(98.0_f32)
        .auto_shrink([false, true])
        .show_viewport(ui, |ui, viewport| {
            let (content_rect, _) =
                ui.allocate_exact_size(vec2(total_w.max(1.0_f32), CARD_H), Sense::hover());

            if should_scroll_to_active {
                let sel_x = content_rect.left() + (selected_idx as f32) * stride;
                let sel_rect = egui::Rect::from_min_size(
                    pos2(sel_x, content_rect.top()),
                    vec2(CARD_W, CARD_H),
                );
                let align = if selected_idx == newest_idx {
                    egui::Align::Max
                } else {
                    egui::Align::Center
                };
                ui.scroll_to_rect(sel_rect.expand2(vec2(8.0_f32, 0.0_f32)), Some(align));
            }

            let vis_start = ((viewport.min.x / stride).floor().max(0.0_f32) as usize)
                .saturating_sub(1)
                .min(total_revs);
            let vis_end = (((viewport.max.x / stride).ceil().max(0.0_f32) as usize)
                .saturating_add(2))
            .max(vis_start)
            .min(total_revs);

            for idx in vis_start..vis_end {
                let Some(rev) = rev_at(idx) else {
                    continue;
                };
                let is_selected = idx == selected_idx;
                let step = idx.saturating_add(1);
                let card_rect = egui::Rect::from_min_size(
                    pos2(
                        content_rect.left() + (idx as f32) * stride,
                        content_rect.top(),
                    ),
                    vec2(CARD_W, CARD_H),
                );
                let resp = ui
                    .interact(
                        card_rect,
                        ui.make_persistent_id(("drawer-delta-card", person.id.as_str(), rev.id)),
                        Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand);

                if ui.is_rect_visible(card_rect) {
                    let in_target_window = idx >= target_lo && idx <= target_hi;
                    let thumb_delta = if should_scroll_to_active && !in_target_window {
                        delta_service.get(&rev.delta_key())
                    } else {
                        delta_service.get_or_request(
                            rev.delta_key(),
                            if is_selected {
                                Priority::Interactive
                            } else {
                                Priority::Visible
                            },
                        )
                    };
                    let hovered = resp.hovered() || resp.has_focus();
                    let card_fill = if is_selected {
                        p.panel
                            .lerp_to_gamma(hue, if dark { 0.16_f32 } else { 0.09_f32 })
                    } else if hovered {
                        p.panel
                            .lerp_to_gamma(p.hover, if dark { 0.45_f32 } else { 0.55_f32 })
                    } else {
                        p.canvas
                    };
                    let card_border = if is_selected {
                        Stroke::new(1.35_f32, p.ink_on(hue, card_fill))
                    } else if hovered {
                        Stroke::new(0.95_f32, dual_border(p, dark, hue))
                    } else {
                        Stroke::new(0.8_f32, p.border)
                    };
                    let painter = ui.painter().with_clip_rect(card_rect.intersect(ui.clip_rect()));
                    painter.rect(
                        card_rect,
                        egui::CornerRadius::same(6),
                        card_fill,
                        card_border,
                        egui::StrokeKind::Inside,
                    );

                    let inner_left = card_rect.left() + 5.0_f32;
                    let inner_w = CARD_W - 10.0_f32;

                    // Top step #k · rev_badge (+ source tag only when revisions span mixed sources)
                    let top_row_cy = card_rect.top() + 11.0_f32;
                    let src_reserved = if has_mixed_sources {
                        let (src_tag, src_tone) = revision_source_tag(rev, p);
                        let src_fill = dual_wash(p, dark, src_tone);
                        let src_border = dual_border(p, dark, src_tone);
                        let src_ink = p.ink_on(src_tone, src_fill);
                        let src_galley = egui::WidgetText::from(
                            design::mono_bold(src_tag, 10.0_f32).color(src_ink),
                        )
                        .into_galley(
                            ui,
                            Some(egui::TextWrapMode::Extend),
                            inner_w,
                            egui::FontSelection::Default,
                        );
                        let src_w = (src_galley.size().x + 6.0_f32).ceil();
                        let src_h = (src_galley.size().y + 2.0_f32).ceil();
                        let src_rect = egui::Rect::from_min_size(
                            pos2(
                                inner_left + inner_w - src_w,
                                (top_row_cy - src_h * 0.5_f32).max(card_rect.top() + 2.5_f32),
                            ),
                            vec2(src_w, src_h),
                        );
                        painter.rect(
                            src_rect,
                            egui::CornerRadius::same(3),
                            src_fill,
                            Stroke::new(0.65_f32, src_border),
                            egui::StrokeKind::Inside,
                        );
                        painter.galley(
                            pos2(
                                src_rect.left() + 3.0_f32,
                                src_rect.center().y - src_galley.size().y * 0.5_f32,
                            ),
                            src_galley,
                            src_ink,
                        );
                        src_w + 3.0_f32
                    } else {
                        0.0_f32
                    };

                    let top_text = format!("#{step} · {}", rev.rev_badge());
                    let top_col = if is_selected {
                        p.ink_on(hue, card_fill)
                    } else {
                        p.muted
                    };
                    let top_max_w = (inner_w - src_reserved).max(20.0_f32);
                    let top_galley = egui::WidgetText::from(
                        design::mono_bold(top_text, 10.0_f32).color(top_col),
                    )
                    .into_galley(
                        ui,
                        Some(egui::TextWrapMode::Truncate),
                        top_max_w,
                        egui::FontSelection::Default,
                    );
                    painter.galley(
                        pos2(
                            inner_left,
                            top_row_cy - top_galley.size().y * 0.5_f32,
                        ),
                        top_galley,
                        top_col,
                    );

                    // Middle 102x48px visual delta mini-thumb
                    let thumb_rect = egui::Rect::from_min_size(
                        pos2(inner_left, card_rect.top() + 21.0_f32),
                        vec2(inner_w, 48.0_f32),
                    );
                    paint_delta_mini_thumb(
                        ui,
                        thumb_rect,
                        rev,
                        thumb_delta.as_deref(),
                        delta_service,
                        hue,
                        p,
                        dark,
                    );

                    // Bottom truncated filename
                    let name_col = if is_selected { p.text } else { p.muted };
                    let name_galley = egui::WidgetText::from(
                        RichText::new(rev.short_name())
                            .size(9.5_f32)
                            .color(name_col),
                    )
                    .into_galley(
                        ui,
                        Some(egui::TextWrapMode::Truncate),
                        inner_w,
                        egui::FontSelection::Default,
                    );
                    painter.galley(
                        pos2(
                            inner_left,
                            card_rect.bottom() - name_galley.size().y - 3.5_f32,
                        ),
                        name_galley,
                        name_col,
                    );

                    let resp = resp.on_hover_ui(|ui| {
                        let tip_headline = delta_rev_headline(rev, thumb_delta.as_deref());
                        ui.label(format!(
                            "Step #{step}/{total_revs} · {} · {}\n{}\n{tip_headline}",
                            rev.rev_badge(),
                            revision_source_description(rev),
                            rev.current.path
                        ));
                    });
                    if resp.clicked() {
                        delta_view.selected_rev_id = Some(rev.id);
                        delta_view.follow_live = false;
                        delta_view.playing = false;
                    }
                } else if resp.clicked() {
                    delta_view.selected_rev_id = Some(rev.id);
                    delta_view.follow_live = false;
                    delta_view.playing = false;
                }
            }
        });
    }

    // 2. In-Place Preview-First Visual Inspector wrapped in `editorial_card` (matching 10dac3c)
    if total_revs > 1 {
        ui.add_space(6.0_f32);
    }
    let selected_delta =
        delta_service.get_or_request(selected_rev.delta_key(), Priority::Interactive);
    if let Some(prev_idx) = selected_idx.checked_sub(1) {
        if let Some(prev_rev) = rev_at(prev_idx) {
            delta_service.request(prev_rev.delta_key(), Priority::Prefetch);
        }
    }
    if let Some(next_rev) = rev_at(selected_idx.saturating_add(1)) {
        delta_service.request(next_rev.delta_key(), Priority::Prefetch);
    }

    let mut step_to_rev: Option<u64> = None;
    let mut toggle_live = false;
    editorial_card(ui, None, |ui| {
        if state.last_narrow_delta_rev != Some(selected_rev.id) {
            state.last_narrow_delta_rev = Some(selected_rev.id);
            state.delta_inspector.inspect_mode = None;
            state.delta_inspector.filter.clear();
        }
        let use_narrow_hunks = ui.available_width() < 460.0_f32
            && selected_delta
                .as_deref()
                .is_some_and(|res| narrow_diff_hunks_for(res, state.delta_inspector.inspect_mode).is_some());
        if use_narrow_hunks {
            if let Some(res) = selected_delta.as_deref() {
                paint_narrow_inline_diff_inspector(ui, selected_rev, res, state, p, dark);
            }
        } else {
            paint_delta_inspector(
                ui,
                selected_rev,
                selected_delta.as_deref(),
                delta_service,
                &mut state.delta_inspector,
                224.0_f32,
                crate::desktop::delta::ui::DeltaChromeMode::CompactEmbedded,
                p,
                dark,
            );
        }
        ui.add_space(4.0_f32);
        hairline_divider(ui);
        ui.add_space(2.0_f32);

        let avail_footer_w = ui.available_width();
        let narrow_footer = avail_footer_w < 300.0_f32;
        let tight_footer = avail_footer_w < 262.0_f32;
        let footer_gap = if tight_footer { 3.0_f32 } else { 4.0_f32 };
        let can_prev = selected_idx > 0;
        let can_next = selected_idx.saturating_add(1) < total_revs;
        let has_open_ref = !selected_rev.current.reference.trim().is_empty();
        let open_label = if narrow_footer { "Open ↗" } else { "Open file ↗" };
        let follow_live = delta_view.follow_live;

        egui::Sides::new()
            .height(22.0_f32)
            .spacing(footer_gap)
            .shrink_left()
            .show(
                ui,
                |ui| {
                    ui.spacing_mut().item_spacing.x = footer_gap;
                    if delta_pill_button(ui, "◀", p.muted, false, can_prev)
                        .on_hover_text("Previous revision")
                        .clicked()
                    {
                        if let Some(prev_idx) = selected_idx.checked_sub(1) {
                            if let Some(prev_rev) = rev_at(prev_idx) {
                                step_to_rev = Some(prev_rev.id);
                            }
                        }
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("{step_num}/{total_revs}"))
                                .monospace()
                                .size(10.5_f32)
                                .color(p.text),
                        )
                        .extend(),
                    );
                    if delta_pill_button(ui, "▶", p.muted, false, can_next)
                        .on_hover_text("Next revision")
                        .clicked()
                    {
                        if let Some(next_rev) = rev_at(selected_idx.saturating_add(1)) {
                            step_to_rev = Some(next_rev.id);
                        }
                    }
                    let live_streaming = person.state.is_live() && total_revs > 1;
                    let (live_label, live_tone, live_active, live_enabled, live_tip) =
                        if live_streaming {
                            (
                                if follow_live { "Live ●" } else { "Live" },
                                TEAL,
                                follow_live,
                                true,
                                if follow_live {
                                    "Following newest revision automatically"
                                } else {
                                    "Jump to newest revision and follow live updates"
                                },
                            )
                        } else {
                            let can_jump_latest = total_revs > 1 && !follow_live;
                            (
                                "Latest",
                                p.muted,
                                false,
                                can_jump_latest,
                                if total_revs <= 1 {
                                    "Showing the only recorded revision"
                                } else if follow_live {
                                    "Showing newest revision"
                                } else {
                                    "Jump to newest revision"
                                },
                            )
                        };
                    if delta_pill_button(ui, live_label, live_tone, live_active, live_enabled)
                        .on_hover_text(live_tip)
                        .on_disabled_hover_text(live_tip)
                        .clicked()
                    {
                        toggle_live = true;
                    }
                },
                |ui| {
                    ui.spacing_mut().item_spacing.x = footer_gap;
                    if delta_pill_button(ui, open_label, p.muted, false, has_open_ref)
                        .on_hover_text("Open file in full viewer")
                        .clicked()
                    {
                        actions.push(Action::OpenResource(
                            selected_rev.current.reference.clone(),
                        ));
                    }
                },
            );
    });

    if let Some(target_id) = step_to_rev {
        delta_view.selected_rev_id = Some(target_id);
        delta_view.follow_live = false;
        delta_view.playing = false;
    }
    if toggle_live {
        delta_view.follow_live = !delta_view.follow_live;
        if delta_view.follow_live {
            delta_view.playing = false;
            if let Some(last) = rev_at(newest_idx) {
                delta_view.selected_rev_id = Some(last.id);
            }
        }
    }
}

struct NarrowDiffSpec<'a> {
    hunks: &'a [CodeHunkLine],
    added: usize,
    removed: usize,
    symbols: &'a [String],
    truncated: bool,
    has_preview: bool,
}

fn narrow_diff_hunks_for(
    res: &DeltaResult,
    inspect_mode: Option<InspectMode>,
) -> Option<NarrowDiffSpec<'_>> {
    match &res.visual {
        DeltaVisual::Code(c) => Some(NarrowDiffSpec {
            hunks: &c.hunks,
            added: c.added_lines,
            removed: c.removed_lines,
            symbols: &c.changed_symbols,
            truncated: c.truncated,
            has_preview: false,
        }),
        DeltaVisual::Document(d) => {
            let mode = inspect_mode.unwrap_or(match d.preview.default_mode {
                DefaultInspectMode::PreviewFirst => InspectMode::Preview,
                DefaultInspectMode::DiffFirst => InspectMode::Diff,
            });
            (mode == InspectMode::Diff).then_some(NarrowDiffSpec {
                hunks: &d.hunks,
                added: d.added_lines,
                removed: d.removed_lines,
                symbols: &[],
                truncated: d.truncated,
                has_preview: true,
            })
        }
        DeltaVisual::RichPreview(r) => {
            let mode = inspect_mode.unwrap_or(match r.preview.default_mode {
                DefaultInspectMode::PreviewFirst => InspectMode::Preview,
                DefaultInspectMode::DiffFirst => InspectMode::Diff,
            });
            if mode != InspectMode::Diff {
                return None;
            }
            let c = r.secondary_hunks.as_ref()?;
            Some(NarrowDiffSpec {
                hunks: &c.hunks,
                added: c.added_lines,
                removed: c.removed_lines,
                symbols: &c.changed_symbols,
                truncated: c.truncated,
                has_preview: true,
            })
        }
        _ => None,
    }
}

/// Narrow-drawer inline diff viewer with default soft-wrapping AND a toggleable
/// horizontal-scroll mode (`Scroll ↔`) so code lines are never clipped mid-token.
fn paint_narrow_inline_diff_inspector(
    ui: &mut Ui,
    rev: &FileRevision,
    res: &DeltaResult,
    state: &mut State,
    p: theme::Palette,
    dark: bool,
) {
    let Some(spec) = narrow_diff_hunks_for(res, state.delta_inspector.inspect_mode) else {
        return;
    };
    let media_opt = (!rev.current.media.trim().is_empty()).then_some(rev.current.media.as_str());
    let fmt_pres = res
        .visual
        .preview()
        .map(|pl| pl.probe.presentation)
        .unwrap_or_else(|| crate::desktop::renderers::probe_path(&rev.current.path, media_opt));
    let rev_badge = rev.rev_badge();

    ui.spacing_mut().item_spacing.y = 4.0_f32;

    // Row 1: `[FMT] filename` + `vN` badge
    egui::Sides::new()
        .height(20.0_f32)
        .spacing(5.0_f32)
        .shrink_left()
        .show(
            ui,
            |ui| {
                ui.spacing_mut().item_spacing.x = 5.0_f32;
                micro_source_tag(ui, fmt_pres.tag, fmt_pres.color);
                ui.add(
                    egui::Label::new(
                        design::semibold(rev.short_name(), 12.0_f32).color(p.text),
                    )
                    .truncate(),
                )
                .on_hover_text(&rev.current.path);
            },
            |ui| {
                micro_source_tag(ui, &rev_badge, p.muted);
            },
        );

    // Row 2: `+N −M` badges on left | `[Wrap / Scroll ↔]` + optional `[Preview]` on right
    let mut toggle_wrap = false;
    let mut switch_to_preview = false;
    egui::Sides::new()
        .height(20.0_f32)
        .spacing(4.0_f32)
        .shrink_left()
        .show(
            ui,
            |ui| {
                ui.spacing_mut().item_spacing.x = 4.0_f32;
                if spec.added > 0 {
                    micro_source_tag(ui, &format!("+{}", spec.added), theme::GREEN);
                }
                if spec.removed > 0 {
                    micro_source_tag(ui, &format!("−{}", spec.removed), CORAL);
                }
            },
            |ui| {
                ui.spacing_mut().item_spacing.x = 4.0_f32;
                if spec.has_preview
                    && delta_pill_button(ui, "Preview", p.blue, false, true)
                        .on_hover_text("Switch to rich rendered preview")
                        .clicked()
                {
                    switch_to_preview = true;
                }
                let wrap_on = !state.narrow_diff_no_wrap;
                let wrap_lbl = if wrap_on { "Wrap ↩" } else { "Scroll ↔" };
                if delta_pill_button(ui, wrap_lbl, TEAL, wrap_on, true)
                    .on_hover_text(if wrap_on {
                        "Wrapping long diff lines · click for horizontal scroll"
                    } else {
                        "Horizontal scroll active · click to wrap long diff lines"
                    })
                    .clicked()
                {
                    toggle_wrap = true;
                }
            },
        );
    if toggle_wrap {
        state.narrow_diff_no_wrap = !state.narrow_diff_no_wrap;
    }
    if switch_to_preview {
        state.delta_inspector.inspect_mode = Some(InspectMode::Preview);
    }

    if !spec.symbols.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(4.0_f32, 3.0_f32);
            for sym in spec.symbols.iter().take(4) {
                micro_source_tag(ui, &clip(sym, 22), p.purple);
            }
            if spec.symbols.len() > 4 {
                ui.label(
                    RichText::new(format!("+{}", spec.symbols.len() - 4))
                        .monospace()
                        .size(9.5_f32)
                        .color(p.muted),
                );
            }
        });
    }

    let add_bg = dual_wash(p, dark, theme::GREEN);
    let del_bg = dual_wash(p, dark, CORAL);
    let add_ink = p.ink_on(theme::GREEN, add_bg);
    let del_ink = p.ink_on(CORAL, del_bg);
    let wrap_lines = !state.narrow_diff_no_wrap;

    egui::Frame::new()
        .fill(p.field)
        .stroke(Stroke::new(0.85_f32, p.hairline))
        .corner_radius(6)
        .inner_margin(egui::Margin::symmetric(0, 3))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.visuals_mut().clip_rect_margin = 0.0_f32;
            if spec.hunks.is_empty() {
                ui.horizontal(|ui| {
                    ui.add_space(8.0_f32);
                    ui.label(
                        RichText::new("No textual diff hunks.")
                            .size(11.5_f32)
                            .color(p.muted),
                    );
                });
                return;
            }

            let scroll = if wrap_lines {
                egui::ScrollArea::vertical()
            } else {
                egui::ScrollArea::both()
            };
            scroll
                .id_salt(("drawer-narrow-diff", rev.id, wrap_lines))
                .max_height(196.0_f32)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0_f32;
                    let row_min_w = ui.available_width().max(120.0_f32);
                    for line in spec.hunks.iter().take(240) {
                        let (row_bg, bar_col, sign, sign_col) = if line.kind > 0 {
                            (Some(add_bg), Some(add_ink), "+", add_ink)
                        } else if line.kind < 0 {
                            (Some(del_bg), Some(del_ink), "−", del_ink)
                        } else {
                            (None, None, " ", p.muted)
                        };
                        let line_bg = row_bg.unwrap_or(p.field);
                        let text_col = p.ink_on(p.text, line_bg);
                        let num_col = p.ink_on(p.muted_subtle(), line_bg);
                        let num_txt = line
                            .new_line
                            .or(line.old_line)
                            .map(|n| format!("{n:>4}"))
                            .unwrap_or_else(|| "    ".to_owned());

                        let row_resp = egui::Frame::new()
                            .fill(row_bg.unwrap_or(Color32::TRANSPARENT))
                            .inner_margin(egui::Margin {
                                left: 5,
                                right: 6,
                                top: 1,
                                bottom: 1,
                            })
                            .show(ui, |ui| {
                                if wrap_lines {
                                    ui.set_width((row_min_w - 11.0_f32).max(80.0_f32));
                                } else {
                                    ui.set_min_width((row_min_w - 11.0_f32).max(80.0_f32));
                                }
                                ui.horizontal_top(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0_f32;
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&num_txt)
                                                .monospace()
                                                .size(9.5_f32)
                                                .color(num_col),
                                        )
                                        .wrap_mode(egui::TextWrapMode::Extend)
                                        .selectable(false),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(sign)
                                                .monospace()
                                                .size(10.5_f32)
                                                .color(sign_col),
                                        )
                                        .wrap_mode(egui::TextWrapMode::Extend)
                                        .selectable(false),
                                    );
                                    let code_rt = RichText::new(&line.text)
                                        .monospace()
                                        .size(10.5_f32)
                                        .color(text_col);
                                    if wrap_lines {
                                        ui.add(
                                            egui::Label::new(code_rt).wrap().selectable(true),
                                        );
                                    } else {
                                        ui.add(
                                            egui::Label::new(code_rt)
                                                .wrap_mode(egui::TextWrapMode::Extend)
                                                .selectable(true),
                                        );
                                    }
                                });
                            })
                            .response;
                        if let Some(bc) = bar_col {
                            let rr = row_resp.rect;
                            ui.painter().rect_filled(
                                egui::Rect::from_min_size(rr.min, vec2(2.5_f32, rr.height())),
                                egui::CornerRadius::ZERO,
                                bc,
                            );
                        }
                    }
                    if spec.hunks.len() > 240 {
                        ui.horizontal(|ui| {
                            ui.add_space(8.0_f32);
                            ui.label(
                                RichText::new(format!(
                                    "… {} more lines — Expand on Stage ↗ for full diff",
                                    spec.hunks.len() - 240
                                ))
                                .monospace()
                                .size(9.5_f32)
                                .color(p.muted),
                            );
                        });
                    }
                    ui.add_space(6.0_f32);
                });
        });

    if spec.truncated {
        ui.label(
            design::italic(
                "Diff truncated to preview budget · full file retained in workspace",
                10.2_f32,
            )
            .color(p.muted),
        );
    }
}

fn compact_radar_axis_3char(label: &str) -> &str {
    match label {
        "Expl" | "exploration" => "EXP",
        "Verif" | "verification" => "VER",
        "Clar" | "clarification" => "CLR",
        "Coll" | "collaboration" => "COL",
        "Chal" | "challenge" => "CHL",
        "Rev" | "revision" => "REV",
        "Intg" | "integration" => "INT",
        "Pers" | "persistence" => "PER",
        "Init" | "initiative" => "INI",
        "Warm" | "warmth" => "WRM",
        "Asst" | "assertiveness" => "AST",
        "Det" | "detail" => "DET",
        other => other
            .char_indices()
            .nth(3)
            .map_or(other, |(idx, _)| &other[..idx]),
    }
}

fn paint_compact_radar(
    ui: &mut Ui,
    live: &[(String, f32)],
    base: &[(String, f32)],
    is_contextual: bool,
    hue: Color32,
    p: theme::Palette,
) {
    const MAX_SPOKES: usize = 16;
    let dark = palette_is_dark(p);
    let side = 130.0_f32;
    let (rect, resp) = ui.allocate_exact_size(vec2(side, side), Sense::hover());
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    let center = rect.center();
    let radius = 35.0_f32;
    let display_pts = if is_contextual {
        live
    } else if !base.is_empty() {
        base
    } else {
        live
    };
    let n = display_pts.len().clamp(1, MAX_SPOKES);

    // Subtle recessed optical plinth
    painter.circle_filled(center, radius + 3.5_f32, p.plinth);
    painter.circle_stroke(
        center,
        radius + 3.5_f32,
        Stroke::new(
            0.75_f32,
            if dark {
                p.hairline
            } else {
                p.border.lerp_to_gamma(p.muted, 0.55_f32)
            },
        ),
    );

    let point_for = |i: usize, val: f32| -> Pos2 {
        let angle = std::f32::consts::TAU * i as f32 / n as f32 - std::f32::consts::FRAC_PI_2;
        let clamped = if val.is_finite() {
            val.clamp(-1.0_f32, 1.0_f32)
        } else {
            0.0_f32
        };
        let norm = (clamped + 1.0_f32) * 0.5_f32;
        let r = radius * (0.14_f32 + 0.86_f32 * norm);
        center + vec2(angle.cos() * r, angle.sin() * r)
    };

    // Determine hovered spoke sector for interactive inspection (including outer 3-char label ring)
    let hovered_idx = resp.hover_pos().and_then(|ptr| {
        let d = ptr - center;
        if d.length() > side * 0.5_f32 || display_pts.is_empty() {
            return None;
        }
        let mut a = d.y.atan2(d.x) + std::f32::consts::FRAC_PI_2;
        if a < 0.0_f32 {
            a += std::f32::consts::TAU;
        }
        let sector = std::f32::consts::TAU / n as f32;
        Some(((a + sector * 0.5_f32) / sector).floor() as usize % n)
    });

    // Spokes + subtle outer calibration ticks + collision-free perimeter axis labels
    let spoke_stroke = if dark {
        Stroke::new(0.55_f32, p.border.gamma_multiply(0.55_f32))
    } else {
        Stroke::new(0.65_f32, p.muted.gamma_multiply(0.28_f32))
    };
    let tick_stroke = Stroke::new(
        0.9_f32,
        if dark {
            p.muted.gamma_multiply(0.5_f32)
        } else {
            p.muted.gamma_multiply(0.55_f32)
        },
    );
    let ink = p.ink(hue);
    let hot_spoke_col = ink.gamma_multiply(0.75_f32);
    let hot_tick_col = ink;
    let label_col_idle = p.muted;
    let label_font = FontId::proportional(8.5_f32);

    let mut label_items: Vec<(egui::Vec2, f32, egui::Vec2)> = Vec::with_capacity(n);
    let mut label_galleys: Vec<(usize, Arc<egui::Galley>)> = Vec::with_capacity(n);
    for i in 0..n {
        let angle = std::f32::consts::TAU * i as f32 / n as f32 - std::f32::consts::FRAC_PI_2;
        let dir = vec2(angle.cos(), angle.sin());
        let is_hot = hovered_idx == Some(i);
        painter.line_segment(
            [center, center + dir * radius],
            if is_hot {
                Stroke::new(1.0_f32, hot_spoke_col)
            } else {
                spoke_stroke
            },
        );
        painter.line_segment(
            [center + dir * radius, center + dir * (radius + 2.5_f32)],
            if is_hot {
                Stroke::new(1.3_f32, hot_tick_col)
            } else {
                tick_stroke
            },
        );
        if let Some((axis_id, _)) = display_pts.get(i) {
            let short = compact_radar_axis_3char(axis_id);
            let galley = ui.painter().layout_no_wrap(
                short.to_owned(),
                label_font.clone(),
                Color32::PLACEHOLDER,
            );
            label_items.push((dir, 5.5_f32, galley.size()));
            label_galleys.push((i, galley));
        }
    }
    if !label_items.is_empty() {
        let label_rects = super::super::super::radar::layout_radar_perimeter_labels(
            center,
            radius,
            rect.shrink(1.0_f32),
            &label_items,
        );
        for ((i, galley), lr) in label_galleys.into_iter().zip(label_rects) {
            let is_hot = hovered_idx == Some(i);
            painter.galley(
                lr.min,
                galley,
                if is_hot { hot_tick_col } else { label_col_idle },
            );
        }
    }

    // Outer rim + dashed neutral 0.0 reference ring
    let rim_stroke = if dark {
        Stroke::new(0.8_f32, p.border)
    } else {
        Stroke::new(0.9_f32, p.border.lerp_to_gamma(p.muted, 0.34_f32))
    };
    painter.circle_stroke(center, radius, rim_stroke);
    let zero_stroke = if dark {
        Stroke::new(0.75_f32, p.muted.gamma_multiply(0.46_f32))
    } else {
        Stroke::new(0.85_f32, p.muted.gamma_multiply(0.60_f32))
    };
    paint_dashed_circle(
        &painter,
        center,
        radius * RADAR_ZERO_RATIO,
        zero_stroke,
        radar_zero_dashes(radius, n),
    );

    let paint_fan_fill = |pts: &[Pos2], fill: Color32| {
        if pts.len() < 3 || !center.is_finite() || !pts.iter().all(|pt| pt.is_finite()) {
            return;
        }
        design::paint_pooled_mesh(&painter, pts.len() + 1, pts.len() * 3, |mesh| {
            mesh.colored_vertex(center, fill);
            for &pt in pts {
                mesh.colored_vertex(pt, fill);
            }
            for i in 0..pts.len() {
                let next = (i + 1) % pts.len();
                mesh.add_triangle(0, (i + 1) as u32, (next + 1) as u32);
            }
        });
    };

    if is_contextual {
        // Baseline ghost polygon (stack buffer — zero Vec allocation)
        if !base.is_empty() && n >= 3 {
            let mut base_pts = [Pos2::ZERO; MAX_SPOKES];
            for (i, (axis_id, _)) in display_pts.iter().take(n).enumerate() {
                let bv = base
                    .iter()
                    .find(|(k, _)| k == axis_id)
                    .or_else(|| base.get(i))
                    .map_or(0.0_f32, |(_, v)| *v);
                base_pts[i] = point_for(i, bv);
            }
            let base_stroke = if dark {
                Stroke::new(1.0_f32, p.muted.gamma_multiply(0.48_f32))
            } else {
                Stroke::new(1.1_f32, p.muted.gamma_multiply(0.62_f32))
            };
            for i in 0..n {
                let next = (i + 1) % n;
                painter.line_segment([base_pts[i], base_pts[next]], base_stroke);
            }
        }

        // Live colored polygon (single indexed Mesh fan + zero-alloc line segments + vertex dots)
        if n >= 3 {
            let mut live_pts = [Pos2::ZERO; MAX_SPOKES];
            for (i, (_, v)) in display_pts.iter().take(n).enumerate() {
                live_pts[i] = point_for(i, *v);
            }
            let fill = ink.gamma_multiply(if dark { 0.24_f32 } else { 0.20_f32 });
            paint_fan_fill(&live_pts[..n], fill);
            let live_stroke = Stroke::new(1.55_f32, ink);
            for i in 0..n {
                let next = (i + 1) % n;
                painter.line_segment([live_pts[i], live_pts[next]], live_stroke);
            }
            for (i, &pt) in live_pts[..n].iter().enumerate() {
                let r = if hovered_idx == Some(i) { 2.8_f32 } else { 1.6_f32 };
                painter.circle_filled(pt, r, ink);
            }
        }
    } else if n >= 3 {
        // Baseline-only polygon tinted with persona's living jewel hue (never dead gray)
        let mut base_pts = [Pos2::ZERO; MAX_SPOKES];
        for (i, (_, v)) in display_pts.iter().take(n).enumerate() {
            base_pts[i] = point_for(i, *v);
        }
        let fill = ink.gamma_multiply(if dark { 0.16_f32 } else { 0.12_f32 });
        paint_fan_fill(&base_pts[..n], fill);
        let outline = Stroke::new(
            1.40_f32,
            ink.gamma_multiply(if dark { 0.78_f32 } else { 0.84_f32 }),
        );
        for i in 0..n {
            let next = (i + 1) % n;
            painter.line_segment([base_pts[i], base_pts[next]], outline);
        }
        for (i, &pt) in base_pts[..n].iter().enumerate() {
            let is_hot = hovered_idx == Some(i);
            let r = if is_hot { 2.6_f32 } else { 1.5_f32 };
            painter.circle_filled(
                pt,
                r,
                if is_hot {
                    ink
                } else {
                    ink.gamma_multiply(0.82_f32)
                },
            );
        }
    }

    if let Some(i) = hovered_idx {
        if let Some((axis_id, val)) = display_pts.get(i) {
            let contract = super::super::super::radar::standard_contract();
            let axis_meta = contract.outputs.get(i);
            let full_name = axis_meta
                .map(|ax| super::super::super::title(&ax.id))
                .unwrap_or_else(|| axis_id.clone());
            let meaning = axis_meta.map(|ax| ax.meaning.as_str()).unwrap_or("");
            resp.on_hover_ui(|ui| {
                if is_contextual {
                    let bv = base
                        .iter()
                        .find(|(k, _)| k == axis_id)
                        .or_else(|| base.get(i))
                        .map(|(_, v)| *v);
                    match bv {
                        Some(b) => {
                            ui.label(
                                design::semibold(format!("{full_name}: {:+.2}", *val), 12.0_f32)
                                    .color(p.text),
                            );
                            ui.label(
                                RichText::new(format!("Baseline: {:+.2} (Δ {:+.2})", b, *val - b))
                                    .monospace()
                                    .size(10.5_f32)
                                    .color(p.muted),
                            );
                        }
                        None => {
                            ui.label(
                                design::semibold(format!("{full_name}: {:+.2}", *val), 12.0_f32)
                                    .color(p.text),
                            );
                        }
                    }
                } else {
                    ui.label(
                        design::semibold(format!("{full_name}: {:+.2}", *val), 12.0_f32)
                            .color(p.text),
                    );
                    ui.label(
                        RichText::new("Baseline — no contextual appraisal yet")
                            .size(10.5_f32)
                            .color(p.muted),
                    );
                }
                if !meaning.is_empty() {
                    ui.add_space(2.0_f32);
                    ui.add(
                        egui::Label::new(RichText::new(meaning).size(10.5_f32).color(p.muted))
                            .wrap(),
                    );
                }
            });
        }
    }
}

fn paint_top_drives(ui: &mut Ui, person: &PersonaNow, hue: Color32, p: theme::Palette) {
    let ink = p.ink(hue);
    for drive in person.top_drives.iter().take(5) {
        let val = if drive.value.is_finite() { drive.value } else { 0.0_f32 };
        let delta = (drive.delta.is_finite() && drive.delta.abs() >= 0.015_f32)
            .then_some(drive.delta);
        let label = non_empty(&drive.label).unwrap_or(&drive.id);

        let val_galley = egui::WidgetText::from(
            design::mono_bold(format!("{val:+.2}"), 10.5_f32).color(p.text),
        )
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        );
        let delta_galley = delta.map(|d| {
            let d_col = p.ink(if d > 0.0_f32 { TEAL } else { CORAL });
            let g = egui::WidgetText::from(
                RichText::new(format!("{d:+.2}"))
                    .monospace()
                    .size(9.5_f32)
                    .color(d_col),
            )
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::FontSelection::Default,
            );
            (g, d_col)
        });

        let row_w = ui.available_width().max(72.0_f32);
        let right_w = val_galley.size().x
            + delta_galley
                .as_ref()
                .map_or(0.0_f32, |(g, _)| g.size().x + 4.0_f32);
        let max_label_w = (row_w - right_w - 6.0_f32).max(16.0_f32);
        let label_galley = egui::WidgetText::from(
            RichText::new(label).size(11.5_f32).color(p.text),
        )
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            max_label_w,
            egui::FontSelection::Default,
        );
        let row_h = label_galley
            .size()
            .y
            .max(val_galley.size().y)
            .max(delta_galley.as_ref().map_or(0.0_f32, |(g, _)| g.size().y))
            .ceil()
            .max(14.0_f32);
        let (rect, resp) = ui.allocate_exact_size(vec2(row_w, row_h), Sense::hover());
        let painter = ui.painter();
        painter.galley(
            pos2(rect.left(), rect.center().y - label_galley.size().y * 0.5_f32),
            label_galley,
            p.text,
        );
        let mut right_x = rect.right();
        if let Some((dg, d_col)) = delta_galley {
            right_x -= dg.size().x;
            painter.galley(
                pos2(right_x, rect.center().y - dg.size().y * 0.5_f32),
                dg,
                d_col,
            );
            right_x -= 4.0_f32;
        }
        right_x -= val_galley.size().x;
        painter.galley(
            pos2(right_x, rect.center().y - val_galley.size().y * 0.5_f32),
            val_galley,
            p.text,
        );
        resp.on_hover_ui(|ui| {
            match delta {
                Some(d) => ui.label(format!("{label}: {val:+.2} (Δ {d:+.2})")),
                None => ui.label(format!("{label}: {val:+.2}")),
            };
        });

        paint_bipolar_bar(
            ui,
            val,
            if val >= 0.0_f32 { ink } else { p.ink(p.amber) },
            5.0_f32,
            p,
        );
        ui.add_space(4.0_f32);
    }
}

pub(crate) fn format_vad_channel(val: Option<f32>) -> String {
    match val.filter(|v| v.is_finite()) {
        Some(v) => format!("{v:+.2}"),
        None => "—".to_owned(),
    }
}

pub(crate) fn vad_trim_caption(
    channels: Option<[Option<f32>; 3]>,
    is_contextual: bool,
) -> Option<&'static str> {
    if !is_contextual {
        return Some("Resting trim (unobserved)");
    }
    let ch = channels?;
    let observed_count = ch.iter().filter(|v| v.is_some_and(f32::is_finite)).count();
    if observed_count == 0 {
        return Some("Resting trim (unobserved)");
    }
    let all_observed_neutral = ch
        .iter()
        .flatten()
        .filter(|v| v.is_finite())
        .all(|v| v.abs() < 0.005_f32);
    if all_observed_neutral {
        Some("Neutral (observed 0.00)")
    } else if observed_count < 3 {
        Some("Partial appraisal — dashed channels unobserved")
    } else {
        None
    }
}

fn paint_dashed_resting_bar(ui: &mut Ui, height: f32, p: theme::Palette) {
    let w = ui.available_width().max(24.0_f32);
    let (rect, _) = ui.allocate_exact_size(vec2(w, height), Sense::hover());
    let painter = ui.painter();
    let cy = rect.center().y;
    let stroke = Stroke::new(1.0_f32, p.muted.gamma_multiply(0.45_f32));
    let mut x = rect.left() + 1.0_f32;
    let right = rect.right() - 1.0_f32;
    while x < right {
        let x1 = (x + 3.5_f32).min(right);
        painter.line_segment([pos2(x, cy), pos2(x1, cy)], stroke);
        x += 6.5_f32;
    }
    let mid_x = rect.center().x;
    painter.line_segment(
        [pos2(mid_x, rect.top()), pos2(mid_x, rect.bottom())],
        Stroke::new(0.8_f32, p.muted.gamma_multiply(0.35_f32)),
    );
}

fn paint_vad_strip(
    ui: &mut Ui,
    channels: [Option<f32>; 3],
    hue: Color32,
    p: theme::Palette,
) {
    let [v, a, d] = channels;
    let items = [
        (
            "Valence",
            "Val",
            v.filter(|x| x.is_finite()),
            v.map_or(p.muted, |x| if x >= 0.0_f32 { theme::GREEN } else { CORAL }),
        ),
        (
            "Arousal",
            "Aro",
            a.filter(|x| x.is_finite()),
            a.map_or(p.muted, |x| if x >= 0.0_f32 { p.amber } else { TEAL }),
        ),
        (
            "Dominance",
            "Dom",
            d.filter(|x| x.is_finite()),
            if d.is_some() { hue } else { p.muted },
        ),
    ];
    let gap = 8.0_f32;
    let col_w = ((ui.available_width() - gap * 2.0_f32) / 3.0_f32).max(52.0_f32);
    let compact = col_w < 96.0_f32;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        for (full_name, short_name, val_opt, col) in items {
            let display_name = if compact { short_name } else { full_name };
            let inner = ui.allocate_ui(vec2(col_w, 34.0_f32), |ui| {
                ui.set_width(col_w);
                ui.vertical(|ui| {
                    let val_text = format_vad_channel(val_opt);
                    let val_col = if val_opt.is_some() {
                        p.text
                    } else {
                        p.muted_subtle()
                    };
                    let val_galley = egui::WidgetText::from(
                        design::mono_bold(val_text, 10.5_f32).color(val_col),
                    )
                    .into_galley(
                        ui,
                        Some(egui::TextWrapMode::Extend),
                        f32::INFINITY,
                        egui::FontSelection::Default,
                    );
                    let max_lbl_w = (col_w - val_galley.size().x - 4.0_f32).max(14.0_f32);
                    let lbl_galley = egui::WidgetText::from(
                        RichText::new(display_name)
                            .monospace()
                            .size(9.5_f32)
                            .color(p.muted),
                    )
                    .into_galley(
                        ui,
                        Some(egui::TextWrapMode::Truncate),
                        max_lbl_w,
                        egui::FontSelection::Default,
                    );
                    let row_h = lbl_galley.size().y.max(val_galley.size().y).ceil().max(13.0_f32);
                    let (rect, _) = ui.allocate_exact_size(vec2(col_w, row_h), Sense::hover());
                    let painter = ui.painter();
                    painter.galley(
                        pos2(rect.left(), rect.center().y - lbl_galley.size().y * 0.5_f32),
                        lbl_galley,
                        p.muted,
                    );
                    painter.galley(
                        pos2(
                            rect.right() - val_galley.size().x,
                            rect.center().y - val_galley.size().y * 0.5_f32,
                        ),
                        val_galley,
                        val_col,
                    );
                    match val_opt {
                        Some(val) => paint_bipolar_bar(ui, val, p.ink(col), 4.0_f32, p),
                        None => paint_dashed_resting_bar(ui, 4.0_f32, p),
                    }
                });
            });
            inner.response.on_hover_ui(|ui| match val_opt {
                Some(val) if val.abs() < 0.005_f32 => {
                    ui.label(format!("{full_name}: 0.00 (checked neutral, known=1)"));
                }
                Some(val) => {
                    ui.label(format!("{full_name}: {val:+.2} (observed)"));
                }
                None => {
                    ui.label(format!("{full_name}: — (unobserved, known=0)"));
                }
            });
        }
    });
}

fn paint_bipolar_bar(ui: &mut Ui, val: f32, bar_color: Color32, height: f32, p: theme::Palette) {
    let dark = palette_is_dark(p);
    let w = ui.available_width().max(24.0_f32);
    let (rect, _) = ui.allocate_exact_size(vec2(w, height), Sense::hover());
    let painter = ui.painter();
    let r = height * 0.5_f32;
    painter.rect_filled(rect, r, p.plinth);
    painter.rect_stroke(
        rect,
        r,
        Stroke::new(
            0.6_f32,
            if dark {
                p.hairline
            } else {
                p.border.lerp_to_gamma(p.muted, 0.55_f32)
            },
        ),
        egui::StrokeKind::Inside,
    );
    let mid_x = rect.center().x;
    let clamped = val.clamp(-1.0_f32, 1.0_f32);
    let half_w = rect.width() * 0.5_f32 - 1.0_f32;
    if clamped.abs() > 0.01_f32 && half_w > 1.0_f32 {
        let span = clamped.abs() * half_w;
        let fill_rect = if clamped >= 0.0_f32 {
            egui::Rect::from_min_max(
                pos2(mid_x, rect.top() + 0.5_f32),
                pos2((mid_x + span).min(rect.right() - 0.5_f32), rect.bottom() - 0.5_f32),
            )
        } else {
            egui::Rect::from_min_max(
                pos2((mid_x - span).max(rect.left() + 0.5_f32), rect.top() + 0.5_f32),
                pos2(mid_x, rect.bottom() - 0.5_f32),
            )
        };
        painter.rect_filled(fill_rect, r * 0.8_f32, bar_color);
    }
    painter.line_segment(
        [pos2(mid_x, rect.top()), pos2(mid_x, rect.bottom())],
        Stroke::new(0.9_f32, p.muted.gamma_multiply(0.55_f32)),
    );
}

/// Compact 1-2 line (`<= 115 chars`) italic voice line in the Persona hero so
/// the hero stays sleek (`~180px`) across all three tabs.
fn paint_hero_stance_line(ui: &mut Ui, quote: &str, hue: Color32, p: theme::Palette) {
    let dark = palette_is_dark(p);
    let quote_col = p
        .text
        .lerp_to_gamma(p.muted, if dark { 0.16_f32 } else { 0.12_f32 });
    let trimmed = quote.trim();
    let clean_quote = document::excerpt(trimmed, 115);
    let shown = if clean_quote.is_empty() {
        trimmed.to_owned()
    } else {
        clean_quote
    };
    let truncated = shown != trimmed;
    let quote_w = (ui.available_width() - 10.0_f32).max(40.0_f32);
    let inner = ui.horizontal(|ui| {
        ui.add_space(10.0_f32);
        ui.allocate_ui_with_layout(
            vec2(quote_w, 0.0_f32),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_width(quote_w);
                ui.set_max_width(quote_w);
                let resp = ui.add(
                    egui::Label::new(
                        design::italic(format!("“{shown}”"), 13.5_f32).color(quote_col),
                    )
                    .wrap(),
                );
                if truncated {
                    resp.on_hover_text(trimmed);
                }
            },
        );
    });
    let r = inner.response.rect;
    let spine = egui::Rect::from_min_max(
        pos2(r.left() + 1.5_f32, r.top() + 2.0_f32),
        pos2(r.left() + 3.5_f32, r.bottom() - 2.0_f32),
    );
    ui.painter().rect_filled(
        spine,
        egui::CornerRadius::same(1),
        p.ink(hue).gamma_multiply(0.72_f32),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_vad_helpers_distinguish_observed_neutral_from_unobserved_channels() {
        assert_eq!(format_vad_channel(Some(0.45)), "+0.45");
        assert_eq!(format_vad_channel(Some(0.0)), "+0.00");
        assert_eq!(format_vad_channel(None), "—");

        // 1-channel partial appraisal renders populated channel + partial caption
        assert_eq!(
            vad_trim_caption(Some([Some(0.6), None, None]), true),
            Some("Partial appraisal — dashed channels unobserved")
        );
        // 2-channel checked neutral (0.00, known=1) is explicitly distinct from unobserved
        assert_eq!(
            vad_trim_caption(Some([Some(0.0), Some(0.0), None]), true),
            Some("Neutral (observed 0.00)")
        );
        // Unobserved / baseline is labeled resting trim (unobserved)
        assert_eq!(
            vad_trim_caption(Some([None, None, None]), true),
            Some("Resting trim (unobserved)")
        );
        assert_eq!(
            vad_trim_caption(Some([Some(0.0), Some(0.0), Some(0.0)]), false),
            Some("Resting trim (unobserved)")
        );
    }
}
