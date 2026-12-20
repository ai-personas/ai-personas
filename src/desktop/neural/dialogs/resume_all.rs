use super::*;
use ai_personas::neural::{membership::ResumePlan, protocol::Continuation};

struct OpenWorkOption {
    id: String,
    title: String,
    resumable: usize,
}

fn resumable_count(app: &App, work: &str) -> usize {
    app.records("participation")
        .iter()
        .filter(|r| {
            let body = &r["body"];
            if body["work"] != work
                || body["declined"] == true
                || !body["departure"].is_null()
                || !body["closed_by_activity"].is_null()
                || !body["pending_resume"].is_null()
            {
                return false;
            }
            if !matches!(body["continuation"]["kind"].as_str(), Some("wait" | "stop")) {
                return false;
            }
            let persona = s(body, "persona");
            !persona.is_empty()
                && !app
                    .snapshot
                    .active
                    .iter()
                    .any(|call| call["actor"] == persona && call["work"] == work)
        })
        .count()
}

fn open_work_options(app: &App) -> Vec<OpenWorkOption> {
    let mut options: Vec<OpenWorkOption> = app
        .home_index
        .activities
        .iter()
        .filter(|a| a.phase == "open")
        .map(|a| OpenWorkOption {
            id: a.id.clone(),
            title: a.title.clone(),
            resumable: resumable_count(app, &a.id),
        })
        .collect();
    if options.is_empty() {
        for record in app.records("work") {
            let body = &record["body"];
            if body["phase"] == "open" {
                let id = s(body, "id");
                if !id.is_empty() {
                    options.push(OpenWorkOption {
                        id: id.to_owned(),
                        title: activity_title(body).to_owned(),
                        resumable: resumable_count(app, id),
                    });
                }
            }
        }
    }
    options
}

fn resolve_initial_work(app: &App) -> String {
    let options = open_work_options(app);
    let is_open = |id: &str| !id.is_empty() && options.iter().any(|w| w.id == id);
    if let Some(scoped) = app.stage.scope_work.as_deref().filter(|w| is_open(w)) {
        return scoped.to_owned();
    }
    if is_open(&app.work) && resumable_count(app, &app.work) > 0 {
        return app.work.clone();
    }
    if let Some(resumable) = options.iter().find(|w| w.resumable > 0) {
        return resumable.id.clone();
    }
    if is_open(&app.work) {
        return app.work.clone();
    }
    options
        .first()
        .map(|w| w.id.clone())
        .unwrap_or_else(|| app.work.clone())
}

struct LoadedMember {
    persona: String,
    handle: String,
    is_stopped: bool,
    selected: bool,
    state: &'static str,
    tone: Color32,
    reason: String,
    reason_excerpt: Option<String>,
}

struct LoadedPlan {
    fingerprint: String,
    members: Vec<LoadedMember>,
    waiting_badge: Option<String>,
    stopped_badge: Option<String>,
    other_note: Option<String>,
}

impl LoadedPlan {
    fn from_plan(plan: ResumePlan) -> Self {
        let mut stopped = 0usize;
        let members: Vec<LoadedMember> = plan
            .members
            .into_iter()
            .map(|member| {
                let handle = member.participation.handle();
                let (is_stopped, state, tone, reason) = match member.continuation {
                    Continuation::Wait { reason, .. } => (false, "WAITING", TEAL, reason),
                    Continuation::Stop { reason } => {
                        stopped += 1;
                        (true, "STOPPED", theme::ACCENT, reason)
                    }
                    Continuation::Ready { .. } => {
                        unreachable!("ready participants are not resumable")
                    }
                };
                let reason_excerpt =
                    (!reason.trim().is_empty()).then(|| document::excerpt(&reason, 96));
                LoadedMember {
                    persona: member.persona,
                    handle,
                    is_stopped,
                    // Default-check Waiting personas; leave cleanly asleep Stopped personas
                    // unchecked unless explicitly opted in by the operator.
                    selected: !is_stopped,
                    state,
                    tone,
                    reason,
                    reason_excerpt,
                }
            })
            .collect();
        let count = members.len();
        let waiting = count - stopped;
        Self {
            fingerprint: plan.fingerprint,
            members,
            waiting_badge: (waiting > 0).then(|| format!("{waiting} waiting")),
            stopped_badge: (stopped > 0).then(|| format!("{stopped} stopped")),
            other_note: (plan.other_participants > 0).then(|| {
                format!(
                    "Not included: {} in this activity.",
                    counted(
                        plan.other_participants as u64,
                        "other participant",
                        "other participants"
                    )
                )
            }),
        }
    }
}

