//! Read and answer shared field reports while keeping the source revision and
//! reporting activity attached to the draft.
use super::{
    activity_title, data, design, document, persona_color, s, theme, time_label, title, TEAL,
};
use ai_personas::neural::{
    self,
    asset_feedback::{self, Feedback, History},
    cli::Command,
    store,
};
use eframe::egui::{self, RichText, Stroke, Ui};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::mpsc,
};

const PAGE: usize = 8;
type Response = Result<Value, String>;

struct Draft {
    work: String,
    kind: String,
    text: String,
    evidence: String,
    reply: Option<(String, String)>,
    request: Option<(String, String)>,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            work: String::new(),
            kind: "note".to_owned(),
            text: String::new(),
            evidence: String::new(),
            reply: None,
            request: None,
        }
    }
}

#[derive(Default)]
pub(super) struct Window {
    visible: bool,
    reference: String,
    drafts: BTreeMap<String, Draft>,
    page: Option<Value>,
    offset: usize,
    pending: Option<mpsc::Receiver<Response>>,
    publishing: bool,
    composing: bool,
    error: Option<String>,
    posted: Option<String>,
}

impl Window {
    pub(super) fn open(&mut self, ctx: &egui::Context, root: &Path, reference: &str, work: &str) {
        self.visible = true;
        if self.publishing {
            return;
        }
        self.composing = false;
        self.reference = reference.to_owned();
        self.drafts
            .entry(self.reference.clone())
            .or_insert_with(|| Draft {
                work: work.to_owned(),
                ..Default::default()
            });
        self.posted = None;
        self.load(ctx, root, 0);
    }

