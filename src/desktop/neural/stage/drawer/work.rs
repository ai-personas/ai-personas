//! `Focus::Work` work & outcomes hub and `Focus::Outcome` detail inspector.
use super::{
    composer::{paint_team_agreements_section, room_composer},
    count_label, dedup_timeline_indices, delivery_card, drawer_markdown, drawer_message_markdown,
    drawer_scroll_body, editorial_card, hairline_divider, heading, humanize_token, mono_badge,
    non_empty, outcome_display_status, outcome_row, ownership_state_color, persona_chip,
    secondary_link, section, section_with_meta, should_show_ownership_badge, status_pill,
    subtle_expand_button, timeline_entry_index, timeline_for_node, timeline_list, work_chip,
    OutcomeLinkedDeliveriesCache, State, CORAL, TEAL,
};
use super::super::{
    model::{
        clip, outcome_is_withdrawn, DeliveryNode, EntryKind, Node, OutcomeNode, StageModel,
    },
    Action, Actions, Focus, Tool, View,
};
use crate::desktop::{
    delta::{FileRevision, FileRevisionLedger},
    design, document, theme,
};
use eframe::egui::{self, vec2, Color32, RichText, Sense, Stroke, Ui};
use std::collections::BTreeSet;

const WORK_LIST_PAGE_SIZE: usize = 12;
const WORK_DELIVERY_SEARCH_CAP: usize = 40;

// ---------------------------------------------------------------------------
// 3. Focus::Work(id) — Work & Outcomes Hub
// ---------------------------------------------------------------------------

