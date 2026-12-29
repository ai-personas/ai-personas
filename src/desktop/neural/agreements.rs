//! An activity's terms, editions and individually attributed responses.
mod form;
use super::*;
use ai_personas::neural::{agreements as model, relationships::Contact};
pub(super) use form::Form;
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::mpsc::{Receiver, TryRecvError},
};

const PAGE: usize = 6;

#[derive(Clone, PartialEq)]
struct Selection {
    work: String,
    operator: String,
    edition: Option<String>,
    index_offset: usize,
    response_offset: usize,
    history: bool,
}

impl Selection {
    fn matches(
        &self,
        work: &str,
        operator: &str,
        edition: Option<&str>,
        index_offset: usize,
        response_offset: usize,
        history: bool,
    ) -> bool {
        self.work == work
            && self.operator == operator
            && self.edition.as_deref() == edition
            && self.index_offset == index_offset
            && self.response_offset == response_offset
            && self.history == history
    }
}

#[derive(Clone, Copy, Default)]
struct PositionCounts {
    endorse: u64,
    dissent: u64,
    withdraw: u64,
}

impl PositionCounts {
    fn from_value(v: &Value) -> Self {
        Self {
            endorse: v["endorse"].as_u64().unwrap_or(0),
            dissent: v["dissent"].as_u64().unwrap_or(0),
            withdraw: v["withdraw"].as_u64().unwrap_or(0),
        }
    }

    fn total(self) -> u64 {
        self.endorse + self.dissent + self.withdraw
    }
}

struct Report {
    index: Value,
    detail: Option<Value>,
    clause_ranges: Vec<(usize, usize)>,
    positions: BTreeMap<String, PositionCounts>,
}

fn scoped_markdown(ui: &mut Ui, text: &str, body_size: f32) {
    ui.scope(|ui| {
        ui.style_mut()
            .text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(body_size));
        ui.style_mut().text_styles.insert(
            egui::TextStyle::Monospace,
            egui::FontId::monospace((body_size - 1.0_f32).max(11.0_f32)),
        );
        document::message_markdown(ui, text);
    });
}

fn compute_clause_ranges(terms: &str) -> Vec<(usize, usize)> {
    let base = terms.as_ptr() as usize;
    split_agreement_clauses(terms)
        .into_iter()
        .map(|slice| {
            let start = slice.as_ptr() as usize - base;
            (start, start + slice.len())
        })
        .collect()
}

fn load(root: &std::path::Path, selection: &Selection) -> ai_personas::neural::Result<Report> {
    let db = data::open(root)?;
    let reader = Contact::operator(&selection.operator);
    let read = |edition: Option<String>, offset| {
        model::inspect(
            &db,
            &selection.work,
            &reader,
            &model::Lookup {
                latest_only: edition.is_some() && !selection.history,
                edition,
                offset,
                page_size: PAGE,
            },
        )
    };
    let index = read(None, selection.index_offset)?;
    let selected = selection
        .edition
        .as_deref()
        .or_else(|| index["items"].get(0)?["reference"].as_str());
    let detail = selected
        .map(|edition| read(Some(edition.to_owned()), selection.response_offset))
        .transpose()?;
    let clause_ranges = detail
        .as_ref()
        .map(|d| compute_clause_ranges(s(&d["record"], "terms")))
        .unwrap_or_default();
    let mut positions = BTreeMap::new();
    if let (Some(sel), Some(det)) = (selected, &detail) {
        positions.insert(
            sel.to_owned(),
            PositionCounts::from_value(&det["positions"]),
        );
    }
    for row in index["items"].as_array().into_iter().flatten() {
        let Some(reference) = row["reference"].as_str() else {
            continue;
        };
        if positions.contains_key(reference) {
            continue;
        }
        if let Ok(summary) = model::inspect(
            &db,
            &selection.work,
            &reader,
            &model::Lookup {
                latest_only: true,
                edition: Some(reference.to_owned()),
                offset: 0,
                page_size: 1,
            },
        ) {
            positions.insert(
                reference.to_owned(),
                PositionCounts::from_value(&summary["positions"]),
            );
        }
    }
    Ok(Report {
        index,
        detail,
        clause_ranges,
        positions,
    })
}

#[derive(Default)]
pub(super) struct Book {
    work: String,
    edition: Option<String>,
    index_offset: usize,
    response_offset: usize,
    history: bool,
    reading: bool,
    requested: Option<(Selection, i64)>,
    pending: Option<Receiver<Result<Report, String>>>,
    report: Option<Report>,
    report_serial: u64,
    error: Option<String>,
    snapshot_cache_key: Option<(u64, u64, String)>,
    persona_labels: HashMap<String, String>,
    persona_colors: HashMap<String, Color32>,
    base_sigils: BTreeMap<String, design::PersonaSigilSpec>,
    participants: Vec<String>,
    participant_count: usize,
    stance_cache_key: Option<(u64, u64, u64)>,
    stances: HashMap<String, StanceCue>,
}

enum Action {
    Edition(String),
    IndexPage(usize),
    ResponsePage(usize),
    History(bool),
    Compose(Form),
    Index,
    Inspect(String),
}

impl Book {
    pub(super) fn request_refresh(&mut self) {
        self.requested = None;
    }
    fn open(&mut self, work: &str, edition: Option<String>) {
        if self.work != work {
            *self = Self::default();
            self.work = work.into();
        }
        self.reading = edition.is_some();
        self.edition = edition;
        self.response_offset = 0;
        self.history = false;
    }

