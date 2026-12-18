use super::*;
use ai_personas::neural::live::{RunScope, RunnerObservation};
use std::fmt::Write as _;

fn contains_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lower.is_ascii() {
        haystack
            .as_bytes()
            .windows(needle_lower.len())
            .any(|w| w.eq_ignore_ascii_case(needle_lower.as_bytes()))
    } else {
        haystack.to_lowercase().contains(needle_lower)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum PersonaAvailability {
    Idle,
    OnWork,
    Busy,
}

impl PersonaAvailability {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::OnWork => "On work",
            Self::Busy => "Busy",
        }
    }

    pub(super) fn detail(self) -> &'static str {
        match self {
            Self::Idle => "Idle — available now",
            Self::OnWork => "On open work",
            Self::Busy => "Busy — active turn in progress",
        }
    }

    pub(super) fn dot_color(self, p: theme::Palette) -> Color32 {
        match self {
            Self::Idle => theme::GREEN,
            Self::OnWork => p.amber,
            Self::Busy => TEAL,
        }
    }
}

fn is_work_open(app: &App, work: &str) -> bool {
    if let Some(act) = app.home_index.activity(work) {
        act.phase == "open"
    } else {
        app.records("work")
            .iter()
            .any(|r| s(&r["body"], "id") == work && s(&r["body"], "phase") == "open")
    }
}

pub(super) fn persona_availability(app: &App, id: &str) -> PersonaAvailability {
    let has_worker = matches!(
        &app.runner_observation,
        RunnerObservation::Observed { workers, .. } if workers.contains_key(id)
    );
    let has_active_call = app.snapshot.active.iter().any(|call| {
        let work = s(call, "work");
        call["actor"] == id
            && app.runner_observation.has_worker(work, id)
            && matches!(
                call["state"].as_str(),
                Some(
                    "dispatched"
                        | "probe_dispatched"
                        | "prepared"
                        | "probe_prepared"
                        | "responded"
                )
            )
    });
    let has_active_effect = app.snapshot.active_effects.iter().any(|effect| {
        let work = s(effect, "work");
        effect["actor"] == id
            && effect["state"] == "dispatched"
            && (app.runner_observation.has_worker(work, id) || effect["job"].is_string())
    });
    if has_worker || has_active_call || has_active_effect {
        return PersonaAvailability::Busy;
    }

    let parts = app.records("participation");
    let active_on_open_work = |body: &Value| -> bool {
        let work = s(body, "work");
        if work.is_empty() || !is_work_open(app, work) {
            return false;
        }
        if body["declined"] == true
            || body["departure"].is_string()
            || body["departure"].is_object()
            || body["closed_by_activity"].is_string()
        {
            return false;
        }
        let cont_kind = s(&body["continuation"], "kind");
        if matches!(cont_kind, "stop" | "stopped") && !body["pending_resume"].is_object() {
            return false;
        }
        true
    };
    let on_open_work = if let Some(indices) = app.home_index.participations.get(id) {
        indices
            .iter()
            .filter_map(|&idx| parts.get(idx))
            .any(|row| active_on_open_work(&row["body"]))
    } else {
        parts
            .iter()
            .any(|row| s(&row["body"], "persona") == id && active_on_open_work(&row["body"]))
    };
    if on_open_work {
        PersonaAvailability::OnWork
    } else {
        PersonaAvailability::Idle
    }
}