pub(super) fn work(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    id: &str,
    focus: &mut Focus,
    actions: &mut Actions,
) {
    let model = view.model;
    let Some(w) = model.work(id) else {
        heading(ui, "Work", None, None, id, focus, actions, true);
        ui.weak("Work not found.");
        return;
    };
    let p = theme::palette(ui);

    // Clear per-work search & pagination expansion when switching to a different work
    if state.delivery_search_work != id {
        state.delivery_search_work = id.to_owned();
        state.delivery_search.clear();
        state.delivery_search_cache = None;
        state.show_all_outcomes_work.clear();
        state.show_all_deliveries_work.clear();
    }

    let phase_tone = if w.is_open() { Some(p.accent) } else { None };
    let phase_label = humanize_token(&w.phase);
    let eyebrow = if phase_label.is_empty() {
        "Work".to_owned()
    } else {
        format!("Work · {phase_label}")
    };
    heading(
        ui,
        &eyebrow,
        phase_tone,
        None,
        &w.title,
        focus,
        actions,
        true,
    );
    hairline_divider(ui);

    drawer_scroll_body(ui, ("stage-drawer-work", id), 4, 24, |ui| {
    // Compact summary pills
    let has_summary_pills = w.deliveries_accepted > 0
        || w.deliveries_verified > 0
        || w.deliveries_issues > 0
        || w.open_requests > 0;
    if has_summary_pills {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0_f32, 3.0_f32);
            if w.deliveries_accepted > 0 {
                status_pill(
                    ui,
                    &format!("{} accepted", w.deliveries_accepted),
                    theme::GREEN,
                    false,
                );
            }
            if w.deliveries_verified > 0 {
                status_pill(
                    ui,
                    &format!("✓ {} checked", w.deliveries_verified),
                    TEAL,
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
            }
            if w.open_requests > 0 {
                status_pill(
                    ui,
                    &count_label(w.open_requests, "open request", "open requests"),
                    p.amber,
                    false,
                );
            }
        });
    }

    // Clickable 28px member persona sigils (only when room_composer isn't shown right below)
    if !w.is_open() && !w.members.is_empty() {
        if has_summary_pills {
            ui.add_space(6.0_f32);
        }
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0_f32, 6.0_f32);
            for m in &w.members {
                let (rect, resp) =
                    ui.allocate_exact_size(vec2(28.0_f32, 28.0_f32), Sense::click());
                let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                view.paint_sigil(ui, rect, m);
                if resp.hovered() || resp.has_focus() {
                    ui.painter().circle_stroke(
                        rect.center(),
                        15.0_f32,
                        Stroke::new(1.5_f32, p.ink(view.color(m))),
                    );
                }
                let resp = resp.on_hover_ui(|ui| {
                    match model.persona(m) {
                        Some(person) if !person.doing.trim().is_empty() => {
                            ui.label(format!(
                                "{} · {}\n{}",
                                person.label,
                                person.state.label(),
                                clip(&person.doing, 90)
                            ));
                        }
                        Some(person) => {
                            ui.label(format!("{} · {}", person.label, person.state.label()));
                        }
                        None => {
                            ui.label(model.label(m));
                        }
                    }
                });
                if resp.clicked() {
                    *focus = Focus::Persona(m.clone());
                }
            }
        });
    }

    // Inline Brief (2-line excerpt + More ▾ / Amend… — never an empty chrome-only box)
    let brief_trimmed = w.need.trim();
    let has_brief = !brief_trimmed.is_empty();
    if has_brief || w.is_open() {
        let brief_open = state.work_brief_open_id.as_deref() == Some(id);
        let brief_excerpt = if has_brief {
            document::excerpt(brief_trimmed, 135)
        } else {
            String::new()
        };
        let brief_needs_more = has_brief
            && (brief_trimmed.chars().count() > 135
                || brief_trimmed.contains('\n')
                || brief_excerpt != brief_trimmed);
        ui.add_space(8.0_f32);
        editorial_card(ui, None, |ui| {
            ui.horizontal(|ui| {
                design::quiet_section_label(ui, "Brief");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                    if w.is_open() {
                        let can_amend = !view.busy;
                        let amend_resp = ui.add_enabled(
                            can_amend,
                            egui::Button::new(
                                RichText::new("Amend…").size(11.5_f32).color(p.muted),
                            )
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::NONE)
                            .corner_radius(5),
                        );
                        let amend_resp = if can_amend {
                            amend_resp.on_hover_cursor(egui::CursorIcon::PointingHand)
                        } else {
                            amend_resp
                        };
                        if amend_resp.clicked() {
                            actions.push(Action::AmendBrief);
                        }
                    }
                    if brief_needs_more {
                        let toggle_lbl = if brief_open { "Less ▴" } else { "More ▾" };
                        if secondary_link(ui, toggle_lbl).clicked() {
                            if brief_open {
                                state.work_brief_open_id = None;
                            } else {
                                state.work_brief_open_id = Some(id.to_owned());
                            }
                        }
                    }
                });
            });
            if has_brief {
                if brief_open && brief_needs_more {
                    hairline_divider(ui);
                    drawer_markdown(ui, &w.need);
                } else {
                    ui.add_space(3.0_f32);
                    ui.add(
                        egui::Label::new(
                            RichText::new(&brief_excerpt).size(12.0_f32).color(p.text),
                        )
                        .wrap(),
                    );
                }
            } else {
                ui.add_space(3.0_f32);
                ui.label(
                    RichText::new("No brief text recorded yet.")
                        .size(11.5_f32)
                        .color(p.muted),
                );
            }
        });
    }

    // Direct Inline Room Composer (open works only)
    if w.is_open() {
        let work_key = format!("work:{id}");
        section(ui, "Message room");
        room_composer(ui, view, state, &work_key, w, actions);
    }

    // Team Agreements
    if !w.agreements.is_empty() {
        paint_team_agreements_section(ui, view, &[w], 8, actions);
    }

    // Outcomes ({complete}/{active}, or (0) when none exist)
    let withdrawn_outcomes = w.outcomes.len().saturating_sub(w.outcomes_active);
    let outcomes_meta =
        (withdrawn_outcomes > 0).then(|| format!("{withdrawn_outcomes} withdrawn"));
    let outcomes_heading = if w.outcomes_active == 0 {
        "Outcomes (0)".to_owned()
    } else {
        format!("Outcomes ({}/{})", w.outcomes_complete, w.outcomes_active)
    };
    section_with_meta(ui, &outcomes_heading, outcomes_meta.as_deref());
    if w.outcomes.is_empty() {
        editorial_card(ui, None, |ui| {
            ui.label(
                RichText::new("No outcomes defined yet.")
                    .size(12.0_f32)
                    .color(p.muted),
            );
        });
    } else {
        let truncate_outcomes =
            w.outcomes.len() > WORK_LIST_PAGE_SIZE && state.show_all_outcomes_work != id;
        let visible_outcomes = if truncate_outcomes {
            &w.outcomes[..WORK_LIST_PAGE_SIZE]
        } else {
            w.outcomes.as_slice()
        };
        for r in visible_outcomes {
            outcome_row(ui, view, r, focus, true, true);
        }
        if truncate_outcomes {
            let label = format!("Show all {} outcomes", w.outcomes.len());
            if subtle_expand_button(ui, &label).clicked() {
                state.show_all_outcomes_work = id.to_owned();
            }
        }
    }

    // Deliverables ({count}) with Studio search field when > 6
    section_with_meta(ui, &format!("Deliverables ({})", w.deliveries.len()), None);
    if w.deliveries.len() > 6 {
        let _ = design::search_field(
            ui,
            &mut state.delivery_search,
            "Filter deliverables…",
            ("work-delivery-search", id),
        );
        ui.add_space(5.0_f32);
    }
    if w.deliveries.is_empty() {
        editorial_card(ui, None, |ui| {
            ui.label(
                RichText::new("No deliveries yet.")
                    .size(12.0_f32)
                    .color(p.muted),
            );
        });
    } else if state.delivery_search.trim().is_empty() {
        let truncate_deliveries =
            w.deliveries.len() > WORK_LIST_PAGE_SIZE && state.show_all_deliveries_work != id;
        let visible_deliveries = if truncate_deliveries {
            &w.deliveries[..WORK_LIST_PAGE_SIZE]
        } else {
            w.deliveries.as_slice()
        };
        for r in visible_deliveries {
            delivery_card(ui, view, r, focus, true);
        }
        if truncate_deliveries {
            let label = format!("Show all {} deliveries", w.deliveries.len());
            if subtle_expand_button(ui, &label).clicked() {
                state.show_all_deliveries_work = id.to_owned();
            }
        }
    } else {
        let filtered_deliveries = state.cached_delivery_search(model, w);
        if filtered_deliveries.is_empty() {
            ui.label(
                RichText::new("No deliverables match that filter.")
                    .size(12.0_f32)
                    .color(p.muted),
            );
        } else {
            let capped = filtered_deliveries.len() > WORK_DELIVERY_SEARCH_CAP;
            let visible = if capped {
                &filtered_deliveries[..WORK_DELIVERY_SEARCH_CAP]
            } else {
                filtered_deliveries
            };
            for r in visible {
                delivery_card(ui, view, r, focus, true);
            }
            if capped {
                ui.label(
                    RichText::new(format!(
                        "Showing first {WORK_DELIVERY_SEARCH_CAP} of {} matching deliveries — refine filter to narrow.",
                        filtered_deliveries.len()
                    ))
                    .size(11.0_f32)
                    .color(p.muted),
                );
            }
        }
    }

    // Subtle deep-tool row (omit duplicate Agreements link when Team Agreements card is shown)
    ui.add_space(8.0_f32);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(6.0_f32, 3.0_f32);
        if secondary_link(ui, "Activity board ↗").clicked() {
            actions.push(Action::OpenTool(Tool::Activity));
        }
        ui.label(RichText::new("·").color(p.muted));
        if secondary_link(ui, "Responsibilities ↗").clicked() {
            actions.push(Action::OpenTool(Tool::Responsibilities));
        }
        if w.agreements.is_empty() {
            ui.label(RichText::new("·").color(p.muted));
            if secondary_link(ui, "Agreements ↗").clicked() {
                actions.push(Action::OpenTool(Tool::Agreements));
            }
        }
    });

    // Work Timeline (last 30 non-quiet events)
    section(ui, "Timeline");
    timeline_for_node(ui, view, state, &Node::Work(id.to_owned()), focus, 30);
    ui.add_space(12.0_f32);
    });
}

