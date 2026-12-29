use super::*;
use ai_personas::neural::live::RunnerObservation;
mod peer;
mod outside;
mod resume;
pub(super) use peer::is_peer_message;

#[derive(Default)]
struct ReportCache {
    preview: Option<String>,
    pending: bool,
    has_pdf_pages: bool,
}

impl ReportCache {
    fn from_report(report: &Value, build_preview: bool) -> Self {
        let preview = if build_preview {
            report["text"]
                .as_str()
                .filter(|text| !text.trim().is_empty())
                .and_then(|text| {
                    text.chars()
                        .nth(600)
                        .is_some()
                        .then(|| document::excerpt(text, 600))
                })
        } else {
            None
        };
        let files = report["attachments"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let pending = report["received"].is_null()
            || report["read_elsewhere"].is_null()
            || files.iter().any(|f| {
                f["whole"].is_null()
                    || f["local_command_inputs"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|run| {
                            run["stdout_bytes"]
                                .as_u64()
                                .is_some_and(|n| n > 0)
                                && run["stdout_supplied"].is_null()
                        })
            });
        let has_pdf_pages = files.iter().any(|f| f["pdf_pages"].is_array());
        Self {
            preview,
            pending,
            has_pdf_pages,
        }
    }
}

#[derive(Default)]
pub(super) struct Window {
    event: Option<i64>,
    peer: bool,
    resume: Option<resume::Request>,
    trail: Vec<i64>,
    decisions_generation: u64,
    cursor: i64,
    asking: outside::Asking,
    reader: Option<mpsc::Receiver<Result<Value, String>>>,
    report: Option<Result<Value, String>>,
    subtitle: String,
    source: String,
    cache: ReportCache,
    peer_cache: peer::Cache,
}

impl App {
    pub(super) fn open_message_receipt(&mut self, ctx: &egui::Context, event: i64) {
        let entry = self.events.binary_search_by_key(&event, |e| e["event"].as_i64().unwrap_or_default())
            .ok().map(|i| &self.events[i]);
        self.message_receipt = Window {
            event: Some(event),
            peer: entry.is_some_and(is_peer_message),
            resume: entry.and_then(resume::Request::at),
            subtitle: format!("Event #{event}"),
            source: format!("experience:event-{event}@1"),
            ..Default::default()
        };
        self.refresh_message_receipt(ctx, event);
    }

    fn refresh_message_receipt(&mut self, ctx: &egui::Context, event: i64) {
        let (root, ctx) = (self.root.clone(), ctx.clone());
        let (tx, rx) = mpsc::channel();
        self.message_receipt.decisions_generation = self.decisions_generation;
        self.message_receipt.cursor = self.cursor;
        self.message_receipt.reader = Some(rx);
        std::thread::spawn(move || {
            let result = data::open(&root)
                .and_then(|db| ai_personas::neural::live::message_receipt(&db, event));
            let _ = tx.send(result.map_err(|e| e.to_string()));
            ctx.request_repaint();
        });
    }