pub(super) fn persona_select_chip(
    ui: &mut Ui,
    app: &App,
    person: &Value,
    chosen: bool,
    single_select: bool,
    max_chip_w: f32,
    tag_buf: &mut String,
) -> egui::Response {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let id = s(person, "id");
    let raw_label = s(person, "label");
    let label = if raw_label.is_empty() { id } else { raw_label };
    let hue = persona_color(id);
    let epoch = person["epoch"].as_u64().unwrap_or(0);
    let avail = persona_availability(app, id);

    let base_fill = if chosen {
        p.panel
            .lerp_to_gamma(hue, if dark { 0.17_f32 } else { 0.11_f32 })
    } else {
        p.field
    };
    let name_rich = design::semibold(label, 13.5_f32);
    let sig_size = 28.0_f32;
    let pad_l = 6.0_f32;
    let pad_r = 10.0_f32;
    let pad_y = 5.0_f32;
    let gap_sig = 8.0_f32;
    let gap_ind = 8.0_f32;
    let ind_size = 13.0_f32;
    let dot_r = 2.6_f32;
    let dot_slot = dot_r * 2.0_f32 + 5.0_f32;
    let line_gap = 1.0_f32;

    let epoch_galley = if epoch > 0 {
        tag_buf.clear();
        let _ = write!(tag_buf, "E{epoch}");
        Some(
            egui::WidgetText::from(
                RichText::new(tag_buf.as_str())
                    .monospace()
                    .size(10.5_f32),
            )
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::FontSelection::Default,
            ),
        )
    } else {
        None
    };
    let epoch_slot = epoch_galley
        .as_ref()
        .map_or(0.0_f32, |g| g.size().x + 6.0_f32);
    let status_galley = egui::WidgetText::from(RichText::new(avail.label()).size(10.5_f32))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        );
    let status_row_w = dot_slot + status_galley.size().x;
    let fixed_w = pad_l + sig_size + gap_sig + gap_ind + ind_size + pad_r;
    let max_text_w = (max_chip_w - fixed_w).max(44.0_f32);
    let max_name_w = (max_text_w - epoch_slot).max(36.0_f32);
    let natural_name = egui::WidgetText::from(name_rich.clone()).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    let name_galley = if natural_name.size().x > max_name_w {
        egui::WidgetText::from(name_rich).into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            max_name_w,
            egui::FontSelection::Default,
        )
    } else {
        natural_name
    };

    let top_row_w = name_galley.size().x + epoch_slot;
    let text_col_w = top_row_w.max(status_row_w).min(max_text_w);
    let text_col_h = name_galley.size().y + line_gap + status_galley.size().y;
    let chip_w = (fixed_w + text_col_w).ceil().min(max_chip_w);
    let chip_h = (sig_size.max(text_col_h) + pad_y * 2.0_f32).ceil();

    ui.push_id(id, |ui| {
        let (rect, resp) =
            ui.allocate_exact_size(egui::vec2(chip_w, chip_h), egui::Sense::click());
        let hovered = resp.hovered();
        let focused = resp.has_focus();
        let fill = if chosen {
            if hovered {
                p.panel
                    .lerp_to_gamma(hue, if dark { 0.23_f32 } else { 0.16_f32 })
            } else {
                base_fill
            }
        } else if hovered {
            p.hover
        } else {
            p.field
        };
        let stroke = if focused {
            Stroke::new(1.5_f32, p.accent)
        } else if chosen {
            Stroke::new(
                1.15_f32,
                if hovered {
                    p.ink_on(hue, fill)
                } else {
                    p.border_for(hue)
                },
            )
        } else if hovered {
            Stroke::new(1.0_f32, p.border_for(hue))
        } else {
            Stroke::new(0.85_f32, p.hairline)
        };
        let name_col = if chosen {
            p.ink_on(p.text, fill)
        } else if hovered {
            p.text
        } else {
            p.ink_on(p.muted, fill)
        };
        let epoch_col = if chosen {
            p.ink_on(hue, fill)
        } else {
            p.muted_subtle()
        };
        let status_col = if chosen {
            p.ink_on(p.muted, fill)
        } else {
            p.muted_subtle()
        };
        let dot_col = p.ink_on(avail.dot_color(p), fill).gamma_multiply(0.85_f32);

        if ui.is_rect_visible(rect) {
            ui.painter()
                .rect(rect, 8.0_f32, fill, stroke, egui::StrokeKind::Inside);
            let sig_rect = egui::Rect::from_center_size(
                egui::pos2(rect.left() + pad_l + sig_size * 0.5_f32, rect.center().y),
                egui::Vec2::splat(sig_size),
            );
            app.paint_persona_sigil(ui, sig_rect, id, None);

            let text_x = sig_rect.right() + gap_sig;
            let text_top = rect.center().y - text_col_h * 0.5_f32;
            let name_w = name_galley.size().x;
            let name_h = name_galley.size().y;
            ui.painter()
                .galley(egui::pos2(text_x, text_top), name_galley, name_col);

            if let Some(eg) = epoch_galley {
                let eg_h = eg.size().y;
                ui.painter().galley(
                    egui::pos2(text_x + name_w + 6.0_f32, text_top + (name_h - eg_h) * 0.5_f32),
                    eg,
                    epoch_col,
                );
            }

            let status_y = text_top + name_h + line_gap;
            let status_h = status_galley.size().y;
            ui.painter().circle_filled(
                egui::pos2(text_x + dot_r, status_y + status_h * 0.5_f32),
                dot_r,
                dot_col,
            );
            ui.painter().galley(
                egui::pos2(text_x + dot_slot, status_y),
                status_galley,
                status_col,
            );

            let ind_rect = egui::Rect::from_center_size(
                egui::pos2(rect.right() - pad_r - ind_size * 0.5_f32, rect.center().y),
                egui::Vec2::splat(ind_size),
            );
            if chosen {
                theme::paint_icon(
                    ui.painter(),
                    ind_rect.shrink(1.0_f32),
                    Icon::Check,
                    p.ink_on(hue, fill),
                );
            } else {
                ui.painter().circle_stroke(
                    ind_rect.center(),
                    4.2_f32,
                    Stroke::new(1.0_f32, if hovered { p.muted } else { p.border }),
                );
            }
        }

        resp.widget_info(|| {
            egui::WidgetInfo::selected(
                if single_select {
                    egui::WidgetType::SelectableLabel
                } else {
                    egui::WidgetType::Checkbox
                },
                ui.is_enabled(),
                chosen,
                label,
            )
        });
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_ui(|ui| {
                let pal = theme::palette(ui);
                ui.set_max_width(320.0_f32);
                ui.label(
                    design::semibold(people::starting_profile_credit(person), 13.0_f32)
                        .color(pal.text),
                );
                ui.add_space(2.0_f32);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                    let (dr, _) =
                        ui.allocate_exact_size(egui::Vec2::splat(8.0_f32), egui::Sense::hover());
                    ui.painter().circle_filled(
                        dr.center(),
                        3.0_f32,
                        pal.ink(avail.dot_color(pal)),
                    );
                    ui.label(
                        RichText::new(avail.detail())
                            .size(theme::SMALL_TEXT)
                            .color(pal.muted),
                    );
                });
                let seed_text = s(person, "seed").trim();
                if !seed_text.is_empty() {
                    ui.add_space(2.0_f32);
                    ui.add(
                        egui::Label::new(
                            RichText::new(document::excerpt(seed_text, 260))
                                .size(theme::SMALL_TEXT)
                                .color(pal.muted),
                        )
                        .wrap(),
                    );
                }
            })
    })
    .inner
}