    fn worker(&mut self, ctx: &egui::Context, action: impl FnOnce() -> Response + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        self.error = None;
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(action());
            ctx.request_repaint();
        });
    }

    fn load(&mut self, ctx: &egui::Context, root: &Path, offset: usize) {
        self.offset = offset;
        self.page = None;
        let query = History {
            reference: self.reference.clone(),
            offset,
            page_size: PAGE,
        };
        let root = root.to_path_buf();
        self.worker(ctx, move || {
            data::open(&root)
                .and_then(|db| feedback_page(&db, &query))
                .map_err(|e| e.to_string())
        });
    }

    fn publish(&mut self, ctx: &egui::Context, root: &Path, operator: &str) -> neural::Result<()> {
        let draft = self
            .drafts
            .get_mut(&self.reference)
            .ok_or_else(|| neural::failure("Choose a revision"))?;
        let kind = match draft.kind.trim() {
            "warning" => "warning",
            "resolved" => "resolved",
            _ => "note",
        };
        let command = Command::AssetFeedback {
            work: draft.work.clone(),
            feedback: Feedback {
                reference: self.reference.clone(),
                text: draft.text.trim().into(),
                kind: kind.to_owned(),
                evidence: draft
                    .evidence
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect(),
                reply_to: draft.reply.as_ref().map(|(handle, _)| handle.clone()),
            },
        };
        let operator = operator.trim().to_owned();
        let intent = serde_json::to_string(&(&operator, &command))?;
        let request = match &draft.request {
            Some((previous, key)) if *previous == intent => key.clone(),
            _ => {
                let key = neural::id("studio-feedback")?;
                draft.request = Some((intent, key.clone()));
                key
            }
        };
        let root = root.to_path_buf();
        self.publishing = true;
        self.posted = None;
        self.worker(ctx, move || {
            super::operator_call(&root,&operator,command,Some(&request))
        });
        Ok(())
    }

    fn receive(&mut self, ctx: &egui::Context, root: &Path) {
        let Some(rx) = &self.pending else { return };
        let answer = match rx.try_recv() {
            Ok(answer) => answer,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("The workspace worker disconnected. Retry the same request.".into())
            }
        };
        self.pending = None;
        let publishing = std::mem::take(&mut self.publishing);
        match answer {
            Err(error) => self.error = Some(error),
            Ok(answer) if publishing => {
                self.composing = false;
                self.posted = answer["reference"].as_str().map(str::to_owned);
                if let Some(draft) = self.drafts.get_mut(&self.reference) {
                    *draft = Draft {
                        work: std::mem::take(&mut draft.work),
                        ..Default::default()
                    };
                }
                self.load(ctx, root, 0);
            }
            Ok(page) => self.page = Some(page),
        }
    }

    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        root: &Path,
        operator: &str,
        status: &Value,
    ) -> Option<String> {
        self.receive(ctx, root);
        if !self.visible {
            return None;
        }
        let busy = self.pending.is_some();
        let mut visible = true;
        let mut inspect = None;
        let mut next_page = None;
        let mut send = false;
        let subtitle = self
            .page
            .as_ref()
            .and_then(|page| page["path"].as_str())
            .map(|path| {
                let path_obj = Path::new(path);
                let file_name = path_obj
                    .file_name()
                    .and_then(|f| f.to_str())
                    .unwrap_or(path);
                match path_obj
                    .parent()
                    .and_then(|d| d.to_str())
                    .filter(|d| !d.is_empty())
                {
                    Some(parent) => format!("{file_name}  ·  {parent}"),
                    None => file_name.to_owned(),
                }
            });
        let spec = design::ModalSheetSpec::new("studio-resource-feedback", "Resource feedback")
            .maybe_subtitle(subtitle.as_deref())
            .default_size(egui::vec2(580.0_f32, 548.0_f32))
            .min_size(egui::vec2(260.0_f32, 200.0_f32))
            .close_on_scrim(!self.composing && !self.publishing)
            .close_on_escape(!self.publishing);

        design::modal_sheet(ctx, &mut visible, spec, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("studio-resource-feedback-scroll")
                .auto_shrink([false, true])
                .show(ui, |ui| {
                let p = theme::palette(ui);
                let page = self.page.as_ref().unwrap_or(&Value::Null);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(&self.reference)
                            .monospace()
                            .size(11.5_f32)
                            .color(p.muted_subtle()),
                    );
                    if ui
                        .small_button("Copy")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Copy exact asset revision")
                        .clicked()
                    {
                        ctx.copy_text(self.reference.clone());
                    }
                    if let Some(peg) = page["pegboard"].as_object() {
                        design::pill_tag(ui, "Community Pegboard", TEAL, false, true);
                        if let Some(ancestor) = peg
                            .get("adapted_from")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            if ui
                                .link(format!("Adapted from {ancestor}"))
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(format!("Open ancestor lineage reference\n{ancestor}"))
                                .clicked()
                            {
                                inspect = Some(ancestor.to_owned());
                            }
                        }
                    } else if self.page.is_some() {
                        design::pill_tag(ui, "Studio Archive", p.muted, false, false);
                    }
                });
                if let Some(purpose) = page["pegboard"]["purpose"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    ui.add_space(2.0_f32);
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Pegboard purpose: {purpose}"))
                                .size(theme::SMALL_TEXT)
                                .color(p.muted),
                        )
                        .wrap(),
                    );
                }
                let active_warnings: Vec<Value> = page["active_warnings"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let active_warning_refs: BTreeSet<String> = active_warnings
                    .iter()
                    .filter_map(|w| w["reference"].as_str().map(str::to_owned))
                    .collect();
                let mut resolve_prefill: Option<(String, String)> = None;
                if !active_warnings.is_empty() {
                    ui.add_space(6.0_f32);
                    let wash = p.wash(theme::CORAL);
                    let ink = p.ink_on(theme::CORAL, wash);
                    egui::Frame::new()
                        .fill(wash)
                        .stroke(Stroke::new(1.0_f32, p.border_for(theme::CORAL)))
                        .corner_radius(6)
                        .inner_margin(egui::Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                design::pill_tag(
                                    ui,
                                    &format!("Enduring Active Warnings ({})", active_warnings.len()),
                                    theme::CORAL,
                                    false,
                                    true,
                                );
                                ui.label(
                                    RichText::new("Pinned across all revisions until resolved")
                                        .size(11.5_f32)
                                        .color(ink),
                                );
                            });
                            for (w_idx, w) in active_warnings.iter().enumerate() {
                                if w_idx > 0 {
                                    ui.add_space(4.0_f32);
                                    design::divider_h(ui);
                                    ui.add_space(4.0_f32);
                                } else {
                                    ui.add_space(4.0_f32);
                                }
                                let w_ref = s(w, "reference");
                                let w_author = person_name(
                                    status,
                                    s(w, "author"),
                                    s(w, "author_kind"),
                                );
                                let w_asset = s(w, "asset");
                                let w_text = s(w, "text");
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        design::semibold(w_author, 12.5_f32).color(ink),
                                    );
                                    if !w_asset.is_empty() {
                                        ui.label(
                                            RichText::new(format!("on {w_asset}"))
                                                .monospace()
                                                .size(11.0_f32)
                                                .color(p.muted),
                                        );
                                    }
                                    if !w_ref.is_empty()
                                        && ui
                                            .small_button("Resolve warning")
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(format!(
                                                "Pre-fill a resolution targeting {w_ref}"
                                            ))
                                            .clicked()
                                    {
                                        resolve_prefill =
                                            Some((w_ref.to_owned(), w_author.to_owned()));
                                    }
                                });
                                if !w_text.is_empty() {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(document::excerpt(w_text, 240))
                                                .size(theme::SMALL_TEXT)
                                                .color(p.text),
                                        )
                                        .wrap(),
                                    );
                                }
                            }
                        });
                }
                ui.add_space(6.0_f32);
                let total = page["total"].as_u64().unwrap_or(0) as usize;
                let mode_tabs = [
                    (false, "Reports", self.page.as_ref().map(|_| total)),
                    (true, "Write feedback", None),
                ];
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let refresh_resp = ui.add_enabled(
                            !busy,
                            egui::Button::new(RichText::new("Refresh").size(theme::SMALL_TEXT))
                                .small()
                                .wrap_mode(egui::TextWrapMode::Extend),
                        );
                        let refresh_resp = if !busy {
                            refresh_resp.on_hover_cursor(egui::CursorIcon::PointingHand)
                        } else {
                            refresh_resp
                        };
                        if refresh_resp.clicked() {
                            next_page = Some(0);
                        }
                        if busy {
                            design::inline_calm_spinner(ui, 14.0_f32, p.accent);
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            design::segmented_tabs(
                                ui,
                                "asset-feedback-mode",
                                &mut self.composing,
                                &mode_tabs,
                                None,
                            );
                        });
                    });
                });
                ui.add_space(6.0_f32);
                design::divider_h(ui);
                ui.add_space(6.0_f32);
                if let Some(error) = &self.error {
                    ui.add(
                        egui::Label::new(
                            RichText::new(error).color(ui.visuals().error_fg_color),
                        )
                        .wrap(),
                    );
                    ui.add_space(4.0_f32);
                }
                if let Some(posted) = &self.posted {
                    let wash = p.wash(TEAL);
                    let ink = p.ink_on(TEAL, wash);
                    egui::Frame::new()
                        .fill(wash)
                        .stroke(Stroke::new(0.9_f32, p.border_for(TEAL)))
                        .corner_radius(6)
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.label(design::semibold("Report published", 13.5_f32).color(ink));
                                if ui
                                    .small_button("Open record")
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    inspect = Some(posted.clone());
                                }
                            });
                        });
                    ui.add_space(6.0_f32);
                }
                let works = status["work"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let work_title = |id: &str| {
                    works
                        .iter()
                        .find(|w| w["body"]["id"] == id)
                        .map(|w| activity_title(&w["body"]))
                        .unwrap_or("")
                        .to_owned()
                };
                let Some(draft) = self.drafts.get_mut(&self.reference) else {
                    return;
                };
                if let Some((w_ref, w_author)) = resolve_prefill {
                    draft.kind = "resolved".to_owned();
                    draft.reply = Some((w_ref, w_author));
                    self.composing = true;
                }
                ui.add_enabled_ui(!self.publishing, |ui| {
                    if !self.composing {
                        if total == 0 && self.page.is_some() {
                            ui.label(
                                RichText::new("No reports on this revision yet.")
                                    .size(theme::SMALL_TEXT)
                                    .color(p.muted_subtle()),
                            );
                        }
                        for (idx, entry) in page["reports"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .enumerate()
                        {
                            if idx > 0 {
                                ui.add_space(4.0_f32);
                                design::divider_h(ui);
                                ui.add_space(6.0_f32);
                            }
                            let report = &entry["report"];
                            match report_card(
                                ui,
                                report,
                                entry,
                                &work_title(s(report, "work")),
                                status,
                                &page["evidence_labels"],
                                &active_warning_refs,
                            ) {
                                Some(ReportAction::Inspect(reference)) => inspect = Some(reference),
                                Some(ReportAction::Reply) => {
                                    draft.kind = "note".to_owned();
                                    draft.reply = Some((
                                        s(report, "reference").into(),
                                        person_name(
                                            status,
                                            s(report, "author"),
                                            s(report, "author_kind"),
                                        )
                                        .into(),
                                    ));
                                    self.composing = true;
                                    ui.scroll_to_cursor(Some(egui::Align::TOP));
                                }
                                Some(ReportAction::ResolveWarning) => {
                                    draft.kind = "resolved".to_owned();
                                    draft.reply = Some((
                                        s(report, "reference").into(),
                                        person_name(
                                            status,
                                            s(report, "author"),
                                            s(report, "author_kind"),
                                        )
                                        .into(),
                                    ));
                                    self.composing = true;
                                    ui.scroll_to_cursor(Some(egui::Align::TOP));
                                }
                                None => {}
                            }
                        }
                        if self.offset > 0 || self.offset.saturating_add(PAGE) < total {
                            ui.add_space(4.0_f32);
                            let shown_start = self.offset + 1;
                            let shown_end = self.offset.saturating_add(PAGE).min(total);
                            let range = format!("{shown_start}–{shown_end} of {total}");
                            let (prev, next) = design::editorial_pager(
                                ui,
                                &range,
                                !busy && self.offset > 0,
                                !busy && self.offset.saturating_add(PAGE) < total,
                            );
                            if prev {
                                next_page = Some(self.offset.saturating_sub(PAGE));
                            } else if next {
                                next_page = Some(self.offset.saturating_add(PAGE));
                            }
                        }
                        return;
                    }
                    ui.horizontal_wrapped(|ui| {
                        ui.label(design::medium("Kind", theme::SMALL_TEXT).color(p.muted));
                        let mut kind_sel = match draft.kind.as_str() {
                            "warning" => "warning",
                            "resolved" => "resolved",
                            _ => "note",
                        };
                        let kind_tone = match kind_sel {
                            "warning" => Some(theme::CORAL),
                            "resolved" => Some(theme::GREEN),
                            _ => None,
                        };
                        if design::segmented_tabs(
                            ui,
                            "asset-feedback-kind",
                            &mut kind_sel,
                            &[
                                ("note", "Note", None),
                                ("warning", "Warning", None),
                                ("resolved", "Resolved", None),
                            ],
                            kind_tone,
                        ) {
                            draft.kind = kind_sel.to_owned();
                            if draft.kind == "resolved" {
                                let reply_is_active_warning = draft
                                    .reply
                                    .as_ref()
                                    .is_some_and(|(h, _)| active_warning_refs.contains(h));
                                if !reply_is_active_warning {
                                    draft.reply = active_warnings.first().and_then(|w| {
                                        let r = w["reference"].as_str()?;
                                        let author = person_name(
                                            status,
                                            s(w, "author"),
                                            s(w, "author_kind"),
                                        );
                                        Some((r.to_owned(), author.to_owned()))
                                    });
                                }
                            }
                        }
                    });
                    if draft.kind == "warning" {
                        ui.label(
                            RichText::new("Enduring warning: stays pinned across all revisions of this asset until explicitly resolved.")
                                .size(11.5_f32)
                                .color(p.ink(theme::CORAL)),
                        );
                    } else if draft.kind == "resolved" {
                        if active_warnings.is_empty() {
                            ui.label(
                                RichText::new("No active warnings on this asset to resolve.")
                                    .size(11.5_f32)
                                    .color(p.muted),
                            );
                        } else {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    design::medium("Target warning", theme::SMALL_TEXT)
                                        .color(p.muted),
                                );
                                let selected_ref = draft
                                    .reply
                                    .as_ref()
                                    .filter(|(h, _)| active_warning_refs.contains(h))
                                    .map(|(h, who)| format!("{who} · {h}"))
                                    .unwrap_or_else(|| "Choose active warning…".to_owned());
                                egui::ComboBox::from_id_salt("resolve-warning-target")
                                    .width(320.0_f32)
                                    .selected_text(document::excerpt(&selected_ref, 44))
                                    .show_ui(ui, |ui| {
                                        for w in &active_warnings {
                                            let w_ref = s(w, "reference");
                                            let w_who = person_name(
                                                status,
                                                s(w, "author"),
                                                s(w, "author_kind"),
                                            );
                                            let label = format!(
                                                "{w_who}: {}",
                                                document::excerpt(s(w, "text"), 48)
                                            );
                                            let is_sel = draft
                                                .reply
                                                .as_ref()
                                                .is_some_and(|(h, _)| h == w_ref);
                                            if ui
                                                .selectable_label(is_sel, label)
                                                .on_hover_text(w_ref)
                                                .clicked()
                                            {
                                                draft.reply =
                                                    Some((w_ref.to_owned(), w_who.to_owned()));
                                            }
                                        }
                                    });
                            });
                        }
                    }
                    ui.add_space(4.0_f32);
                    if let Some((handle, who)) = draft.reply.clone() {
                        ui.horizontal_wrapped(|ui| {
                            let heading = if draft.kind == "resolved" {
                                format!("Resolving warning from {who}")
                            } else {
                                format!("Reply to {who}")
                            };
                            ui.label(design::semibold(heading, 14.5_f32).color(p.text))
                                .on_hover_text(handle);
                            if ui
                                .small_button(if draft.kind == "resolved" {
                                    "Clear target"
                                } else {
                                    "Cancel reply"
                                })
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                draft.reply = None;
                            }
                        });
                    } else {
                        let owner = page["content_author"]
                            .as_str()
                            .unwrap_or("the content author");
                        ui.label(
                            design::semibold(
                                format!(
                                    "Report to {}",
                                    person_name(status, owner, "persona")
                                ),
                                14.5_f32,
                            )
                            .color(p.text),
                        );
                    }
                    ui.label(
                        RichText::new(format!(
                            "Published as {operator} · Visible to this workspace"
                        ))
                        .size(theme::SMALL_TEXT)
                        .color(p.muted_subtle()),
                    );
                    ui.add_space(6.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            design::medium("Reporting activity", theme::SMALL_TEXT).color(p.muted),
                        );
                        let current_work = work_title(&draft.work);
                        egui::ComboBox::from_id_salt("reporting-activity")
                            .width(272.)
                            .selected_text(if current_work.is_empty() {
                                "Choose an activity".into()
                            } else {
                                document::excerpt(&current_work, 36)
                            })
                            .show_ui(ui, |ui| {
                                for w in works {
                                    let body = &w["body"];
                                    let act_title = activity_title(body);
                                    ui.selectable_value(
                                        &mut draft.work,
                                        s(body, "id").to_owned(),
                                        document::excerpt(act_title, 52),
                                    )
                                    .on_hover_text(format!("{act_title}\n{}", s(body, "id")));
                                }
                            });
                    });
                    ui.add_space(5.0_f32);
                    ui.add(
                        egui::TextEdit::multiline(&mut draft.text)
                            .desired_rows(3)
                            .desired_width(f32::INFINITY)
                            .hint_text("What happened when you used this revision?"),
                    );
                    ui.add_space(6.0_f32);
                    design::quiet_section_label(ui, "Evidence");
                    ui.add(
                        egui::TextEdit::multiline(&mut draft.evidence)
                            .desired_rows(1)
                            .desired_width(f32::INFINITY)
                            .hint_text(
                                "Exact receipt or resource references, separated by whitespace",
                            ),
                    );
                    ui.add_space(8.0_f32);
                    let reply_targets_active_warning = draft
                        .reply
                        .as_ref()
                        .is_some_and(|(h, _)| active_warning_refs.contains(h));
                    let disabled_reason = if busy {
                        Some("Waiting for the current request to finish.")
                    } else if self.page.is_none() {
                        Some("Waiting for revision details to finish loading.")
                    } else if operator.trim().is_empty() {
                        Some("Set an operator name before publishing feedback.")
                    } else if draft.work.is_empty() {
                        Some("Choose a reporting activity before publishing.")
                    } else if draft.kind == "resolved" && !reply_targets_active_warning {
                        Some("Resolving requires selecting an active warning to reply to.")
                    } else if draft.text.trim().is_empty() {
                        Some("Write a feedback note before publishing.")
                    } else {
                        None
                    };
                    let can_publish = disabled_reason.is_none();
                    let pub_resp = ui
                        .add_enabled_ui(can_publish, |ui| theme::primary_btn(ui, "Publish feedback"))
                        .inner;
                    let pub_resp = if let Some(reason) = disabled_reason {
                        pub_resp.on_disabled_hover_text(reason)
                    } else {
                        pub_resp.on_hover_text("Publish this field report to the workspace")
                    };
                    send = can_publish && pub_resp.clicked();
                });
                });
        });
        self.visible = visible;
        if let Some(offset) = next_page {
            self.load(ctx, root, offset);
        }
        if send {
            if let Err(error) = self.publish(ctx, root, operator) {
                self.error = Some(error.to_string());
            }
        }
        inspect
    }
}

