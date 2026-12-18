//! Human messages use the same attributed, idempotent write as the operator CLI.
use super::{
    design, excerpt, input_files::Picker, operator_call, persona_color, s, theme, App, Command,
    Icon, Update,
};
use ai_personas::neural::input_files::{CapturedFile, InputFiles};
use eframe::egui::{self, RichText, Ui};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Composer {
    activities: BTreeMap<String, Activity>,
}

#[derive(Default)]
struct Activity {
    selected: Destination,
    drafts: BTreeMap<Destination, Draft>,
}

#[derive(Clone, Default, Eq, PartialEq, Ord, PartialOrd)]
struct Destination {
    person: String,
    delivery: Option<String>,
}

impl Destination {
    fn conversation(person: &str) -> Self {
        Self {
            person: person.into(),
            delivery: None,
        }
    }
}

impl Activity {
    fn select(&mut self, destination: Destination) -> &mut Draft {
        self.selected.clone_from(&destination);
        let draft = self.drafts.entry(destination).or_default();
        draft.focus = true;
        draft
    }

    fn feedback_drafts(&mut self, ui: &mut Ui) {
        let person = &self.selected.person;
        let mut drafts = self
            .drafts
            .iter()
            .filter(|(to, _)| to.person == *person && to.delivery.is_some())
            .filter_map(|(to, draft)| {
                let status = draft
                    .status()
                    .or_else(|| draft.saved_event.map(|_| "recorded"))?;
                Some((to, draft, status))
            })
            .peekable();
        if drafts.peek().is_none() {
            return;
        }
        let mut selected = None;
        ui.menu_button("Package feedback", |ui| {
            ui.set_max_width((ui.ctx().content_rect().width().min(340.0_f32) - 30.0_f32).max(1.0_f32));
            egui::ScrollArea::vertical()
                .max_height(220.0_f32)
                .show(ui, |ui| {
                    for (to, draft, status) in drafts {
                        let reference = to.delivery.as_deref().unwrap_or_default();
                        let label = format!(
                            "{} · {status}",
                            package_title(&draft.delivery_title, reference)
                        );
                        if ui.button(label).on_hover_text(reference).clicked() {
                            selected = Some(to.clone());
                            ui.close();
                        }
                    }
                });
        });
        if let Some(to) = selected {
            self.select(to);
        }
    }
}

fn package_title(title: &str, reference: &str) -> String {
    let title = if title.trim().is_empty() {
        "Issued package"
    } else {
        title
    };
    let revision = reference
        .rsplit_once('@')
        .and_then(|(_, r)| r.parse::<u64>().ok());
    match revision {
        Some(revision) => format!("{title} · revision {revision}"),
        None => title.into(),
    }
}

pub(super) fn feedback_link(
    ui: &mut Ui,
    title: &str,
    reference: &str,
    max_rows: usize,
) -> egui::Response {
    let title = package_title(title, reference);
    let mut label = egui::text::LayoutJob::simple_format(
        format!("Feedback on {}", excerpt(&title, 180)),
        egui::TextFormat {
            font_id: egui::TextStyle::Body.resolve(ui.style()),
            color: ui.visuals().hyperlink_color,
            ..Default::default()
        },
    );
    label.wrap.max_rows = max_rows;
    ui.scope(|ui| {
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
        ui.link(label).on_hover_text(format!("{title}\n{reference}"))
    })
    .inner
}

#[derive(Default)]
struct Draft {
    delivery_title: String,
    input: Message,
    picker: Picker,
    focus: bool,
    pending: Option<Attempt>,
    failed: Vec<(Attempt, String)>,
    issue: Option<String>,
    saved_event: Option<i64>,
}

#[derive(Clone, Default)]
struct Message {
    text: String,
    reply: Option<(String, String)>,
    files: Vec<CapturedFile>,
}

impl Message {
    fn parent(&self) -> Option<&str> {
        self.reply.as_ref().map(|(reference, _)| reference.as_str())
    }