    fn refresh(
        &mut self,
        ctx: &egui::Context,
        root: &std::path::Path,
        operator: &str,
        cursor: i64,
    ) {
        if let Some(receiver) = &self.pending {
            match receiver.try_recv() {
                Ok(result) => {
                    self.pending = None;
                    self.report_serial = self.report_serial.wrapping_add(1);
                    match result {
                        Ok(report) => {
                            self.report = Some(report);
                            self.error = None;
                        }
                        Err(error) => {
                            self.error = Some(error);
                            self.report = None;
                        }
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.report = None;
                    self.report_serial = self.report_serial.wrapping_add(1);
                    self.error = Some("The agreement reader closed.".into());
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        let same = self.requested.as_ref().is_some_and(|(s, _)| {
            s.matches(
                &self.work,
                operator,
                self.edition.as_deref(),
                self.index_offset,
                self.response_offset,
                self.history,
            )
        });
        if same
            && (self.pending.is_some()
                || self
                    .requested
                    .as_ref()
                    .is_some_and(|(_, seen)| *seen == cursor))
        {
            return;
        }
        if !same {
            self.report = None;
            self.report_serial = self.report_serial.wrapping_add(1);
            self.error = None;
        }
        let selection = Selection {
            work: self.work.clone(),
            operator: operator.to_owned(),
            edition: self.edition.clone(),
            index_offset: self.index_offset,
            response_offset: self.response_offset,
            history: self.history,
        };
        self.requested = Some((selection.clone(), cursor));
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        let (ctx, root) = (ctx.clone(), root.to_owned());
        std::thread::spawn(move || {
            let _ = tx.send(load(&root, &selection).map_err(|e| e.to_string()));
            ctx.request_repaint();
        });
    }

    fn ensure_stance_cache(
        &mut self,
        snapshot_generation: u64,
        decisions_generation: u64,
        decisions: &[Value],
        evaluations: &BTreeMap<String, ai_personas::persona_model::Evaluation>,
    ) {
        let key = (self.report_serial, decisions_generation, snapshot_generation);
        if self.stance_cache_key == Some(key) {
            return;
        }
        self.stance_cache_key = Some(key);
        self.stances.clear();
        let Some(detail) = self.report.as_ref().and_then(|r| r.detail.as_ref()) else {
            return;
        };
        let mut pending_keys: HashSet<&str> = HashSet::new();
        for item in detail["items"].as_array().into_iter().flatten() {
            if let Some(call) = item["decision"].as_str().filter(|c| !c.is_empty()) {
                pending_keys.insert(call);
            }
        }
        if pending_keys.is_empty() {
            return;
        }
        for decision in decisions.iter().rev() {
            let Some(inv) = decision["invocation"].as_str() else {
                continue;
            };
            if !pending_keys.remove(inv) {
                continue;
            }
            if let Some(cue) = parse_stance_cue(decision, evaluations) {
                self.stances.insert(inv.to_owned(), cue);
            }
            if pending_keys.is_empty() {
                break;
            }
        }
    }

    fn page(
        &mut self,
        ui: &mut Ui,
        operator: &str,
        active_in_work: &HashSet<&str>,
    ) -> Option<Action> {
        let mut action = None;
        let palette = theme::palette(ui);
        let wide = ui.available_width() >= 730.0_f32;

        // 1) Fixed non-scrolling top controls & status banners (never starved by long terms)
        if self.reading && !wide {
            if theme::ghost_btn(ui, "← All editions").clicked() {
                action = Some(Action::Index);
            }
            ui.add_space(6.0_f32);
        }
        if let Some(error) = &self.error {
            let mut retry = false;
            design::state_card(
                ui,
                design::StateKind::Error,
                "Could not load agreement book",
                error.as_str(),
                |ui| {
                    if theme::tinted_btn(ui, "Retry", theme::ACCENT).clicked() {
                        retry = true;
                    }
                },
            );
            if retry {
                self.requested = None;
            }
            ui.add_space(10.0_f32);
        }
        let Some(report) = &self.report else {
            if self.pending.is_some() {
                design::state_card(
                    ui,
                    design::StateKind::Loading,
                    "Loading agreement editions…",
                    "Reading recorded editions and signed responses for this activity.",
                    |_| {},
                );
            }
            return action;
        };
        let selected = report.detail.as_ref().and_then(|v| v["reference"].as_str());
        let roster = AuthorRoster {
            labels: &self.persona_labels,
            colors: &self.persona_colors,
            sigils: &self.base_sigils,
            active_in_work,
        };
        let total = report.index["total"].as_u64().unwrap_or(0);
        let ended = report.index["ended"] == true;
        // Avoid duplicate giant CTA when empty state already renders "Propose first edition…".
        let show_top_propose = !ended && total > 0;
        let show_top_bar = total > 0 || ended || self.pending.is_some();
        if show_top_bar {
            let paint_left_pills = |ui: &mut Ui| {
                if total > 0 {
                    design::pill_tag(
                        ui,
                        &counted(total, "edition", "editions"),
                        PURPLE,
                        true,
                        true,
                    );
                }
                if ended {
                    design::pill_tag(ui, "Activity ended", theme::ACCENT, false, true);
                }
                if self.pending.is_some() {
                    design::inline_calm_spinner(ui, 14.0_f32, palette.accent);
                }
            };
            if show_top_propose && ui.available_width() >= 480.0_f32 {
                egui::Sides::new()
                    .shrink_left()
                    .height(28.0_f32)
                    .spacing(8.0_f32)
                    .show(
                        ui,
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                            paint_left_pills(ui);
                        },
                        |ui| {
                            if theme::primary_btn(ui, "Propose terms…").clicked() {
                                action = Some(Action::Compose(Form::proposal(
                                    &self.work,
                                    operator,
                                    &report.index,
                                    None,
                                )));
                            }
                        },
                    );
            } else {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                    paint_left_pills(ui);
                });
                if show_top_propose {
                    ui.add_space(6.0_f32);
                    if theme::primary_btn(ui, "Propose terms…").clicked() {
                        action = Some(Action::Compose(Form::proposal(
                            &self.work,
                            operator,
                            &report.index,
                            None,
                        )));
                    }
                }
            }
            ui.add_space(6.0_f32);
            design::divider_h(ui);
            ui.add_space(8.0_f32);
        }

        let body_h = ui.available_height().max(120.0_f32);
        if total == 0 {
            egui::ScrollArea::vertical()
                .id_salt(("agreement-book-empty", &self.work))
                .max_height(body_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    design::state_card(
                        ui,
                        design::StateKind::Empty,
                        "No agreement editions yet",
                        "People in this activity can propose terms and record their own signed responses.",
                        |ui| {
                            if !self.participants.is_empty() || !operator.is_empty() {
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(8.0_f32, 4.0_f32);
                                    ui.label(design::caption("Can sign", palette.muted));
                                    for pid in &self.participants {
                                        let label = self
                                            .persona_labels
                                            .get(pid)
                                            .map(String::as_str)
                                            .unwrap_or(pid.as_str());
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 4.0_f32;
                                            let ink = paint_persona_sigil(
                                                ui,
                                                pid,
                                                label,
                                                18.0_f32,
                                                roster,
                                            );
                                            ui.label(
                                                design::semibold(label, theme::SMALL_TEXT)
                                                    .color(ink),
                                            );
                                        });
                                    }
                                    if !operator.is_empty() {
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 4.0_f32;
                                            let ink = paint_operator_sigil(ui, 18.0_f32);
                                            ui.label(
                                                design::semibold(
                                                    format!("{operator} · Operator"),
                                                    theme::SMALL_TEXT,
                                                )
                                                .color(ink),
                                            );
                                        });
                                    }
                                });
                                if !ended {
                                    ui.add_space(8.0_f32);
                                }
                            }
                            if !ended
                                && theme::tinted_btn(ui, "Propose first edition…", theme::ACCENT)
                                    .clicked()
                            {
                                action = Some(Action::Compose(Form::proposal(
                                    &self.work,
                                    operator,
                                    &report.index,
                                    None,
                                )));
                            }
                        },
                    );
                });
            return action;
        }

        // 2) Independent split-pane scroll regions in wide mode; single bounded scroll in narrow mode
        if wide {
            let gap = 16.0_f32;
            let width = ui.available_width().max(1.0_f32);
            let left = (width * 0.29_f32).clamp(210.0_f32, 320.0_f32);
            let right = (width - left - gap).max(1.0_f32);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.allocate_ui_with_layout(
                    egui::vec2(left, body_h),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(left);
                        ui.set_max_width(left);
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        egui::ScrollArea::vertical()
                            .id_salt(("agreement-book-index", &self.work, self.index_offset))
                            .max_height(body_h)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                let content_w = (ui.available_width() - 4.0_f32).max(1.0_f32);
                                ui.set_width(content_w);
                                ui.set_max_width(content_w);
                                index(
                                    ui,
                                    &report.index,
                                    &report.positions,
                                    selected,
                                    roster,
                                    self.participant_count,
                                    &mut action,
                                );
                                ui.add_space(12.0_f32);
                            });
                    },
                );
                ui.allocate_ui_with_layout(
                    egui::vec2(right, body_h),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(right);
                        ui.set_max_width(right);
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        egui::ScrollArea::vertical()
                            .id_salt((
                                "agreement-book-reader",
                                &self.work,
                                &self.edition,
                                self.response_offset,
                                self.history,
                            ))
                            .max_height(body_h)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                let content_w = (ui.available_width() - 6.0_f32).max(1.0_f32);
                                ui.set_width(content_w);
                                ui.set_max_width(content_w);
                                if let Some(detail) = &report.detail {
                                    reader(
                                        ui,
                                        detail,
                                        &report.clause_ranges,
                                        operator,
                                        &self.stances,
                                        roster,
                                        self.participant_count,
                                        self.history,
                                        &mut action,
                                    );
                                }
                                ui.add_space(14.0_f32);
                            });
                    },
                );
            });
        } else {
            egui::ScrollArea::vertical()
                .id_salt((
                    "agreement-book-narrow",
                    &self.work,
                    &self.edition,
                    self.reading,
                    self.index_offset,
                    self.response_offset,
                ))
                .max_height(body_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let content_w = (ui.available_width() - 4.0_f32).max(1.0_f32);
                    ui.set_width(content_w);
                    ui.set_max_width(content_w);
                    if self.reading {
                        if let Some(detail) = &report.detail {
                            reader(
                                ui,
                                detail,
                                &report.clause_ranges,
                                operator,
                                &self.stances,
                                roster,
                                self.participant_count,
                                self.history,
                                &mut action,
                            );
                        }
                    } else {
                        index(
                            ui,
                            &report.index,
                            &report.positions,
                            selected,
                            roster,
                            self.participant_count,
                            &mut action,
                        );
                    }
                    ui.add_space(14.0_f32);
                });
        }
        action
    }
}

fn build_base_sigil(
    app: &App,
    id: &str,
    epoch: u64,
    work_filter: Option<&str>,
) -> design::PersonaSigilSpec {
    let (live_eval, baseline_eval, basis_code, _) =
        widgets::persona_live_eval(app, id, work_filter);
    let contextual = basis_code == "contextual";
    let mut spec = design::PersonaSigilSpec::seeded(id);
    spec.inclinations = live_eval.and_then(super::radar::eval_axes);
    spec.baseline = baseline_eval.and_then(super::radar::eval_axes);
    spec.epoch = epoch;
    spec.vad = live_eval
        .filter(|_| contextual)
        .and_then(super::radar::eval_vad);
    spec.contextual = contextual;
    spec
}