// ---------------------------------------------------------------------------
// 4. Focus::Outcome(ref) — Outcome Detail
// ---------------------------------------------------------------------------

#[derive(Default)]
struct OutcomeArtifactSignals<'a> {
    exact_refs: BTreeSet<&'a str>,
    asset_stems: BTreeSet<&'a str>,
    norm_paths: BTreeSet<&'a str>,
    linked_deliveries: BTreeSet<&'a str>,
}

impl<'a> OutcomeArtifactSignals<'a> {
    fn record_ref(&mut self, fref: &'a str) {
        if let Some(clean) = non_empty(fref) {
            self.exact_refs.insert(clean);
            if let Some(stem) = asset_ref_stem(clean) {
                self.asset_stems.insert(stem);
            }
        }
    }

    fn record_path(&mut self, fpath: &'a str) {
        if let Some(clean) = norm_artifact_path(fpath) {
            self.norm_paths.insert(clean);
        }
    }

    fn record_rev(&mut self, rev: &'a FileRevision) {
        self.record_ref(&rev.current.reference);
        self.record_path(&rev.current.path);
        for dref in &rev.delivery_refs {
            if let Some(dr) = non_empty(dref) {
                self.linked_deliveries.insert(dr);
            }
        }
    }
}

fn asset_ref_stem(reference: &str) -> Option<&str> {
    let trimmed = reference.trim();
    if !trimmed.starts_with("asset:") {
        return None;
    }
    Some(trimmed.rsplit_once('@').map_or(trimmed, |(stem, _)| stem))
}