    fn same_content(&self, other: &Self) -> bool {
        self.text == other.text
            && self.parent() == other.parent()
            && self.files.len() == other.files.len()
            && self
                .files
                .iter()
                .zip(&other.files)
                .all(|(a, b)| a.name() == b.name() && a.sha256() == b.sha256())
    }

    fn can_send(&self) -> bool {
        !self.text.trim().is_empty() || !self.files.is_empty()
    }
}

#[derive(Clone)]
struct Attempt {
    work: String,
    destination: Destination,
    request: String,
    operator: String,
    message: Message,
}

pub(super) struct SubmissionResult {
    work: String,
    destination: Destination,
    request: String,
    event: Result<i64, String>,
}

struct Recipient {
    id: String,
    name: String,
    state: Option<super::dialogs::RecipientState>,
}

impl Composer {
    pub(super) fn selected_status(&self, work: &str) -> Option<&'static str> {
        let activity = self.activities.get(work)?;
        activity.drafts.get(&activity.selected)?.status()
    }

    fn address(&mut self, work: &str, destination: Destination) -> Option<&mut Draft> {
        if work.is_empty() || destination.person.is_empty() {
            return None;
        }
        let activity = self.activities.entry(work.to_owned()).or_default();
        Some(activity.select(destination))
    }

    pub(super) fn receive(&mut self, result: SubmissionResult) -> bool {
        let Some(draft) = self
            .activities
            .get_mut(&result.work)
            .and_then(|activity| activity.drafts.get_mut(&result.destination))
        else {
            return false;
        };
        let Some(sent) = draft.pending.take_if(|sent| sent.request == result.request) else {
            return false;
        };
        match result.event {
            Ok(event) => {
                draft.saved_event = Some(event);
                true
            }
            Err(reason) => {
                // A new message may already be in the editor. Keep both in that case.
                if draft.input.text.is_empty()
                    && draft.input.reply.is_none()
                    && draft.input.files.is_empty()
                    && !draft.picker.busy()
                {
                    draft.input = sent.message.clone();
                }
                draft.failed.push((sent, reason));
                false
            }
        }
    }
}