fn collect_active_in_work<'a>(
    runner_observation: &'a ai_personas::neural::live::RunnerObservation,
    active_calls: &'a [Value],
    active_effects: &'a [Value],
    work: &str,
) -> HashSet<&'a str> {
    let mut active = HashSet::new();
    if let ai_personas::neural::live::RunnerObservation::Observed { workers, .. } =
        runner_observation
    {
        for (pid, w) in workers {
            if w == work {
                active.insert(pid.as_str());
            }
        }
    }
    for call in active_calls {
        if s(call, "work") != work {
            continue;
        }
        let actor = s(call, "actor");
        if !actor.is_empty()
            && runner_observation.has_worker(work, actor)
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
        {
            active.insert(actor);
        }
    }
    for effect in active_effects {
        if s(effect, "work") != work || effect["state"] != "dispatched" {
            continue;
        }
        let actor = s(effect, "actor");
        if !actor.is_empty()
            && (runner_observation.has_worker(work, actor) || effect["job"].is_string())
        {
            active.insert(actor);
        }
    }
    active
}

impl App {
    pub(super) fn show_agreements(&mut self, edition: Option<String>) {
        self.agreement_book.open(&self.work, edition);
        self.tool = Some(Tool::Agreements);
    }
    fn ensure_agreements_snapshot_cache(&mut self) {
        let generation = self.home_index.generation;
        let stage_generation = self.stage.model.records_generation;
        if self
            .agreement_book
            .snapshot_cache_key
            .as_ref()
            .is_some_and(|(g, sg, w)| {
                *g == generation && *sg == stage_generation && w == &self.work
            })
        {
            return;
        }
        let mut persona_labels = HashMap::new();
        let mut base_sigils = BTreeMap::new();
        for p in self.records("personas") {
            let Some(id) = p["body"]["id"].as_str() else {
                continue;
            };
            if !persona_labels.contains_key(id) {
                let label = p["body"]["label"].as_str().unwrap_or(id);
                persona_labels.insert(id.to_owned(), label.to_owned());
                let epoch = p["body"]["epoch"].as_u64().unwrap_or(0);
                base_sigils.insert(
                    id.to_owned(),
                    build_base_sigil(self, id, epoch, Some(&self.work)),
                );
            }
        }
        let fallback_cohort =
            theme::cohort_persona_colors(persona_labels.keys().map(String::as_str));
        let mut persona_colors = HashMap::with_capacity(persona_labels.len());
        for id in persona_labels.keys() {
            let hue = self
                .stage
                .model
                .persona(id)
                .map(|p| p.color)
                .or_else(|| fallback_cohort.get(id).copied())
                .unwrap_or_else(|| persona_color(id));
            persona_colors.insert(id.clone(), hue);
        }
        let mut participants = Vec::new();
        let mut seen_participants = HashSet::new();
        for r in self.records("participation") {
            let b = &r["body"];
            if b["work"] == self.work && b["accepted"] == true && b["departure"].is_null() {
                if let Some(pid) = b["persona"].as_str().filter(|p| !p.is_empty()) {
                    if seen_participants.insert(pid) {
                        participants.push(pid.to_owned());
                    }
                }
            }
        }
        participants.sort_by(|a, b| {
            let la = persona_labels.get(a).map(String::as_str).unwrap_or(a.as_str());
            let lb = persona_labels.get(b).map(String::as_str).unwrap_or(b.as_str());
            la.cmp(lb)
        });
        let participant_count = participants.len();
        self.agreement_book.persona_labels = persona_labels;
        self.agreement_book.persona_colors = persona_colors;
        self.agreement_book.base_sigils = base_sigils;
        self.agreement_book.participants = participants;
        self.agreement_book.participant_count = participant_count;
        self.agreement_book.snapshot_cache_key =
            Some((generation, stage_generation, self.work.clone()));
    }
    pub(super) fn agreements(&mut self, ui: &mut Ui) {
        if self.work.is_empty() {
            design::state_card(
                ui,
                design::StateKind::Empty,
                "No activity selected",
                "Open an activity to see its agreements.",
                |_| {},
            );
            return;
        }
        if self.agreement_book.work != self.work {
            self.agreement_book.open(&self.work, None);
        }
        self.agreement_book
            .refresh(ui.ctx(), &self.root, self.operator.trim(), self.cursor);
        self.ensure_agreements_snapshot_cache();
        self.agreement_book.ensure_stance_cache(
            self.snapshot_generation,
            self.decisions_generation,
            &self.character_decisions,
            &self.snapshot.evaluations,
        );
        let page_action = {
            let active_in_work = collect_active_in_work(
                &self.runner_observation,
                &self.snapshot.active,
                &self.snapshot.active_effects,
                &self.work,
            );
            let operator = self.operator.trim();
            let book = &mut self.agreement_book;
            book.page(ui, operator, &active_in_work)
        };
        match page_action {
            Some(Action::Edition(reference)) => {
                self.agreement_book.open(&self.work, Some(reference))
            }
            Some(Action::IndexPage(offset)) => {
                self.agreement_book.index_offset = offset;
                self.agreement_book.open(&self.work, None);
            }
            Some(Action::History(history)) => {
                self.agreement_book.history = history;
                self.agreement_book.response_offset = 0;
            }
            Some(Action::ResponsePage(offset)) => self.agreement_book.response_offset = offset,
            Some(Action::Index) => self.agreement_book.reading = false,
            Some(Action::Inspect(reference)) => self.open_resource(ui.ctx(), reference),
            Some(Action::Compose(form)) => {
                self.error = None;
                self.dialog = Some(Dialog::Agreement(form));
            }
            None => {}
        }
    }
}

fn paint_operator_sigil(ui: &mut Ui, mark_size: f32) -> Color32 {
    let palette = theme::palette(ui);
    let (mark, _) = ui.allocate_exact_size(egui::vec2(mark_size, mark_size), egui::Sense::hover());
    ui.painter()
        .circle_filled(mark.center(), mark_size * 0.5_f32, palette.panel);
    let ring_alpha = if palette.dark { 0.55_f32 } else { 0.72_f32 };
    ui.painter().circle_stroke(
        mark.center(),
        mark_size * 0.5_f32 - 0.5_f32,
        Stroke::new(
            0.8_f32,
            palette.ink(theme::ACCENT).gamma_multiply(ring_alpha),
        ),
    );
    theme::paint_icon(
        ui.painter(),
        mark.shrink(mark_size * 0.22_f32),
        Icon::People,
        palette.ink(theme::ACCENT),
    );
    palette.ink(theme::ACCENT)
}

#[derive(Clone, Copy)]
struct AuthorRoster<'a, 'b> {
    labels: &'a HashMap<String, String>,
    colors: &'a HashMap<String, Color32>,
    sigils: &'a BTreeMap<String, design::PersonaSigilSpec>,
    active_in_work: &'a HashSet<&'b str>,
}

fn resolved_persona_color(id: &str, persona_colors: &HashMap<String, Color32>) -> Color32 {
    persona_colors
        .get(id)
        .copied()
        .unwrap_or_else(|| persona_color(id))
}

fn paint_persona_sigil(
    ui: &mut Ui,
    id: &str,
    label: &str,
    mark_size: f32,
    roster: AuthorRoster<'_, '_>,
) -> Color32 {
    let palette = theme::palette(ui);
    let hue = resolved_persona_color(id, roster.colors);
    let (mark, _) = ui.allocate_exact_size(egui::vec2(mark_size, mark_size), egui::Sense::hover());
    if ui.is_rect_visible(mark) {
        if let Some(&base) = roster.sigils.get(id) {
            let mut spec = base;
            spec.active = roster.active_in_work.contains(id);
            design::persona_sigil(ui, mark, label, hue, &spec);
        } else {
            let seeded = design::PersonaSigilSpec::seeded(id);
            design::persona_sigil(ui, mark, label, hue, &seeded);
        }
    }
    palette.ink(hue)
}

fn paint_sigil_for_author(
    ui: &mut Ui,
    author: &Value,
    label: &str,
    mark_size: f32,
    roster: AuthorRoster<'_, '_>,
) -> Color32 {
    if author["kind"] == "operator" {
        paint_operator_sigil(ui, mark_size)
    } else {
        paint_persona_sigil(ui, s(author, "id"), label, mark_size, roster)
    }
}

fn name<'a>(author: &'a Value, persona_labels: &'a HashMap<String, String>) -> Cow<'a, str> {
    let id = s(author, "id");
    if author["kind"] == "operator" {
        return Cow::Owned(format!("{id} · Operator"));
    }
    Cow::Borrowed(
        persona_labels
            .get(id)
            .map(String::as_str)
            .unwrap_or(id),
    )
}