fn norm_artifact_path(path: &str) -> Option<&str> {
    let trimmed = path.trim().trim_start_matches("./").trim_start_matches('/');
    (!trimmed.is_empty()).then_some(trimmed)
}

fn outcome_link_matches(link: &Node, o: &OutcomeNode) -> bool {
    match link {
        Node::Outcome(lr) => {
            lr == &o.reference
                || (!o.id.is_empty()
                    && lr
                        .strip_prefix("outcome:")
                        .and_then(|rest| rest.strip_prefix(o.id.as_str()))
                        .is_some_and(|rest| rest.starts_with('@') || rest.is_empty()))
        }
        _ => false,
    }
}

fn collect_outcome_artifact_signals<'a>(
    model: &'a StageModel,
    ledger: &'a FileRevisionLedger,
    o: &OutcomeNode,
    owner: &str,
) -> OutcomeArtifactSignals<'a> {
    let mut signals = OutcomeArtifactSignals::default();

    for key in [o.reference.as_str(), o.id.as_str()] {
        if key.is_empty() {
            continue;
        }
        if let Some(seqs) = model.recent_by_outcome.get(key) {
            for &seq in seqs {
                if let Some(entry) = model.entry(seq) {
                    for link in &entry.links {
                        if let Node::Delivery(dref) = link {
                            if let Some(dr) = non_empty(dref) {
                                signals.linked_deliveries.insert(dr);
                            }
                        }
                    }
                    if let Some(fref) = entry.file_reference.as_deref() {
                        signals.record_ref(fref);
                    }
                    if let Some(fpath) = entry.file_path.as_deref() {
                        signals.record_path(fpath);
                    }
                }
            }
        }
    }

    for &idx in ledger.work_revision_indices(&o.work) {
        if let Some(rev) = ledger.revisions.get(idx) {
            if rev.persona_id == owner || rev.content_author == owner {
                signals.record_rev(rev);
            }
        }
    }
    if let Some(idxs) = ledger.by_persona.get(owner) {
        for &idx in idxs {
            if let Some(rev) = ledger.revisions.get(idx) {
                if rev.work_id.is_empty() {
                    signals.record_rev(rev);
                }
            }
        }
    }
    if let Some(seqs) = model.recent_by_persona.get(owner) {
        for &seq in seqs {
            if let Some(entry) = model.entry(seq) {
                if entry.work == o.work && entry.actor == owner {
                    if let Some(fref) = entry.file_reference.as_deref() {
                        signals.record_ref(fref);
                    }
                    if let Some(fpath) = entry.file_path.as_deref() {
                        signals.record_path(fpath);
                    }
                }
            }
        }
    }

    signals
}