enum ReportAction {
    Inspect(String),
    Reply,
    ResolveWarning,
}

fn person_name<'a>(status: &'a Value, name: &'a str, kind: &str) -> &'a str {
    if kind == "persona" {
        if let Some(label) = status["personas"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|p| p["body"]["id"] == name)
            .and_then(|p| p["body"]["label"].as_str())
        {
            return label;
        }
    }
    name
}

fn feedback_page(db: &rusqlite::Connection, query: &History) -> neural::Result<Value> {
    let mut page = asset_feedback::history(db, query)?;
    let warnings = asset_feedback::active_warnings(db, &query.reference)?;
    page["active_warnings"] = serde_json::to_value(&warnings)?;
    if let Ok(source) = store::exact(db, &query.reference) {
        if source.body["pegboard"].is_object() {
            page["pegboard"] = source.body["pegboard"].clone();
        }
    }
    let mut labels: BTreeMap<String, String> = BTreeMap::new();
    for entry in page["reports"].as_array().into_iter().flatten() {
        for reference in entry["report"]["evidence"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            labels
                .entry(reference.to_owned())
                .or_insert_with(|| evidence_label(db, reference));
        }
    }
    for w in &warnings {
        for reference in w["evidence"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            labels
                .entry(reference.to_owned())
                .or_insert_with(|| evidence_label(db, reference));
        }
    }
    page["evidence_labels"] = serde_json::to_value(labels)?;
    Ok(page)
}