fn author_chip_inline(
    ui: &mut Ui,
    author: &Value,
    roster: AuthorRoster<'_, '_>,
    mark_size: f32,
    small: bool,
    hover_id: bool,
) {
    let label = name(author, roster.labels);
    let id = s(author, "id");
    let color = paint_sigil_for_author(ui, author, label.as_ref(), mark_size, roster);
    let styled = design::semibold(
        label.as_ref(),
        if small {
            theme::SMALL_TEXT
        } else {
            theme::BODY_TEXT
        },
    )
    .color(color);
    let resp = ui.add(egui::Label::new(styled).wrap());
    if hover_id && !id.is_empty() {
        resp.on_hover_text(id);
    }
}

fn author_chip(
    ui: &mut Ui,
    author: &Value,
    roster: AuthorRoster<'_, '_>,
    mark_size: f32,
    small: bool,
    hover_id: bool,
) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0_f32;
        author_chip_inline(ui, author, roster, mark_size, small, hover_id);
    });
}

fn position_summary_text(counts: PositionCounts, participant_count: usize) -> String {
    let signed = counts.total() as usize;
    let denom = signed.max(participant_count);
    let unsigned = denom.saturating_sub(signed);
    let mut base = format!("{} endorsed", counts.endorse);
    if counts.dissent > 0 {
        base.push_str(&format!(" · {} dissented", counts.dissent));
    }
    if counts.withdraw > 0 {
        base.push_str(&format!(" · {} withdrew", counts.withdraw));
    }
    if unsigned > 0 {
        base.push_str(&format!(
            " · {unsigned} pending ({signed}/{denom} responses recorded)"
        ));
    } else if denom > 0 {
        let pct = ((counts.endorse as f64 / denom as f64) * 100.0_f64).round() as u64;
        base.push_str(&format!(" ({pct}% endorsed of {denom})"));
    }
    base
}

fn is_withdrawn_edition(value: &Value, counts: PositionCounts) -> bool {
    value["status"].as_str() == Some("withdrawn") || (counts.endorse == 0 && counts.withdraw > 0)
}

fn consensus_readout(counts: PositionCounts, participant_count: usize) -> Option<(String, Option<Color32>)> {
    let signed = counts.total() as usize;
    let denom = signed.max(participant_count);
    if denom == 0 {
        return None;
    }
    let pct = ((counts.endorse as f64 / denom as f64) * 100.0_f64).round() as u64;
    if counts.endorse == 0 && counts.withdraw > 0 {
        Some((format!("Withdrawn · {}/{denom}", counts.withdraw), None))
    } else if counts.dissent > 0 {
        Some((format!("{pct}% · {} dissent", counts.dissent), Some(PURPLE)))
    } else if counts.endorse > 0 && counts.endorse as usize == denom && counts.withdraw == 0 {
        Some((format!("100% · {}/{denom}", counts.endorse), Some(theme::GREEN)))
    } else if counts.endorse > 0 {
        Some((format!("{pct}% · {signed}/{denom}"), Some(theme::GREEN)))
    } else {
        Some((format!("0/{denom} signed"), None))
    }
}

fn paint_consensus_bar(
    ui: &mut Ui,
    width: f32,
    height: f32,
    counts: PositionCounts,
    participant_count: usize,
    show_tooltip: bool,
) {
    let palette = theme::palette(ui);
    let (bar, bar_resp) =
        ui.allocate_exact_size(egui::vec2(width.max(24.0_f32), height), egui::Sense::hover());
    let radius = (height * 0.45_f32).round().max(2.0_f32) as u8;
    let painter = ui.painter();
    let bar_border = if palette.dark {
        palette.border
    } else {
        palette.border.lerp_to_gamma(palette.muted, 0.55_f32)
    };
    painter.rect(
        bar,
        radius,
        palette.plinth,
        Stroke::new(0.8_f32, bar_border),
        egui::StrokeKind::Inside,
    );

    let inner = bar.shrink(1.0_f32);
    let signed = counts.total() as usize;
    let denom = signed.max(participant_count);
    let unsigned = denom.saturating_sub(signed);

    if denom > 0 && inner.width() > 2.0_f32 && inner.height() > 1.0_f32 {
        let mut active = [(0u64, Color32::TRANSPARENT, false); 3];
        let mut active_len = 0usize;
        for (n, color, specular) in [
            (counts.endorse, palette.ink(theme::GREEN), true),
            (counts.dissent, palette.ink(PURPLE), true),
            (counts.withdraw, palette.muted.gamma_multiply(0.74_f32), false),
        ] {
            if n > 0 {
                active[active_len] = (n, color, specular);
                active_len += 1;
            }
        }
        let gap = if active_len > 1 && inner.width() > 30.0_f32 {
            1.2_f32
        } else {
            0.0_f32
        };
        let usable = (inner.width() - gap * (active_len.saturating_sub(1) as f32)).max(0.0_f32);
        let seg_r = radius.saturating_sub(1).max(1);
        let mut x = inner.left();
        for (idx, &(n, color, specular)) in active[..active_len].iter().enumerate() {
            let is_last_filled = idx + 1 == active_len && unsigned == 0;
            let seg_w = if is_last_filled {
                (inner.right() - x).max(0.0_f32)
            } else {
                (usable * (n as f32 / denom as f32)).max(2.0_f32)
            };
            if seg_w > 0.0_f32 {
                let x_end = (x + seg_w).min(inner.right());
                let seg_rect = egui::Rect::from_min_max(
                    egui::pos2(x, inner.top()),
                    egui::pos2(x_end, inner.bottom()),
                );
                let corners = egui::CornerRadius {
                    nw: if idx == 0 { seg_r } else { 1 },
                    sw: if idx == 0 { seg_r } else { 1 },
                    ne: if is_last_filled { seg_r } else { 1 },
                    se: if is_last_filled { seg_r } else { 1 },
                };
                painter.rect_filled(seg_rect, corners, color);
                if specular && seg_rect.height() >= 4.5_f32 && seg_rect.width() > 4.0_f32 {
                    painter.hline(
                        (seg_rect.left() + 1.5_f32)..=(seg_rect.right() - 1.5_f32),
                        seg_rect.top() + 0.6_f32,
                        Stroke::new(0.8_f32, palette.specular),
                    );
                }
            }
            x += seg_w + gap;
        }
        if unsigned > 0 && x < inner.right() - 2.0_f32 {
            let hatch_col = if palette.dark {
                palette.hairline.gamma_multiply(0.95_f32)
            } else {
                palette.muted.gamma_multiply(0.75_f32)
            };
            let mut hx = x + 3.0_f32;
            let dy = inner.height();
            while hx < inner.right() - 1.5_f32 {
                let x0 = hx.min(inner.right() - 1.0_f32);
                let x1 = (hx - dy * 0.65_f32).max(x + 1.0_f32);
                painter.line_segment(
                    [egui::pos2(x0, inner.top() + 0.5_f32), egui::pos2(x1, inner.bottom() - 0.5_f32)],
                    Stroke::new(0.65_f32, hatch_col),
                );
                hx += 5.5_f32;
            }
        }
        if denom > 1 && denom <= 12 {
            let tick_col = if palette.dark {
                palette.canvas.gamma_multiply(0.65_f32)
            } else {
                palette.muted.gamma_multiply(0.75_f32)
            };
            for seat in 1..denom {
                let tx = inner.left() + inner.width() * (seat as f32 / denom as f32);
                painter.vline(
                    tx,
                    inner.top()..=inner.bottom(),
                    Stroke::new(0.85_f32, tick_col),
                );
            }
        }
    }
    if show_tooltip {
        bar_resp.on_hover_ui(|ui| {
            ui.label(position_summary_text(counts, participant_count));
        });
    }
}