fn delivery_contains_outcome_artifact(
    d: &DeliveryNode,
    o: &OutcomeNode,
    signals: &OutcomeArtifactSignals<'_>,
    ledger: &FileRevisionLedger,
    model: &StageModel,
    owner: &str,
) -> bool {
    if signals.linked_deliveries.contains(d.reference.as_str()) {
        return true;
    }
    if let Some(seqs) = model.recent_by_delivery.get(&d.reference) {
        if seqs.iter().filter_map(|&seq| model.entry(seq)).any(|e| {
            e.links.iter().any(|l| outcome_link_matches(l, o))
                || (!o.reference.is_empty() && e.summary.contains(o.reference.as_str()))
        }) {
            return true;
        }
    }
    if let Some(idxs) = ledger.by_delivery_ref.get(&d.reference) {
        if idxs.iter().filter_map(|&idx| ledger.revisions.get(idx)).any(|rev| {
            (rev.work_id.is_empty() || rev.work_id == o.work)
                && (rev.persona_id == owner || rev.content_author == owner)
        }) {
            return true;
        }
    }
    for art in &d.artifacts {
        if let Some(aref) = non_empty(&art.reference) {
            if signals.exact_refs.contains(aref) {
                return true;
            }
            if let Some(stem) = asset_ref_stem(aref) {
                if signals.asset_stems.contains(stem) {
                    return true;
                }
                if !o.description.is_empty() && o.description.contains(stem) {
                    return true;
                }
            }
            if !o.description.is_empty() && o.description.contains(aref) {
                return true;
            }
            if let Some(&idx) = ledger.by_asset_handle.get(aref) {
                if ledger.revisions.get(idx).is_some_and(|rev| {
                    (rev.work_id.is_empty() || rev.work_id == o.work)
                        && (rev.persona_id == owner || rev.content_author == owner)
                }) {
                    return true;
                }
            }
        }
        if let Some(apath) = norm_artifact_path(&art.path) {
            if signals.norm_paths.contains(apath) {
                return true;
            }
            if apath.len() >= 5 && !o.description.is_empty() && o.description.contains(apath) {
                return true;
            }
        }
    }
    false
}

