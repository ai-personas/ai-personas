//! Outside work keeps its own holder and lifecycle when an activity ends.
use super::*;

fn address(step: &Value) -> Option<(&str, &str)> {
    step["reference"]
        .as_str()?
        .strip_prefix("human_request:")?
        .rsplit_once('@')
}

impl Board {
    pub(in super::super) fn closing_outside(&self, ui: &mut Ui, work: &str) {
        let p = theme::palette(ui);
        if let Some(report) = self.report.as_ref().filter(|r| r["work"] == work) {
            let steps = items(report, "outside_steps");
            let count = |state: &str| steps.iter().filter(|s| s["state"] == state).count();
            let open = count("open");
            let in_progress = count("in_progress");
            ui.horizontal_wrapped(|ui| {
                let accent = if open > 0 {
                    theme::ACCENT
                } else if in_progress > 0 {
                    TEAL
                } else {
                    p.muted
                };
                let (crest_r, _) =
                    ui.allocate_exact_size(egui::Vec2::splat(18.0_f32), egui::Sense::hover());
                paint_human_crest(ui, crest_r, accent, open + in_progress > 0);
                ui.label(
                    design::medium(
                        format!(
                            "Outside work last observed · {open} not taken · {in_progress} in progress"
                        ),
                        13.0_f32,
                    )
                    .color(p.text),
                );
            });
            let missing = steps
                .iter()
                .filter(|s| s["unavailable"].is_string())
                .count();
            if missing > 0 {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "Additional requests with unknown status: {missing}"
                        ))
                        .size(theme::SMALL_TEXT)
                        .color(p.muted_subtle()),
                    )
                    .wrap(),
                );
            }
        }
        ui.add(
            egui::Label::new(
                RichText::new("Ending the activity records the request editions at that moment. It does not cancel outside work or release its holder.")
                    .size(theme::SMALL_TEXT)
                    .color(p.muted_subtle()),
            )
            .wrap(),
        );
    }
}

fn status(
    ui: &mut Ui,
    members: &[Value],
    sigils: &BTreeMap<String, design::PersonaSigilSpec>,
    cohort_colors: &BTreeMap<String, Color32>,
    step: &Value,
) {
    let p = theme::palette(ui);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 3.0_f32);
        let (phase_label, color) = inbox::phase(s(step, "state"));
        design::pill_tag(ui, phase_label, color, false, true);
        if let Some((_, edition)) = address(step) {
            meta_chip(
                ui,
                &format!("Edition {edition}"),
                p.muted,
                Some(s(step, "reference")),
            );
        }
        let requester = s(step, "requester");
        let req_name = person(members, requester);
        if !requester.is_empty() {
            let (sig_rect, _) =
                ui.allocate_exact_size(egui::Vec2::splat(18.0_f32), egui::Sense::hover());
            paint_member_sigil(ui, sig_rect, requester, req_name, sigils, cohort_colors);
        }
        ui.label(
            design::semibold(req_name, 12.5_f32)
                .color(p.ink(cohort_color(cohort_colors, requester))),
        );
        ui.label(RichText::new("→").size(12.0_f32).color(p.muted_subtle()));
        if let Some(who) = step["claimed_by"].as_str() {
            let (verb, crest_col) = if step["state"] == "in_progress" {
                ("Held by", TEAL)
            } else {
                ("Reported by", theme::GREEN)
            };
            let (crest_r, _) =
                ui.allocate_exact_size(egui::Vec2::splat(18.0_f32), egui::Sense::hover());
            paint_human_crest(ui, crest_r, crest_col, true);
            ui.label(design::semibold(format!("{verb} {who}"), 12.5_f32).color(p.text));
        } else if step["state"] == "open" {
            let (crest_r, _) =
                ui.allocate_exact_size(egui::Vec2::splat(18.0_f32), egui::Sense::hover());
            paint_human_crest(ui, crest_r, theme::ACCENT, true);
            meta_chip(
                ui,
                "Awaiting human pickup",
                theme::ACCENT,
                Some("Persona requested outside action from a human operator"),
            );
        } else {
            ui.label(
                RichText::new("No human holder")
                    .size(11.5_f32)
                    .color(p.muted_subtle()),
            );
        }
    });
}