pub(super) struct RunnerInviteStatus {
    pub action: &'static str,
    pub detail: &'static str,
    pub can_start: bool,
}

pub(super) fn workspace_listening(app: &App, work: Option<&str>) -> bool {
    matches!(
        &app.runner_observation,
        RunnerObservation::Observed {
            session,
            finish_requested_by: None,
            ..
        } if session.watch
            && (session.scope == RunScope::Workspace
                || work.is_some_and(|w| matches!(
                    &session.scope,
                    RunScope::ActivityTree { work: active } if active.as_str() == w
                )))
    ) && !app
        .following
        .as_ref()
        .is_some_and(|(_, f)| f.load(std::sync::atomic::Ordering::Acquire))
}

pub(super) fn single_invite_status(app: &App, work: &str, person: &str) -> RunnerInviteStatus {
    let held = !app
        .paused_controls_for_target(work, (!person.is_empty()).then_some(person))
        .is_empty();
    let listening = workspace_listening(app, Some(work));
    let can_start = !held
        && app.can_start_run()
        && matches!(app.runner_observation, RunnerObservation::Unobserved);
    let (action, detail) = if held {
        (
            "Queue invitation",
            "Scheduling is on hold. Saving the invitation keeps that control in effect.",
        )
    } else if listening {
        (
            "Send invitation",
            "The workspace is listening — invitation arrives immediately.",
        )
    } else if can_start {
        (
            "Invite & run workspace",
            "The workspace will follow eligible activity and incoming replies while Studio is open.",
        )
    } else {
        (
            "Save invitation",
            "Invitation is saved to this activity. Run the workspace so the invitee can respond.",
        )
    };
    RunnerInviteStatus {
        action,
        detail,
        can_start,
    }
}