pub(super) fn outcome(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    ledger: &FileRevisionLedger,
    reference: &str,
    focus: &mut Focus,
    actions: &mut Actions,
) {
    let model = view.model;
    let Some(o) = model.outcome(reference) else {
        heading(ui, "Outcome", None, None, reference, focus, actions, true);
        ui.weak("This outcome is no longer present.");
        return;
    };
    let p = theme::palette(ui);
    let withdrawn = outcome_is_withdrawn(o);
    let (state_label, tone) = outcome_display_status(o, p);
    let title = non_empty(&o.short_title)
        .map(str::to_owned)
        .unwrap_or_else(|| document::excerpt(&o.description, 68));

    let eyebrow = if state_label.is_empty() {
        "Outcome".to_owned()
    } else {
        format!("Outcome · {state_label}")
    };
    heading(
        ui,
        &eyebrow,
        Some(tone),
        None,
        &title,
        focus,
        actions,
        true,
    );
    hairline_divider(ui);

    drawer_scroll_body(ui, ("stage-drawer-outcome", reference), 4, 24, |ui| {
    let owner = non_empty(&o.owner);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(6.0_f32, 4.0_f32);
        if let Some(ow) = owner {
            persona_chip(ui, view, ow, focus);
        }
        if !o.work.is_empty() {
            work_chip(ui, model, &o.work, focus);
        }
        if should_show_ownership_badge(o, &state_label) {
            if let Some(own_state) = non_empty(&o.ownership_state) {
                let own_tone = ownership_state_color(own_state, p);
                status_pill(ui, &humanize_token(own_state), own_tone, false);
            }
        }
        if o.artifacts > 0 {
            mono_badge(
                ui,
                &count_label(o.artifacts, "artifact", "artifacts"),
                p.muted,
            );
        }
    });

    // Full outcome description (rendered markdown)
    section(ui, "Description");
    editorial_card(ui, (!withdrawn).then_some(tone), |ui| {
        if let Some(desc) = non_empty(&o.description) {
            drawer_message_markdown(ui, desc, 13.0_f32);
        } else {
            ui.label(
                RichText::new("No description recorded.")
                    .size(12.5_f32)
                    .color(p.muted),
            );
        }
    });

    // Remaining items (rendered markdown bullet list)
    if !o.remaining.is_empty() {
        section_with_meta(
            ui,
            "Remaining",
            Some(&format!("{}", o.remaining.len())),
        );
        editorial_card(ui, None, |ui| {
            let list = o
                .remaining
                .iter()
                .map(|item| format!("- {}", item.trim()))
                .collect::<Vec<_>>()
                .join("\n");
            drawer_message_markdown(ui, &list, 12.2_f32);
        });
    }

    // Linked deliveries on this work (cached by records/timeline/ledger generation)
    let linked_hit = state
        .outcome_linked_deliveries_cache
        .as_ref()
        .is_some_and(|c| {
            c.records_gen == model.records_generation
                && c.timeline_gen == model.timeline_generation
                && c.ledger_gen == ledger.generation
                && c.outcome_ref == reference
        });
    if !linked_hit {
        let artifact_signals =
            owner.map(|ow| collect_outcome_artifact_signals(model, ledger, o, ow));
        let delivery_refs: Vec<String> = model
            .deliveries
            .iter()
            .filter(|d| {
                d.work == o.work
                    && match (owner, artifact_signals.as_ref()) {
                        (Some(ow), Some(signals)) => {
                            d.owner == ow
                                || delivery_contains_outcome_artifact(
                                    d, o, signals, ledger, model, ow,
                                )
                        }
                        _ => true,
                    }
            })
            .map(|d| d.reference.clone())
            .collect();
        state.outcome_linked_deliveries_cache = Some(OutcomeLinkedDeliveriesCache {
            records_gen: model.records_generation,
            timeline_gen: model.timeline_generation,
            ledger_gen: ledger.generation,
            outcome_ref: reference.to_owned(),
            delivery_refs,
        });
    }
    let linked_refs: &[String] = state
        .outcome_linked_deliveries_cache
        .as_ref()
        .map_or(&[], |c| c.delivery_refs.as_slice());
    section_with_meta(
        ui,
        "Linked deliveries",
        (!linked_refs.is_empty())
            .then(|| format!("{}", linked_refs.len()))
            .as_deref(),
    );
    if linked_refs.is_empty() {
        editorial_card(ui, None, |ui| {
            ui.label(
                RichText::new("No deliveries yet.")
                    .size(12.0_f32)
                    .color(p.muted),
            );
        });
    } else {
        for d_ref in linked_refs.iter().take(8) {
            delivery_card(ui, view, d_ref, focus, true);
        }
    }

    // Filtered Timeline (O(1) indexed seq lookup via recent_by_outcome / recent_by_work)
    section(ui, "Timeline");
    let key_focus = Focus::Outcome(reference.to_owned());
    let indices = state.cached_timeline(
        model.timeline_generation,
        model.timeline.len(),
        &key_focus,
        25,
        || {
            let direct: Vec<usize> = model
                .recent_by_outcome
                .get(reference)
                .or_else(|| model.recent_by_outcome.get(&o.id))
                .map(Vec::as_slice)
                .unwrap_or(&[])
                .iter()
                .filter_map(|&seq| model.entry(seq))
                .filter(|e| !e.is_quiet())
                .take(50)
                .filter_map(|e| timeline_entry_index(model, e))
                .collect();
            let raw = if !direct.is_empty() || o.work.is_empty() {
                direct
            } else {
                let from_work: Vec<usize> = model
                    .recent_by_work
                    .get(&o.work)
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
                    .iter()
                    .filter_map(|&seq| model.entry(seq))
                    .filter(|e| {
                        !e.is_quiet()
                            && (e.kind_group == EntryKind::Outcome
                                || owner.is_some_and(|ow| e.actor == ow))
                    })
                    .take(40)
                    .filter_map(|e| timeline_entry_index(model, e))
                    .collect();
                if !from_work.is_empty() {
                    from_work
                } else if let Some(ow) = owner {
                    model
                        .recent_by_persona
                        .get(ow)
                        .map(Vec::as_slice)
                        .unwrap_or(&[])
                        .iter()
                        .filter_map(|&seq| model.entry(seq))
                        .filter(|e| !e.is_quiet() && e.work == o.work)
                        .take(40)
                        .filter_map(|e| timeline_entry_index(model, e))
                        .collect()
                } else {
                    from_work
                }
            };
            dedup_timeline_indices(model, raw, 25)
        },
    );
    timeline_list(ui, view, indices, focus);
    ui.add_space(12.0_f32);
    });
}