    pub(super) fn message_receipt_window(&mut self, ctx: &egui::Context) {
        let Some(event) = self.message_receipt.event else {
            return;
        };
        if let Some(reader) = &self.message_receipt.reader {
            match reader.try_recv() {
                Ok(mut result) => {
                    if let Some(request) = &mut self.message_receipt.resume {
                        if let Some(action) = request.checked(&mut result) {
                            self.message_receipt = Default::default();
                            match action {
                                resume::Follow::Journal(reference) => self.open_choice_or_record(ctx, reference),
                                resume::Follow::Rejection(seq) => self.open_rejection(ctx, seq),
                            }
                            return;
                        }
                    } else if result.as_ref().is_ok_and(|r| r["kind"] == "decision_request") {
                        result = Err("Reopen this decision request from its activity.".into());
                    }
                    if let Some(reference) = self.message_receipt.asking.checked(&result) {
                        self.message_receipt = Default::default();
                        self.open_choice_or_record(ctx, reference);
                        return;
                    }
                    if let Ok(report) = &result {
                        if report["kind"] == "peer_exchange" {
                            self.message_receipt.cache = Default::default();
                            self.message_receipt.peer_cache.set_report(report);
                        } else {
                            let build_preview = self.message_receipt.resume.is_none();
                            self.message_receipt.cache =
                                ReportCache::from_report(report, build_preview);
                            self.message_receipt.peer_cache = Default::default();
                        }
                    } else {
                        self.message_receipt.cache = Default::default();
                        self.message_receipt.peer_cache = Default::default();
                    }
                    self.message_receipt.report = Some(result);
                    self.message_receipt.reader = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    let mut error = Err("The receipt reader stopped.".to_owned());
                    if let Some(request) = &mut self.message_receipt.resume {request.checked(&mut error);}
                    self.message_receipt.asking.checked(&error);
                    self.message_receipt.cache = Default::default();
                    self.message_receipt.peer_cache = Default::default();
                    self.message_receipt.report = Some(error);
                    self.message_receipt.reader = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(Ok(report)) = &self.message_receipt.report {
            if report["kind"] == "peer_exchange" {
                peer::sync_refs_cache(
                    &mut self.message_receipt.peer_cache,
                    report,
                    &self.snapshot.assets,
                    self.snapshot.assets_version,
                    &self.snapshot.status,
                    self.home_index.generation,
                );
            }
        }
        let mut visible = true;
        let mut follow = None;
        let mut back = false;
        let mut inspect = None;
        let mut inspect_run = None;
        let mut open_file = None;
        let mut open_package = None;
        let mut review_choice = None;
        let mut refresh = false;
        let report = self.message_receipt.report.as_ref().and_then(|r| r.as_ref().ok());
        let peer = self.message_receipt.peer || report.is_some_and(|r| r["kind"] == "peer_exchange");
        let resume = self.message_receipt.resume.is_some();
        let recipient = report.filter(|_| resume).map(|r| self.label(s(r,"recipient")).to_owned());
        let title = if resume { "Decision request receipt" } else if peer { "Peer exchange" } else if report.is_some_and(|r| r["delivery"].is_string()) { "Feedback receipt" }
            else if report.is_some_and(|r| r["kind"] == "user_message" && r["request"].is_string()) { "Outside report" }
            else { "Delivery status" };
        let dark = ctx.style().visuals.dark_mode;
        let pal = theme::Palette::new(dark);
        let viewport = ctx.content_rect().shrink(14.0_f32);
        let available = viewport.size().max(egui::vec2(260.0_f32, 180.0_f32));
        let initial = egui::vec2(560.0_f32, 640.0_f32).min(available);
        let id = if resume {
            egui::Id::new(("decision-request", event))
        } else if peer {
            egui::Id::new(("peer-exchange", event))
        } else {
            egui::Id::new("human-message-receipt")
        };
        let scrim_id = id.with("scrim");
        let popup_open_before = egui::Popup::is_any_open(ctx);
        let scrim_resp = design::backdrop_scrim(ctx, scrim_id, egui::Order::Foreground);
        ctx.set_sublayer(
            egui::LayerId::new(egui::Order::Foreground, scrim_id),
            egui::LayerId::new(egui::Order::Foreground, id),
        );
        let window_frame = egui::Frame::new()
            .fill(pal.canvas)
            .stroke(Stroke::new(1.0_f32, pal.border))
            .corner_radius(egui::CornerRadius::same(10))
            .inner_margin(egui::Margin::symmetric(16, 14))
            .shadow(pal.elevated_shadow());
        let win = egui::Window::new(title)
            .id(id)
            .order(egui::Order::Foreground)
            .title_bar(false)
            .collapsible(false)
            .frame(window_frame)
            .default_size(initial)
            .default_pos(viewport.center() - initial * 0.5_f32)
            .min_size(egui::vec2(260.0_f32, 180.0_f32).min(available))
            .max_size(available)
            .constrain_to(viewport)
            .resizable(true)
            .show(ctx, |ui| {
                if design::sheet_header_bar(
                    ui,
                    title,
                    Some(self.message_receipt.subtitle.as_str()),
                    true,
                ) {
                    visible = false;
                }
                if let Some(previous) = self.message_receipt.trail.last() {
                    back = theme::ghost_btn(ui, &format!("← Exchange #{previous}")).clicked();
                    ui.add_space(4.0_f32);
                }
                egui::ScrollArea::vertical()
                    .id_salt(("message-receipt-body", event, peer, resume))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let report = match &self.message_receipt.report {
                            Some(Ok(report)) => report,
                            Some(Err(error)) => {
                                card(ui).show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    if resume {
                                        ui.label(
                                            design::semibold(
                                                "Decision request unavailable",
                                                14.5_f32,
                                            )
                                            .color(pal.text),
                                        );
                                    }
                                    ui.colored_label(ui.visuals().error_fg_color, error);
                                    ui.add_space(4.0_f32);
                                    refresh = theme::tinted_btn(ui, "Retry", theme::ACCENT).clicked();
                                });
                                return;
                            }
                            None => {
                                ui.horizontal(|ui| {
                                    design::inline_calm_spinner(
                                        ui,
                                        14.0_f32,
                                        theme::palette(ui).accent,
                                    );
                                    ui.weak("Verifying receipt…");
                                });
                                return;
                            }
                        };
                        if let Some(request) = &mut self.message_receipt.resume {
                            refresh = request.show(
                                ui,
                                report,
                                recipient.as_deref().unwrap_or("Participant"),
                                self.message_receipt.reader.is_some(),
                            );
                            return;
                        }
                        if report["kind"] == "peer_exchange" {
                            match peer::show(
                                ui,
                                self,
                                event,
                                report,
                                &self.message_receipt.peer_cache,
                            ) {
                                Some(peer::Action::Inspect(r)) => inspect = Some(r),
                                Some(peer::Action::Follow(seq)) => follow = Some(seq),
                                Some(peer::Action::Refresh) => refresh = true,
                                None => (),
                            }
                            return;
                        }
                        let recipient_id = s(report, "recipient");
                        let is_broadcast = recipient_id == "*";
                        let recipient = if is_broadcast {
                            "Everyone".to_owned()
                        } else {
                            self.label(recipient_id).to_owned()
                        };
                        let delivery = report["delivery"].as_str();
                        let (heading, noun) = if delivery.is_some() {
                            ("Package feedback", "feedback")
                        } else if report["kind"] == "human_request_progress" {
                            if report["state"] == "in_progress" {
                                ("Request claim", "claim")
                            } else {
                                ("Request release", "release")
                            }
                        } else if report["request"].is_string() {
                            ("Human report", "report")
                        } else {
                            ("Message", "message")
                        };

                        // Card 1: Message header and body preview (with Full message toggle below preview)
                        card(ui).show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.add(
                                egui::Label::new(
                                    design::semibold(format!("{heading} to {recipient}"), 18.5_f32)
                                        .color(pal.text),
                                )
                                .wrap(),
                            );
                            let action = if delivery.is_some() { "Recorded" } else { "Sent" };
                            ui.weak(format!(
                                "{action} by {} · {}",
                                s(report, "sender"),
                                time_label(report["sent_at"].as_i64().unwrap_or(0))
                            ));
                            if let Some(reference) = delivery {
                                if live_composer::feedback_link(
                                    ui,
                                    s(report, "delivery_title"),
                                    reference,
                                    usize::MAX,
                                )
                                .clicked()
                                {
                                    open_package =
                                        Some((reference.to_owned(), s(report, "work").to_owned()));
                                }
                            }
                            if let Some(text) =
                                report["text"].as_str().filter(|text| !text.trim().is_empty())
                            {
                                ui.add_space(6.0_f32);
                                if let Some(preview) = self.message_receipt.cache.preview.as_deref() {
                                    let expand_id = ui.id().with((event, "original-text-expanded"));
                                    let expanded = ui
                                        .ctx()
                                        .data(|d| d.get_temp::<bool>(expand_id).unwrap_or(false));
                                    if expanded {
                                        document::message_edition(
                                            ui,
                                            ui.id().with((event, "original")),
                                            text,
                                            false,
                                        );
                                    } else {
                                        ui.add(egui::Label::new(preview).wrap().selectable(true));
                                    }
                                    ui.add_space(3.0_f32);
                                    if ui
                                        .link(if expanded { "Show less" } else { "Full message" })
                                        .clicked()
                                    {
                                        ui.ctx().data_mut(|d| d.insert_temp(expand_id, !expanded));
                                    }
                                } else {
                                    document::message_edition(
                                        ui,
                                        ui.id().with((event, "original")),
                                        text,
                                        false,
                                    );
                                }
                            }
                        });

                        // Card 2: Receipt verification status & asking trace
                        let elsewhere = &report["read_elsewhere"];
                        let recipient_state = if report["received"]["decision"].is_null()
                            && !is_broadcast
                        {
                            let work = s(report, "work");
                            let open = self
                                .home_index
                                .activity(work)
                                .is_some_and(|a| a.phase == "open");
                            let parts = self.records("participation");
                            report["recipient"]
                                .as_str()
                                .filter(|pid| *pid != "*")
                                .and_then(|pid| self.home_index.participations.get(pid))
                                .and_then(|indices| {
                                    indices
                                        .iter()
                                        .filter_map(|&idx| parts.get(idx))
                                        .find(|r| r["body"]["work"] == work)
                                })
                                .and_then(|r| dialogs::RecipientState::read(r, open))
                        } else {
                            None
                        };
                        let can_review = self.dialog.is_none() && !self.busy;
                        let no_runner = !self.running
                            && !self.snapshot.status.is_null()
                            && matches!(self.runner_observation, RunnerObservation::Unobserved);
                        let elsewhere_title = elsewhere["decision"].as_str().map(|_| {
                            let work = s(elsewhere, "work");
                            self.home_index
                                .activity(work)
                                .map_or(work, |a| a.title.as_str())
                                .to_owned()
                        });
                        let loading_receipt = self.message_receipt.reader.is_some();
                        let asking = &mut self.message_receipt.asking;
                        ui.add_space(8.0_f32);
                        card(ui).show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            if let Some(call) = report["received"]["decision"].as_str() {
                                theme::badge(ui, "Received in a decision", TEAL);
                                let when =
                                    time_label(report["received"]["accepted_at"].as_i64().unwrap_or(0));
                                ui.add(
                                    egui::Label::new(format!(
                                        "{recipient} received this {noun} in a decision accepted at {when}."
                                    ))
                                    .wrap(),
                                );
                                let label = if report["request"].is_string() {
                                    "Inspect receiving decision"
                                } else {
                                    "Inspect decision"
                                };
                                ui.add_space(3.0_f32);
                                if ui.button(label).clicked() {
                                    inspect = Some(call.to_owned());
                                }
                            } else {
                                theme::badge(ui, &format!("{heading} recorded"), PURPLE);
                                ui.add(
                                    egui::Label::new(format!(
                                        "No verified receipt in {recipient}’s decisions in the original activity."
                                    ))
                                    .wrap(),
                                );
                                if let Some(state) = recipient_state {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            design::semibold("Participation now", 14.0_f32)
                                                .color(pal.text),
                                        );
                                        review_choice = state.show(ui, can_review);
                                    });
                                }
                                if no_runner {
                                    ui.weak(
                                        "No activity runner is currently observed in this workspace.",
                                    );
                                }
                            }
                            asking.show(
                                ui,
                                report,
                                &recipient,
                                loading_receipt,
                                &mut refresh,
                            );
                            if let Some(call) = elsewhere["decision"].as_str() {
                                ui.add_space(6.0_f32);
                                design::divider_h(ui);
                                ui.add_space(6.0_f32);
                                theme::badge(ui, "Read in another activity", TEAL);
                                let title_txt = elsewhere_title.as_deref().unwrap_or("");
                                let when = time_label(
                                    elsewhere["accepted_at"].as_i64().unwrap_or_default(),
                                );
                                ui.add(
                                    egui::Label::new(format!(
                                        "{recipient} received the complete {noun} in a later decision · {when}"
                                    ))
                                    .wrap(),
                                );
                                ui.label(excerpt(title_txt, 120)).on_hover_text(title_txt);
                                if ui.small_button("Inspect later decision").clicked() {
                                    inspect = Some(call.into());
                                }
                            }
                        });

                        // Card 3: Replies to this message
                        if let Some(answers) = report["replies"].as_array() {
                            ui.add_space(8.0_f32);
                            card(ui).show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.label(
                                    design::semibold("Replies to this message", 14.5_f32)
                                        .color(pal.text),
                                );
                                let gaps = report["unverified_replies"]
                                    .as_array()
                                    .map(Vec::as_slice)
                                    .unwrap_or_default();
                                if answers.is_empty() && gaps.is_empty() {
                                    ui.weak("No explicitly addressed reply recorded.");
                                }
                                for answer in answers {
                                    ui.push_id(answer["event"].as_i64(), |ui| {
                                        let stamp = time_label(
                                            answer["sent_at"].as_i64().unwrap_or_default(),
                                        );
                                        let replier = if is_broadcast {
                                            answer["event"]
                                                .as_i64()
                                                .and_then(|seq| {
                                                    self.events
                                                        .binary_search_by_key(&seq, |e| {
                                                            e["event"].as_i64().unwrap_or_default()
                                                        })
                                                        .ok()
                                                        .map(|i| self.label(s(&self.events[i], "actor")))
                                                })
                                                .unwrap_or(recipient.as_str())
                                        } else {
                                            recipient.as_str()
                                        };
                                        egui::CollapsingHeader::new(format!(
                                            "{replier} · {stamp}"
                                        ))
                                        .default_open(answers.len() == 1)
                                        .show(ui, |ui| {
                                            document::message_edition(
                                                ui,
                                                ui.id().with("answer"),
                                                s(answer, "text"),
                                                false,
                                            );
                                            ui.small(if answer["parent_via"] == "reply_address" {
                                                "Reply address verified. This does not establish a full read in the answering decision."
                                            } else {
                                                "The answering decision also received the original message text."
                                            });
                                            ui.horizontal_wrapped(|ui| {
                                                if ui.small_button("Published reply").clicked() {
                                                    inspect =
                                                        Some(s(answer, "message").to_owned());
                                                }
                                                if ui.small_button("Answering decision").clicked() {
                                                    inspect = Some(
                                                        s(&answer["sent"], "decision").to_owned(),
                                                    );
                                                }
                                            });
                                        });
                                    });
                                }
                                for gap in gaps {
                                    ui.weak(format!(
                                        "Reply evidence unavailable: {}",
                                        s(gap, "reason")
                                    ));
                                }
                                if !gaps.is_empty() && ui.small_button("Check again").clicked() {
                                    refresh = true;
                                }
                            });
                        }

                        // Card 4: Attached / Returned files
                        let files = report["attachments"]
                            .as_array()
                            .map(Vec::as_slice)
                            .unwrap_or_default();
                        let source = self.message_receipt.source.as_str();
                        let busy = self.busy;
                        if !files.is_empty() {
                            let repeated = overview::repeated_file_names(files);
                            ui.add_space(8.0_f32);
                            card(ui).show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.label(
                                    design::semibold(
                                        if report["request"].is_string() {
                                            "Returned files"
                                        } else {
                                            "Attached files"
                                        },
                                        14.5_f32,
                                    )
                                    .color(pal.text),
                                );
                                if elsewhere.is_object() {
                                    ui.weak(
                                        "File and page receipts below refer to the original activity.",
                                    );
                                }
                                for (index, file) in files.iter().enumerate() {
                                    if index > 0 {
                                        ui.add_space(4.0_f32);
                                        design::divider_h(ui);
                                        ui.add_space(4.0_f32);
                                    }
                                    ui.push_id(index, |ui| {
                                        let file_size = file["bytes"].as_u64().unwrap_or(0);
                                        if let Some(selected) =
                                            overview::source_file_link(ui, file, source, &repeated)
                                        {
                                            open_file = Some(selected);
                                        }
                                        let supplied = &file["supplied"];
                                        if let Some(call) = supplied["decision"].as_str() {
                                            let start = supplied["range"][0].as_u64().unwrap_or(0);
                                            let end = supplied["range"][1].as_u64().unwrap_or(0);
                                            let label = if file["pdf_pages"].is_array()
                                                && supplied["kind"] == "text"
                                            {
                                                format!("Source bytes supplied as text · {start}..{end}")
                                            } else if supplied["kind"] == "image" {
                                                "Image supplied".to_owned()
                                            } else if start == 0 && end == file_size {
                                                "Whole text supplied".into()
                                            } else {
                                                format!("Text supplied · bytes {start}..{end}")
                                            };
                                            ui.horizontal_wrapped(|ui| {
                                                theme::badge(ui, &label, TEAL);
                                                if ui
                                                    .small_button("Inspect file receipt")
                                                    .clicked()
                                                {
                                                    inspect = Some(call.to_owned());
                                                }
                                            });
                                            if let Some(later) = file["whole"]["decision"]
                                                .as_str()
                                                .filter(|_| end - start < file_size)
                                            {
                                                let label = if file["pdf_pages"].is_array() {
                                                    "Inspect source-byte receipt"
                                                } else {
                                                    "Inspect whole-file receipt"
                                                };
                                                if ui.small_button(label).clicked() {
                                                    inspect = Some(later.to_owned());
                                                }
                                            }
                                        } else if report["received"].is_object() {
                                            ui.weak("File reference received");
                                        } else {
                                            ui.weak("Attachment recorded");
                                        }
                                        if let Some(runs) = file["local_command_inputs"].as_array()
                                        {
                                            egui::CollapsingHeader::new(format!(
                                                "Local command inputs · {}",
                                                runs.len()
                                            ))
                                            .id_salt(("attachment-mounts", event, index))
                                            .default_open(true)
                                            .show(ui, |ui| {
                                                ui.small("These exact bytes were staged after the message arrived.");
                                                for run in runs {
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.label(
                                                            design::mono_bold(
                                                                s(run, "program"),
                                                                13.5_f32,
                                                            )
                                                            .color(pal.text),
                                                        );
                                                        ui.monospace(s(run, "path"));
                                                        if run["process_started"] == false {
                                                            ui.weak("Did not start");
                                                        } else if let Some(code) =
                                                            run["exit_code"].as_i64()
                                                        {
                                                            ui.weak(format!("Exit {code}"));
                                                        } else {
                                                            ui.weak("No exit code");
                                                        }
                                                        if ui
                                                            .add_enabled(
                                                                !busy,
                                                                egui::Button::new("Inspect run")
                                                                    .small(),
                                                            )
                                                            .clicked()
                                                        {
                                                            inspect_run =
                                                                Some(s(run, "receipt").to_owned());
                                                        }
                                                    });
                                                    let output = &run["stdout_supplied"];
                                                    if let (Some(call), Some(a), Some(b)) = (
                                                        output["decision"].as_str(),
                                                        output["range"][0].as_u64(),
                                                        output["range"][1].as_u64(),
                                                    ) {
                                                        ui.horizontal_wrapped(|ui| {
                                                            let span = if a == 0
                                                                && output["bytes"].as_u64()
                                                                    == Some(b)
                                                            {
                                                                size(b)
                                                            } else {
                                                                format!(
                                                                    "bytes {a}..{b} ({})",
                                                                    size(b.saturating_sub(a))
                                                                )
                                                            };
                                                            ui.small(format!(
                                                                "Standard output supplied · {span}"
                                                            ));
                                                            if ui
                                                                .small_button("Receiving decision")
                                                                .clicked()
                                                            {
                                                                inspect = Some(call.to_owned());
                                                            }
                                                        });
                                                    }
                                                }
                                            });
                                        }
                                        if let Some(pages) = file["pdf_pages"].as_array() {
                                            if let Some(reference) =
                                                page_receipts(ui, file, pages, &recipient)
                                            {
                                                inspect = Some(reference);
                                            }
                                        }
                                    });
                                }
                            });
                        }
                        let unverified = report["unverified_candidates"].as_u64().unwrap_or(0)
                            + report["unverified_elsewhere"].as_u64().unwrap_or(0);
                        if unverified > 0 {
                            ui.add_space(4.0_f32);
                            ui.weak(format!("Unverified candidate inputs · {unverified}"));
                        }
                        if let Some(n) =
                            report["unverified_command_inputs"].as_u64().filter(|n| *n > 0)
                        {
                            ui.weak(format!("Unverified command inputs · {n}"));
                        }
                        let mut should_refresh = refresh
                            || (self.message_receipt.cache.pending
                                && self.message_receipt.decisions_generation
                                    != self.decisions_generation);
                        let since = self.message_receipt.cursor;
                        if !should_refresh && self.cursor != since {
                            if self.message_receipt.cache.has_pdf_pages {
                                should_refresh = true;
                            } else {
                                let check_command = !files.is_empty();
                                let work = &report["work"];
                                let recipient_val = &report["recipient"];
                                should_refresh = self
                                    .events
                                    .iter()
                                    .rev()
                                    .take_while(|e| {
                                        e["event"].as_i64().is_some_and(|seq| seq > since)
                                    })
                                    .any(|e| {
                                        e["work"] == *work
                                            && (is_broadcast || e["actor"] == *recipient_val)
                                            && ((check_command
                                                && e["kind"] == "tool_result"
                                                && e["body"]["tool"] == "command.local")
                                                || (e["target"] == "user"
                                                    && e["body"]["reply_to"] == source))
                                    });
                            }
                        }
                        refresh = should_refresh;
                    });
            });
        let win_rect = win.as_ref().map(|r| r.response.rect);
        if let Some(resp) = win {
            let layer_painter = ctx.layer_painter(resp.response.layer_id);
            design::specimen_card_chrome(
                &layer_painter,
                resp.response.rect,
                10.0_f32,
                Some(if peer { TEAL } else if resume { PURPLE } else { theme::ACCENT }),
                pal,
                dark,
            );
        }
        let scrim_dismiss = scrim_resp.clicked()
            && win_rect.is_none_or(|rect| {
                ctx.input(|i| i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()))
                    .is_none_or(|pos| !rect.contains(pos))
            });
        if visible
            && !popup_open_before
            && !egui::Popup::is_any_open(ctx)
            && !self.workspace_find.open
            && ctx.memory(|m| m.top_modal_layer().is_none())
            && (scrim_dismiss
                || (!ctx.wants_keyboard_input()
                    && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))))
        {
            visible = false;
        }
        if !visible {
            self.message_receipt = Default::default();
        } else if back || follow.is_some() {
            let mut trail = std::mem::take(&mut self.message_receipt.trail);
            let next = if back { trail.pop() } else { trail.push(event); follow };
            if let Some(next) = next {
                self.open_message_receipt(ctx, next);
                self.message_receipt.trail = trail;
            }
        } else if refresh && self.message_receipt.reader.is_none() {
            self.refresh_message_receipt(ctx, event);
        }
        if let Some(choice) = review_choice {
            if self.review_continuation(choice) { self.message_receipt = Default::default(); }
        } else if let Some((reference, work)) = open_package {
            self.message_receipt = Default::default();
            self.open_home_delivery(&reference, &work);
        } else if let Some(reference) = inspect_run {
            self.message_receipt = Default::default();
            let command = self.command_bench.locate(reference);
            self.command(ctx, command);
        } else if let Some(reference) = inspect {
            self.message_receipt = Default::default();
            self.open_choice_or_record(ctx, reference);
        } else if let Some((reference, name)) = open_file {
            let source = std::mem::take(&mut self.message_receipt.source);
            self.message_receipt = Default::default();
            self.open_named_resource(ctx, reference, Some((source, name)));
        }
    }
}

