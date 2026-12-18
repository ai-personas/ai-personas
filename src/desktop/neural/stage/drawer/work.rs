//! `Focus::Work` work & outcomes hub and `Focus::Outcome` detail inspector.
use super::{
    compact_action_button,
    composer::{paint_team_agreements_section, room_composer},
    count_label, dedup_timeline_indices,
    delivery::scroll_body_with_footer,
    delivery_card, drawer_markdown, drawer_message_markdown, editorial_card, hairline_divider,
    heading, humanize_token, mono_badge, non_empty, outcome_display_status, outcome_row,
    ownership_state_color, persona_chip, secondary_link, section, section_with_meta,
    should_show_ownership_badge, status_pill, subtle_expand_button, timeline_entry_index,
    timeline_for_node, timeline_list, work_chip, OutcomeLinkedDeliveriesCache, State, CORAL, TEAL,
};
use super::super::{
    model::{
        clip, outcome_is_withdrawn, DeliveryNode, EntryKind, NeedKind, Node, NowState, OutcomeNode,
        StageModel,
    },
    Action, Actions, Focus, Tool, View,
};
use super::super::super::widgets::{dual_border, dual_wash, palette_is_dark};
use crate::desktop::{
    delta::{FileRevision, FileRevisionLedger},
    design, document, theme,
};
use eframe::egui::{self, pos2, vec2, Color32, RichText, Sense, Stroke, Ui};
use std::collections::BTreeSet;

const WORK_LIST_PAGE_SIZE: usize = 12;
const WORK_DELIVERY_SEARCH_CAP: usize = 40;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TeamChipKind {
    Accepted,
    Invited,
    Declined,
}

fn paint_rounded_dashed_outline(
    painter: &egui::Painter,
    rect: egui::Rect,
    radius: f32,
    stroke: Stroke,
    dash_len: f32,
    gap_len: f32,
) {
    let r = rect.shrink(0.5_f32);
    if r.width() <= 2.0_f32 || r.height() <= 2.0_f32 {
        return;
    }
    let rad = radius.min(r.width() * 0.5_f32).min(r.height() * 0.5_f32);
    let mut pts = Vec::with_capacity(21);
    let corners = [
        (
            pos2(r.right() - rad, r.top() + rad),
            -std::f32::consts::FRAC_PI_2,
            0.0_f32,
        ),
        (
            pos2(r.right() - rad, r.bottom() - rad),
            0.0_f32,
            std::f32::consts::FRAC_PI_2,
        ),
        (
            pos2(r.left() + rad, r.bottom() - rad),
            std::f32::consts::FRAC_PI_2,
            std::f32::consts::PI,
        ),
        (
            pos2(r.left() + rad, r.top() + rad),
            std::f32::consts::PI,
            3.0_f32 * std::f32::consts::FRAC_PI_2,
        ),
    ];
    let steps = 4usize;
    for (center, start_a, end_a) in corners {
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let a = start_a + (end_a - start_a) * t;
            pts.push(pos2(center.x + rad * a.cos(), center.y + rad * a.sin()));
        }
    }
    if let Some(&first) = pts.first() {
        pts.push(first);
    }
    painter.extend(egui::Shape::dashed_line(&pts, stroke, dash_len, gap_len));
}

