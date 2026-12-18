use super::*;
mod model;
use std::{
    path::Path,
    sync::mpsc::{Receiver, TryRecvError},
};

pub(super) enum Action {
    Record(String),
    Paths { decision: String, owner: String, utc: String },
    Generation { owner: String, decision: String, origin: Return },
}

/// A place to return to, not a cached report. Re-read the question on return.
pub(super) struct Return {
    reference: String,
    title: String,
    filter: Filter,
    page: usize,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
enum Filter {
    #[default]
    All,
    FullQuestion,
    Trials,
    Switch,
}

#[derive(Default)]
pub(super) struct History {
    selection: Option<(String, String)>,
    pending: Option<Receiver<Result<Value, String>>>,
    result: Option<Result<Value, String>>,
    page: usize,
    filter: Filter,
}

impl History {
    pub(super) fn open(
        &mut self,
        ctx: &egui::Context,
        root: &Path,
        reference: String,
        title: String,
    ) {
        let (sender, receiver) = mpsc::channel();
        if self.selection.as_ref().is_none_or(|(r, _)| r != &reference) {
            self.filter = Filter::All;
            self.page = 0;
        }
        self.selection = Some((reference.clone(), title));
        self.pending = Some(receiver);
        self.result = None;
        let root = root.to_owned();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = data::open(&root)
                .and_then(|db| ai_personas::neural::question_history::inspect(&db, &reference));
            let _ = sender.send(result.map_err(|e| e.to_string()));
            ctx.request_repaint();
        });
    }

    pub(super) fn reopen(&mut self, ctx: &egui::Context, root: &Path, origin: Return) {
        self.open(ctx, root, origin.reference, origin.title);
        self.filter = origin.filter;
        self.page = origin.page;
    }

    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        root: &Path,
        status: &Value,
    ) -> Option<Action> {
        let (reference, title) = self.selection.as_ref()?;
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(result) => {
                    self.result = Some(result);
                    self.pending = None;
                }
                Err(TryRecvError::Disconnected) => {
                    self.result = Some(Err("The history reader stopped.".into()));
                    self.pending = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        let mut visible = true;
        let mut inspect = None;
        let mut action = None;
        let mut refresh = false;
        let bounds = ctx
            .content_rect()
            .shrink(14.0_f32)
            .size()
            .max(egui::vec2(260.0_f32, 180.0_f32));
        // In a short or highly zoomed window the labels and navigation must
        // scroll too. Use a single scroll surface in that layout.
        let compact = bounds.x < 380.0_f32 || bounds.y < 400.0_f32;
        let owner_subtitle = self
            .result
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .map(|report| persona_label(status, s(report, "owner")).to_owned())
            .filter(|name| !name.is_empty());
        let spec = design::ModalSheetSpec::new("question-history", "Question history")
            .maybe_subtitle(owner_subtitle.as_deref())
            .accent(PURPLE)
            .default_size(egui::vec2(720.0_f32, 560.0_f32))
            .min_size(egui::vec2(260.0_f32, 180.0_f32))
            .vscroll(compact);
        design::modal_sheet(ctx, &mut visible, spec, |ui| {
            let p = theme::palette(ui);
            ui.add(
                egui::Label::new(design::semibold(title.as_str(), 16.5_f32).color(p.text)).wrap(),
            );
            ui.add_space(6.0_f32);
            match &self.result {
                None => {
                    ui.horizontal(|ui| {
                        design::inline_calm_spinner(ui, 14.0_f32, p.accent);
                        ui.weak("Reading accepted decisions…");
                    });
                }
                    Some(Err(error)) => {
                        ui.colored_label(ui.visuals().error_fg_color, error);
                        ui.add_space(4.0_f32);
                        refresh = theme::tinted_btn(ui, "Try again", theme::ACCENT).clicked();
                    }
                    Some(Ok(report)) => {
                        let all_rows = report["decisions"]
                            .as_array()
                            .map(Vec::as_slice)
                            .unwrap_or_default();
                        let full_q_count = all_rows
                            .iter()
                            .filter(|r| r["full_question_supplied"] == true)
                            .count();
                        let trial_count = all_rows
                            .iter()
                            .filter(|r| {
                                r["application"].is_string()
                                    || ["application_reads", "revisions_written"]
                                        .iter()
                                        .any(|key| r[*key].as_array().is_some_and(|v| !v.is_empty()))
                            })
                            .count();
                        let switch_count = all_rows
                            .iter()
                            .filter(|r| {
                                matches!(
                                    r["next_model_choice"].as_str(),
                                    Some("activate" | "rollback")
                                )
                            })
                            .count();
                        ui.horizontal_wrapped(|ui| {
                            design::pill_tag(
                                ui,
                                &format!("Record or cue · {}", report["decisions_supplied"]),
                                PURPLE,
                                false,
                                false,
                            );
                            design::pill_tag(
                                ui,
                                &format!("Full question · {}", report["decisions_with_full_question"]),
                                PURPLE,
                                false,
                                false,
                            );
                            design::pill_tag(
                                ui,
                                &format!("Explicit uses · {}", report["decisions_applied"]),
                                TEAL,
                                false,
                                false,
                            );
                            refresh = theme::ghost_btn(ui, "Refresh").clicked();
                        });
                        ui.add_space(5.0_f32);
                        let filter_items = [
                            (Filter::All, "All decisions", Some(all_rows.len())),
                            (Filter::FullQuestion, "Full question inputs", Some(full_q_count)),
                            (Filter::Trials, "Trial & application trail", Some(trial_count)),
                            (Filter::Switch, "Switch choices", Some(switch_count)),
                        ];
                        if design::segmented_tabs(
                            ui,
                            ("question-history-filter", reference),
                            &mut self.filter,
                            &filter_items,
                            None,
                        ) {
                            self.page = 0;
                        }
                        ui.add_space(4.0_f32);
                        let rows: Vec<_> = all_rows
                            .iter()
                            .filter(|r| match self.filter {
                                Filter::All => true,
                                Filter::FullQuestion => r["full_question_supplied"] == true,
                                Filter::Trials => {
                                    r["application"].is_string()
                                        || ["application_reads", "revisions_written"]
                                            .iter()
                                            .any(|key| {
                                                r[*key].as_array().is_some_and(|v| !v.is_empty())
                                            })
                                }
                                Filter::Switch => matches!(
                                    r["next_model_choice"].as_str(),
                                    Some("activate" | "rollback")
                                ),
                            })
                            .collect();
                        match self.filter {
                            Filter::FullQuestion if rows.is_empty() => {
                                ui.weak("No accepted input contained the full question record.");
                            }
                            Filter::FullQuestion => {
                                ui.weak("These inputs contained the question itself. Receiving it is not an explicit use.");
                            }
                            Filter::Trials if rows.is_empty() => {
                                ui.weak("No trial or application entry on this timeline.");
                            }
                            Filter::Trials => {
                                ui.weak("Newest first · What was trialed or applied, what came back, and what the owner concluded.");
                            }
                            Filter::Switch if rows.is_empty() => {
                                ui.weak("No decision on this timeline chose activation or rollback.");
                            }
                            Filter::All if rows.is_empty() => {
                                ui.weak("No related accepted decisions found.");
                            }
                            Filter::Switch => {
                                ui.weak("Input shows what the persona received. A verified switch starts a new epoch.");
                            }
                            Filter::All => {}
                        }
                        if rows.is_empty() {
                            return;
                        }
                        const PAGE: usize = 8;
                        self.page = self.page.min((rows.len() - 1) / PAGE);
                        let start = self.page * PAGE;
                        if rows.len() > PAGE {
                            let range = format!(
                                "{}–{} of {}",
                                number((start + 1) as u64),
                                number((start + PAGE).min(rows.len()) as u64),
                                counted(rows.len() as u64, "decision", "decisions")
                            );
                            let (prev, next) = design::editorial_pager(
                                ui,
                                &range,
                                self.page > 0,
                                start + PAGE < rows.len(),
                            );
                            if prev {
                                self.page = self.page.saturating_sub(1);
                            }
                            if next {
                                self.page += 1;
                            }
                        }
                        ui.add_space(4.0_f32);
                        design::divider_h(ui);
                        ui.add_space(6.0_f32);
                        let mut cards = |ui: &mut Ui| {
                            for row in rows.iter().skip(self.page * PAGE).take(PAGE) {
                                let work = status["work"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .find(|w| w["body"]["id"] == row["work"]);
                                let activity = work
                                    .map(|w| activity_title(&w["body"]))
                                    .unwrap_or(s(row, "work"));
                                let findings = row["findings_recorded"]
                                    .as_array()
                                    .map(Vec::as_slice)
                                    .unwrap_or_default();
                                let supplied = row["supplied"]
                                    .as_array()
                                    .map(Vec::as_slice)
                                    .unwrap_or_default();
                                let revisions: Vec<&str> = row["revisions_written"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .filter_map(Value::as_str)
                                    .collect();
                                let app_reads = row["application_reads"]
                                    .as_array()
                                    .map(Vec::as_slice)
                                    .unwrap_or_default();
                                ui.push_id(s(row, "decision"), |ui| {
                                    card(ui).show(ui, |ui| {
                                        ui.set_min_width(ui.available_width());
                                        // 1. Card header: activity/phase + timestamp
                                        if self.filter == Filter::Switch {
                                            model::switch_heading(ui, row);
                                            ui.small(excerpt(activity, 92)).on_hover_text(activity);
                                        } else if self.filter == Filter::Trials {
                                            let phase = if !findings.is_empty() {
                                                "Judged the outcome"
                                            } else if row["application_detail"]["action"].is_object() {
                                                "Trialed a concrete action"
                                            } else if row["application"].is_string() {
                                                "Applied the question"
                                            } else if !app_reads.is_empty() {
                                                "Received an earlier trial record"
                                            } else if revisions.iter().any(|r| r.ends_with("@1")) {
                                                "Opened the question"
                                            } else {
                                                "Revised the question"
                                            };
                                            ui.label(
                                                design::semibold(phase, 14.0_f32).color(p.text),
                                            );
                                            ui.small(excerpt(activity, 92)).on_hover_text(activity);
                                        } else {
                                            ui.add(
                                                egui::Label::new(
                                                    design::semibold(
                                                        excerpt(activity, 92),
                                                        14.0_f32,
                                                    )
                                                    .color(p.text),
                                                )
                                                .wrap(),
                                            )
                                            .on_hover_text(activity);
                                        }
                                        if let Some(utc) = row["accepted_utc"].as_str() {
                                            ui.small(RichText::new(utc).color(p.muted));
                                        }

                                        // 2. Promoted findings & reasoning above provenance links
                                        if !findings.is_empty() {
                                            ui.add_space(5.0_f32);
                                            for finding in findings {
                                                let f_resp = egui::Frame::new()
                                                    .fill(p.field)
                                                    .stroke(Stroke::new(0.85_f32, p.border))
                                                    .corner_radius(6)
                                                    .inner_margin(egui::Margin {
                                                        left: 12,
                                                        right: 9,
                                                        top: 6,
                                                        bottom: 6,
                                                    })
                                                    .show(ui, |ui| {
                                                        ui.set_min_width(ui.available_width());
                                                        let finding_clean = document::excerpt(
                                                            s(finding, "finding"),
                                                            200,
                                                        );
                                                        ui.label(
                                                            design::semibold(
                                                                format!(
                                                                    "Finding · {finding_clean}"
                                                                ),
                                                                14.0_f32,
                                                            )
                                                            .color(p.text),
                                                        );
                                                        let interp = s(finding, "interpretation");
                                                        if !interp.trim().is_empty() {
                                                            document::message_markdown(ui, interp);
                                                        }
                                                    })
                                                    .response;
                                                let fr = f_resp.rect;
                                                if fr.height() > 12.0_f32 {
                                                    ui.painter().rect_filled(
                                                        egui::Rect::from_min_max(
                                                            egui::pos2(
                                                                fr.left() + 1.5_f32,
                                                                fr.top() + 5.0_f32,
                                                            ),
                                                            egui::pos2(
                                                                fr.left() + 4.0_f32,
                                                                fr.bottom() - 5.0_f32,
                                                            ),
                                                        ),
                                                        1.5_f32,
                                                        p.ink(TEAL),
                                                    );
                                                }
                                                ui.add_space(3.0_f32);
                                            }
                                        }

                                        let why = if self.filter == Filter::Switch {
                                            "next_model_reason"
                                        } else {
                                            "reason"
                                        };
                                        if let Some(reason) = row[why]
                                            .as_str()
                                            .filter(|txt| !txt.trim().is_empty())
                                        {
                                            ui.add_space(4.0_f32);
                                            document::message_markdown(ui, reason);
                                        }

                                        let detail = &row["application_detail"];
                                        if let Some(watch) = detail["watch_for"].as_str() {
                                            let tried = &detail["action"];
                                            let role = match tried["kind"].as_str() {
                                                Some("operation") => format!(
                                                    "Named action · {} ({})",
                                                    s(tried, "tool"),
                                                    s(tried, "id")
                                                ),
                                                Some("reply") => "Tried in the reply".into(),
                                                _ => "Examined in this choice".into(),
                                            };
                                            ui.add_space(4.0_f32);
                                            ui.label(
                                                design::semibold(role, 14.0_f32).color(p.text),
                                            );
                                            ui.small(
                                                RichText::new("Watching for").color(p.muted),
                                            );
                                            document::message_markdown(ui, watch);
                                        }

                                        // 3. Epoch / model status row
                                        ui.add_space(5.0_f32);
                                        let origin = || Return {
                                            reference: reference.clone(),
                                            title: title.clone(),
                                            filter: self.filter,
                                            page: self.page,
                                        };
                                        model::at_choice(
                                            ui,
                                            row,
                                            s(report, "owner"),
                                            origin,
                                            &mut action,
                                        );

                                        // 4. Collapsible provenance & links footer
                                        let provenance_count = supplied.len()
                                            + revisions.len()
                                            + usize::from(row["application"].is_string())
                                            + app_reads.len()
                                            + 2;
                                        ui.add_space(4.0_f32);
                                        egui::CollapsingHeader::new(format!(
                                            "Evidence & links · {provenance_count}"
                                        ))
                                        .id_salt(("question-history-evidence", s(row, "decision")))
                                        .show(ui, |ui| {
                                            if !supplied.is_empty()
                                                || !revisions.is_empty()
                                                || row["application"].is_string()
                                            {
                                                ui.horizontal_wrapped(|ui| {
                                                    for item in supplied {
                                                        let label = match item["source"].as_str() {
                                                            Some("reminder") => "Reminder supplied",
                                                            Some("revisit_cue") => {
                                                                "Revisit cue supplied"
                                                            }
                                                            Some("interpreted_prediction") => {
                                                                "Own prediction supplied"
                                                            }
                                                            Some("search_result") => {
                                                                "Found in search"
                                                            }
                                                            Some("trial_receipt" | "practice_receipt") => {
                                                                "Full trial plan supplied"
                                                            }
                                                            Some("selected_record") => {
                                                                "Selected full record"
                                                            }
                                                            Some("activity_feedback") => {
                                                                "Activity feedback pointer"
                                                            }
                                                            Some("tool_record") => {
                                                                "Question in tool result"
                                                            }
                                                            _ => "Question reference",
                                                        };
                                                        let item_ref = s(item, "reference");
                                                        let label = item_ref.rsplit_once('@').map_or_else(
                                                            || label.to_owned(),
                                                            |(_, rev)| format!("{label} · rev {rev}"),
                                                        );
                                                        if ui
                                                            .small_button(label)
                                                            .on_hover_text(item_ref)
                                                            .clicked()
                                                        {
                                                            inspect = Some(item_ref.into());
                                                        }
                                                    }
                                                    for revision in &revisions {
                                                        let label = if revision.ends_with("@1") {
                                                            "Opened question"
                                                        } else {
                                                            "Revised question"
                                                        };
                                                        if ui
                                                            .small_button(label)
                                                            .on_hover_text(*revision)
                                                            .clicked()
                                                        {
                                                            inspect = Some((*revision).into());
                                                        }
                                                    }
                                                    if let Some(application) =
                                                        row["application"].as_str()
                                                    {
                                                        if ui
                                                            .small_button("Application record ↗")
                                                            .clicked()
                                                        {
                                                            inspect = Some(application.into());
                                                        }
                                                    }
                                                });
                                            }
                                            for read in app_reads {
                                                ui.label(
                                                    design::semibold(
                                                        "Received an earlier application record",
                                                        14.0_f32,
                                                    )
                                                    .color(p.text),
                                                );
                                                ui.horizontal_wrapped(|ui| {
                                                    if ui
                                                        .small_button("Open application ↗")
                                                        .clicked()
                                                    {
                                                        inspect =
                                                            Some(s(read, "reference").into());
                                                    }
                                                    for ret in read["returns_supplied"]
                                                        .as_array()
                                                        .into_iter()
                                                        .flatten()
                                                    {
                                                        let addr = s(ret, "experience");
                                                        let number = addr
                                                            .strip_prefix("experience:event-")
                                                            .and_then(|r| r.strip_suffix("@1"))
                                                            .unwrap_or(addr);
                                                        let label = match ret["relation"].as_str() {
                                                            Some("operation_result") => {
                                                                "Operation receipt"
                                                            }
                                                            Some("direct_reply") => "Reply",
                                                            _ => "Return",
                                                        };
                                                        if ui
                                                            .small_button(format!(
                                                                "{label} #{number} also supplied ↗"
                                                            ))
                                                            .clicked()
                                                        {
                                                            inspect = Some(addr.into());
                                                        }
                                                    }
                                                });
                                                if findings.is_empty() {
                                                    ui.weak("Receiving the records is not a finding or a character change.");
                                                }
                                            }
                                            ui.horizontal_wrapped(|ui| {
                                                if ui.small_button("Supplied input ↗").clicked() {
                                                    inspect = Some(s(row, "input").into());
                                                }
                                                if ui.small_button("Accepted decision ↗").clicked() {
                                                    inspect = Some(s(row, "decision").into());
                                                }
                                            });
                                        });
                                    });
                                });
                                ui.add_space(6.0_f32);
                            }
                        };
                        if compact {
                            cards(ui);
                        } else {
                            egui::ScrollArea::vertical()
                                .id_salt(("question-history-rows", reference, self.filter, self.page))
                                .auto_shrink([false, false])
                                .show(ui, cards);
                        }
                    }
                }
            });
        if refresh {
            self.open(ctx, root, reference.clone(), title.clone());
        }
        if !visible || inspect.is_some() || matches!(action, Some(Action::Generation { .. })) {
            self.selection = None;
            self.pending = None;
            self.result = None;
        }
        action.or_else(|| inspect.map(Action::Record))
    }
}