enum PlanState {
    Loading,
    Loaded(Result<LoadedPlan, String>),
}

pub(in crate::desktop::neural) struct Form {
    root: std::path::PathBuf,
    work: String,
    title: String,
    short_title: String,
    plan: PlanState,
    generation: u64,
    needs_inspect: bool,
    rx: Option<std::sync::mpsc::Receiver<(u64, Result<LoadedPlan, String>)>>,
    reason: String,
    focused_once: bool,
    pub start_runner_now: bool,
}

pub(super) struct BodyState {
    pub confirm_label: Option<String>,
    pub can_submit: bool,
    pub shortcut_submit: bool,
}

impl Form {
    pub(super) fn open(app: &App) -> Self {
        let work = resolve_initial_work(app);
        let title = if work.is_empty() {
            String::new()
        } else {
            app.work_name(&work)
        };
        let short_title = excerpt(&title, 120);
        let needs_inspect = !work.is_empty();
        let paused_scopes = app.paused_controls_for_target(&work, None);
        Self {
            root: app.root.clone(),
            work,
            title,
            short_title,
            plan: PlanState::Loading,
            generation: 1,
            needs_inspect,
            rx: None,
            reason: String::new(),
            focused_once: false,
            start_runner_now: paused_scopes.is_empty(),
        }
    }

    pub(super) fn is_clean(&self) -> bool {
        self.reason.trim().is_empty()
    }

    fn switch_work(&mut self, ctx: &egui::Context, app: &mut App, work: String) {
        self.work = work;
        self.title = app.work_name(&self.work);
        self.short_title = excerpt(&self.title, 120);
        self.start_runner_now = app.paused_controls_for_target(&self.work, None).is_empty();
        self.generation = self.generation.wrapping_add(1);
        self.plan = PlanState::Loading;
        self.needs_inspect = false;
        app.error = None;
        self.start_inspect(ctx);
    }

    fn start_inspect(&mut self, ctx: &egui::Context) {
        self.needs_inspect = false;
        let generation = self.generation;
        let root = self.root.clone();
        let work = self.work.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = ctx.clone();
        self.rx = Some(rx);
        std::thread::spawn(move || {
            let result = ResumePlan::inspect(&root, &work)
                .map(LoadedPlan::from_plan)
                .map_err(|e| e.to_string());
            let _ = tx.send((generation, result));
            ctx.request_repaint();
        });
    }