fn evidence_label(db: &rusqlite::Connection, reference: &str) -> String {
    let (kind, identity) = reference.split_once(':').unwrap_or(("resource", reference));
    match kind {
        "asset" => {
            if let Ok(asset) = store::exact(db, reference) {
                let bytes = db
                    .query_row(
                        "SELECT length(bytes) FROM objects WHERE digest=?1",
                        [s(&asset.body, "blob")],
                        |row| row.get::<_, i64>(0),
                    )
                    .ok();
                let size = bytes
                    .map(|b| format!(" · {}", super::size(b as u64)))
                    .unwrap_or_default();
                return format!(
                    "{} · v{}{size}",
                    s(&asset.body, "path"),
                    asset.reference.revision
                );
            }
        }
        "command_run" => {
            if let Ok(run) = store::exact(db, reference) {
                let exit = run.body["exit_code"]
                    .as_i64()
                    .map(|v| format!("exit {v}"))
                    .unwrap_or_else(|| "no exit code".into());
                let input = run.body["stdin"]["reference"]
                    .as_str()
                    .filter(|r| r.starts_with("asset:"))
                    .and_then(|r| store::exact(db, r).ok())
                    .and_then(|a| {
                        Path::new(s(&a.body, "path"))
                            .file_name()
                            .map(|f| f.to_string_lossy().into_owned())
                    });
                let name = input.as_deref().unwrap_or_else(|| s(&run.body, "argv0"));
                return format!("Command receipt · {name} · {exit}");
            }
        }
        _ => {}
    }
    let n = identity.chars().count();
    let display = if n > 24 {
        format!("…{}", identity.chars().skip(n - 12).collect::<String>())
    } else {
        identity.to_owned()
    };
    format!("{} · {display}", super::title(kind))
}