pub(super) fn current(
    ui: &mut Ui,
    members: &[Value],
    sigils: &BTreeMap<String, design::PersonaSigilSpec>,
    cohort_colors: &BTreeMap<String, Color32>,
    steps: &[Value],
) -> Option<Action> {
    if steps.is_empty() {
        return None;
    }
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let open_count = steps.iter().filter(|st| st["state"] == "open").count();
    let in_progress_count = steps
        .iter()
        .filter(|st| st["state"] == "in_progress")
        .count();
    let done_count = steps.iter().filter(|st| st["state"] == "completed").count();
    let card_accent = if open_count > 0 {
        theme::ACCENT
    } else if in_progress_count > 0 {
        TEAL
    } else {
        theme::GREEN
    };
    let mut action = None;
    ui.add_space(10.0_f32);
    let rendered = egui::Frame::new()
        .fill(p.panel)
        .stroke(Stroke::new(
            1.0_f32,
            p.border.lerp_to_gamma(p.ink(card_accent), 0.28_f32),
        ))
        .corner_radius(8)
        .inner_margin(egui::Margin {
            left: 15,
            right: 13,
            top: 11,
            bottom: 11,
        })
        .shadow(p.shadow())
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(7.0_f32, 4.0_f32);
                let (crest_r, _) =
                    ui.allocate_exact_size(egui::Vec2::splat(24.0_f32), egui::Sense::hover());
                paint_human_crest(ui, crest_r, card_accent, open_count + in_progress_count > 0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0_f32;
                    design::quiet_section_label(ui, "Needs from human  /  Outside steps");
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                        ui.label(
                            design::semibold("Current outside steps", 17.0_f32).color(p.text),
                        );
                        if open_count > 0 {
                            meta_chip(
                                ui,
                                &format!("{open_count} awaiting human"),
                                theme::ACCENT,
                                Some("Outside steps not yet claimed by a human operator"),
                            );
                        }
                        if in_progress_count > 0 {
                            meta_chip(
                                ui,
                                &format!("{in_progress_count} in progress"),
                                TEAL,
                                Some("Outside steps currently held by a human operator"),
                            );
                        }
                        if done_count > 0 {
                            meta_chip(
                                ui,
                                &format!("{done_count} reported complete"),
                                theme::GREEN,
                                None,
                            );
                        }
                    });
                });
            });
            ui.add_space(6.0_f32);
            for (idx, step) in steps.iter().enumerate() {
                if idx > 0 {
                    ui.add_space(2.0_f32);
                    design::divider_h(ui);
                    ui.add_space(2.0_f32);
                }
                let Some((id, _)) = address(step) else {
                    unavailable(ui, step, "Current request unavailable");
                    continue;
                };
                let (_, step_col) = inbox::phase(s(step, "state"));
                ui.push_id(id, |ui| {
                    let bg_slot = ui.painter().add(egui::Shape::Noop);
                    let row = egui::Frame::new()
                        .fill(Color32::TRANSPARENT)
                        .stroke(Stroke::NONE)
                        .corner_radius(6)
                        .inner_margin(egui::Margin::symmetric(8, 7))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                design::medium("Open →", 11.5_f32)
                                                    .color(p.muted_subtle()),
                                            )
                                            .selectable(false),
                                        );
                                        ui.with_layout(
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        design::semibold(
                                                            document::excerpt(s(step, "title"), 160),
                                                            14.0_f32,
                                                        )
                                                        .color(p.text),
                                                    )
                                                    .wrap()
                                                    .selectable(false),
                                                );
                                            },
                                        );
                                    },
                                );
                            });
                            ui.add_space(3.0_f32);
                            status(ui, members, sigils, cohort_colors, step);
                        });
                    let rr = row.response.rect;
                    let hit_id = ui.make_persistent_id(("outside-step-card", id));
                    let resp = ui
                        .interact(rr, hit_id, egui::Sense::click())
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(s(step, "reference"));
                    let hovered = resp.hovered() || resp.has_focus();
                    let fill = if hovered {
                        p.hover
                    } else {
                        Color32::TRANSPARENT
                    };
                    let stroke = if resp.has_focus() {
                        Stroke::new(1.25_f32, p.ink(step_col))
                    } else if hovered {
                        Stroke::new(0.85_f32, p.border_for(step_col))
                    } else {
                        Stroke::NONE
                    };
                    if fill != Color32::TRANSPARENT || stroke != Stroke::NONE {
                        let corner = egui::CornerRadius::same(6);
                        let mut shapes = Vec::with_capacity(2);
                        if fill != Color32::TRANSPARENT {
                            shapes.push(egui::epaint::RectShape::filled(rr, corner, fill).into());
                        }
                        if stroke != Stroke::NONE {
                            shapes.push(
                                egui::epaint::RectShape::stroke(
                                    rr,
                                    corner,
                                    stroke,
                                    egui::StrokeKind::Inside,
                                )
                                .into(),
                            );
                        }
                        ui.painter().set(bg_slot, egui::Shape::Vec(shapes));
                    }
                    if resp.clicked() {
                        action = Some(Action::OpenRequest(id.into()));
                    }
                });
            }
        });
    design::specimen_card_chrome(
        ui.painter(),
        rendered.response.rect,
        8.0_f32,
        Some(card_accent),
        p,
        dark,
    );
    action
}

