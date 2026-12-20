//! Inspect the chosen wait or stop separately from sending a message, requesting
//! a decision, or starting a listener. A link never falls back to another member.
use super::*;

pub(in crate::desktop::neural) enum RecipientState {
    Review(Choice),
    Note(&'static str),
}

impl RecipientState {
    pub(in crate::desktop::neural) fn read(record: &Value, open: bool) -> Option<Self> {
        let body = &record["body"];
        if body["closed_by_activity"].is_string() {
            Some(Self::Note("Activity ended"))
        } else if body["departure"].is_string() {
            Some(Self::Note("Left this activity"))
        } else if body["declined"] == true {
            Some(Self::Note("Invitation declined"))
        } else if body["pending_resume"].is_object() {
            Some(Self::Note("Resume requested"))
        } else if open {
            Choice::read(record).map(Self::Review)
        } else {
            None
        }
    }

    pub(in crate::desktop::neural) fn show(&self, ui: &mut Ui, available: bool) -> Option<Choice> {
        match self {
            Self::Review(choice) if choice.link(ui, available) => Some(choice.clone()),
            Self::Note(status) => {
                ui.weak(RichText::new(*status).small());
                None
            }
            _ => None,
        }
    }
}

fn id_matches(id: &str, work: &str, person: &str) -> bool {
    id.strip_prefix(work)
        .and_then(|rest| rest.strip_prefix('/'))
        == Some(person)
}

fn deciding(app: &App, work: &str, person: &str) -> bool {
    app.snapshot
        .active
        .iter()
        .any(|call| call["actor"] == person && call["work"] == work)
}

struct Parsed<'a> {
    work: &'a str,
    person: &'a str,
    revision: u64,
    stop: bool,
}

impl<'a> Parsed<'a> {
    fn read(record: &'a Value) -> Option<Self> {
        let part = &record["body"];
        if part["declined"] != false
            || !part["departure"].is_null()
            || !part["closed_by_activity"].is_null()
            || !part["pending_resume"].is_null()
        {
            return None;
        }
        let stop = match part["continuation"]["kind"].as_str()? {
            "stop" => true,
            "wait" => false,
            _ => return None,
        };
        let work = part["work"].as_str()?;
        let person = part["persona"].as_str()?;
        let r = &record["reference"];
        let revision = r["revision"].as_u64()?;
        if r["kind"] != "participation"
            || revision == 0
            || r["id"]
                .as_str()
                .is_none_or(|id| !id_matches(id, work, person))
        {
            return None;
        }
        Some(Self {
            work,
            person,
            revision,
            stop,
        })
    }
}

#[derive(Clone, PartialEq)]
pub(in crate::desktop::neural) struct Choice {
    work: String,
    person: String,
    revision: u64,
    stop: bool,
}

impl Choice {
    fn read(record: &Value) -> Option<Self> {
        let parsed = Parsed::read(record)?;
        Some(Self {
            work: parsed.work.into(),
            person: parsed.person.into(),
            revision: parsed.revision,
            stop: parsed.stop,
        })
    }

    fn deciding(&self, app: &App) -> bool {
        deciding(app, &self.work, &self.person)
    }

    fn current<'a>(&self, app: &'a App) -> Option<&'a Value> {
        if !app
            .records("work")
            .iter()
            .any(|r| r["body"]["id"] == self.work && r["body"]["phase"] == "open")
        {
            return None;
        }
        app.records("participation").iter().find(|r| {
            r["body"]["work"] == self.work
                && r["body"]["persona"] == self.person
                && Parsed::read(r).is_some_and(|p| {
                    p.work == self.work
                        && p.person == self.person
                        && p.revision == self.revision
                        && p.stop == self.stop
                })
        })
    }

    fn link(&self, ui: &mut Ui, available: bool) -> bool {
        ui.small(if self.stop {
            "Stopped · a message won’t resume work."
        } else {
            "Last choice: wait"
        });
        ui.add_enabled(
            available,
            egui::Button::new(if self.stop {
                "Review stop…"
            } else {
                "Review wait…"
            })
            .small(),
        )
        .on_hover_text("Read this participant’s choice. Nothing is sent or started by opening it.")
        .on_disabled_hover_text("Finish the current action or close its form first.")
        .clicked()
    }
}

pub(super) fn any_available(app: &App) -> bool {
    app.records("participation")
        .iter()
        .filter(|r| r["body"]["work"] == app.work)
        .filter_map(Parsed::read)
        .any(|p| !deciding(app, p.work, p.person))
}