fn page_receipts(ui: &mut Ui, file: &Value, pages: &[Value], recipient: &str) -> Option<String> {
    if pages.is_empty() {
        ui.weak("No page render verified for this PDF.");
        return None;
    }
    let p = theme::palette(ui);
    let supplied = pages.iter().filter(|p| p["supplied"].is_object()).count();
    let mut inspect = None;
    egui::CollapsingHeader::new(format!("PDF pages · {} rendered · {supplied} supplied", pages.len()))
        .id_salt(("pdf-pages", s(file, "reference"))).default_open(pages.len() <= 5)
        .show(ui, |ui| {
            for page in pages {
                ui.push_id(page["page"].as_u64(), |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            design::semibold(
                                format!("Page {} of {}", page["page"], page["page_count"]),
                                13.5_f32,
                            )
                            .color(p.text),
                        )
                            .on_hover_text(format!("{}\n{}\n{}", s(file, "name"), s(page,"source_bytes"), s(page,"image")));
                        if page["supplied"].is_object() {
                            theme::badge(ui, "Page pixels supplied", TEAL);
                        } else {
                            theme::badge(ui, "Page rendered", p.muted);
                        }
                    });
                    if let Some(decision) = page["supplied"]["decision"].as_str() {
                        let when = time_label(page["supplied"]["accepted_at"].as_i64().unwrap_or_default());
                        ui.small(format!("First verified in {recipient}’s decision · {when}"));
                        if ui.small_button("Inspect receiving decision").clicked() {
                            inspect = Some(decision.into());
                        }
                    }
                    ui.horizontal_wrapped(|ui| {
                        if ui.link("Page image").on_hover_text(s(page, "image")).clicked() {
                            inspect = Some(s(page, "image").into());
                        }
                        if ui.link("Render receipt").on_hover_text(s(&page["render"], "event")).clicked() {
                            inspect = Some(s(&page["render"], "event").into());
                        }
                        if page["source"] != page["source_bytes"]
                            && ui.link("Source revision").on_hover_text(s(page, "source")).clicked() {
                            inspect = Some(s(page, "source").into());
                        }
                    });
                });
            }
        });
    inspect
}