fn paint_pending_hatch_legend(ui: &mut Ui, unsigned: usize, text_size: f32) {
    let palette = theme::palette(ui);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0_f32;
        let (swatch, _) = ui.allocate_exact_size(egui::vec2(12.0_f32, 7.0_f32), egui::Sense::hover());
        let painter = ui.painter();
        let swatch_border = if palette.dark {
            palette.border
        } else {
            palette.border.lerp_to_gamma(palette.muted, 0.55_f32)
        };
        painter.rect(
            swatch,
            2,
            palette.plinth,
            Stroke::new(0.7_f32, swatch_border),
            egui::StrokeKind::Inside,
        );
        let inner = swatch.shrink(1.0_f32);
        let hatch_col = if palette.dark {
            palette.hairline.gamma_multiply(0.95_f32)
        } else {
            palette.muted.gamma_multiply(0.75_f32)
        };
        let mut hx = inner.left() + 2.5_f32;
        let dy = inner.height();
        while hx < inner.right() {
            let x0 = hx.min(inner.right() - 0.5_f32);
            let x1 = (hx - dy * 0.65_f32).max(inner.left() + 0.5_f32);
            painter.line_segment(
                [
                    egui::pos2(x0, inner.top() + 0.4_f32),
                    egui::pos2(x1, inner.bottom() - 0.4_f32),
                ],
                Stroke::new(0.65_f32, hatch_col),
            );
            hx += 4.0_f32;
        }
        ui.add(
            egui::Label::new(
                RichText::new(format!("{unsigned} pending"))
                    .size(text_size)
                    .color(palette.muted),
            )
            .selectable(false),
        );
    });
}

fn consensus_meter_block(
    ui: &mut Ui,
    counts: PositionCounts,
    participant_count: usize,
    bar_height: f32,
    compact: bool,
) {
    let palette = theme::palette(ui);
    let text_size = if compact { 11.5_f32 } else { theme::SMALL_TEXT };
    let signed = counts.total() as usize;
    let denom = signed.max(participant_count);
    let unsigned = denom.saturating_sub(signed);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0_f32;
        let endorse_text = if counts.endorse > 0 {
            design::semibold(format!("{} endorsed", counts.endorse), text_size)
                .color(palette.ink(theme::GREEN))
        } else {
            RichText::new(format!("{} endorsed", counts.endorse))
                .size(text_size)
                .color(palette.muted)
        };
        ui.add(egui::Label::new(endorse_text).wrap());
        if counts.dissent > 0 {
            ui.label(RichText::new("·").size(text_size).color(palette.muted));
            let dissent_text = design::semibold(format!("{} dissented", counts.dissent), text_size)
                .color(palette.ink(PURPLE));
            ui.add(egui::Label::new(dissent_text).wrap());
        }
        if counts.withdraw > 0 {
            ui.label(RichText::new("·").size(text_size).color(palette.muted));
            ui.add(
                egui::Label::new(
                    RichText::new(format!("{} withdrew", counts.withdraw))
                        .size(text_size)
                        .color(palette.muted),
                )
                .wrap(),
            );
        }
        if let Some((tag, tint)) = consensus_readout(counts, participant_count) {
            let ink = tint.map_or(palette.muted, |c| palette.ink(c));
            ui.label(RichText::new("·").size(text_size).color(palette.muted));
            ui.label(design::mono_bold(tag, 11.0_f32).color(ink));
        }
    });
    ui.add_space(if compact { 3.0_f32 } else { 4.0_f32 });
    let bar_width = ui.available_width().max(24.0_f32);
    paint_consensus_bar(ui, bar_width, bar_height, counts, participant_count, !compact);
    if unsigned > 0 {
        ui.add_space(2.0_f32);
        paint_pending_hatch_legend(ui, unsigned, 10.5_f32);
    }
}

fn split_agreement_clauses(terms: &str) -> Vec<&str> {
    let paragraphs: Vec<&str> = terms
        .split("\n\n")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if paragraphs.len() > 1 {
        return paragraphs;
    }
    let lines: Vec<&str> = terms
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if lines.len() > 1 {
        let structured = lines
            .iter()
            .filter(|l| {
                l.starts_with("- ")
                    || l.starts_with("* ")
                    || l.starts_with("• ")
                    || l.as_bytes()
                        .first()
                        .is_some_and(u8::is_ascii_digit)
                        && l.get(1..3)
                            .is_some_and(|s| s.starts_with('.') || s.starts_with(')'))
            })
            .count();
        if structured >= 2 {
            return lines;
        }
    }
    paragraphs
}

fn version(reference: &str) -> &str {
    reference.rsplit_once('@').map_or("?", |(_, v)| v)
}

fn index(
    ui: &mut Ui,
    report: &Value,
    positions: &BTreeMap<String, PositionCounts>,
    selected: Option<&str>,
    roster: AuthorRoster<'_, '_>,
    participant_count: usize,
    action: &mut Option<Action>,
) {
    let palette = theme::palette(ui);
    design::section_header(ui, "Editions", None);
    for row in report["items"].as_array().into_iter().flatten() {
        let reference = s(row, "reference");
        let selected = Some(reference) == selected;
        let counts = positions
            .get(reference)
            .copied()
            .unwrap_or_else(|| PositionCounts::from_value(&row["positions"]));
        let withdrawn = is_withdrawn_edition(row, counts);
        ui.push_id(reference, |ui| {
            let label = s(row, "title");
            let id = ui.make_persistent_id(("agreement-edition-card", reference));
            let bg_slot = ui.painter().add(egui::Shape::Noop);
            let card_bg = if selected {
                palette.selection
            } else {
                palette.panel
            };
            let rev_ink = if selected {
                palette.ink_on(palette.accent, palette.selection)
            } else {
                palette.muted
            };
            let muted_ink = if selected {
                palette.ink_on(palette.muted, palette.selection)
            } else {
                palette.muted
            };
            let inner = egui::Frame::new()
                .fill(Color32::TRANSPARENT)
                .stroke(Stroke::NONE)
                .corner_radius(7)
                .inner_margin(egui::Margin {
                    left: 13,
                    right: 11,
                    top: 10,
                    bottom: 10,
                })
                .show(ui, |ui| {
                    let inner_w = ui.available_width().max(1.0_f32);
                    ui.set_width(inner_w);
                    ui.set_max_width(inner_w);
                    ui.spacing_mut().item_spacing.y = 4.0_f32;
                    let revision = format!(
                        "Edition {}{}",
                        row["revision"],
                        if row["latest"] == false {
                            " · Earlier"
                        } else {
                            ""
                        }
                    );
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0_f32;
                        ui.add(
                            egui::Label::new(design::semibold(revision, 12.0_f32).color(rev_ink))
                                .wrap()
                                .selectable(false),
                        );
                        if let Some(ts) = row["at_unix"].as_i64() {
                            ui.add(
                                egui::Label::new(
                                    RichText::new("·").size(12.0_f32).color(muted_ink),
                                )
                                .selectable(false),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(time_label(ts))
                                        .size(12.0_f32)
                                        .color(muted_ink),
                                )
                                .wrap()
                                .selectable(false),
                            );
                        }
                        if withdrawn {
                            design::pill_tag(ui, "Withdrawn", palette.muted, false, false);
                        }
                    });
                    let title_ink = if withdrawn && !selected {
                        muted_ink
                    } else {
                        palette.ink_on(palette.text, card_bg)
                    };
                    ui.add(
                        egui::Label::new(design::semibold(label, 15.5_f32).color(title_ink))
                            .wrap()
                            .selectable(false),
                    );
                    author_chip(
                        ui,
                        &row["author"],
                        roster,
                        20.0_f32,
                        true,
                        false,
                    );
                    ui.add_space(2.0_f32);
                    consensus_meter_block(ui, counts, participant_count, 7.0_f32, true);
                });
            let r = inner.response.rect;
            let response = ui
                .interact(r, id, egui::Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_ui(|ui| {
                    ui.label(label);
                    ui.label(position_summary_text(counts, participant_count));
                });
            let hovered = response.hovered() || response.has_focus();
            let fill = if selected {
                palette.selection
            } else if hovered {
                palette.hover
            } else {
                palette.panel
            };
            let stroke = if selected {
                Stroke::new(1.25_f32, palette.ink_on(palette.accent, palette.selection))
            } else if hovered {
                Stroke::new(1.0_f32, palette.border.lerp_to_gamma(palette.muted, 0.55_f32))
            } else {
                Stroke::new(1.0_f32, palette.border)
            };
            let corner = egui::CornerRadius::same(7);
            ui.painter().set(
                bg_slot,
                egui::Shape::Vec(vec![
                    egui::epaint::RectShape::filled(r, corner, fill).into(),
                    egui::epaint::RectShape::stroke(r, corner, stroke, egui::StrokeKind::Inside)
                        .into(),
                ]),
            );
            if selected {
                ui.painter().rect_filled(
                    egui::Rect::from_min_max(
                        egui::pos2(r.left() + 1.0_f32, r.top() + 5.0_f32),
                        egui::pos2(r.left() + 3.5_f32, r.bottom() - 5.0_f32),
                    ),
                    1.5_f32,
                    palette.ink_on(palette.accent, palette.selection),
                );
            }
            if response.clicked() {
                *action = Some(Action::Edition(reference.into()));
            }
            ui.add_space(6.0_f32);
        });
    }
    let total = report["total"].as_u64().unwrap_or(0) as usize;
    let old_page = (report["offset"].as_u64().unwrap_or(0) as usize) / PAGE;
    let mut page = old_page;
    widgets::pager(ui, &mut page, total, PAGE, "editions");
    if page != old_page {
        *action = Some(Action::IndexPage(page * PAGE));
    }
}