impl Draft {
    fn status(&self) -> Option<&'static str> {
        if self.pending.is_some() {
            Some("saving")
        } else if self.picker.busy() {
            Some("adding files")
        } else if !self.failed.is_empty() {
            Some("send unconfirmed")
        } else if !self.input.text.is_empty()
            || self.input.reply.is_some()
            || !self.input.files.is_empty()
        {
            Some("draft")
        } else {
            None
        }
    }

    fn prepare(
        &mut self,
        work: &str,
        destination: &Destination,
        operator: &str,
        retry: Option<usize>,
    ) -> Option<Attempt> {
        if self.pending.is_some() || operator.is_empty() || self.picker.busy() {
            return None;
        }
        let retry = retry.or_else(|| {
            self.failed.iter().position(|(sent, _)| {
                sent.operator == operator && sent.message.same_content(&self.input)
            })
        });
        let sent = if let Some(index) = retry {
            if self.failed.get(index)?.0.operator != operator {
                return None;
            }
            let (sent, _) = self.failed.remove(index);
            if sent.message.same_content(&self.input) {
                self.input = Message::default();
                self.picker = Picker::default();
            }
            sent
        } else {
            if !self.input.can_send() {
                return None;
            }
            let request = match ai_personas::neural::id("studio-message") {
                Ok(request) => request,
                Err(reason) => {
                    self.issue = Some(format!("Could not prepare the message. {reason}"));
                    return None;
                }
            };
            self.picker = Picker::default();
            Attempt {
                work: work.to_owned(),
                destination: destination.clone(),
                request,
                operator: operator.to_owned(),
                message: std::mem::take(&mut self.input),
            }
        };
        self.issue = None;
        self.saved_event = None;
        self.focus = true;
        self.pending = Some(sent.clone());
        Some(sent)
    }

    fn editor(
        &mut self,
        ui: &mut Ui,
        work: &str,
        destination: &Destination,
        person: &Recipient,
        operator: &str,
        multi_peer: bool,
    ) -> Option<Attempt> {
        let p = theme::palette(ui);
        let recipient_tone = persona_color(&person.id);
        let room_shared = multi_peer && destination.delivery.is_none();
        ui.push_id(
            ("message-files", work, &person.id, &destination.delivery),
            |ui| {
                self.picker.details(ui, &mut self.input.files);
            },
        );
        let id =
            ui.make_persistent_id(("operator-message", work, &person.id, &destination.delivery));
        let has_focus = ui.memory(|memory| memory.has_focus(id));
        if self.input.reply.is_some()
            && has_focus
            && !egui::Popup::is_any_open(ui.ctx())
            && ui.ctx().memory(|m| m.top_modal_layer().is_none())
            && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.input.reply = None;
            self.focus = true;
        }
        if let Some((reference, quote)) = &self.input.reply {
            let reply_bg = p.wash(recipient_tone);
            let reply_ink = p.ink_on(recipient_tone, reply_bg);
            let clear = egui::Frame::new()
                .fill(reply_bg)
                .stroke(egui::Stroke::new(0.75_f32, p.border_for(recipient_tone)))
                .corner_radius(egui::CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(8, 3))
                .show(ui, |ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(ui.available_width(), 20.0_f32),
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            let clear = ui
                                .small_button("Clear reply")
                                .on_hover_text("Clear reply target (Esc)")
                                .clicked();
                            ui.allocate_ui_with_layout(
                                egui::vec2(ui.available_width().max(0.0_f32), 20.0_f32),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(format!("Reply · {quote}"))
                                                .small()
                                                .color(reply_ink),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(format!("{quote}\n{reference}"));
                                },
                            );
                            clear
                        },
                    )
                    .inner
                })
                .inner;
            ui.add_space(4.0_f32);
            if clear {
                self.input.reply = None;
                self.focus = true;
            }
        }
        let focus = std::mem::take(&mut self.focus);
        let shortcut = egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::Enter);
        let enter = has_focus && ui.input_mut(|input| input.consume_shortcut(&shortcut));
        let enabled = !operator.is_empty()
            && self.pending.is_none()
            && !self.picker.busy()
            && self.input.can_send();
        let retry_same = self.failed.iter().any(|(sent, _)| {
            sent.operator == operator && sent.message.same_content(&self.input)
        });
        let shell_stroke = if has_focus {
            egui::Stroke::new(1.3_f32, p.ink(recipient_tone))
        } else {
            egui::Stroke::new(0.85_f32, p.border)
        };
        let mut clicked_send = false;
        let shell_resp = egui::Frame::new()
            .fill(p.field)
            .stroke(shell_stroke)
            .corner_radius(egui::CornerRadius::same(9))
            .inner_margin(egui::Margin::symmetric(10, 7))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::ScrollArea::vertical()
                    .id_salt(id)
                    .max_height(68.0_f32)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        let editor = ui.add(
                            egui::TextEdit::multiline(&mut self.input.text)
                                .id(id)
                                .frame(false)
                                .hint_text(if !self.input.files.is_empty() {
                                    "Add a note to accompany these files (optional)…".into()
                                } else if destination.delivery.is_some() {
                                    format!("Write package feedback to {}…", person.name)
                                } else if room_shared {
                                    format!("Addressed to {}…", person.name)
                                } else {
                                    format!(
                                        "Steer ensemble, answer a question, or write to {}…",
                                        person.name
                                    )
                                })
                                .desired_rows(2)
                                .desired_width(f32::INFINITY),
                        );
                        if focus {
                            editor.request_focus();
                            // A menu or Conversation button can still own this click.
                            // Apply the request once more after its popup has closed.
                            if ui.input(|input| input.pointer.any_click()) {
                                self.focus = true;
                                ui.ctx().request_repaint();
                            }
                        }
                    });

                ui.add_space(5.0_f32);
                let (div_r, _) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), 1.0_f32),
                    egui::Sense::hover(),
                );
                ui.painter().line_segment(
                    [
                        egui::pos2(div_r.left(), div_r.center().y),
                        egui::pos2(div_r.right(), div_r.center().y),
                    ],
                    egui::Stroke::new(0.7_f32, p.hairline),
                );
                ui.add_space(5.0_f32);

                let bar_w = ui.available_width();
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                    design::paint_keycap(
                        ui,
                        if cfg!(target_os = "macos") {
                            "⌘↵"
                        } else {
                            "Ctrl+↵"
                        },
                        p,
                    );
                    let hint_lbl = if bar_w >= 320.0_f32 {
                        "to send · Enter for newline"
                    } else {
                        "to send"
                    };
                    ui.label(RichText::new(hint_lbl).size(10.5_f32).color(p.muted));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let send_tip = if room_shared {
                            format!(
                                "Send as {operator}, addressed to {} ({})",
                                person.name,
                                ui.ctx().format_shortcut(&shortcut)
                            )
                        } else {
                            format!(
                                "Send as {operator} to {} ({})",
                                person.name,
                                ui.ctx().format_shortcut(&shortcut)
                            )
                        };
                        let btn_resp = ui
                            .add_enabled_ui(enabled, |ui| {
                                theme::primary_btn(ui, if retry_same { "Retry" } else { "Send" })
                            })
                            .inner
                            .on_hover_text(send_tip);
                        if btn_resp.clicked() {
                            clicked_send = true;
                        }
                    });
                });
            })
            .response;
        if has_focus {
            ui.painter().rect_stroke(
                shell_resp.rect.expand(1.5_f32),
                egui::CornerRadius::same(10),
                egui::Stroke::new(2.0_f32, p.ink(recipient_tone).gamma_multiply(0.16_f32)),
                egui::StrokeKind::Outside,
            );
        }
        let send = enabled && (clicked_send || enter);
        if let Some(error) = &self.issue {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        let mut retry = None;
        let mut dismiss = None;
        if !self.failed.is_empty() {
            egui::ScrollArea::vertical()
                .id_salt((id, "unsent"))
                .max_height(80.0_f32)
                .show(ui, |ui| {
                    for (index, (sent, reason)) in self.failed.iter().enumerate() {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("Send unconfirmed")
                                    .small()
                                    .color(ui.visuals().error_fg_color),
                            );
                            ui.label(RichText::new(reason).small());
                            if !sent.message.same_content(&self.input) || sent.operator != operator
                            {
                                if !sent.message.text.is_empty() {
                                    ui.label(
                                        design::italic(
                                            excerpt(&sent.message.text, 54),
                                            theme::SMALL_TEXT,
                                        )
                                        .color(p.muted_subtle()),
                                    )
                                    .on_hover_text(&sent.message.text);
                                }
                                if let Some(first) = sent.message.files.first() {
                                    let label = match sent.message.files.len() {
                                        1 => first.name().to_owned(),
                                        count => format!("{} + {}", first.name(), count - 1),
                                    };
                                    ui.add(
                                        egui::Label::new(RichText::new(label).small()).truncate(),
                                    )
                                    .on_hover_ui(|ui| {
                                        for file in &sent.message.files {
                                            ui.label(format!(
                                                "{} · {}",
                                                file.name(),
                                                super::size(file.len() as u64)
                                            ));
                                        }
                                    });
                                }
                                if ui
                                    .add_enabled(
                                        self.pending.is_none()
                                            && !self.picker.busy()
                                            && operator == sent.operator,
                                        egui::Button::new("Retry").small(),
                                    )
                                    .clicked()
                                {
                                    retry = Some(index);
                                }
                            }
                            if ui
                                .small_button("Dismiss")
                                .on_hover_text("Clear this unconfirmed send notice")
                                .clicked()
                            {
                                dismiss = Some(index);
                            }
                        });
                    }
                });
        }
        if let Some(index) = dismiss {
            self.failed.remove(index);
            return None;
        }
        if send || retry.is_some() {
            return self.prepare(work, destination, operator, retry);
        }
        None
    }
}

