//! The selected activity may change behind this window. Only an explicit
//! choice moves the draft (including its already captured files) to new terms.
use super::*;

struct BasisView {
    brief: String,
    revision: Option<i64>,
    brief_pill: String,
    title: String,
    last_excerpt: Option<String>,
}

impl BasisView {
    fn from_basis(basis: &Value) -> Self {
        let brief = inbox::handle(basis);
        let revision = basis["reference"]["revision"].as_i64();
        let brief_pill = revision.map_or_else(String::new, |n| format!("brief {n}"));
        let body = &basis["body"];
        let need = s(body, "original_need");
        let title = if need.is_empty() {
            "Open conversation".to_owned()
        } else {
            document::excerpt(need, 96)
        };
        let last_excerpt = body["amendments"]
            .as_array()
            .and_then(|a| a.last())
            .map(|change| document::excerpt(s(change, "text"), 280));
        Self {
            brief,
            revision,
            brief_pill,
            title,
            last_excerpt,
        }
    }
}

pub(in crate::desktop::neural) struct Form {
    basis: Value,
    basis_view: BasisView,
    text: String,
    sources: SourceFiles,
    pub(super) retry: Option<(String, String)>,
}

fn current<'a>(app: &'a App, work: &str) -> Option<&'a Value> {
    app.records("work").iter().find(|r| {
        let reference = &r["reference"];
        reference["kind"] == "work"
            && reference["id"] == work
            && r["body"]["id"] == work
            && reference["revision"].as_i64().is_some_and(|n| n > 0)
            && reference["digest"].is_string()
            && r["body"]["amendments"].is_array()
    })
}

fn latest_change(ui: &mut Ui, app: &App, work: &str, change: &Value, fallback_summary: &str) {
    let author = s(change, "author");
    let is_ai = app.is_persona(author);
    let accent = if is_ai {
        persona_color(author)
    } else {
        theme::ACCENT
    };
    editorial_quote(ui, accent, |ui| {
        let p = theme::palette(ui);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0_f32;
            ui.label(design::caption("Latest amendment", p.muted_subtle()));
            if is_ai {
                let (sig_rect, _) =
                    ui.allocate_exact_size(egui::Vec2::splat(18.0_f32), egui::Sense::hover());
                app.paint_persona_sigil(ui, sig_rect, author, Some(work));
                ui.label(
                    design::semibold(app.label(author), 13.5_f32)
                        .color(p.ink_on(persona_color(author), p.panel)),
                );
            } else {
                human_crest(ui, 18.0_f32);
                ui.label(design::semibold(author, 13.5_f32).color(p.text));
            }
        });
        ui.add_space(4.0_f32);
        let raw = s(change, "text").trim();
        if !raw.is_empty() && raw.chars().count() <= 420 {
            document::markdown(ui, raw);
        } else if !fallback_summary.is_empty() {
            ui.add(
                egui::Label::new(
                    RichText::new(fallback_summary)
                        .size(theme::SMALL_TEXT)
                        .color(p.text),
                )
                .wrap(),
            );
        }
    });
}

pub(super) struct BodyState {
    pub ready: bool,
    pub shortcut_submit: bool,
}

impl Form {
    pub(super) fn open(app: &App) -> Option<Self> {
        let basis = current(app, &app.work)?;
        (basis["body"]["phase"] == "open").then(|| {
            let basis_view = BasisView::from_basis(basis);
            Self {
                basis: basis.clone(),
                basis_view,
                text: String::new(),
                sources: SourceFiles::default(),
                retry: None,
            }
        })
    }

    pub(super) fn work(&self) -> &str {
        s(&self.basis["reference"], "id")
    }