fn report_card(
    ui: &mut Ui,
    report: &Value,
    entry: &Value,
    activity: &str,
    status: &Value,
    evidence_labels: &Value,
    active_warning_refs: &BTreeSet<String>,
) -> Option<ReportAction> {
    let mut inspect = None;
    let p = theme::palette(ui);
    let report_ref = s(report, "reference");
    let kind = report["kind"].as_str().unwrap_or("note");
    let is_active_warning = kind == "warning" && active_warning_refs.contains(report_ref);
    let author_id = s(report, "author");
    let author_kind = s(report, "author_kind");
    let author_name = person_name(status, author_id, author_kind);
    let is_persona = author_kind == "persona";
    let author_color = if is_persona {
        p.ink_on(persona_color(author_id), p.canvas)
    } else {
        p.ink_on(theme::BLUE, p.canvas)
    };
    ui.vertical(|ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            let (sig_rect, _) =
                ui.allocate_exact_size(egui::vec2(24.0_f32, 24.0_f32), egui::Sense::hover());
            if is_persona {
                let mut spec = design::PersonaSigilSpec::seeded(author_id);
                spec.epoch = status["personas"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|item| item["body"]["id"] == author_id)
                    .and_then(|item| item["body"]["epoch"].as_u64())
                    .unwrap_or(0);
                design::persona_sigil(
                    ui,
                    sig_rect,
                    author_name,
                    persona_color(author_id),
                    &spec,
                );
            } else {
                let c = sig_rect.center();
                let r = 12.0_f32;
                let blue = p.ink_on(theme::BLUE, p.plinth);
                ui.painter().circle_filled(c, r, p.plinth);
                ui.painter().circle_stroke(
                    c,
                    r - 0.75_f32,
                    Stroke::new(1.2_f32, blue.gamma_multiply(0.70_f32)),
                );
                theme::paint_icon(
                    ui.painter(),
                    egui::Rect::from_center_size(c, egui::Vec2::splat(13.5_f32)),
                    theme::Icon::People,
                    blue,
                );
            }
            ui.label(design::semibold(author_name, 14.0_f32).color(author_color))
                .on_hover_text(author_id);
            let role_label = title(author_kind);
            let role_tone = if is_persona { TEAL } else { theme::BLUE };
            design::pill_tag(ui, &role_label, role_tone, false, false);
            let (kind_label, kind_tone) = match kind {
                "warning" if is_active_warning => ("Warning (Active)", theme::CORAL),
                "warning" => ("Warning (Resolved)", p.amber),
                "resolved" => ("Resolved", theme::GREEN),
                _ => ("Note", p.muted),
            };
            design::pill_tag(ui, kind_label, kind_tone, false, true);
            ui.label(
                RichText::new(
                    entry["time_utc"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| time_label(entry["time"].as_i64().unwrap_or(0))),
                )
                .monospace()
                .size(11.0_f32)
                .color(p.muted_subtle()),
            );
        });
        ui.add_space(2.0_f32);
        ui.add(
            egui::Label::new(
                RichText::new(document::excerpt(activity, 72))
                    .size(theme::SMALL_TEXT)
                    .color(p.muted_subtle()),
            )
            .truncate(),
        )
        .on_hover_text(format!("{activity}\n{}", s(report, "work")));
        if let Some(parent) = report["reply_to"].as_str() {
            ui.add_space(3.0_f32);
            if ui
                .small_button(format!(
                    "In reply to {}",
                    person_name(status, s(report, "recipient"), s(report, "recipient_kind"))
                ))
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(parent)
                .clicked()
            {
                inspect = Some(ReportAction::Inspect(parent.to_owned()));
            }
        }
        ui.add_space(4.0_f32);
        let text = s(report, "text");
        if text.chars().count() > 320 {
            let id = ui.id().with(("full-report", s(report, "reference")));
            let expanded = ui.data(|d| d.get_temp::<bool>(id).unwrap_or(false));
            if expanded {
                document::message_markdown(ui, text);
            } else {
                ui.add(
                    egui::Label::new(document::excerpt(text, 320))
                        .wrap()
                        .selectable(true),
                );
            }
            if ui
                .small_button(if expanded {
                    "Show less"
                } else {
                    "Read full report"
                })
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                ui.data_mut(|d| d.insert_temp(id, !expanded));
            }
        } else if !text.trim().is_empty() {
            document::message_markdown(ui, text);
        }
        let evidence: Vec<&str> = report["evidence"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if !evidence.is_empty() {
            ui.add_space(4.0_f32);
            ui.horizontal_wrapped(|ui| {
                for reference in evidence {
                    let label = evidence_labels[reference].as_str().unwrap_or(reference);
                    if ui
                        .link(label)
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(reference)
                        .clicked()
                    {
                        inspect = Some(ReportAction::Inspect(reference.into()));
                    }
                }
            });
        }
        ui.add_space(4.0_f32);
        ui.horizontal(|ui| {
            if is_active_warning
                && ui
                    .small_button("Resolve warning")
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
            {
                inspect = Some(ReportAction::ResolveWarning);
            }
            if ui
                .small_button("Reply")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                inspect = Some(ReportAction::Reply);
            }
            if ui
                .small_button("Record")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                inspect = Some(ReportAction::Inspect(report_ref.into()));
            }
        });
    });
    ui.add_space(4.0_f32);
    inspect
}