fn unavailable(ui: &mut Ui, step: &Value, label: &str) {
    let p = theme::palette(ui);
    let fill = p.wash(theme::ACCENT);
    let ink = p.ink_on(theme::ACCENT, fill);
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.85_f32, p.border_for(theme::ACCENT)))
        .corner_radius(6)
        .inner_margin(egui::Margin::symmetric(10, 7))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                theme::glyph(ui, Icon::Alert, ink);
                ui.label(design::semibold(label, 12.5_f32).color(ink))
                    .on_hover_text(s(step, "request_id"));
            });
            let detail = s(step, "unavailable");
            if !detail.is_empty() {
                ui.add_space(2.0_f32);
                ui.add(
                    egui::Label::new(
                        RichText::new(detail)
                            .size(12.0_f32)
                            .color(p.ink_on(p.text, fill)),
                    )
                    .wrap(),
                );
            }
        });
}

pub(super) fn at_end(
    ui: &mut Ui,
    members: &[Value],
    sigils: &BTreeMap<String, design::PersonaSigilSpec>,
    cohort_colors: &BTreeMap<String, Color32>,
    closure: &Value,
    current: &[Value],
) -> Option<Action> {
    let p = theme::palette(ui);
    let Some(steps) = closure["outside_steps_at_closure"].as_array() else {
        ui.add(
            egui::Label::new(
                RichText::new(if closure.get("outside_steps_at_closure").is_none() {
                    "Outside steps were not recorded at this closure."
                } else {
                    "The outside-step record for this closure is unreadable."
                })
                .size(theme::SMALL_TEXT)
                .color(p.muted_subtle()),
            )
            .wrap(),
        );
        return None;
    };
    if steps.is_empty() {
        ui.label(
            RichText::new("No outside steps at closure.")
                .size(theme::SMALL_TEXT)
                .color(p.muted_subtle()),
        );
        return None;
    }
    let mut action = None;
    egui::CollapsingHeader::new(format!("Outside steps at closure · {}", steps.len()))
        .id_salt("outside-steps-at-closure")
        .default_open(steps.len() == 1)
        .show(ui, |ui| {
            for (idx, step) in steps.iter().enumerate() {
                if idx > 0 {
                    ui.add_space(5.0_f32);
                    design::divider_h(ui);
                    ui.add_space(5.0_f32);
                }
                let (Some((id, edition)), Some(source)) = (address(step), step["source"].as_str())
                else {
                    unavailable(ui, step, "Outside step unavailable at closure");
                    continue;
                };
                ui.push_id(id, |ui| {
                    ui.add(
                        egui::Label::new(
                            design::semibold(document::excerpt(s(step, "title"), 160), 13.5_f32)
                                .color(p.text),
                        )
                        .wrap(),
                    );
                    ui.add_space(2.0_f32);
                    status(ui, members, sigils, cohort_colors, step);
                    ui.add_space(3.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .small_button(format!("Read edition {edition} at closure ↗"))
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(format!("{}\n{source}", s(step, "reference")))
                            .clicked()
                        {
                            action = Some(Action::Inspect(source.into()));
                        }
                        match step["file_count"].as_u64() {
                            Some(0) => (),
                            Some(n) => {
                                if ui
                                    .small_button("Save files at closure…")
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(format!(
                                        "{n} attached to this edition. A later packet and a human’s return are not included."
                                    ))
                                    .clicked()
                                {
                                    action = Some(Action::SaveOutside {
                                        reference: s(step, "reference").into(),
                                        source: source.into(),
                                        title: s(step, "title").into(),
                                    });
                                }
                            }
                            None => {
                                ui.label(
                                    RichText::new("File list unavailable")
                                        .size(11.5_f32)
                                        .color(p.muted_subtle()),
                                );
                            }
                        }
                        if let Some((_, now)) = current
                            .iter()
                            .filter_map(address)
                            .find(|(other, _)| *other == id)
                        {
                            if ui
                                .link(format!("Current request · edition {now} →"))
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                action = Some(Action::OpenRequest(id.into()));
                            }
                        }
                    });
                });
            }
        });
    action
}