struct Target {
    choice: Choice,
    participation: String,
    label: String,
    reason: String,
    wake_summary: Option<String>,
    wake_at_summary: Option<String>,
    draft: String,
}

impl Target {
    fn new(app: &App, record: &Value, choice: Choice) -> Self {
        let continuation = &record["body"]["continuation"];
        let (wake_summary, wake_at_summary) = if choice.stop {
            (None, None)
        } else {
            let wake = live_board::wake_labels(continuation, |id| app.label(id));
            let mut summary = String::from("Wake on: ");
            if wake.is_empty() {
                summary.push_str("any new arrival");
            } else {
                for (i, label) in wake.iter().enumerate() {
                    if i > 0 {
                        summary.push_str(" or ");
                    }
                    summary.push_str(label);
                }
            }
            let wake_at_summary = continuation["wake_at_unix"]
                .as_i64()
                .map(|at| format!("Or at: {} (Unix time {at})", time_label(at)));
            (Some(summary), wake_at_summary)
        };
        Self {
            participation: inbox::handle(record),
            label: app.label(&choice.person).into(),
            choice,
            reason: s(continuation, "reason").into(),
            wake_summary,
            wake_at_summary,
            draft: String::new(),
        }
    }
}

pub(in crate::desktop::neural) struct Form {
    title: String,
    targets: Vec<Target>,
    selected: usize,
    pub start_runner_now: bool,
}

pub(super) struct BodyState {
    pub has_target: bool,
    pub can_submit: bool,
    pub shortcut_submit: bool,
}

fn targets_for_work(app: &App, work: &str) -> Vec<Target> {
    app.records("participation")
        .iter()
        .filter(|r| r["body"]["work"] == work)
        .filter_map(|r| Some(Target::new(app, r, Choice::read(r)?)))
        .collect()
}

fn resolve_resume_work(app: &App) -> (String, Vec<Target>) {
    let mut open_ids: Vec<String> = app
        .home_index
        .activities
        .iter()
        .filter(|a| a.phase == "open")
        .map(|a| a.id.clone())
        .collect();
    if open_ids.is_empty() {
        for record in app.records("work") {
            let body = &record["body"];
            if body["phase"] == "open" {
                let id = s(body, "id");
                if !id.is_empty() {
                    open_ids.push(id.to_owned());
                }
            }
        }
    }
    let is_open = |id: &str| !id.is_empty() && open_ids.iter().any(|w| w == id);
    if is_open(&app.work) && !app.persona.is_empty() {
        let targets = targets_for_work(app, &app.work);
        if targets.iter().any(|t| t.choice.person == app.persona) {
            return (app.work.clone(), targets);
        }
    }
    if let Some(scoped) = app.stage.scope_work.as_deref().filter(|w| is_open(w)) {
        let targets = targets_for_work(app, scoped);
        if !targets.is_empty() {
            return (scoped.to_owned(), targets);
        }
    }
    if is_open(&app.work) {
        let targets = targets_for_work(app, &app.work);
        if !targets.is_empty() {
            return (app.work.clone(), targets);
        }
    }
    if !app.persona.is_empty() {
        for id in &open_ids {
            let targets = targets_for_work(app, id);
            if targets.iter().any(|t| t.choice.person == app.persona) {
                return (id.clone(), targets);
            }
        }
    }
    for id in &open_ids {
        let targets = targets_for_work(app, id);
        if !targets.is_empty() {
            return (id.clone(), targets);
        }
    }
    let targets = targets_for_work(app, &app.work);
    (app.work.clone(), targets)
}

impl Form {
    pub(super) fn new(app: &App) -> Self {
        let (work, targets) = resolve_resume_work(app);
        let selected = targets
            .iter()
            .position(|t| t.choice.person == app.persona)
            .unwrap_or(0);
        let title = if work.is_empty() {
            app.task_title().into()
        } else {
            app.work_name(&work)
        };
        let paused_scopes = app.paused_controls_for_target(
            &work,
            targets.get(selected).map(|t| t.choice.person.as_str()),
        );
        Self {
            title,
            targets,
            selected,
            start_runner_now: paused_scopes.is_empty(),
        }
    }