#[derive(Default)]
pub(in crate::desktop::neural) struct Roster {
    pub(super) selected: BTreeSet<String>,
    pub customized: bool,
    initialized: bool,
    initialized_social: bool,
    query: String,
    query_lower: String,
    matched: Vec<usize>,
    count_pill_key: (usize, usize),
    count_pill: String,
    tag_buf: String,
    search_revealed: bool,
    focus_search: bool,
}

impl Roster {
    fn is_retired(person: &Value) -> bool {
        s(person, "lifecycle") == "retired" || person["retired"] == true
    }

    pub(super) fn ensure_initialized(&mut self, app: &App, social: bool) {
        if app.snapshot.status.is_null() {
            return;
        }
        let mode_changed =
            self.initialized && !self.customized && self.initialized_social != social;
        if self.initialized && !mode_changed {
            return;
        }
        if mode_changed {
            self.selected.clear();
        }
        if self.selected.is_empty() {
            let personas = app.records("personas");
            let mut eligible: Vec<(usize, &str)> = personas
                .iter()
                .enumerate()
                .filter_map(|(idx, record)| {
                    let body = &record["body"];
                    let id = s(body, "id");
                    (!id.is_empty() && !Self::is_retired(body)).then_some((idx, id))
                })
                .collect();
            if social {
                eligible.sort_by_key(|&(idx, id)| {
                    (
                        app.persona.is_empty() || id != app.persona.as_str(),
                        persona_availability(app, id),
                        idx,
                    )
                });
                let take = eligible.len().min(3);
                for &(_, id) in eligible.iter().take(take) {
                    self.selected.insert(id.to_owned());
                }
            } else {
                let preferred = (!app.persona.is_empty())
                    .then(|| eligible.iter().find(|&&(_, id)| id == app.persona.as_str()))
                    .flatten();
                if let Some(&(_, id)) = preferred.or_else(|| eligible.first()) {
                    self.selected.insert(id.to_owned());
                }
            }
        }
        self.initialized = true;
        self.initialized_social = social;
    }

    fn pick_count(&mut self, app: &App, all_personas: &[Value], count: usize) {
        let mut ranked: Vec<(usize, &str)> = self
            .matched
            .iter()
            .enumerate()
            .filter_map(|(pos, &idx)| {
                let id = s(&all_personas[idx]["body"], "id");
                (!id.is_empty()).then_some((pos, id))
            })
            .collect();
        ranked.sort_by_key(|&(pos, id)| {
            (
                app.persona.is_empty() || id != app.persona.as_str(),
                persona_availability(app, id),
                pos,
            )
        });
        self.selected.clear();
        for &(_, id) in ranked.iter().take(count) {
            self.selected.insert(id.to_owned());
        }
        self.customized = true;
    }

