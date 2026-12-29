//! The source of an invitation is not the author of the resulting commitment.
use super::*;

pub(super) struct Panel {
    actor: String,
    pending: Option<Receiver<Result<Value, String>>>,
    result: Option<Result<Value, String>>,
}

impl Panel {
    fn open(ctx: &egui::Context, root: &Path, work: &str, actor: &str) -> Self {
        let (tx, rx) = mpsc::channel();
        let (ctx, root, work, who) = (
            ctx.clone(),
            root.to_owned(),
            work.to_owned(),
            actor.to_owned(),
        );
        std::thread::spawn(move || {
            let page = data::open(&root)
                .and_then(|db| ai_personas::neural::live::participation_terms(&db, &work, &who));
            let _ = tx.send(page.map_err(|e| e.to_string()));
            ctx.request_repaint();
        });
        Self {
            actor: actor.into(),
            pending: Some(rx),
            result: None,
        }
    }

    fn receive(&mut self) {
        let Some(rx) = &self.pending else { return };
        self.result = Some(match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("Participation reader closed".into()),
        });
        self.pending = None;
    }
}

fn link(ui: &mut Ui, label: &str, address: &Value, action: &mut Option<Action>) {
    if let Some(r) = address.as_str() {
        if ui.small_button(label).on_hover_text(r).clicked() {
            *action = Some(Action::Inspect(r.into()));
        }
    }
}

fn member_label<'a>(labels: &'a BTreeMap<&str, &str>, actor: &'a str) -> &'a str {
    match labels.get(actor) {
        Some(&label) => label,
        None => actor,
    }
}