impl App {
    pub(super) fn address_in_live(&mut self, person: &str) {
        if self
            .live_composer
            .address(&self.work, Destination::conversation(person))
            .is_some()
        {
            self.live_board.show_message(&self.work);
        }
    }



    pub(super) fn open_delivery_feedback(
        &mut self,
        reference: &str,
        work: &str,
        owner: &str,
        title: &str,
    ) {
        if reference.is_empty() || work.is_empty() || owner.is_empty() {
            return;
        }
        self.open_home_activity(work);
        owner.clone_into(&mut self.persona);
        let to = Destination {
            person: owner.into(),
            delivery: Some(reference.into()),
        };
        if let Some(draft) = self.live_composer.address(work, to) {
            title.clone_into(&mut draft.delivery_title);
            self.live_board.show_message(work);
        }
    }

    pub(super) fn reply_in_live(&mut self, person: &str, reference: &str, quote: &str) {
        let to = self
            .live_composer
            .activities
            .get(&self.work)
            .filter(|activity| activity.selected.person == person)
            .map_or_else(
                || Destination::conversation(person),
                |activity| activity.selected.clone(),
            );
        if let Some(draft) = self.live_composer.address(&self.work, to) {
            draft.input.reply = Some((reference.to_owned(), excerpt(quote, 180)));
            self.live_board.show_message(&self.work);
        }
    }