    fn show(&mut self, ui: &mut Ui, app: &App, social: bool) {
        let p = theme::palette(ui);
        let all_personas = app.records("personas");
        let show_search = all_personas.len() > 8
            || !self.query.is_empty()
            || self.search_revealed
            || self.focus_search;

        if show_search {
            let focus_requested = std::mem::take(&mut self.focus_search);
            let mut search_changed = false;
            let search_resp = ui
                .scope(|ui| {
                    let edit_id = ui.id().with(("studio-search-field", "invite-roster-search"));
                    search_changed = design::search_field(
                        ui,
                        &mut self.query,
                        "Find a name or starting profile…",
                        "invite-roster-search",
                    );
                    if focus_requested {
                        ui.memory_mut(|m| m.request_focus(edit_id));
                    }
                })
                .response;
            if focus_requested {
                search_resp.scroll_to_me(Some(egui::Align::Min));
            }
            if search_changed {
                self.query_lower.clear();
                let trimmed = self.query.trim();
                if trimmed.is_ascii() {
                    self.query_lower.push_str(trimmed);
                    self.query_lower.make_ascii_lowercase();
                } else {
                    self.query_lower
                        .extend(trimmed.chars().flat_map(char::to_lowercase));
                }
            }
            ui.add_space(6.0_f32);
        } else {
            self.focus_search = false;
        }

        self.matched.clear();
        let mut active_total = 0usize;
        for (idx, record) in all_personas.iter().enumerate() {
            let person = &record["body"];
            if Self::is_retired(person) {
                self.selected.remove(s(person, "id"));
                continue;
            }
            active_total += 1;
            if self.query_lower.is_empty()
                || ["id", "label", "seed"]
                    .iter()
                    .any(|k| contains_ignore_case(s(person, k), &self.query_lower))
            {
                self.matched.push(idx);
            }
        }
        let has_query = !self.query_lower.is_empty();
        let has_unselected = self
            .matched
            .iter()
            .any(|&idx| !self.selected.contains(s(&all_personas[idx]["body"], "id")));
        let matched_count = self.matched.len();

        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0_f32;
                if !self.selected.is_empty() && theme::ghost_btn(ui, "Clear").clicked() {
                    self.selected.clear();
                    self.customized = true;
                }
                if has_unselected {
                    let add = if has_query {
                        "Select matches"
                    } else {
                        "Select all"
                    };
                    if theme::ghost_btn(ui, add).clicked() {
                        // A concrete set of IDs at click time, never a live invitation rule.
                        for &idx in &self.matched {
                            let id = s(&all_personas[idx]["body"], "id");
                            if !self.selected.contains(id) {
                                self.selected.insert(id.to_owned());
                            }
                        }
                        self.customized = true;
                    }
                }
                if matched_count >= 3
                    && theme::ghost_btn(ui, "Trio")
                        .on_hover_text("Select 3 personas, preferring idle colleagues")
                        .clicked()
                {
                    self.pick_count(app, all_personas, 3);
                }
                if matched_count >= 2
                    && theme::ghost_btn(ui, "Pair")
                        .on_hover_text("Select 2 personas, preferring idle colleagues")
                        .clicked()
                {
                    self.pick_count(app, all_personas, 2);
                }
                if matched_count >= 1
                    && theme::ghost_btn(ui, "Solo")
                        .on_hover_text("Select 1 persona, preferring an idle colleague")
                        .clicked()
                {
                    self.pick_count(app, all_personas, 1);
                }
                if has_query && theme::ghost_btn(ui, "Show all").clicked() {
                    self.query.clear();
                    self.query_lower.clear();
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 7.0_f32;
                    form_label(ui, "Invite personas");
                    if active_total > 0 {
                        let key = (self.selected.len(), active_total);
                        if self.count_pill_key != key || self.count_pill.is_empty() {
                            self.count_pill_key = key;
                            self.count_pill.clear();
                            let _ = write!(&mut self.count_pill, "{}/{}", key.0, key.1);
                        }
                        if self.selected.is_empty() {
                            ui.label(
                                RichText::new("None selected")
                                    .size(12.0_f32)
                                    .color(p.muted_subtle()),
                            );
                        } else {
                            modal_pill(ui, &self.count_pill, TEAL);
                        }
                    }
                });
            });
        });
        ui.add_space(6.0_f32);

        if self.matched.is_empty() {
            ui.label(
                RichText::new("No matching personas.")
                    .size(theme::SMALL_TEXT)
                    .color(p.muted_subtle()),
            );
            return;
        }

        // Tactile clickable Optical Astrolabe portrait chips
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0_f32, 7.0_f32);
            let max_chip_w = ui.available_width().max(120.0_f32);
            for i in 0..self.matched.len() {
                let person = &all_personas[self.matched[i]]["body"];
                let id = s(person, "id");
                let was_chosen = self.selected.contains(id);
                let resp = persona_select_chip(
                    ui,
                    app,
                    person,
                    was_chosen,
                    false,
                    max_chip_w,
                    &mut self.tag_buf,
                );
                if resp.clicked() {
                    if was_chosen {
                        self.selected.remove(id);
                    } else {
                        self.selected.insert(id.to_owned());
                    }
                    self.customized = true;
                }
            }
        });

        if social && self.selected.len() == 1 {
            ui.add_space(6.0_f32);
            ui.add(
                egui::Label::new(
                    design::italic(
                        "Only 1 persona selected — invite 2+ colleagues for peer conversation.",
                        12.0_f32,
                    )
                    .color(p.ink_on(p.amber, p.panel)),
                )
                .wrap(),
            );
        }
    }

    fn address_summary_label(&self, ui: &mut Ui, app: &App, summary: RichText) {
        ui.add(egui::Label::new(summary).truncate())
            .on_hover_ui(|ui| {
                ui.set_max_width(ui.spacing().tooltip_width);
                if self.selected.is_empty() {
                    ui.label("Choose who receives this invitation.");
                } else {
                    let mut detail = String::new();
                    for (i, id) in self.selected.iter().enumerate() {
                        if i > 0 {
                            detail.push('\n');
                        }
                        let _ = write!(&mut detail, "{} · {id}", app.label(id));
                    }
                    ui.label(detail);
                }
            });
    }

    pub(super) fn address_line(&mut self, ui: &mut Ui, app: &App, show_edit_btn: bool) {
        let p = theme::palette(ui);
        let active_total = app
            .records("personas")
            .iter()
            .filter(|r| !Self::is_retired(&r["body"]))
            .count();
        let selected_count = self.selected.len();
        let summary = if selected_count == 0 {
            design::medium("No invitees yet", 12.5_f32).color(p.muted_subtle())
        } else {
            let mut text = String::new();
            for (i, id) in self.selected.iter().enumerate() {
                if i > 0 {
                    text.push_str(", ");
                }
                text.push_str(app.label(id));
            }
            if active_total > 0 {
                let _ = write!(&mut text, " ({selected_count}/{active_total})");
            }
            design::semibold(text, 12.5_f32).color(p.text)
        };
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0_f32;
            ui.label(design::caption("To:", p.muted_subtle()));
            if show_edit_btn {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let edit = if selected_count == 0 {
                        "Choose invitees…"
                    } else {
                        "Edit invitees…"
                    };
                    if theme::ghost_btn(ui, edit).clicked() {
                        self.search_revealed = true;
                        self.focus_search = true;
                        ui.ctx().request_repaint();
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        self.address_summary_label(ui, app, summary);
                    });
                });
            } else {
                self.address_summary_label(ui, app, summary);
            }
        });
    }
}