fn paint_work_team_chip(
    ui: &mut Ui,
    view: &View,
    persona_id: &str,
    kind: TeamChipKind,
    p: theme::Palette,
    dark: bool,
) -> egui::Response {
    let name = view.model.label(persona_id);
    let (tone, fill, border_col, label_text, semibold) = match kind {
        TeamChipKind::Accepted => {
            let t = view.color(persona_id);
            (
                t,
                dual_wash(p, dark, t),
                dual_border(p, dark, t),
                clip(name, 18),
                true,
            )
        }
        TeamChipKind::Invited => {
            let t = p.amber;
            (
                t,
                dual_wash(p, dark, t),
                dual_border(p, dark, t),
                format!("{} · Invited", clip(name, 16)),
                false,
            )
        }
        TeamChipKind::Declined => {
            let t = CORAL;
            let f = p
                .panel
                .lerp_to_gamma(CORAL, if dark { 0.09_f32 } else { 0.055_f32 });
            (
                t,
                f,
                p.border_for(CORAL).gamma_multiply(0.75_f32),
                format!("{} · Declined", clip(name, 16)),
                false,
            )
        }
    };
    let ink = p.ink_on(tone, fill);
    let rt = if semibold {
        design::semibold(&label_text, 11.2_f32).color(ink)
    } else {
        design::medium(&label_text, 11.0_f32).color(ink)
    };
    let galley = egui::WidgetText::from(rt).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Small,
    );
    let sigil_w = 14.0_f32;
    let sigil_gap = 5.0_f32;
    let pad_l = 5.0_f32;
    let pad_r = 9.0_f32;
    let w = pad_l + sigil_w + sigil_gap + galley.size().x.ceil() + pad_r;
    let h = 22.0_f32;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered() || resp.has_focus();
        let draw_fill = if hovered {
            fill.lerp_to_gamma(tone, if dark { 0.12_f32 } else { 0.08_f32 })
        } else {
            fill
        };
        let draw_border = if hovered { p.ink(tone) } else { border_col };
        if kind == TeamChipKind::Invited {
            ui.painter()
                .rect_filled(rect, egui::CornerRadius::same(11), draw_fill);
            paint_rounded_dashed_outline(
                ui.painter(),
                rect,
                11.0_f32,
                Stroke::new(1.0_f32, draw_border),
                3.5_f32,
                2.5_f32,
            );
        } else {
            ui.painter().rect(
                rect,
                egui::CornerRadius::same(11),
                draw_fill,
                Stroke::new(if hovered { 1.1_f32 } else { 0.85_f32 }, draw_border),
                egui::StrokeKind::Inside,
            );
        }
        let sig_rect = egui::Rect::from_center_size(
            pos2(rect.left() + pad_l + sigil_w * 0.5_f32, rect.center().y),
            vec2(sigil_w, sigil_w),
        );
        view.paint_sigil(ui, sig_rect, persona_id);
        let text_x = rect.left() + pad_l + sigil_w + sigil_gap;
        ui.painter().galley(
            pos2(text_x, rect.center().y - galley.size().y * 0.5_f32),
            galley,
            ink,
        );
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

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

    let is_social = w.is_social();
    let phase_tone = if w.is_open() {
        Some(if is_social { p.amber } else { p.accent })
    } else {
        None
    };
    let phase_label = humanize_token(&w.phase);
    let base_eyebrow = if is_social { "Evening Tea" } else { "Work" };
    let eyebrow = if phase_label.is_empty() {
        base_eyebrow.to_owned()
    } else {
        format!("{base_eyebrow} · {phase_label}")
    };
    let work_title = if w.title.trim().is_empty() && is_social {
        "Evening Tea"
    } else {
        w.title.as_str()
    };
    let header_w = ui.available_width().max(80.0_f32);
    ui.allocate_ui_with_layout(
        vec2(header_w, 0.0_f32),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.set_width(header_w);
            ui.set_max_width(header_w);
            heading(
                ui,
                &eyebrow,
                phase_tone,
                None,
                work_title,
                focus,
                actions,
                true,
            );
            hairline_divider(ui);
        },
    );

    // Bottom-pinned room composer (open works only) BEFORE `scroll_body_with_footer`
    // so typing never shifts or clips off-screen when sections above change height.
    if w.is_open() {
        let avail_before_composer = ui.available_rect_before_wrap().intersect(ui.clip_rect());
        let multi_peer = w.members.len() > 1;
        let has_stopped = w
            .members
            .iter()
            .any(|m| model.persona_in_work(m, id).is_some_and(|pr| pr.state == NowState::Stopped));
        let est_composer_h = 186.0_f32
            + if multi_peer { 20.0_f32 } else { 0.0_f32 }
            + if has_stopped { 58.0_f32 } else { 0.0_f32 };
        let composer_panel =
            egui::TopBottomPanel::bottom(egui::Id::new(("drawer-work-composer", id)))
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
                    let composer_w = ui.available_width().max(80.0_f32);
                    ui.set_width(composer_w);
                    ui.set_max_width(composer_w);
                    hairline_divider(ui);
                    section(ui, "Message room");
                    let work_key = format!("work:{id}");
                    room_composer(ui, view, state, &work_key, w, actions);
                });
        let composer_rect = composer_panel.response.rect;
        if composer_rect.height() <= avail_before_composer.height() + 0.5_f32
            && (composer_rect.bottom() - avail_before_composer.bottom()).abs() > 1.0_f32
        {
            ui.ctx().request_repaint();
        }
    }

    scroll_body_with_footer(ui, ("stage-drawer-work", id), 4, 16, |ui| {
    // Compact summary pills + work-scoped scheduling breaker controls
    let work_scope = format!("work:{id}");
    let work_hold = model
        .need(&work_scope)
        .filter(|n| n.kind == NeedKind::Paused);
    let has_summary_pills = w.is_open()
        || (is_social && w.social_exchange_count > 0)
        || w.deliveries_accepted > 0
        || w.deliveries_verified > 0
        || w.deliveries_issues > 0
        || w.outcomes_unowned > 0
        || w.open_requests > 0;
    if has_summary_pills {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0_f32, 3.0_f32);
            let pause_tip = if is_social {
                "Pause scheduling for this conversation"
            } else {
                "Pause scheduling for this work"
            };
            let cancel_tip = if is_social {
                "Cancel scheduling for this conversation"
            } else {
                "Cancel scheduling for this work"
            };
            if w.is_open() {
                if let Some(hold) = work_hold {
                    let is_canceled = hold.title.ends_with("canceled");
                    status_pill(
                        ui,
                        if is_canceled { "Canceled" } else { "Paused" },
                        CORAL,
                        false,
                    );
                    if compact_action_button(ui, "Resume", theme::GREEN, !view.busy)
                        .on_hover_text(format!("Re-enable scheduling for {work_scope}"))
                        .clicked()
                    {
                        actions.push(Action::Enable(work_scope.clone()));
                    }
                    if !is_canceled
                        && compact_action_button(ui, "Cancel", CORAL, !view.busy)
                            .on_hover_text(cancel_tip)
                            .clicked()
                    {
                        actions.push(Action::CancelWork(id.to_owned()));
                    }
                } else {
                    if compact_action_button(ui, "Pause", p.amber, !view.busy)
                        .on_hover_text(pause_tip)
                        .clicked()
                    {
                        actions.push(Action::PauseWork(id.to_owned()));
                    }
                    if compact_action_button(ui, "Cancel", CORAL, !view.busy)
                        .on_hover_text(cancel_tip)
                        .clicked()
                    {
                        actions.push(Action::CancelWork(id.to_owned()));
                    }
                }
            }
            if is_social && w.social_exchange_count > 0 {
                status_pill(
                    ui,
                    &count_label(w.social_exchange_count, "exchange", "exchanges"),
                    p.amber,
                    false,
                );
            }
            if w.outcomes_unowned > 0 {
                status_pill(
                    ui,
                    &format!("⚠ {} unowned", w.outcomes_unowned),
                    CORAL,
                    false,
                );
            }
            if w.deliveries_accepted > 0 {
                status_pill(
                    ui,
                    &format!("✓ {} accepted", w.deliveries_accepted),
                    theme::GREEN,
                    false,
                );
            }
            if w.deliveries_verified > 0 {
                status_pill(
                    ui,
                    &format!("{} checked", w.deliveries_verified),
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

    // Team & Invitations strip (accepted members, pending invitations, declined reasons, invite CTA)
    let dark = palette_is_dark(p);
    let has_invitable_neighbors = w.is_open()
        && model.personas.iter().any(|person| {
            person.state != NowState::Retired
                && !w.members.iter().any(|m| m == &person.id)
                && !w.invited_members.iter().any(|m| m == &person.id)
        });
    if !w.members.is_empty()
        || !w.invited_members.is_empty()
        || !w.declined_members.is_empty()
        || has_invitable_neighbors
    {
        let mut team_meta_parts = Vec::new();
        if !w.members.is_empty() {
            team_meta_parts.push(format!("{} active", w.members.len()));
        }
        if !w.invited_members.is_empty() {
            team_meta_parts.push(format!("{} invited", w.invited_members.len()));
        }
        if !w.declined_members.is_empty() {
            team_meta_parts.push(format!("{} declined", w.declined_members.len()));
        }
        let team_meta = (!team_meta_parts.is_empty()).then(|| team_meta_parts.join(" · "));
        let team_heading = if is_social {
            if !w.invited_members.is_empty() || !w.declined_members.is_empty() {
                "Room & invitations"
            } else {
                "In the room"
            }
        } else {
            "Team & invitations"
        };
        section_with_meta(ui, team_heading, team_meta.as_deref());
        editorial_card(ui, None, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(5.0_f32, 4.0_f32);
                if w.members.is_empty()
                    && w.invited_members.is_empty()
                    && w.declined_members.is_empty()
                {
                    ui.label(
                        RichText::new(if is_social {
                            "No colleagues in this room yet."
                        } else {
                            "No colleagues in this work yet."
                        })
                        .size(11.5_f32)
                        .color(p.muted),
                    );
                }
                for m in &w.members {
                    let resp = paint_work_team_chip(ui, view, m, TeamChipKind::Accepted, p, dark)
                        .on_hover_ui(|ui| match model.persona_in_work(m, id) {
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
                        });
                    if resp.clicked() {
                        *focus = Focus::Persona(m.clone());
                    }
                }
                for m in &w.invited_members {
                    let tip = format!("{} · Invited (awaiting response)", model.label(m));
                    let resp = paint_work_team_chip(ui, view, m, TeamChipKind::Invited, p, dark)
                        .on_hover_text(tip);
                    if resp.clicked() {
                        *focus = Focus::Persona(m.clone());
                    }
                }
                for (pid, reason) in &w.declined_members {
                    let trimmed_reason = reason.trim();
                    let tip = if trimmed_reason.is_empty() {
                        format!("{} · Declined invitation", model.label(pid))
                    } else {
                        format!("{} · Declined\n{trimmed_reason}", model.label(pid))
                    };
                    let resp = paint_work_team_chip(ui, view, pid, TeamChipKind::Declined, p, dark)
                        .on_hover_text(tip);
                    if resp.clicked() {
                        *focus = Focus::Persona(pid.clone());
                    }
                }
                if has_invitable_neighbors
                    && compact_action_button(ui, "+ Invite colleague", p.accent, !view.busy)
                        .on_hover_text(if is_social {
                            "Invite a colleague from the studio to join this conversation"
                        } else {
                            "Invite a colleague from the studio to join this work"
                        })
                        .clicked()
                {
                    actions.push(Action::InviteToWork {
                        work: Some(w.id.clone()),
                        persona: None,
                    });
                }
            });
        });
    }

    // Inline Brief / Topic (2-line excerpt + More ▾ / Amend… — never an empty chrome-only box)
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
            egui::Sides::new()
                .height(20.0_f32)
                .spacing(6.0_f32)
                .shrink_left()
                .show(
                    ui,
                    |ui| {
                        design::quiet_section_label(ui, if is_social { "Topic" } else { "Brief" });
                    },
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        if w.is_open() {
                            let can_amend = !view.busy;
                            let amend_label = if is_social { "Edit topic…" } else { "Amend…" };
                            let amend_resp = ui.add_enabled(
                                can_amend,
                                egui::Button::new(
                                    RichText::new(amend_label).size(11.5_f32).color(p.muted),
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
                    },
                );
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
                    RichText::new(if is_social {
                        "No topic recorded yet."
                    } else {
                        "No brief text recorded yet."
                    })
                    .size(11.5_f32)
                    .color(p.muted),
                );
            }
        });
    }

    // Team Agreements
    if !w.agreements.is_empty() {
        paint_team_agreements_section(ui, view, &[w], 8, actions);
    }

    // Outcomes ({complete}/{active}, or (0) when none exist — hidden when empty on Evening Tea)
    if !is_social || !w.outcomes.is_empty() {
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
    }

    // Deliverables ({count}) with Studio search field when > 6 (hidden when empty on Evening Tea)
    if !is_social || !w.deliveries.is_empty() {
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
    }

    // Subtle deep-tool row (omit task-only Responsibilities/Agreements on social Evening Tea rooms
    // unless relevant records exist, and omit duplicate Agreements link when Team Agreements card is shown)
    ui.add_space(8.0_f32);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(6.0_f32, 3.0_f32);
        if secondary_link(ui, "Activity board ↗").clicked() {
            actions.push(Action::OpenTool(Tool::Activity));
        }
        if !is_social || !w.outcomes.is_empty() {
            ui.label(RichText::new("·").color(p.muted));
            if secondary_link(ui, "Responsibilities ↗").clicked() {
                actions.push(Action::OpenTool(Tool::Responsibilities));
            }
        }
        if !is_social && w.agreements.is_empty() {
            ui.label(RichText::new("·").color(p.muted));
            if secondary_link(ui, "Agreements ↗").clicked() {
                actions.push(Action::OpenTool(Tool::Agreements));
            }
        }
    });

    // Work Timeline (last 30 non-quiet events)
    section(ui, "Timeline");
    timeline_for_node(ui, view, state, &Node::Work(id.to_owned()), focus, 30);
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
    let header_w = ui.available_width().max(80.0_f32);
    ui.allocate_ui_with_layout(
        vec2(header_w, 0.0_f32),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.set_width(header_w);
            ui.set_max_width(header_w);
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
        },
    );

    scroll_body_with_footer(ui, ("stage-drawer-outcome", reference), 4, 16, |ui| {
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
    });
}