    pub(super) fn live_composer(&mut self, ui: &mut Ui) {
        self.compose_for_work(ui, &self.work.clone());
    }

    fn compose_for_work(&mut self, ui: &mut Ui, work: &str) {
        if work.is_empty() {
            return;
        }
        let open_activity = self.records("work").iter()
            .any(|row| row["body"]["id"] == work && row["body"]["phase"] == "open");
        let members: Vec<_> = self
            .records("participation")
            .iter()
            .filter(|row| row["body"]["work"] == work)
            .filter_map(|row| {
                let body = &row["body"];
                let id = body["persona"].as_str()?;
                Some(Recipient {
                    id: id.to_owned(),
                    name: self.label(id).to_owned(),
                    state: super::dialogs::RecipientState::read(row, open_activity),
                })
            })
            .collect();
        let can_invite = open_activity
            && self.records("personas").iter().any(|row| {
                let body = &row["body"];
                let id = s(body, "id");
                !id.is_empty()
                    && s(body, "lifecycle") != "retired"
                    && body["retired"] != true
                    && !self.records("participation").iter().any(|part| {
                        let p = &part["body"];
                        p["work"] == work
                            && p["persona"] == id
                            && p["declined"] != true
                            && !p["departure"].is_string()
                            && !p["departure"].is_object()
                            && !p["closed_by_activity"].is_string()
                    })
            });
        let sigil_specs: BTreeMap<String, design::PersonaSigilSpec> = members
            .iter()
            .map(|m| (m.id.clone(), self.persona_sigil_spec(&m.id, Some(work))))
            .collect();
        let activity = self
            .live_composer
            .activities
            .entry(work.to_owned())
            .or_default();
        for draft in activity.drafts.values_mut() {
            draft.picker.poll(&mut draft.input.files);
        }
        if activity.selected.person.is_empty() {
            if let Some(person) = members
                .iter()
                .find(|person| person.id == self.persona)
                .or(members.first())
            {
                activity.selected.person.clone_from(&person.id);
            }
        }
        let p = theme::palette(ui);
        let operator = self.operator.trim();
        let mut receipt = None;
        let mut open_package = None;
        let mut invite = false;
        let mut review_choice = None;
        let can_review = self.dialog.is_none() && !self.busy;
        let frame_resp = egui::Frame::new()
            .fill(p.panel)
            .stroke(egui::Stroke::new(1.0_f32, p.border))
            .corner_radius(9)
            .shadow(p.shadow())
            .inner_margin(egui::Margin::symmetric(12, 9))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                let width = ui.available_width();
                if let Some(reference) = &activity.selected.delivery {
                    let title = activity.drafts.get(&activity.selected)
                        .map_or("", |draft| draft.delivery_title.as_str());
                    let mut conversation = false;
                    ui.allocate_ui_with_layout(egui::vec2(width, 22.0_f32), egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        conversation = ui.small_button("Conversation")
                            .on_hover_text("Return to the regular conversation and keep this feedback draft.")
                            .clicked();
                        ui.allocate_ui_with_layout(egui::vec2(ui.available_width().max(1.0_f32), 22.0_f32), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                    if feedback_link(ui, title, reference, 2).clicked() {
                                open_package = Some(reference.clone());
                            }
                        });
                    });
                    if conversation {
                        activity.select(Destination::conversation(&activity.selected.person));
                    }
                }
                let bound = activity.selected.delivery.is_some();
                let multi_peer = members.len() > 1;
                let use_recipient_chips = !bound && multi_peer && members.len() <= 6;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 4.0_f32);
                    if width >= 245.0_f32 {
                        theme::glyph(ui, Icon::Conversation, p.accent);
                    }
                    if bound {
                        ui.label(design::semibold("To", 13.5_f32).color(p.text));
                    } else if members.is_empty() || width >= 330.0_f32 {
                        ui.label(design::semibold(excerpt(operator, 28), 13.5_f32).color(p.text))
                            .on_hover_text(format!("Writing as {operator}"));
                        if members.is_empty() {
                            return;
                        }
                        ui.add_space(4.0_f32);
                        ui.label(RichText::new("To").small().color(p.muted));
                    } else {
                        ui.label(
                            design::semibold(
                                if width >= 177.0_f32 { "Message to" } else { "To" },
                                13.5_f32,
                            )
                            .color(p.text),
                        );
                    }
                    let selected = members
                        .iter()
                        .find(|person| person.id == activity.selected.person);
                    if !use_recipient_chips {
                        if let Some(person) = selected {
                            if let Some(spec) = sigil_specs.get(&person.id) {
                                let (sig_rect, _) = ui.allocate_exact_size(
                                    egui::Vec2::splat(22.0_f32),
                                    egui::Sense::hover(),
                                );
                                design::persona_sigil(
                                    ui,
                                    sig_rect,
                                    &person.name,
                                    persona_color(&person.id),
                                    spec,
                                );
                            }
                        }
                    }
                    if let Some(person) = selected.filter(|_| bound || members.len() == 1) {
                        ui.add(
                            egui::Label::new(
                                design::semibold(&person.name, 13.5_f32)
                                    .color(p.ink(persona_color(&person.id))),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&person.id);
                    } else if bound {
                        ui.weak("Issuer unavailable");
                    } else if use_recipient_chips {
                        let mut picked_to: Option<Destination> = None;
                        for person in &members {
                            let to = Destination::conversation(&person.id);
                            let is_sel = activity.selected == to;
                            let hue = persona_color(&person.id);
                            let draft_status =
                                activity.drafts.get(&to).and_then(Draft::status);
                            let fill = if is_sel { p.wash(hue) } else { p.field };
                            let ink = if is_sel { p.ink_on(hue, fill) } else { p.muted };
                            let stroke = if is_sel {
                                egui::Stroke::new(1.0_f32, p.border_for(hue))
                            } else {
                                egui::Stroke::new(0.75_f32, p.hairline)
                            };
                            let rt = if is_sel {
                                design::semibold(excerpt(&person.name, 16), 11.0_f32)
                            } else {
                                design::medium(excerpt(&person.name, 16), 11.0_f32)
                            }
                            .color(ink);
                            let g = egui::WidgetText::from(rt).into_galley(
                                ui,
                                Some(egui::TextWrapMode::Extend),
                                f32::INFINITY,
                                egui::TextStyle::Small,
                            );
                            let has_spec = sigil_specs.contains_key(&person.id);
                            let sig_slot = if has_spec { 19.0_f32 } else { 0.0_f32 };
                            let dot_slot = if draft_status.is_some() { 9.0_f32 } else { 0.0_f32 };
                            let chip_w = 14.0_f32 + sig_slot + g.size().x.ceil() + dot_slot;
                            let (cr, cresp) = ui.allocate_exact_size(
                                egui::vec2(chip_w, 22.0_f32),
                                egui::Sense::click(),
                            );
                            if ui.is_rect_visible(cr) {
                                let hovered = cresp.hovered();
                                let draw_fill = if !is_sel && hovered {
                                    p.panel.lerp_to_gamma(p.hover, 0.72_f32)
                                } else {
                                    fill
                                };
                                let draw_stroke = if !is_sel && hovered {
                                    egui::Stroke::new(0.85_f32, p.border_for(hue))
                                } else {
                                    stroke
                                };
                                ui.painter().rect(
                                    cr,
                                    egui::CornerRadius::same(11),
                                    draw_fill,
                                    draw_stroke,
                                    egui::StrokeKind::Inside,
                                );
                                let mut cx = cr.left() + 6.0_f32;
                                if let Some(spec) = sigil_specs.get(&person.id) {
                                    let sig_r = egui::Rect::from_center_size(
                                        egui::pos2(cx + 7.0_f32, cr.center().y),
                                        egui::Vec2::splat(14.0_f32),
                                    );
                                    design::persona_sigil(ui, sig_r, &person.name, hue, spec);
                                    cx += sig_slot;
                                }
                                ui.painter().galley(
                                    egui::pos2(cx, cr.center().y - g.size().y * 0.5_f32),
                                    g,
                                    ink,
                                );
                                if let Some(st) = draft_status {
                                    let dot_col = if st == "send unconfirmed" {
                                        p.coral
                                    } else {
                                        p.amber
                                    };
                                    ui.painter().circle_filled(
                                        egui::pos2(cr.right() - 7.0_f32, cr.center().y),
                                        2.5_f32,
                                        p.ink_on(dot_col, draw_fill),
                                    );
                                }
                            }
                            let tip = match draft_status {
                                Some(st) => format!(
                                    "Addressed to {} ({}) · {st}",
                                    person.name, person.id
                                ),
                                None => format!("Addressed to {} ({})", person.name, person.id),
                            };
                            if cresp
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(tip)
                                .clicked()
                            {
                                picked_to = Some(to);
                            }
                        }
                        if let Some(to) = picked_to {
                            activity.select(to);
                        }
                    } else {
                        let combo_w = (width * 0.30_f32)
                            .clamp(130.0_f32, 220.0_f32)
                            .min(width.max(96.0_f32));
                        egui::ComboBox::from_id_salt(("message-to", work))
                            .width(combo_w)
                            .truncate()
                            .selected_text(
                                selected
                                    .map_or("Choose a recipient", |person| person.name.as_str()),
                            )
                            .show_ui(ui, |ui| {
                                ui.set_max_width(width.min(320.0_f32));
                                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                                for person in &members {
                                    let to = Destination::conversation(&person.id);
                                    let label = activity
                                        .drafts
                                        .get(&to)
                                        .and_then(Draft::status)
                                        .map(|status| format!("{} · {status}", person.name));
                                    let chosen = ui
                                        .horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                                            if let Some(spec) = sigil_specs.get(&person.id) {
                                                let (sig_r, _) = ui.allocate_exact_size(
                                                    egui::Vec2::splat(16.0_f32),
                                                    egui::Sense::hover(),
                                                );
                                                design::persona_sigil(
                                                    ui,
                                                    sig_r,
                                                    &person.name,
                                                    persona_color(&person.id),
                                                    spec,
                                                );
                                            }
                                            ui.selectable_label(
                                                activity.selected == to,
                                                label.as_deref().unwrap_or(&person.name),
                                            )
                                            .on_hover_text(format!(
                                                "Addressed to {} ({})",
                                                person.name, person.id
                                            ))
                                            .clicked()
                                        })
                                        .inner;
                                    if chosen {
                                        activity.select(to);
                                        ui.close();
                                    }
                                }
                            });
                    }
                    let selected = members
                        .iter()
                        .find(|person| person.id == activity.selected.person);
                    if let Some(person) = selected {
                        let draft = activity.drafts.entry(activity.selected.clone()).or_default();
                        ui.push_id(("attach-to", work, &person.id, &activity.selected.delivery), |ui| {
                            draft.picker.button(ui, draft.input.files.len())
                        });
                    }
                    if !bound {
                        activity.feedback_drafts(ui);
                        if !members.is_empty() && can_invite {
                            if ui
                                .add_enabled(
                                    !self.busy && self.dialog.is_none(),
                                    egui::Button::new("Invite a persona…").small(),
                                )
                                .on_hover_text("Invite another studio persona into this activity")
                                .clicked()
                            {
                                invite = true;
                            }
                        }
                    }
                    if let Some(draft) = activity.drafts.get(&activity.selected) {
                        if draft.pending.is_some() {
                            design::inline_calm_spinner(ui, 13.0_f32, p.accent);
                            ui.small("Saving…");
                        } else if let Some(event) = draft.saved_event {
                            if ui
                                .link(RichText::new(format!("Saved · event {event}")).small())
                                .on_hover_text("Open the message receipt")
                                .clicked()
                            {
                                receipt = Some(event);
                            }
                        }
                    }
                });
                if let Some(state) = members
                    .iter()
                    .find(|person| person.id == activity.selected.person)
                    .and_then(|person| person.state.as_ref())
                {
                    ui.add_space(2.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        review_choice = state.show(ui, can_review);
                    });
                }
                if members.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.weak("This activity has no participants.");
                        if can_invite {
                            invite = ui
                                .add_enabled(
                                    !self.busy && self.dialog.is_none(),
                                    egui::Button::new("Invite a persona…").small(),
                                )
                                .on_hover_text("Invite a studio persona into this activity")
                                .clicked();
                        }
                    });
                    return None;
                }
                let person = members
                    .iter()
                    .find(|person| person.id == activity.selected.person)?;
                if operator.is_empty() {
                    let palette_shortcut =
                        egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::K);
                    ui.weak(format!(
                        "Open a named window from the command palette ({} → Operator desk…) to send.",
                        ui.ctx().format_shortcut(&palette_shortcut)
                    ));
                }
                if multi_peer && !bound {
                    ui.add_space(2.0_f32);
                    ui.label(
                        RichText::new(format!("Addressed to {}", person.name))
                            .size(10.5_f32)
                            .color(p.muted),
                    );
                }
                ui.add_space(4.0_f32);
                let draft = activity.drafts.entry(activity.selected.clone()).or_default();
                draft.editor(ui, work, &activity.selected, person, operator, multi_peer)
            });
        let dock_rect = frame_resp.response.rect;
        let selected_tone = members
            .iter()
            .find(|pr| pr.id == activity.selected.person)
            .map(|pr| persona_color(&pr.id))
            .or(Some(p.accent));
        design::specimen_card_chrome(ui.painter(), dock_rect, 9.0_f32, selected_tone, p, p.dark);
        let sent = frame_resp.inner;
        if let Some(choice) = review_choice {
            self.review_continuation(choice);
        }
        if let Some(reference) = open_package {
            self.open_home_delivery(&reference, work);
        }
        if let Some(event) = receipt {
            self.open_message_receipt(ui.ctx(), event);
        }
        if invite {
            self.select_activity(work);
            self.dialog = Some(self.participation_dialog(super::dialogs::Action::Invite));
        }
        let Some(attempt) = sent else {
            return;
        };
        let (root, tx, ctx) = (self.root.clone(), self.tx.clone(), ui.ctx().clone());
        std::thread::spawn(move || {
            let work = attempt.work;
            let destination = attempt.destination;
            let command = Command::Message {
                work: work.clone(),
                persona: destination.person.clone(),
                delivery: destination.delivery.clone(),
                reply_to: attempt.message.parent().map(str::to_owned),
                text: attempt.message.text,
                files: InputFiles::from(attempt.message.files),
            };
            let event = operator_call(&root, &attempt.operator, command, Some(&attempt.request)).and_then(|receipt| {
                if receipt["delivery"].as_str() != destination.delivery.as_deref() {
                    return Err("The workspace did not confirm this package reference. Retry to check this submission.".into());
                }
                receipt["event"].as_i64().filter(|event| *event > 0)
                    .ok_or_else(|| "The workspace returned no message event. Retry to check this submission.".to_owned())
            });
            let _ = tx.send(Update::LiveMessage(SubmissionResult {
                work,
                destination,
                request: attempt.request,
                event,
            }));
            ctx.request_repaint();
        });
    }
}