pub(super) struct FooterState {
    pub action: &'static str,
    pub detail: &'static str,
    pub can_start: bool,
    pub eligible: bool,
    pub disabled_hover: Option<&'static str>,
    pub shortcut_submit: bool,
}

/// Some actions submit to a listener already in place. Saving an invitation
/// never creates another executor or clears a pause.
pub(super) fn show_body(
    app: &App,
    ui: &mut Ui,
    social: &mut bool,
    brief: &mut String,
    roster: &mut Roster,
    sources: &mut SourceFiles,
    edition: Option<&SourceEdition>,
    fresh: bool,
) -> FooterState {
    if edition.is_none() {
        let modes = [
            (false, "Task brief", None),
            (true, "Evening Tea", None),
        ];
        let mode_tone = if *social { TEAL } else { theme::ACCENT };
        if design::segmented_tabs(ui, "activity-kind-toggle", social, &modes, Some(mode_tone)) {
            if !roster.customized {
                roster.ensure_initialized(app, *social);
            }
            ui.ctx().request_repaint();
        }
        ui.add_space(8.0_f32);
    }

    let is_social = *social;
    let accent = if is_social { TEAL } else { theme::ACCENT };
    let can_submit_shortcut = !sources.picker.busy()
        && !roster.selected.is_empty()
        && (is_social || !brief.trim().is_empty());
    let shortcut_submit = consume_submit_shortcut(ui, app, can_submit_shortcut);

    if let Some(source) = edition {
        editorial_quote(ui, accent, |ui| {
            let p = theme::palette(ui);
            design::quiet_section_label(ui, "Starting edition");
            ui.add_space(2.0_f32);
            ui.add(
                egui::Label::new(
                    design::semibold(document::excerpt(&source.title, 120), 15.5_f32)
                        .color(p.text),
                )
                .wrap(),
            )
            .on_hover_text(&source.title);
            ui.add_space(4.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                let issuer_is_ai = app.is_persona(&source.issuer);
                let issuer_label = app.label(&source.issuer);
                if issuer_is_ai {
                    let (sig_rect, _) = ui.allocate_exact_size(
                        egui::Vec2::splat(22.0_f32),
                        egui::Sense::hover(),
                    );
                    app.paint_persona_sigil(ui, sig_rect, &source.issuer, None);
                } else {
                    human_crest(ui, 22.0_f32);
                }
                ui.label(
                    RichText::new("Issued by")
                        .size(theme::SMALL_TEXT)
                        .color(p.muted_subtle()),
                );
                ui.label(
                    design::semibold(issuer_label, 13.5_f32).color(if issuer_is_ai {
                        p.ink_on(persona_color(&source.issuer), p.panel)
                    } else {
                        p.text
                    }),
                );
                if let Some((_, rev)) = source.reference.rsplit_once('@') {
                    ui.scope(|ui| {
                        modal_pill(ui, &format!("rev {rev}"), theme::ACCENT);
                    })
                    .response
                    .on_hover_text(&source.reference);
                }
            });
            ui.add_space(3.0_f32);
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Invite personas to check or revise this edition in a new activity.",
                    )
                    .size(12.0_f32)
                    .color(p.muted_subtle()),
                )
                .wrap(),
            );
        });
        ui.add_space(8.0_f32);
        design::divider_h(ui);
        ui.add_space(8.0_f32);
    } else {
        let p = theme::palette(ui);
        ui.add(
            egui::Label::new(
                RichText::new(if is_social {
                    "An opening topic is optional. Each persona decides whether and how to join."
                } else {
                    "Describe the task or open question. Each persona chooses its approach, tools, and collaborators."
                })
                .size(theme::SMALL_TEXT)
                .color(p.muted),
            )
            .wrap(),
        );
        ui.add_space(8.0_f32);
    }

    let brief_label = form_label(
        ui,
        if is_social {
            "Opening topic"
        } else {
            "Task brief"
        },
    );
    let brief_resp = multiline(
        ui,
        brief,
        if is_social {
            "Open a topic for Evening Tea (optional — leave blank for unprompted fellowship)…"
        } else {
            "Describe what you'd like the invited colleague(s) to explore or build…"
        },
    )
    .labelled_by(brief_label.id);
    if fresh {
        brief_resp.request_focus();
    }
    sources.picker.show(ui, &mut sources.files);
    ui.add_space(10.0_f32);
    design::divider_h(ui);
    ui.add_space(8.0_f32);
    roster.show(ui, app, is_social);
    ui.add_space(4.0_f32);

    let held = app
        .records("controls")
        .iter()
        .any(|c| matches!(s(c, "scope"), "global" | "admission") && c["state"] != "running");
    let listening = workspace_listening(app, None);
    let can_start = !held
        && app.can_start_run()
        && matches!(app.runner_observation, RunnerObservation::Unobserved);
    let (action, detail) = if held {
        (
            "Queue invitations",
            "Scheduling is on hold. Saving the invitations keeps that control in effect.",
        )
    } else if listening {
        (
            "Send invitations",
            "The workspace is listening. Eligible invitees can respond as soon as they are free.",
        )
    } else if can_start {
        (
            "Invite & run workspace",
            "The workspace will follow eligible activity and incoming replies while Studio is open.",
        )
    } else {
        (
            "Save invitations",
            "Invitations are saved to the activity. Run the workspace to follow all eligible work.",
        )
    };
    let eligible = !sources.picker.busy()
        && !roster.selected.is_empty()
        && (is_social || !brief.trim().is_empty());
    let disabled_hover = if sources.picker.busy() {
        Some("Wait for attached files to finish loading.")
    } else if roster.selected.is_empty() {
        Some("Select at least one persona to invite")
    } else if !is_social && brief.trim().is_empty() {
        Some("Describe what you'd like the invited colleague(s) to explore or build.")
    } else {
        None
    };

    FooterState {
        action,
        detail,
        can_start,
        eligible,
        disabled_hover,
        shortcut_submit,
    }
}