fn entry(
    ui: &mut Ui,
    e: &Value,
    member_labels: &BTreeMap<&str, &str>,
    sigils: &BTreeMap<String, design::PersonaSigilSpec>,
    cohort_colors: &BTreeMap<String, Color32>,
    subject: &str,
    action: &mut Option<Action>,
) {
    let p = theme::palette(ui);
    let kind = s(e, "kind");
    let b = &e["record"];
    let (label, ink) = match kind {
        "invitation" if e["previous_participation"].is_string() => ("Invited again", PURPLE),
        "invitation" => ("Posted invitation", PURPLE),
        "contribution_proposal" => ("Additional proposal", PURPLE),
        "invitation_response" if b["accept"] == true => ("Accepted contribution", TEAL),
        "invitation_response" => ("Declined invitation", theme::ACCENT),
        "commitment_changed" => ("Revised commitment", TEAL),
        "participation_left" => ("Departure notice", theme::ACCENT),
        _ => ("Terms unavailable", theme::ACCENT),
    };
    ui.add_space(3.0_f32);
    ui.painter().hline(
        ui.available_rect_before_wrap().x_range(),
        ui.cursor().min.y,
        Stroke::new(0.75_f32, p.hairline),
    );
    ui.add_space(4.0_f32);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 3.0_f32);
        theme::badge(ui, label, ink);
        if let Some(author) = e["author"].as_str() {
            if e["author_kind"] == "operator" {
                let (crest_r, _) =
                    ui.allocate_exact_size(egui::Vec2::splat(16.0_f32), egui::Sense::hover());
                paint_human_crest(ui, crest_r, theme::ACCENT, false);
                ui.label(
                    design::semibold(format!("Operator · {author}"), 12.5_f32).color(p.text),
                );
            } else {
                let author_name = member_label(member_labels, author);
                let (sig_r, _) =
                    ui.allocate_exact_size(egui::Vec2::splat(16.0_f32), egui::Sense::hover());
                paint_member_sigil(ui, sig_r, author, author_name, sigils, cohort_colors);
                ui.label(
                    design::semibold(author_name, 12.5_f32)
                        .color(p.ink(cohort_color(cohort_colors, author))),
                )
                .on_hover_text(author);
            }
        } else if matches!(
            kind,
            "invitation_response" | "commitment_changed" | "participation_left"
        ) {
            let subj_name = member_label(member_labels, subject);
            let (sig_r, _) =
                ui.allocate_exact_size(egui::Vec2::splat(16.0_f32), egui::Sense::hover());
            paint_member_sigil(ui, sig_r, subject, subj_name, sigils, cohort_colors);
            ui.label(
                design::semibold(subj_name, 12.5_f32)
                    .color(p.ink(cohort_color(cohort_colors, subject))),
            )
            .on_hover_text(subject);
        }
        let event_link_label = match kind {
            "invitation" => format!("Invitation #{} ↗", e["event"]),
            "contribution_proposal" => format!("Proposal #{} ↗", e["event"]),
            "invitation_response" if b["accept"] == true => format!("Accepted #{} ↗", e["event"]),
            "invitation_response" => format!("Declined #{} ↗", e["event"]),
            "commitment_changed" => format!("Revision #{} ↗", e["event"]),
            "participation_left" => format!("Departure #{} ↗", e["event"]),
            _ => format!("Event #{} ↗", e["event"]),
        };
        link(ui, &event_link_label, &e["reference"], action);
        if e["decision"].is_string() {
            let proof = match s(e, "binding") {
                "provider_output" => "Matched the original provider final and ordered input",
                "provider_completion" => "Matched the provider completion and ordered input",
                _ => "Matched the retained accepted choice and ordered input",
            };
            let decision_ref = s(e, "decision");
            if ui
                .small_button("Choice ↗")
                .on_hover_ui(|ui| {
                    ui.label(proof);
                    ui.weak(decision_ref);
                })
                .clicked()
            {
                *action = Some(Action::Inspect(decision_ref.into()));
            }
            link(ui, "Result ↗", &e["result"], action);
        }
    });
    if let Some(offer) = e["contribution"].as_str().filter(|t| !t.trim().is_empty()) {
        scoped_markdown(ui, offer, 13.5_f32);
    }
    if e["previous_participation"].is_string() {
        link(
            ui,
            "Before this invitation ↗",
            &e["previous_participation"],
            action,
        );
    }
    if e["existing_participation"].is_string() {
        ui.horizontal_wrapped(|ui| {
            ui.small("No new acceptance. The recorded continuation was unchanged.");
            link(
                ui,
                "Existing participation ↗",
                &e["existing_participation"],
                action,
            );
        });
    }
    if kind == "unavailable" {
        let reason = s(e, "reason");
        if !reason.trim().is_empty() {
            scoped_markdown(ui, reason, 13.5_f32);
        }
        return;
    }
    if let Some(text) = b["commitment"]
        .as_str()
        .filter(|t| !t.trim().is_empty() && b["accept"] != false)
    {
        scoped_markdown(ui, text, 13.5_f32);
    }
    if kind == "commitment_changed" {
        link(ui, "Previous wording ↗", &b["previous"], action);
    }
    if let Some(reason) = b["reason"].as_str().filter(|t| !t.trim().is_empty()) {
        ui.add_space(2.0_f32);
        ui.label(design::caption("Reason", p.muted));
        scoped_markdown(ui, reason, 13.5_f32);
    }
    for seq in items(e, "unmatched_incoming") {
        ui.small(format!(
            "Could not match incoming offer #{seq} to its posted record."
        ));
    }
    let offered = items(e, "incoming_offers");
    if !offered.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.small("Incoming with this choice:");
            for r in offered {
                if let Some(n) = r
                    .as_str()
                    .and_then(|s| s.strip_prefix("experience:event-"))
                    .and_then(|s| s.strip_suffix("@1"))
                {
                    link(ui, &format!("Offer #{n} ↗"), r, action);
                }
            }
        });
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn show(
    ui: &mut Ui,
    root: &Path,
    work: &str,
    cursor: i64,
    members: &[Value],
    member_controls: &BTreeMap<String, MemberControl>,
    member_dispositions: &HashMap<String, MemberDisposition>,
    undisturbed_neighbors: &[(String, String)],
    ended: bool,
    sigils: &BTreeMap<String, design::PersonaSigilSpec>,
    cohort_colors: &BTreeMap<String, Color32>,
    panel: &mut Option<Panel>,
) -> Option<Action> {
    let mut action = None;
    let mut select = None;
    let mut member_labels: BTreeMap<&str, &str> = BTreeMap::new();
    for m in members {
        if let Some(actor) = m["actor"].as_str() {
            member_labels
                .entry(actor)
                .or_insert_with(|| m["label"].as_str().unwrap_or(actor));
        }
    }
    let palette = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0_f32;
        eyebrow(ui, "AI PERSONA PARTICIPATION");
        ui.label(RichText::new("·").small().color(palette.muted_subtle()));
        ui.label(
            RichText::new("Select a persona to inspect posted terms")
                .small()
                .color(palette.muted),
        );
    });
    ui.add_space(3.0_f32);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
        for m in members {
            let actor = s(m, "actor");
            let label = member_label(&member_labels, actor);
            let hue = cohort_color(cohort_colors, actor);
            let is_stopped = m["state"] == "accepted"
                && matches!(s(&m["continuation"], "kind"), "stop" | "stopped");
            let hold = (m["state"] == "accepted" && !is_stopped)
                .then(|| member_controls.get(actor))
                .flatten();
            let disp = member_dispositions.get(actor);
            let (status, pip_col, status_tone) = if let Some(hold) = hold {
                if hold.state == "canceled" {
                    ("Joined · canceled", theme::ACCENT, Some(theme::ACCENT))
                } else {
                    ("Joined · paused", palette.amber, Some(palette.amber))
                }
            } else if m["pending_resume"].is_object() {
                ("Resume requested", palette.amber, None)
            } else if m["state"] == "accepted" {
                match s(&m["continuation"], "kind") {
                    "stop" | "stopped" => {
                        if disp.is_some_and(|d| d.owns_claimed_complete > 0 && d.owns_active == 0) {
                            ("Owner · Claimed complete · Stopped", PURPLE, None)
                        } else if disp.is_some_and(|d| d.owns_active > 0) {
                            ("Owner · Stopped", palette.amber, Some(palette.amber))
                        } else if disp.is_some_and(|d| d.handed_off) {
                            ("Handed off · Stopped", palette.muted, None)
                        } else {
                            ("Stopped after finishing", palette.muted, None)
                        }
                    }
                    "wait" => {
                        if disp.is_some_and(|d| d.owns_active > 0) {
                            ("Owner · Waiting", TEAL, None)
                        } else if disp.is_some_and(|d| d.owns_claimed_complete > 0) {
                            ("Owner · Claimed complete · Waiting", PURPLE, None)
                        } else if disp.is_some_and(|d| d.handed_off) {
                            ("Handed off · Waiting", TEAL, None)
                        } else {
                            ("Joined · waiting", TEAL, None)
                        }
                    }
                    _ => {
                        if disp.is_some_and(|d| d.owns_active > 0) {
                            ("Owner · Active", theme::GREEN, None)
                        } else if disp.is_some_and(|d| d.owns_claimed_complete > 0) {
                            ("Owner · Claimed complete", PURPLE, None)
                        } else {
                            ("Joined · active", theme::GREEN, None)
                        }
                    }
                }
            } else {
                match s(m, "state") {
                    "invited" => ("Invited", palette.muted, None),
                    "departed" => ("Departed", palette.muted, None),
                    "declined" => ("Declined", palette.muted, None),
                    "activity ended" => ("Activity ended", palette.muted, None),
                    other => (other, palette.muted, None),
                }
            };
            let on = panel.as_ref().is_some_and(|p| p.actor == actor);
            let base_fill = if on {
                palette.wash(hue)
            } else {
                palette.panel
            };
            let ink = palette.ink_on(hue, base_fill);
            let status_color = status_tone.map_or(palette.muted, |tone| {
                palette.ink_on(tone, base_fill)
            });
            let pill_hover = if let Some(hold) = hold {
                let heading = if hold.state == "canceled" {
                    format!("Scheduling canceled ({})", hold.scope_label())
                } else {
                    format!("Scheduling paused ({})", hold.scope_label())
                };
                if hold.reason.is_empty() {
                    format!(
                        "{heading}\nClick to inspect posted terms and recorded continuation"
                    )
                } else {
                    format!(
                        "{heading}: {}\nClick to inspect posted terms and recorded continuation",
                        excerpt(&hold.reason, 160)
                    )
                }
            } else {
                "Read posted offers, the persona’s choices and its recorded continuation".to_owned()
            };
            ui.push_id(actor, |ui| {
                let bg_slot = ui.painter().add(egui::Shape::Noop);
                let pill = egui::Frame::new()
                    .fill(Color32::TRANSPARENT)
                    .stroke(Stroke::NONE)
                    .corner_radius(7)
                    .inner_margin(egui::Margin::symmetric(7, 4))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                            let (sig_rect, _) = ui.allocate_exact_size(
                                egui::Vec2::splat(20.0_f32),
                                egui::Sense::hover(),
                            );
                            paint_member_sigil(ui, sig_rect, actor, label, sigils, cohort_colors);
                            ui.add(
                                egui::Label::new(
                                    design::semibold(label, 12.5_f32).color(if on {
                                        ink
                                    } else {
                                        palette.text
                                    }),
                                )
                                .selectable(false),
                            );
                            let (pip_r, _) = ui.allocate_exact_size(
                                egui::vec2(6.0_f32, 12.0_f32),
                                egui::Sense::hover(),
                            );
                            ui.painter().circle_filled(
                                pip_r.center(),
                                2.5_f32,
                                palette.ink_on(pip_col, base_fill),
                            );
                            let status_rt = if status_tone.is_some() {
                                design::medium(status, 11.5_f32).color(status_color)
                            } else {
                                RichText::new(status).size(11.5_f32).color(status_color)
                            };
                            ui.add(egui::Label::new(status_rt).selectable(false));
                        });
                    });
                let rect = pill.response.rect;
                let hit_id = ui.make_persistent_id(("persona-terms-pill", actor));
                let resp = ui
                    .interact(rect, hit_id, egui::Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(pill_hover);
                let hovered = resp.hovered() || resp.has_focus();
                let fill = if on {
                    if hovered {
                        base_fill.lerp_to_gamma(palette.hover, 0.35_f32)
                    } else {
                        base_fill
                    }
                } else if hovered {
                    palette.hover
                } else {
                    palette.panel
                };
                let stroke = if resp.has_focus() {
                    Stroke::new(1.5_f32, ink)
                } else if on {
                    Stroke::new(1.1_f32, palette.border_for(hue))
                } else if hovered {
                    Stroke::new(1.0_f32, palette.border_for(hue))
                } else if let Some(tone) = status_tone {
                    Stroke::new(0.95_f32, palette.border_for(tone))
                } else {
                    Stroke::new(0.9_f32, palette.border)
                };
                let corner = egui::CornerRadius::same(7);
                ui.painter().set(
                    bg_slot,
                    egui::Shape::Vec(vec![
                        egui::epaint::RectShape::filled(rect, corner, fill).into(),
                        egui::epaint::RectShape::stroke(
                            rect,
                            corner,
                            stroke,
                            egui::StrokeKind::Inside,
                        )
                        .into(),
                    ]),
                );
                resp.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::Button,
                        ui.is_enabled(),
                        on,
                        format!(
                            "{label} ({status}) — {}",
                            if on {
                                "posted terms expanded"
                            } else {
                                "inspect posted terms"
                            }
                        ),
                    )
                });
                if resp.clicked() {
                    select = Some(if on { None } else { Some(actor) });
                }
            });
        }
    });
    if !undisturbed_neighbors.is_empty() {
        ui.add_space(4.0_f32);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
            let count = undisturbed_neighbors.len();
            let names_preview = if count <= 5 {
                undisturbed_neighbors
                    .iter()
                    .map(|(_, label)| label.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            } else {
                let shown = undisturbed_neighbors
                    .iter()
                    .take(4)
                    .map(|(_, label)| label.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{shown}, +{} more", count - 4)
            };
            let full_tip = format!(
                "Born personas not invited to this activity (undisturbed in hallway):\n{}",
                undisturbed_neighbors
                    .iter()
                    .map(|(_, label)| label.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let quiet_text = format!(
                "{} undisturbed in hallway · {names_preview}",
                counted(count as u64, "neighbor", "neighbors")
            );
            ui.label(
                RichText::new(quiet_text)
                    .size(11.5_f32)
                    .color(palette.muted),
            )
            .on_hover_text(&full_tip);
            if !ended {
                ui.menu_button("+ Invite…", |ui| {
                    ui.set_min_width(190.0_f32);
                    let p = theme::palette(ui);
                    ui.label(design::caption("Invite a hallway neighbor", p.muted));
                    ui.add_space(3.0_f32);
                    design::divider_h(ui);
                    ui.add_space(3.0_f32);
                    egui::ScrollArea::vertical()
                        .max_height(240.0_f32)
                        .show(ui, |ui| {
                            for (actor, label) in undisturbed_neighbors {
                                let clicked = ui
                                    .push_id(("invite-neighbor", actor.as_str()), |ui| {
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                                            let (sig_r, _) = ui.allocate_exact_size(
                                                egui::Vec2::splat(18.0_f32),
                                                egui::Sense::hover(),
                                            );
                                            paint_member_sigil(
                                                ui,
                                                sig_r,
                                                actor,
                                                label,
                                                sigils,
                                                cohort_colors,
                                            );
                                            ui.add(
                                                egui::Button::new(
                                                    design::semibold(label.as_str(), 12.5_f32)
                                                        .color(p.ink_on(
                                                            cohort_color(cohort_colors, actor),
                                                            p.panel,
                                                        )),
                                                )
                                                .frame(false),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(actor.as_str())
                                            .clicked()
                                        })
                                        .inner
                                    })
                                    .inner;
                                if clicked {
                                    action = Some(Action::Invite(actor.clone()));
                                    ui.close();
                                }
                            }
                        });
                });
            }
        });
    }
    if let Some(person) = select {
        *panel = person.map(|actor| Panel::open(ui.ctx(), root, work, actor));
    }
    let p = panel.as_mut()?;
    let member = members.iter().find(|m| m["actor"] == p.actor)?;
    p.receive();
    let mut refresh = false;
    let mut close = false;
    let actor_hue = cohort_color(cohort_colors, &p.actor);
    ui.add_space(6.0_f32);
    let terms_card = egui::Frame::new()
        .fill(palette.panel)
        .stroke(Stroke::new(1.0_f32, palette.border_for(actor_hue)))
        .corner_radius(8)
        .inner_margin(egui::Margin {
            left: 15,
            right: 13,
            top: 11,
            bottom: 11,
        })
        .shadow(palette.shadow())
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::icon_button(ui, Icon::Close, "Close terms").clicked() {
                        close = true;
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        eyebrow(ui, "Participation  /  Posted terms");
                    });
                });
            });
            let active_hold = (member["state"] == "accepted"
                && !matches!(s(&member["continuation"], "kind"), "stop" | "stopped"))
                .then(|| member_controls.get(&p.actor))
                .flatten();
            ui.horizontal_wrapped(|ui| {
                let label = member_label(&member_labels, &p.actor);
                let (sig_rect, _) =
                    ui.allocate_exact_size(egui::Vec2::splat(26.0_f32), egui::Sense::hover());
                paint_member_sigil(ui, sig_rect, &p.actor, label, sigils, cohort_colors);
                ui.label(
                    design::semibold(label, 19.0_f32)
                        .color(palette.ink_on(actor_hue, palette.panel)),
                )
                .on_hover_text(&p.actor);
                if let Some(hold) = active_hold {
                    let (hold_label, hold_tone) = if hold.state == "canceled" {
                        ("Canceled", theme::ACCENT)
                    } else {
                        ("Paused", palette.amber)
                    };
                    design::pill_tag(ui, hold_label, hold_tone, false, true);
                }
                link(
                    ui,
                    "Current participation ↗",
                    &member["participation"],
                    &mut action,
                );
            });
            if let Some(hold) = active_hold {
                let hold_tone = if hold.state == "canceled" {
                    theme::ACCENT
                } else {
                    palette.amber
                };
                let hold_fill = palette.wash(hold_tone);
                let hold_ink = palette.ink_on(hold_tone, hold_fill);
                let body_ink = palette.ink_on(palette.text, hold_fill);
                ui.add_space(4.0_f32);
                egui::Frame::new()
                    .fill(hold_fill)
                    .stroke(Stroke::new(0.85_f32, palette.border_for(hold_tone)))
                    .corner_radius(6)
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                            ui.label(
                                design::semibold(
                                    if hold.state == "canceled" {
                                        "Scheduling canceled"
                                    } else {
                                        "Scheduling paused"
                                    },
                                    12.5_f32,
                                )
                                .color(hold_ink),
                            );
                            meta_chip(ui, hold.scope_label(), hold_tone, Some(hold.scope.as_str()));
                            if let Some(rec) = hold.record.as_deref() {
                                if ui
                                    .small_button("Control record ↗")
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(rec)
                                    .clicked()
                                {
                                    action = Some(Action::Inspect(rec.into()));
                                }
                            }
                        });
                        if !hold.reason.is_empty() {
                            ui.add_space(2.0_f32);
                            let concise = excerpt(&hold.reason, 220);
                            let lbl = ui.add(
                                egui::Label::new(
                                    RichText::new(&concise).size(12.0_f32).color(body_ink),
                                )
                                .wrap(),
                            );
                            if concise != hold.reason {
                                lbl.on_hover_text(&hold.reason);
                            }
                        }
                    });
                ui.add_space(2.0_f32);
            }
            if member["state"] == "accepted" {
                let c = &member["continuation"];
                if let Some(reason) = c["purpose"].as_str().or(c["reason"].as_str()) {
                    let cont_label = match s(c, "kind") {
                        "stop" | "stopped" => "Stopped after finishing",
                        "wait" => "Waiting for next signal",
                        "ready" if active_hold.is_some() => "Ready on resume (held while paused)",
                        "ready" => "Ready to continue",
                        "continue" if active_hold.is_some() => {
                            "Continuing on resume (held while paused)"
                        }
                        "continue" => "Continuing work",
                        other if !other.is_empty() => other,
                        _ => "Continuation",
                    };
                    egui::CollapsingHeader::new(format!("Recorded continuation · {cont_label}"))
                        .id_salt(("participation-terms-continuation", work, p.actor.as_str()))
                        .show(ui, |ui| {
                        scoped_markdown(ui, reason, 13.5_f32);
                        if c["kind"] == "wait" {
                            ui.horizontal_wrapped(|ui| {
                                ui.small("Wake on:");
                                let triggers = items(c, "on_events");
                                let labels_ref = &member_labels;
                                let peers: Vec<_> = live_board::peer_wakes(c, move |id| {
                                    member_label(labels_ref, id)
                                })
                                .collect();
                                if triggers.is_empty() && peers.is_empty() {
                                    ui.label("Any new arrival");
                                }
                                for (index, trigger) in
                                    triggers.iter().filter_map(Value::as_str).enumerate()
                                {
                                    if index != 0 {
                                        ui.weak("or");
                                    }
                                    if trigger.starts_with("human_request:") {
                                        if ui
                                            .small_button("Outside step changes ↗")
                                            .on_hover_text(trigger)
                                            .clicked()
                                        {
                                            action = Some(Action::Inspect(trigger.into()));
                                        }
                                    } else {
                                        ui.label(live_board::wake_event_name(trigger));
                                    }
                                }
                                for (index, peer) in peers.iter().enumerate() {
                                    if index != 0 || !triggers.is_empty() {
                                        ui.weak("or");
                                    }
                                    ui.label(peer);
                                }
                                if let Some(time) = c["wake_at_unix"].as_i64() {
                                    ui.label(format!("or {}", time_label(time)));
                                }
                            });
                        }
                    });
                }
            }
            ui.label(
                RichText::new(
                    "Shows offered parts and recorded commitments for this participant.",
                )
                .small()
                .color(palette.muted),
            );
            match &p.result {
                None => {
                    design::inline_calm_spinner(ui, 14.0_f32, palette.accent);
                }
                Some(Err(error)) => {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                    refresh = ui.small_button("Retry terms").clicked();
                }
                Some(Ok(page)) => {
                    ui.horizontal_wrapped(|ui| {
                        ui.small(format!("Journal through #{}", page["through_event"]));
                        let newer = page["through_event"].as_i64().is_some_and(|n| n < cursor)
                            || member["participation"] != page["participation"];
                        if newer {
                            meta_chip(ui, "Activity has changed", theme::ACCENT, None);
                            if member["participation"] != page["participation"] {
                                link(ui, "At snapshot ↗", &page["participation"], &mut action);
                            }
                        }
                        refresh = ui.small_button("Refresh terms").clicked();
                    });
                    if items(page, "entries").is_empty() {
                        ui.weak("No scope notices or results indexed for this participation.");
                    }
                    for e in items(page, "entries") {
                        ui.push_id(e["event"].as_i64(), |ui| {
                            entry(
                                ui,
                                e,
                                &member_labels,
                                sigils,
                                cohort_colors,
                                &p.actor,
                                &mut action,
                            )
                        });
                    }
                }
            }
        });
    design::specimen_card_chrome(
        ui.painter(),
        terms_card.response.rect,
        8.0_f32,
        Some(actor_hue),
        palette,
        dark,
    );
    if close {
        *panel = None;
    } else if refresh {
        *panel = Some(Panel::open(ui.ctx(), root, work, &p.actor));
    }
    action
}