struct StanceCue {
    leading: Vec<String>,
    leading_tip: String,
    effect: String,
}

fn clean_stance_axis(raw: &str) -> String {
    raw.trim()
        .trim_start_matches(['↑', '↓'])
        .trim()
        .replace('_', " ")
}

fn clean_stance_effect(raw: &str) -> String {
    raw.trim()
        .trim_matches(|c| matches!(c, '"' | '“' | '”'))
        .trim()
        .to_owned()
}

fn extract_inclination_leading_drives(map: &serde_json::Map<String, Value>) -> Vec<String> {
    let mut vals: Vec<(f64, String)> = map
        .iter()
        .filter_map(|(axis, v)| {
            let num = v
                .as_f64()
                .or_else(|| v.get("value").and_then(Value::as_f64))?;
            let clean = clean_stance_axis(axis);
            (num.is_finite() && !clean.is_empty()).then_some((num, clean))
        })
        .collect();
    vals.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let strong: Vec<String> = vals
        .iter()
        .filter(|(v, _)| *v >= 0.25)
        .take(3)
        .map(|(_, axis)| axis.clone())
        .collect();
    if !strong.is_empty() {
        return strong;
    }
    vals.into_iter()
        .filter(|(v, _)| *v > 0.0)
        .take(3)
        .map(|(_, axis)| axis)
        .collect()
}

fn extract_state_leading_drives(state: &Value) -> Vec<String> {
    let Some(obj) = state.as_object() else {
        return Vec::new();
    };
    let dominant: Vec<String> = obj
        .get("dominant_poles")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            item.get("axis")
                .and_then(Value::as_str)
                .or_else(|| item.as_str())
        })
        .map(clean_stance_axis)
        .filter(|s| !s.is_empty())
        .take(3)
        .collect();
    if !dominant.is_empty() {
        return dominant;
    }
    obj.get("inclinations")
        .and_then(Value::as_object)
        .map(extract_inclination_leading_drives)
        .unwrap_or_default()
}

fn parse_stance_cue(
    decision: &Value,
    evaluations: &BTreeMap<String, ai_personas::persona_model::Evaluation>,
) -> Option<StanceCue> {
    // Synthesize a concise historical stance cue strictly from the recorded decision's own
    // preserved `leading_drives`, inline `character_state`, or explicit decision `evaluation`.
    // Never fall back to current `participations.last_evaluation` or current `characters.baseline`
    // on historical signatures!
    let mut leading: Vec<String> = decision
        .get("leading_drives")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(clean_stance_axis)
        .filter(|s| !s.is_empty())
        .take(3)
        .collect();
    if leading.is_empty() {
        leading = decision
            .get("character_state")
            .map(extract_state_leading_drives)
            .unwrap_or_default();
    }
    if leading.is_empty() {
        if let Some(outputs) = decision
            .get("evaluation")
            .and_then(|ev| ev.get("outputs"))
            .and_then(Value::as_object)
        {
            leading = extract_inclination_leading_drives(outputs);
        }
    }
    if leading.is_empty() {
        if let Some(ev) = decision["evaluation"]
            .as_str()
            .and_then(|eref| evaluations.get(eref))
        {
            leading = widgets::top_drives(ev, 3)
                .into_iter()
                .filter(|(_, val)| val.is_finite() && *val > 0.0)
                .map(|(axis, _)| clean_stance_axis(&axis))
                .filter(|s| !s.is_empty())
                .collect();
        }
    }
    let effect = decision["judgment"]["reason"]
        .as_str()
        .map(clean_stance_effect)
        .filter(|text| !text.is_empty())
        .map(|text| excerpt(&text, 160))
        .unwrap_or_default();
    if leading.is_empty() && effect.is_empty() {
        return None;
    }
    let leading_tip = if leading.is_empty() {
        String::new()
    } else {
        format!("\nStance: ↑ {}", leading.join(" · ↑ "))
    };
    Some(StanceCue {
        leading,
        leading_tip,
        effect,
    })
}

fn signatory_seal_strip(
    ui: &mut Ui,
    detail: &Value,
    counts: PositionCounts,
    stances: &HashMap<String, StanceCue>,
    roster: AuthorRoster<'_, '_>,
    participant_count: usize,
    action: &mut Option<Action>,
) {
    let palette = theme::palette(ui);
    let raw_items = detail["items"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let has_latest = raw_items.iter().any(|item| item["latest"] != false);
    egui::Frame::new()
        .fill(palette.field)
        .stroke(Stroke::new(0.85_f32, palette.hairline))
        .corner_radius(7)
        .inner_margin(egui::Margin::symmetric(11, 8))
        .show(ui, |ui| {
            let w = ui.available_width().max(1.0_f32);
            ui.set_width(w);
            ui.set_max_width(w);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(7.0_f32, 4.0_f32);
                ui.label(design::caption("Signatories", palette.muted));
                let endorse_ink = if counts.endorse > 0 {
                    palette.ink_on(theme::GREEN, palette.field)
                } else {
                    palette.muted
                };
                ui.label(
                    design::semibold(format!("{} endorsed", counts.endorse), 12.0_f32)
                        .color(endorse_ink),
                );
                if counts.dissent > 0 {
                    ui.label(RichText::new("·").size(12.0_f32).color(palette.muted));
                    let dissent_ink = palette.ink_on(PURPLE, palette.field);
                    ui.label(
                        design::semibold(format!("{} dissented", counts.dissent), 12.0_f32)
                            .color(dissent_ink),
                    );
                }
                if counts.withdraw > 0 {
                    ui.label(RichText::new("·").size(12.0_f32).color(palette.muted));
                    ui.label(
                        RichText::new(format!("{} withdrew", counts.withdraw))
                            .size(12.0_f32)
                            .color(palette.muted),
                    );
                }
                if let Some((tag, tint)) = consensus_readout(counts, participant_count) {
                    let ink = tint.map_or(palette.muted, |c| palette.ink_on(c, palette.field));
                    ui.label(RichText::new("·").size(12.0_f32).color(palette.muted));
                    ui.label(design::mono_bold(tag, 11.0_f32).color(ink));
                }
                if (counts.total() > 0 || participant_count > 0)
                    && ui.available_width() >= 84.0_f32
                {
                    let bar_w = ui.available_width().clamp(84.0_f32, 168.0_f32);
                    paint_consensus_bar(ui, bar_w, 9.0_f32, counts, participant_count, true);
                }
                let signed = counts.total() as usize;
                let unsigned = signed.max(participant_count).saturating_sub(signed);
                if unsigned > 0 {
                    paint_pending_hatch_legend(ui, unsigned, 11.0_f32);
                }
            });
            ui.add_space(6.0_f32);
            if !has_latest {
                if counts.total() > 0 {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("Showing an earlier response history page.")
                                .size(12.0_f32)
                                .color(palette.muted),
                        );
                        if ui.link("View current signatories").clicked() {
                            *action = Some(Action::History(false));
                        }
                    });
                } else {
                    ui.label(
                        RichText::new("No signed responses recorded on this edition yet.")
                            .size(12.0_f32)
                            .color(palette.muted),
                    );
                }
            } else {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 5.0_f32);
                    for item in raw_items.iter().filter(|item| item["latest"] != false) {
                        let pos = s(item, "position");
                        let (seal_tag, seal_col) = match pos {
                            "endorse" => ("✓ Endorsed", theme::GREEN),
                            "dissent" => ("× Dissented", PURPLE),
                            _ => ("− Withdrew", palette.muted),
                        };
                        let rest_fill = if matches!(pos, "endorse" | "dissent") {
                            palette.wash(seal_col)
                        } else {
                            palette.panel
                        };
                        let seal_ink = palette.ink_on(seal_col, rest_fill);
                        let author = &item["author"];
                        let who = name(author, roster.labels);
                        let author_hue = if author["kind"] == "operator" {
                            theme::ACCENT
                        } else {
                            resolved_persona_color(s(author, "id"), roster.colors)
                        };
                        let who_col = palette.ink_on(author_hue, rest_fill);
                        let reason = s(item, "reason");
                        let cue = item["decision"]
                            .as_str()
                            .filter(|c| !c.is_empty())
                            .and_then(|call| stances.get(call));
                        let ts = item["at_unix"].as_i64();
                        let pill_ref = s(item, "reference");
                        ui.push_id(("signatory-pill", pill_ref), |ui| {
                            let bg_slot = ui.painter().add(egui::Shape::Noop);
                            let pill = egui::Frame::new()
                                .fill(Color32::TRANSPARENT)
                                .stroke(Stroke::NONE)
                                .corner_radius(7)
                                .inner_margin(egui::Margin::symmetric(7, 4))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 5.0_f32;
                                        let _ = paint_sigil_for_author(
                                            ui,
                                            author,
                                            who.as_ref(),
                                            22.0_f32,
                                            roster,
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                design::semibold(who.as_ref(), 12.5_f32)
                                                    .color(who_col),
                                            )
                                            .selectable(false),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                design::semibold(seal_tag, 11.5_f32)
                                                    .color(seal_ink),
                                            )
                                            .selectable(false),
                                        );
                                    });
                                });
                            let rect = pill.response.rect;
                            let id = ui.make_persistent_id(("signatory-pill-hit", pill_ref));
                            let resp = ui
                                .interact(rect, id, egui::Sense::click())
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_ui(|ui| {
                                    let mut tip = format!("{who} · {seal_tag}");
                                    if let Some(ts) = ts {
                                        tip.push_str(&format!(" · {}", time_label(ts)));
                                    }
                                    if !reason.is_empty() {
                                        tip.push_str(&format!("\n{reason}"));
                                    }
                                    if let Some(c) = cue {
                                        if !c.leading_tip.is_empty() {
                                            tip.push_str(&c.leading_tip);
                                        }
                                    }
                                    ui.label(tip);
                                });
                            let hovered = resp.hovered() || resp.has_focus();
                            let fill = if hovered {
                                rest_fill.lerp_to_gamma(palette.hover, 0.45_f32)
                            } else {
                                rest_fill
                            };
                            let border = if resp.has_focus() {
                                Stroke::new(1.25_f32, seal_ink)
                            } else if hovered {
                                Stroke::new(1.0_f32, seal_ink.gamma_multiply(0.75_f32))
                            } else {
                                Stroke::new(0.9_f32, palette.border_for(seal_col))
                            };
                            let corner = egui::CornerRadius::same(7);
                            ui.painter().set(
                                bg_slot,
                                egui::Shape::Vec(vec![
                                    egui::epaint::RectShape::filled(rect, corner, fill).into(),
                                    egui::epaint::RectShape::stroke(
                                        rect,
                                        corner,
                                        border,
                                        egui::StrokeKind::Inside,
                                    )
                                    .into(),
                                ]),
                            );
                            if resp.clicked() {
                                *action = Some(Action::Inspect(pill_ref.into()));
                            }
                        });
                    }
                });
            }
        });
}