    pub(super) fn show_body(&mut self, ui: &mut Ui, app: &mut App, fresh: bool) -> BodyState {
        let work_id = s(&self.basis["reference"], "id");
        let body = &self.basis["body"];
        let Some(n) = self.basis_view.revision else {
            return BodyState {
                ready: false,
                shortcut_submit: false,
            };
        };
        let mut inspect = None;
        let p = theme::palette(ui);
        design::quiet_section_label(ui, "Activity  /  Change of terms");
        ui.add_space(2.0_f32);
        ui.add(
            egui::Label::new(
                design::semibold(self.basis_view.title.as_str(), 15.0_f32).color(p.text),
            )
            .wrap(),
        );
        ui.add_space(4.0_f32);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0_f32;
            human_crest(ui, 18.0_f32);
            ui.label(
                RichText::new(format!("Writing as {}", app.operator))
                    .size(theme::SMALL_TEXT)
                    .color(p.muted_subtle()),
            );
            if !self.basis_view.brief_pill.is_empty() {
                modal_pill(ui, &self.basis_view.brief_pill, theme::ACCENT);
            }
        });
        ui.add_space(8.0_f32);
        design::divider_h(ui);
        ui.add_space(6.0_f32);
        brief_terms::show(ui, &self.basis_view.brief, body, "Draft basis", &mut inspect);

        let mut ready = false;
        let mut rebase_to: Option<Value> = None;
        match current(app, work_id) {
            Some(now) if now["body"]["phase"] == "dissolved" => {
                ui.add_space(5.0_f32);
                modal_notice(
                    ui,
                    theme::ACCENT,
                    "This activity has ended. Your draft has not been sent.",
                );
                ui.add_space(4.0_f32);
                brief_terms::show(
                    ui,
                    &inbox::handle(now),
                    &now["body"],
                    "Current terms",
                    &mut inspect,
                );
            }
            Some(now) if now["body"]["phase"] == "open" => {
                let latest = &now["reference"];
                if latest == &self.basis["reference"] {
                    if let (Some(last), Some(summary)) = (
                        body["amendments"].as_array().and_then(|a| a.last()),
                        self.basis_view.last_excerpt.as_deref(),
                    ) {
                        ui.add_space(5.0_f32);
                        latest_change(ui, app, work_id, last, summary);
                    }
                    ready = true;
                } else if let Some(next) = latest["revision"].as_i64().filter(|next| *next > n) {
                    ui.add_space(6.0_f32);
                    modal_notice(
                        ui,
                        theme::ACCENT,
                        &format!(
                            "Brief {next} is current. Your draft is still based on brief {n}."
                        ),
                    );
                    if let (Some(prior), Some(changes)) = (
                        body["amendments"].as_array(),
                        now["body"]["amendments"].as_array(),
                    ) {
                        if let Some(last) = changes
                            .strip_prefix(prior.as_slice())
                            .and_then(|added| added.last())
                        {
                            ui.add_space(6.0_f32);
                            latest_change(
                                ui,
                                app,
                                work_id,
                                last,
                                &document::excerpt(s(last, "text"), 280),
                            );
                        }
                    }
                    ui.add_space(6.0_f32);
                    brief_terms::show(
                        ui,
                        &inbox::handle(now),
                        &now["body"],
                        "Current terms",
                        &mut inspect,
                    );
                    ui.add_space(6.0_f32);
                    if theme::tinted_btn(
                        ui,
                        &format!("Use brief {next} for this draft"),
                        theme::ACCENT,
                    )
                    .clicked()
                    {
                        rebase_to = Some(now.clone());
                    }
                } else {
                    ui.add_space(5.0_f32);
                    modal_notice(
                        ui,
                        theme::ACCENT,
                        "The stored revision no longer matches the draft basis. Inspect the workspace before starting a new amendment.",
                    );
                }
            }
            _ => {
                ui.add_space(5.0_f32);
                modal_notice(
                    ui,
                    theme::ACCENT,
                    "The current brief is unavailable. Your draft is kept.",
                );
            }
        }
        if let Some(next_basis) = rebase_to {
            self.basis_view = BasisView::from_basis(&next_basis);
            self.basis = next_basis;
            app.error = None;
        }
        if let Some(link) = inspect {
            link.open(app, ui.ctx());
        }
        ui.add_space(10.0_f32);
        design::divider_h(ui);
        ui.add_space(8.0_f32);
        let amend_label = form_label(ui, "Your amendment");
        let can_submit_before =
            ready && !self.sources.picker.busy() && !self.text.trim().is_empty();
        let shortcut_submit = consume_submit_shortcut(ui, app, can_submit_before);
        let amend_resp = multiline(ui, &mut self.text, "What should change?")
            .labelled_by(amend_label.id);
        if fresh && ready {
            amend_resp.request_focus();
        }
        self.sources.picker.show(ui, &mut self.sources.files);
        ui.add_space(2.0_f32);
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Adds to the brief. Does not replace the original request or resume a stopped persona.",
                )
                .size(theme::SMALL_TEXT)
                .color(theme::palette(ui).muted_subtle()),
            )
            .wrap(),
        );
        let can_submit = ready && !self.sources.picker.busy() && !self.text.trim().is_empty();
        BodyState {
            ready: can_submit,
            shortcut_submit,
        }
    }

    pub(super) fn build_command(&self) -> Command {
        Command::Amend {
            brief: self.basis_view.brief.clone(),
            expect_digest: Some(s(&self.basis["reference"], "digest").to_owned()),
            text: self.text.clone(),
            files: InputFiles::from(self.sources.files.clone()),
        }
    }
}