    fn poll_plan(&mut self, ctx: &egui::Context) {
        if self.needs_inspect {
            self.start_inspect(ctx);
        }
        let received = self.rx.as_ref().map(|rx| rx.try_recv());
        match received {
            Some(Ok((generation, result))) => {
                if generation == self.generation {
                    self.plan = PlanState::Loaded(result);
                    self.rx = None;
                }
            }
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                self.plan = PlanState::Loaded(Err(
                    "Participant verification stopped unexpectedly. Use Refresh list to try again."
                        .into(),
                ));
                self.rx = None;
            }
            Some(Err(std::sync::mpsc::TryRecvError::Empty)) | None => {}
        }
    }

    pub(super) fn show_body(&mut self, ui: &mut Ui, app: &mut App, fresh: bool) -> BodyState {
        if fresh {
            self.focused_once = false;
        }
        let p = theme::palette(ui);
        let open_works = open_work_options(app);
        if open_works.is_empty() {
            ui.add_space(6.0_f32);
            ui.label(
                RichText::new("No open activities are available to resume.")
                    .size(theme::SMALL_TEXT)
                    .color(p.muted),
            );
            return BodyState {
                confirm_label: None,
                can_submit: false,
                shortcut_submit: false,
            };
        }
        let current_is_open = open_works.iter().any(|w| w.id == self.work);
        if current_is_open {
            self.poll_plan(ui.ctx());
        }
        let loading = self.rx.is_some();
        let show_selector = open_works.len() > 1 || !current_is_open;
        let mut refresh_clicked = false;
        let mut next_work: Option<String> = None;
        if show_selector {
            design::quiet_section_label(ui, "Open activity");
            ui.add_space(3.0_f32);
        }
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let refresh_lbl = if loading {
                    "Checking…"
                } else {
                    "Refresh list"
                };
                if ui
                    .add_enabled_ui(current_is_open && !loading, |ui| {
                        theme::ghost_btn(ui, refresh_lbl)
                    })
                    .inner
                    .clicked()
                {
                    refresh_clicked = true;
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    if show_selector {
                        let combo_w = (ui.available_width() - 6.0_f32).clamp(100.0_f32, 360.0_f32);
                        let selected_label = if current_is_open {
                            document::excerpt(&self.short_title, 44)
                        } else {
                            "Choose an open activity…".to_owned()
                        };
                        egui::ComboBox::from_id_salt("resume-all-work")
                            .width(combo_w)
                            .truncate()
                            .selected_text(selected_label)
                            .show_ui(ui, |ui| {
                                let pal = theme::palette(ui);
                                for opt in &open_works {
                                    let selected = opt.id == self.work;
                                    let opt_label = document::excerpt(&opt.title, 46);
                                    let text = if selected {
                                        design::semibold(opt_label, 13.5_f32).color(pal.text)
                                    } else if opt.resumable > 0 {
                                        design::medium(opt_label, 13.5_f32).color(pal.text)
                                    } else {
                                        RichText::new(opt_label).size(13.5_f32).color(pal.muted)
                                    };
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                                        let resp = ui.selectable_label(selected, text);
                                        if opt.resumable > 0 {
                                            modal_pill(
                                                ui,
                                                &format!("{} to wake", opt.resumable),
                                                pal.amber,
                                            );
                                        }
                                        if resp.on_hover_text(&opt.title).clicked() {
                                            next_work = Some(opt.id.clone());
                                        }
                                    });
                                }
                            });
                    } else {
                        ui.add(
                            egui::Label::new(
                                design::semibold(self.short_title.as_str(), 14.5_f32).color(p.text),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&self.title);
                    }
                });
            });
        });
        if let Some(work) = next_work.filter(|w| w != &self.work) {
            self.switch_work(ui.ctx(), app, work);
        } else if !current_is_open {
            ui.add_space(6.0_f32);
            modal_notice(
                ui,
                theme::ACCENT,
                "This activity is no longer open. Choose an open activity above to review its participants.",
            );
            return BodyState {
                confirm_label: None,
                can_submit: false,
                shortcut_submit: false,
            };
        } else if refresh_clicked {
            self.generation = self.generation.wrapping_add(1);
            self.plan = PlanState::Loading;
            app.error = None;
            self.start_inspect(ui.ctx());
        }
        let plan = match &self.plan {
            PlanState::Loading => {
                ui.add_space(8.0_f32);
                design::divider_h(ui);
                ui.add_space(8.0_f32);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0_f32;
                    design::inline_calm_spinner(ui, 14.0_f32, p.accent);
                    ui.label(
                        RichText::new("Checking waiting and stopped participants…")
                            .size(theme::SMALL_TEXT)
                            .color(p.muted),
                    );
                });
                return BodyState {
                    confirm_label: None,
                    can_submit: false,
                    shortcut_submit: false,
                };
            }
            PlanState::Loaded(Ok(plan)) => plan,
            PlanState::Loaded(Err(e)) => {
                ui.add_space(6.0_f32);
                modal_notice(
                    ui,
                    theme::ACCENT,
                    "The participants could not be verified. Nothing was requested.",
                );
                ui.add_space(4.0_f32);
                ui.add(
                    egui::Label::new(
                        RichText::new(e)
                            .size(theme::SMALL_TEXT)
                            .color(p.muted),
                    )
                    .wrap(),
                );
                return BodyState {
                    confirm_label: None,
                    can_submit: false,
                    shortcut_submit: false,
                };
            }
        };
        if plan.members.is_empty() {
            ui.add_space(8.0_f32);
            design::divider_h(ui);
            ui.add_space(8.0_f32);
            ui.label(
                RichText::new("No waiting or stopped participants are available to resume.")
                    .size(theme::SMALL_TEXT)
                    .color(p.muted),
            );
            return BodyState {
                confirm_label: None,
                can_submit: false,
                shortcut_submit: false,
            };
        }

        // Flat, hairline-separated resumable ensemble list (no boxed wrapper and no nested ScrollArea;
        // the outer dialog body handles scrolling cleanly without scroll-wheel trapping).
        ui.add_space(8.0_f32);
        design::divider_h(ui);
        ui.add_space(8.0_f32);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0_f32;
            design::quiet_section_label(ui, "Resumable ensemble");
            if let Some(badge) = &plan.waiting_badge {
                modal_pill(ui, badge, TEAL);
            }
            if let Some(badge) = &plan.stopped_badge {
                modal_pill(ui, badge, theme::ACCENT);
            }
        });
        ui.add_space(3.0_f32);
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Waiting personas are checked by default. Cleanly stopped personas stay unchecked unless you opt them in.",
                )
                .size(12.5_f32)
                .color(p.muted),
            )
            .wrap(),
        );
        ui.add_space(6.0_f32);
        let work_id = self.work.clone();
        let waiting_indices: Vec<usize> = plan
            .members
            .iter()
            .enumerate()
            .filter_map(|(i, m)| (!m.is_stopped).then_some(i))
            .collect();
        let stopped_indices: Vec<usize> = plan
            .members
            .iter()
            .enumerate()
            .filter_map(|(i, m)| m.is_stopped.then_some(i))
            .collect();
        let render_group = |ui: &mut Ui,
                            heading_label: &str,
                            indices: &[usize],
                            members: &mut [LoadedMember]| {
            if indices.is_empty() {
                return;
            }
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                design::quiet_section_label(ui, heading_label);
                if indices.len() > 1 {
                    let all_sel = indices.iter().all(|&i| members[i].selected);
                    let toggle_lbl = if all_sel { "Uncheck all" } else { "Check all" };
                    if theme::ghost_btn(ui, toggle_lbl).clicked() {
                        for &i in indices {
                            members[i].selected = !all_sel;
                        }
                    }
                }
            });
            ui.add_space(3.0_f32);
            for (pos, &idx) in indices.iter().enumerate() {
                if pos > 0 {
                    ui.add_space(4.0_f32);
                    design::divider_h(ui);
                    ui.add_space(4.0_f32);
                }
                let member = &mut members[idx];
                let label = app.label(&member.persona);
                let hue = persona_color(&member.persona);
                let reason_full = member.reason.clone();
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 7.0_f32;
                    ui.checkbox(&mut member.selected, "")
                        .on_hover_text(format!("Include {label} in this decision request"));
                    let (rect, _) = ui.allocate_exact_size(
                        egui::Vec2::splat(24.0_f32),
                        egui::Sense::hover(),
                    );
                    app.paint_persona_sigil(
                        ui,
                        rect,
                        &member.persona,
                        Some(work_id.as_str()),
                    );
                    ui.label(design::semibold(label, 13.5_f32).color(p.ink_on(hue, p.panel)))
                        .on_hover_text(&member.handle);
                    let state_resp = ui
                        .scope(|ui| {
                            modal_pill(ui, member.state, member.tone);
                        })
                        .response;
                    if !reason_full.trim().is_empty() {
                        state_resp.on_hover_ui(|ui| {
                            ui.set_max_width(340.0_f32);
                            document::markdown(ui, &reason_full);
                        });
                    }
                    if let Some(short) = &member.reason_excerpt {
                        ui.add(
                            egui::Label::new(
                                RichText::new(short)
                                    .size(12.5_f32)
                                    .color(p.muted),
                            )
                            .wrap(),
                        )
                        .on_hover_ui(|ui| {
                            ui.set_max_width(340.0_f32);
                            document::markdown(ui, &reason_full);
                        });
                    }
                });
            }
        };
        if let PlanState::Loaded(Ok(plan_mut)) = &mut self.plan {
            render_group(
                ui,
                "Waiting (checked by default)",
                &waiting_indices,
                &mut plan_mut.members,
            );
            if !waiting_indices.is_empty() && !stopped_indices.is_empty() {
                ui.add_space(8.0_f32);
                design::divider_h(ui);
                ui.add_space(6.0_f32);
            }
            render_group(
                ui,
                "Stopped (cleanly asleep — opt in to wake)",
                &stopped_indices,
                &mut plan_mut.members,
            );
        }
        let (selected_count, other_note) = match &self.plan {
            PlanState::Loaded(Ok(plan)) => (
                plan.members.iter().filter(|m| m.selected).count(),
                plan.other_note.clone(),
            ),
            _ => (0, None),
        };
        if let Some(note) = &other_note {
            ui.add_space(6.0_f32);
            ui.label(
                RichText::new(note)
                    .size(12.0_f32)
                    .color(p.muted_subtle()),
            );
        }

        let confirm = if selected_count > 0 {
            format!("Resume {}", counted(selected_count as u64, "persona", "personas"))
        } else {
            "Select personas to resume".to_owned()
        };
        let has_reason = !self.reason.trim().is_empty();
        let can_submit = selected_count > 0 && has_reason;
        ui.add_space(10.0_f32);
        design::divider_h(ui);
        ui.add_space(8.0_f32);
        let dir_label = form_label(ui, "Reason for requesting another decision (required)");
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Each selected persona decides freely what follows. This request does not send a message or change the brief.",
                )
                .size(theme::SMALL_TEXT)
                .color(p.muted),
            )
            .wrap(),
        );
        ui.add_space(4.0_f32);
        let shortcut_submit = consume_submit_shortcut(ui, app, can_submit);
        let reason_resp = ui
            .add(
                egui::TextEdit::multiline(&mut self.reason)
                    .hint_text(
                        "Explain what changed or what you'd like the selected personas to consider…",
                    )
                    .desired_rows(3)
                    .desired_width(f32::INFINITY),
            )
            .labelled_by(dir_label.id);
        if !self.focused_once {
            self.focused_once = true;
            reason_resp.request_focus();
        }
        if !has_reason {
            ui.add_space(2.0_f32);
            ui.label(
                RichText::new("Enter a reason before requesting decisions from selected personas.")
                    .size(11.5_f32)
                    .color(p.muted),
            );
        }
        ui.add_space(6.0_f32);
        ui.checkbox(
            &mut self.start_runner_now,
            "Start workspace runner right away",
        );
        ui.add_space(3.0_f32);
        let paused_scopes = app.paused_controls_for_target(&self.work, None);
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
            "A workspace runner is already active and will process eligible requests immediately."
        } else if self.start_runner_now {
            "The workspace runner will start automatically after confirming."
        } else {
            "Use Run in the top bar after confirming to process the requests."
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
            confirm_label: Some(confirm),
            can_submit,
            shortcut_submit,
        }
    }

    pub(super) fn build_commands(&self) -> Vec<Command> {
        let PlanState::Loaded(Ok(plan)) = &self.plan else {
            return Vec::new();
        };
        let trimmed = self.reason.trim();
        if trimmed.is_empty() || plan.members.is_empty() {
            return Vec::new();
        }
        let selected: Vec<&LoadedMember> = plan.members.iter().filter(|m| m.selected).collect();
        if selected.is_empty() {
            return Vec::new();
        }
        if selected.len() == plan.members.len() {
            return vec![Command::ResumeAll {
                work: self.work.clone(),
                reason: trimmed.to_owned(),
                expected: plan.fingerprint.clone(),
            }];
        }
        selected
            .into_iter()
            .map(|m| Command::Resume {
                work: self.work.clone(),
                persona: m.persona.clone(),
                reason: trimmed.to_owned(),
                expected: m.handle.clone(),
            })
            .collect()
    }
}