#[allow(clippy::too_many_arguments)]
fn reader(
    ui: &mut Ui,
    detail: &Value,
    clause_ranges: &[(usize, usize)],
    operator: &str,
    stances: &HashMap<String, StanceCue>,
    roster: AuthorRoster<'_, '_>,
    participant_count: usize,
    history: bool,
    action: &mut Option<Action>,
) {
    let reference = s(detail, "reference");
    let work = s(detail, "work");
    let record = &detail["record"];
    let current = detail["latest"] == reference;
    let current_brief = detail["brief"] == record["brief"];
    let open = detail["ended"] != true;
    let standing = detail["your_position"]["body"]["position"]
        .as_str()
        .is_some_and(|v| v != "withdraw");
    let counts = PositionCounts::from_value(&detail["positions"]);
    let withdrawn = is_withdrawn_edition(detail, counts);
    let palette = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let sheet = egui::Frame::new()
        .fill(palette.panel)
        .stroke(Stroke::new(1.0_f32, palette.border))
        .corner_radius(8)
        .inner_margin(egui::Margin {
            left: 16,
            right: 16,
            top: 14,
            bottom: 14,
        })
        .shadow(palette.shadow());
    let surface = sheet
        .show(ui, |ui| {
            let inner_w = ui.available_width().max(1.0_f32);
            ui.set_width(inner_w);
            ui.set_max_width(inner_w);

            let can_respond = open && ((current && current_brief) || standing);
            let has_pos = detail["your_position"].is_object();
            let can_revise = open && current;
            let prior_ref = record["previous"].as_str();
            let has_actions = can_respond || can_revise || prior_ref.is_some() || !current;

            let paint_meta_pills = |ui: &mut Ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                    design::pill_tag(
                        ui,
                        &format!("Edition {}", version(reference)),
                        if withdrawn { palette.muted } else { theme::ACCENT },
                        true,
                        false,
                    );
                    if withdrawn {
                        design::pill_tag(ui, "Withdrawn", palette.muted, false, false);
                    }
                    if !current_brief {
                        design::pill_tag(ui, "Earlier activity brief", palette.muted, false, false);
                    }
                    if let Some(pos) = detail["your_position"]["body"]["position"].as_str() {
                        let (pos_label, pos_color) = match pos {
                            "endorse" => ("Your position · Endorsed", theme::GREEN),
                            "dissent" => ("Your position · Dissented", PURPLE),
                            _ => ("Your position · Withdrew", palette.muted),
                        };
                        design::pill_tag(ui, pos_label, pos_color, false, true);
                    }
                });
            };

            let paint_actions_rtl = |ui: &mut Ui, act: &mut Option<Action>| {
                if can_respond {
                    let clicked = if has_pos {
                        theme::tinted_btn(ui, "Change my position…", theme::ACCENT).clicked()
                    } else {
                        theme::primary_btn(ui, "Record my position…").clicked()
                    };
                    if clicked {
                        *act = Some(Action::Compose(Form::response(
                            work,
                            operator,
                            detail,
                            !current || !current_brief,
                        )));
                    }
                }
                if can_revise
                    && ui
                        .add(
                            egui::Button::new("Revise terms…")
                                .wrap_mode(egui::TextWrapMode::Extend),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                {
                    *act = Some(Action::Compose(Form::proposal(
                        work,
                        operator,
                        detail,
                        Some(record),
                    )));
                }
                if !current
                    && theme::tinted_btn(ui, "Read latest edition", theme::ACCENT).clicked()
                {
                    *act = Some(Action::Edition(s(detail, "latest").into()));
                }
                if let Some(prior) = prior_ref {
                    if theme::ghost_btn(ui, "Previous edition").clicked() {
                        *act = Some(Action::Edition(prior.into()));
                    }
                }
            };

            if has_actions && inner_w >= 540.0_f32 {
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        paint_actions_rtl(ui, action);
                        ui.with_layout(egui::Layout::top_down(egui::Align::Min), paint_meta_pills);
                    });
                });
            } else {
                paint_meta_pills(ui);
                if has_actions {
                    ui.add_space(6.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                        if can_respond {
                            let clicked = if has_pos {
                                theme::tinted_btn(ui, "Change my position…", theme::ACCENT)
                                    .clicked()
                            } else {
                                theme::primary_btn(ui, "Record my position…").clicked()
                            };
                            if clicked {
                                *action = Some(Action::Compose(Form::response(
                                    work,
                                    operator,
                                    detail,
                                    !current || !current_brief,
                                )));
                            }
                        }
                        if can_revise
                            && ui
                                .add(
                                    egui::Button::new("Revise terms…")
                                        .wrap_mode(egui::TextWrapMode::Extend),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                        {
                            *action = Some(Action::Compose(Form::proposal(
                                work,
                                operator,
                                detail,
                                Some(record),
                            )));
                        }
                        if !current
                            && theme::tinted_btn(ui, "Read latest edition", theme::ACCENT).clicked()
                        {
                            *action = Some(Action::Edition(s(detail, "latest").into()));
                        }
                        if let Some(prior) = prior_ref {
                            if theme::ghost_btn(ui, "Previous edition").clicked() {
                                *action = Some(Action::Edition(prior.into()));
                            }
                        }
                    });
                }
            }

            ui.add_space(8.0_f32);
            ui.add(
                egui::Label::new(
                    design::semibold(s(record, "title"), 21.0_f32).color(palette.text),
                )
                .wrap(),
            );
            ui.add_space(4.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                ui.label(RichText::new("Proposed by").small().color(palette.muted));
                author_chip_inline(
                    ui,
                    &record["author"],
                    roster,
                    22.0_f32,
                    true,
                    true,
                );
            });
            ui.add_space(9.0_f32);
            signatory_seal_strip(
                ui,
                detail,
                counts,
                stances,
                roster,
                participant_count,
                action,
            );
            ui.add_space(10.0_f32);
            ui.label(design::caption("Scope", palette.muted));
            ui.add_space(2.0_f32);
            scoped_markdown(ui, s(record, "scope"), 14.0_f32);
            ui.add_space(9.0_f32);
            let terms_text = s(record, "terms");
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                ui.label(design::caption("Terms", palette.muted));
                if clause_ranges.len() > 1 {
                    ui.label(
                        RichText::new(format!(
                            "· {}",
                            counted(clause_ranges.len() as u64, "clause", "clauses")
                        ))
                        .monospace()
                        .size(11.0_f32)
                        .color(palette.muted),
                    );
                }
            });
            ui.add_space(3.0_f32);
            egui::Frame::new()
                .fill(palette.field)
                .stroke(Stroke::new(0.85_f32, palette.hairline))
                .corner_radius(6)
                .inner_margin(egui::Margin::symmetric(12, 9))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width().max(1.0_f32));
                    if clause_ranges.len() > 1 {
                        for (idx, &(start, end)) in clause_ranges.iter().enumerate() {
                            let Some(clause) = terms_text.get(start..end) else {
                                continue;
                            };
                            if idx > 0 {
                                ui.add_space(5.0_f32);
                                design::divider_h(ui);
                                ui.add_space(5.0_f32);
                            }
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0_f32;
                                ui.label(
                                    design::mono_bold(format!("{:02}", idx + 1), 11.0_f32)
                                        .color(palette.muted),
                                );
                                ui.vertical(|ui| {
                                    ui.set_width(ui.available_width().max(1.0_f32));
                                    scoped_markdown(ui, clause, 14.5_f32);
                                });
                            });
                        }
                    } else {
                        scoped_markdown(ui, terms_text, 14.5_f32);
                    }
                });
        })
        .response
        .rect;
    design::specimen_card_chrome(
        ui.painter(),
        surface,
        8.0_f32,
        Some(theme::ACCENT),
        palette,
        dark,
    );
    ui.add_space(14.0_f32);
    if counts.total() > 0 {
        let mut view_history = history;
        if ui.available_width() >= 420.0_f32 {
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if design::segmented_tabs(
                        ui,
                        ("agreement-responses-mode", reference),
                        &mut view_history,
                        &[
                            (false, "Current", Some(counts.total() as usize)),
                            (true, "History", None),
                        ],
                        Some(theme::ACCENT),
                    ) {
                        *action = Some(Action::History(view_history));
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.label(design::caption("Signed responses", palette.muted));
                    });
                });
            });
        } else {
            ui.label(design::caption("Signed responses", palette.muted));
            ui.add_space(4.0_f32);
            if design::segmented_tabs(
                ui,
                ("agreement-responses-mode", reference),
                &mut view_history,
                &[
                    (false, "Current", Some(counts.total() as usize)),
                    (true, "History", None),
                ],
                Some(theme::ACCENT),
            ) {
                *action = Some(Action::History(view_history));
            }
        }
        ui.add_space(4.0_f32);
        design::divider_h(ui);
        ui.add_space(8.0_f32);
    } else {
        design::section_header(ui, "Signed responses", None);
    }
    if detail["total"] == 0 {
        design::state_card(
            ui,
            design::StateKind::Empty,
            "No signed responses yet",
            "No one has recorded a position on this edition.",
            |_| {},
        );
        return;
    }
    for item in detail["items"].as_array().into_iter().flatten() {
        let (label, color) = match s(item, "position") {
            "endorse" => ("Endorsed", theme::GREEN),
            "dissent" => ("Dissented", PURPLE),
            _ => ("Withdrew", palette.muted),
        };
        let accent = palette.ink(color);
        ui.push_id(s(item, "reference"), |ui| {
            let resp_rect = egui::Frame::new()
                .fill(palette.panel)
                .stroke(Stroke::new(
                    1.0_f32,
                    palette.border.lerp_to_gamma(accent, 0.25_f32),
                ))
                .corner_radius(7)
                .inner_margin(egui::Margin {
                    left: 14,
                    right: 12,
                    top: 10,
                    bottom: 10,
                })
                .shadow(palette.shadow())
                .show(ui, |ui| {
                    let inner_w = ui.available_width().max(1.0_f32);
                    ui.set_width(inner_w);
                    ui.set_max_width(inner_w);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        theme::badge(ui, label, color);
                        author_chip_inline(
                            ui,
                            &item["author"],
                            roster,
                            22.0_f32,
                            false,
                            true,
                        );
                        if let Some(ts) = item["at_unix"].as_i64() {
                            ui.label(
                                RichText::new(time_label(ts))
                                    .small()
                                    .color(palette.muted),
                            );
                        }
                        if item["latest"] == false {
                            theme::badge(ui, "Earlier position", palette.muted);
                        }
                    });
                    let reason = s(item, "reason");
                    if !reason.is_empty() {
                        ui.add_space(5.0_f32);
                        scoped_markdown(ui, reason, 14.0_f32);
                    }
                    if let Some(cue) = item["decision"]
                        .as_str()
                        .filter(|c| !c.is_empty())
                        .and_then(|call| stances.get(call))
                    {
                        ui.add_space(6.0_f32);
                        let leading_ink = palette.ink(TEAL);
                        egui::Frame::new()
                            .fill(palette.field)
                            .stroke(Stroke::new(0.75_f32, palette.border))
                            .corner_radius(5)
                            .inner_margin(egui::Margin::symmetric(8, 5))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width().max(1.0_f32));
                                if !cue.leading.is_empty() {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 3.0_f32);
                                        ui.label(
                                            RichText::new("STANCE")
                                                .monospace()
                                                .size(11.0_f32)
                                                .color(palette.muted),
                                        );
                                        for drive in cue.leading.iter().take(3) {
                                            ui.label(
                                                design::semibold(
                                                    format!("↑ {drive}"),
                                                    theme::SMALL_TEXT,
                                                )
                                                .color(leading_ink),
                                            );
                                        }
                                    });
                                }
                                if !cue.effect.is_empty() {
                                    if !cue.leading.is_empty() {
                                        ui.add_space(2.0_f32);
                                    }
                                    ui.add(
                                        egui::Label::new(
                                            design::italic(
                                                format!("“{}”", cue.effect),
                                                theme::SMALL_TEXT,
                                            )
                                            .color(palette.text),
                                        )
                                        .wrap(),
                                    );
                                }
                            });
                    }
                    ui.add_space(6.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        if ui.small_button("View signed record").clicked() {
                            *action = Some(Action::Inspect(s(item, "reference").into()));
                        }
                        if let Some(call) = item["decision"].as_str().filter(|c| !c.is_empty()) {
                            if ui.small_button("Decision ↗").clicked() {
                                *action = Some(Action::Inspect(format!("experience:{call}@1")));
                            }
                        }
                    });
                })
                .response
                .rect;
            ui.painter().rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(resp_rect.left() + 1.0_f32, resp_rect.top() + 5.0_f32),
                    egui::pos2(resp_rect.left() + 3.5_f32, resp_rect.bottom() - 5.0_f32),
                ),
                1.5_f32,
                accent,
            );
            ui.add_space(6.0_f32);
        });
    }
    let total = detail["total"].as_u64().unwrap_or(0) as usize;
    let old_page = (detail["offset"].as_u64().unwrap_or(0) as usize) / PAGE;
    let mut page = old_page;
    widgets::pager(ui, &mut page, total, PAGE, "responses");
    if page != old_page {
        *action = Some(Action::ResponsePage(page * PAGE));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_stance_cue_uses_preserved_historical_drives_and_never_fabricates() {
        let empty_evals = BTreeMap::new();
        let with_historical = json!({
            "actor": "ada",
            "work": "w1",
            "basis": "contextual",
            "leading_drives": ["verification", "clarification"],
            "judgment": {"reason": "Endorsed after checking tolerances"}
        });
        let cue = parse_stance_cue(&with_historical, &empty_evals).expect("historical cue");
        assert_eq!(cue.leading, vec!["verification", "clarification"]);
        assert!(cue.effect.contains("Endorsed"));

        let missing_drives = json!({
            "actor": "ada",
            "work": "w1",
            "basis": "contextual",
            "judgment": {"reason": "Signed earlier"}
        });
        let cue_missing =
            parse_stance_cue(&missing_drives, &empty_evals).expect("reason-only cue");
        assert!(
            cue_missing.leading.is_empty(),
            "must never fabricate current baseline/evaluation drives on historical signatures"
        );
    }
}