    pub(super) fn review(app: &App, choice: Choice) -> Option<Self> {
        let record = choice.current(app)?;
        let paused_scopes = app.paused_controls_for_target(&choice.work, Some(&choice.person));
        Some(Self {
            title: app.work_name(&choice.work),
            targets: vec![Target::new(app, record, choice)],
            selected: 0,
            start_runner_now: paused_scopes.is_empty(),
        })
    }

    pub(super) fn is_clean(&self) -> bool {
        self.targets.iter().all(|t| t.draft.trim().is_empty())
    }

    pub(super) fn show_body(&mut self, ui: &mut Ui, app: &App, fresh: bool) -> BodyState {
        let p = theme::palette(ui);
        ui.add(
            egui::Label::new(
                RichText::new(document::excerpt(&self.title, 110))
                    .size(theme::SMALL_TEXT)
                    .color(p.muted_subtle()),
            )
            .truncate(),
        )
        .on_hover_text(&self.title);
        if self.targets.is_empty() {
            ui.add_space(8.0_f32);
            ui.label(
                RichText::new("No participant has a wait or stop available to resume.")
                    .size(theme::SMALL_TEXT)
                    .color(p.muted),
            );
            return BodyState {
                has_target: false,
                can_submit: false,
                shortcut_submit: false,
            };
        }
        ui.add_space(4.0_f32);
        if self.targets.len() > 1 {
            let mut next_selected = self.selected;
            let current = &self.targets[self.selected];
            let current_stop = current.choice.stop;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 7.0_f32;
                let (sig_rect, _) = ui.allocate_exact_size(
                    egui::Vec2::splat(24.0_f32),
                    egui::Sense::hover(),
                );
                app.paint_persona_sigil(
                    ui,
                    sig_rect,
                    &current.choice.person,
                    Some(current.choice.work.as_str()),
                );
                let combo_w = (ui.available_width() - 106.0_f32).clamp(100.0_f32, 260.0_f32);
                egui::ComboBox::from_id_salt("resume-target")
                    .width(combo_w)
                    .truncate()
                    .selected_text(&current.label)
                    .show_ui(ui, |ui| {
                        let pal = theme::palette(ui);
                        for (i, target) in self.targets.iter().enumerate() {
                            let selected = next_selected == i;
                            let ink = pal.ink(persona_color(&target.choice.person));
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                let (sr, sr_resp) = ui.allocate_exact_size(
                                    egui::Vec2::splat(20.0_f32),
                                    egui::Sense::click(),
                                );
                                app.paint_persona_sigil(
                                    ui,
                                    sr,
                                    &target.choice.person,
                                    Some(target.choice.work.as_str()),
                                );
                                let resp = ui.selectable_label(
                                    selected,
                                    design::semibold(target.label.as_str(), 13.5_f32)
                                        .color(if selected { pal.text } else { ink }),
                                );
                                modal_pill(
                                    ui,
                                    if target.choice.stop { "STOP" } else { "WAIT" },
                                    if target.choice.stop {
                                        theme::ACCENT
                                    } else {
                                        TEAL
                                    },
                                );
                                if sr_resp
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    next_selected = i;
                                    ui.close();
                                } else if resp.clicked() {
                                    next_selected = i;
                                }
                            });
                        }
                    });
                modal_pill(
                    ui,
                    if current_stop { "STOPPED" } else { "WAITING" },
                    if current_stop { theme::ACCENT } else { TEAL },
                );
            });
            if next_selected != self.selected {
                self.selected = next_selected;
                let next_t = &self.targets[self.selected];
                self.start_runner_now = app
                    .paused_controls_for_target(&next_t.choice.work, Some(&next_t.choice.person))
                    .is_empty();
            }
        } else {
            let person = &self.targets[0].choice.person;
            let work = &self.targets[0].choice.work;
            let stop = self.targets[0].choice.stop;
            let hue = persona_color(person);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0_f32;
                let (sig_rect, _) = ui.allocate_exact_size(
                    egui::Vec2::splat(28.0_f32),
                    egui::Sense::hover(),
                );
                app.paint_persona_sigil(ui, sig_rect, person, Some(work.as_str()));
                ui.label(
                    design::semibold(self.targets[0].label.as_str(), 16.0_f32)
                        .color(p.ink_on(hue, p.panel)),
                );
                modal_pill(
                    ui,
                    if stop { "STOPPED" } else { "WAITING" },
                    if stop { theme::ACCENT } else { TEAL },
                );
            });
        }

        let target = &mut self.targets[self.selected];
        let choice = &target.choice;
        let status_tone = if choice.stop { theme::ACCENT } else { TEAL };
        ui.add_space(8.0_f32);
        editorial_quote(ui, status_tone, |ui| {
            let pal = theme::palette(ui);
            ui.label(design::caption(
                if choice.stop {
                    "Last choice · stop"
                } else {
                    "Last choice · wait"
                },
                pal.ink_on(status_tone, pal.panel),
            ));
            ui.add_space(4.0_f32);
            if !target.reason.trim().is_empty() {
                document::markdown(ui, &target.reason);
            } else {
                ui.label(
                    RichText::new("No continuation note recorded.")
                        .size(theme::SMALL_TEXT)
                        .color(pal.muted_subtle()),
                );
            }
            if let Some(wake_summary) = &target.wake_summary {
                ui.add_space(5.0_f32);
                ui.add(
                    egui::Label::new(
                        RichText::new(wake_summary)
                            .size(theme::SMALL_TEXT)
                            .color(pal.muted),
                    )
                    .wrap(),
                );
                if let Some(wake_at) = &target.wake_at_summary {
                    ui.add(
                        egui::Label::new(
                            RichText::new(wake_at)
                                .size(theme::SMALL_TEXT)
                                .color(pal.muted),
                        )
                        .wrap(),
                    );
                }
            }
            ui.add_space(4.0_f32);
            ui.add(
                egui::Label::new(
                    RichText::new(&target.participation)
                        .monospace()
                        .size(11.0_f32)
                        .color(pal.muted_subtle()),
                )
                .truncate(),
            )
            .on_hover_text(&target.participation);
        });

        let current = choice.current(app).is_some();
        let deciding = choice.deciding(app);
        if !current {
            ui.add_space(6.0_f32);
            modal_notice(
                ui,
                theme::ACCENT,
                "This choice is no longer current or available. Close and inspect the current participation.",
            );
        } else if deciding {
            ui.add_space(6.0_f32);
            modal_notice(
                ui,
                TEAL,
                "A decision is already in flight. Wait for its result.",
            );
        }

        ui.add_space(10.0_f32);
        design::divider_h(ui);
        ui.add_space(8.0_f32);
        let request_label = form_label(ui, "Request another decision");
        ui.add(
            egui::Label::new(
                RichText::new(
                    "The participant chooses what follows. This request does not send a message or change the brief.",
                )
                .size(theme::SMALL_TEXT)
                .color(p.muted),
            )
            .wrap(),
        );
        ui.add_space(5.0_f32);
        let can_submit_before = current && !deciding && !target.draft.trim().is_empty();
        let shortcut_submit = consume_submit_shortcut(ui, app, can_submit_before);
        let draft_resp = multiline(
            ui,
            &mut target.draft,
            "Your reason for requesting another decision…",
        )
        .labelled_by(request_label.id);
        if fresh {
            draft_resp.request_focus();
        }
        let target_work = target.choice.work.clone();
        let target_person = target.choice.person.clone();
        let can_submit = current && !deciding && !target.draft.trim().is_empty();
        ui.add_space(6.0_f32);
        ui.checkbox(
            &mut self.start_runner_now,
            "Start workspace runner right away",
        );
        ui.add_space(3.0_f32);
        let paused_scopes = app.paused_controls_for_target(&target_work, Some(&target_person));
        if !paused_scopes.is_empty() {
            modal_notice(
                ui,
                theme::ACCENT,
                &format!(
                    "Scheduling is currently paused ({}). Use Resume in the top bar to lift the hold.",
                    paused_scopes.join(", ")
                ),
            );
            ui.add_space(3.0_f32);
        }
        let runner_hint = if app.running || app.runner_observed() {
            "A workspace runner is already active and can process eligible work immediately."
        } else if self.start_runner_now {
            "The workspace runner will start automatically after confirming."
        } else {
            "No runner observed. Use Run in the top bar separately when you want eligible work to run."
        };
        ui.add(
            egui::Label::new(
                RichText::new(runner_hint)
                    .size(theme::SMALL_TEXT)
                    .color(p.muted),
            )
            .wrap(),
        );
        BodyState {
            has_target: true,
            can_submit,
            shortcut_submit,
        }
    }

    pub(super) fn build_command(&self) -> Option<Command> {
        let target = self.targets.get(self.selected)?;
        Some(Command::Resume {
            work: target.choice.work.clone(),
            persona: target.choice.person.clone(),
            reason: target.draft.clone(),
            expected: target.participation.clone(),
        })
    }
}
