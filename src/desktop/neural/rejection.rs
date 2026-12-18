//! Follow an unadopted response without putting the activity back to work.
mod inputs;
mod resources;
use super::*;
use std::borrow::Cow;

fn hover_str(resp: egui::Response, text: &str) -> egui::Response {
    resp.on_hover_ui(|ui| {
        ui.set_max_width(ui.spacing().tooltip_width);
        ui.add(egui::Label::new(text));
    })
}

#[derive(Clone)]
struct Target {
    seq: i64,
    work: String,
    call: String,
    source: String,
}

struct TargetLabels {
    return_label: String,
    subtitle: String,
    loading_label: String,
    received_notice_label: String,
    no_full_notice_label: String,
}

impl TargetLabels {
    fn for_seq(seq: i64) -> Self {
        Self {
            return_label: format!("← Response at #{seq}"),
            subtitle: format!("Event #{seq}"),
            loading_label: format!("Loading response record for event #{seq}…"),
            received_notice_label: format!("Received notice #{seq}"),
            no_full_notice_label: format!("No full notice #{seq} in its inbox"),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Response,
    Input,
    Following,
}

struct CachedChoiceHeader {
    status_title: String,
    next_label: String,
}

impl CachedChoiceHeader {
    fn from_row(row: &Value) -> Self {
        Self {
            status_title: title(row["status"].as_str().unwrap_or("judgment_unavailable")),
            next_label: format!(
                "Next: {}",
                row["continuation"].as_str().unwrap_or("unavailable")
            ),
        }
    }
}

struct CachedCitedRow {
    reference: String,
    brief: Option<String>,
    observation: &'static str,
}

struct CachedSelectedRow {
    path: Option<String>,
    reference: String,
    brief: Option<String>,
    detail: String,
    end_exclusive: bool,
}

struct CachedFollowingRow {
    choice_header: Option<CachedChoiceHeader>,
    inspect_label: Option<String>,
}

struct LoadedReport {
    raw: Value,
    response_json: Option<String>,
    proposed_header: Option<CachedChoiceHeader>,
    cited_rows: Option<Vec<CachedCitedRow>>,
    inbox_heading: String,
    selected_heading: Option<String>,
    selected_rows: Option<Vec<CachedSelectedRow>>,
    following_count: Option<usize>,
    following_rows: Vec<CachedFollowingRow>,
}

impl LoadedReport {
    fn from_value(raw: Value, response_json: Option<String>) -> Self {
        let proposed_header = raw["proposed"]
            .is_object()
            .then(|| CachedChoiceHeader::from_row(&raw["proposed"]));
        let cited_rows = raw["cited_for_character"].as_array().map(|rows| {
            rows.iter()
                .map(|row| {
                    let reference = s(row, "reference");
                    let brief = match brief_address(reference) {
                        Cow::Borrowed(_) => None,
                        Cow::Owned(s) => Some(s),
                    };
                    let observation = match s(row, "observation") {
                        "previous_choice" => "Previous choice",
                        "record" => "Supplied record",
                        "incoming_event" => "Incoming event",
                        "recalled_pair" => "Recalled pair",
                        "action_with_return" => "Action with its return",
                        "weather_refresh" | "refresh" => "Carried with weather refresh",
                        _ if row["in_previous_judgment"] == true => {
                            "Earlier citation · no observation here"
                        }
                        _ => "Not supplied as an observation",
                    };
                    CachedCitedRow {
                        reference: reference.to_owned(),
                        brief,
                        observation,
                    }
                })
                .collect()
        });
        let inbox_heading = match raw["incoming_count"].as_u64() {
            Some(1) => "In this input · 1 inbox entry".to_owned(),
            Some(n) => format!("In this input · {n} inbox entries"),
            None => "In this input · unknown inbox entries".to_owned(),
        };
        let (selected_heading, selected_rows) = match raw["selected"].as_array() {
            Some(rows) => {
                let heading = format!("Selected resources: {}", rows.len());
                let cached = rows
                    .iter()
                    .map(|row| {
                        let reference = s(row, "reference");
                        let path = row["path"].as_str().map(str::to_owned);
                        let brief = if path.is_none() {
                            match brief_address(reference) {
                                Cow::Borrowed(_) => None,
                                Cow::Owned(s) => Some(s),
                            }
                        } else {
                            None
                        };
                        let (detail, end_exclusive) = if let (Some(a), Some(b), Some(n)) = (
                            row["range"][0].as_u64(),
                            row["range"][1].as_u64(),
                            row["bytes"].as_u64(),
                        ) {
                            let form = title(s(row, "form"));
                            if a == 0 && b == n {
                                (format!("{form} · all {n} bytes"), false)
                            } else {
                                (format!("{form} · bytes {a}–{b} of {n}"), true)
                            }
                        } else {
                            let text = match s(row, "form") {
                                "binary_metadata" => "Binary file · metadata only",
                                "recovery_metadata" => "Withheld in context recovery",
                                "pointer" => "Pointer to another input slot",
                                "record" => "Record",
                                _ => "Other supplied view",
                            };
                            (text.to_owned(), false)
                        };
                        CachedSelectedRow {
                            path,
                            reference: reference.to_owned(),
                            brief,
                            detail,
                            end_exclusive,
                        }
                    })
                    .collect();
                (Some(heading), Some(cached))
            }
            None => (None, None),
        };
        let following_raw = raw["following"].as_array();
        let following_count = following_raw.map(Vec::len);
        let following_rows = following_raw
            .map(|rows| {
                rows.iter()
                    .map(|row| {
                        if row["unavailable"].is_string() {
                            CachedFollowingRow {
                                choice_header: None,
                                inspect_label: None,
                            }
                        } else {
                            CachedFollowingRow {
                                choice_header: Some(CachedChoiceHeader::from_row(&row["choice"])),
                                inspect_label: row["notice_event"]
                                    .as_i64()
                                    .map(|n| format!("Inspect rejection #{n} →")),
                            }
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            raw,
            response_json,
            proposed_header,
            cited_rows,
            inbox_heading,
            selected_heading,
            selected_rows,
            following_count,
            following_rows,
        }
    }
}

type Report = Result<LoadedReport, String>;
pub(super) struct Reader {
    target: Target,
    labels: TargetLabels,
    back: Vec<(Target, Page, TargetLabels)>,
    page: Page,
    away: Option<(String, Option<Tool>)>,
    pending: Option<mpsc::Receiver<Report>>,
    report: Option<Report>,
    heading_gen: Option<u64>,
    heading: String,
    open_after_check: Option<(String, String)>,
    input_changed: bool,
}

enum Action {
    Read(String),
    LaterInput(String, String),
    Follow(Target),
    Journal(String),
    Back,
    Refresh,
}

fn panel_card(ui: &mut Ui, accent: Option<Color32>, body: impl FnOnce(&mut Ui)) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let resp = egui::Frame::new()
        .fill(p.panel)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(8)
        .inner_margin(egui::Margin::symmetric(12, 10))
        .shadow(p.shadow())
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            body(ui);
        });
    design::specimen_card_chrome(ui.painter(), resp.response.rect, 8.0_f32, accent, p, dark);
}

fn muted_note(ui: &mut Ui, text: &str) {
    let p = theme::palette(ui);
    ui.add(
        egui::Label::new(RichText::new(text).size(12.0_f32).color(p.muted)).wrap(),
    );
}

impl Reader {
    pub(super) fn return_from_away(&mut self) {
        self.away = None;
    }
    fn load(&mut self, ctx: &egui::Context, root: &std::path::Path) {
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        self.report = None;
        self.heading_gen = None;
        self.heading.clear();
        self.open_after_check = None;
        self.input_changed = false;
        let (ctx, root, t) = (ctx.clone(), root.to_owned(), self.target.clone());
        std::thread::spawn(move || {
            let result = data::open(&root)
                .and_then(|db| {
                    let r = ai_personas::neural::live::rejected_decision(&db, t.seq)?;
                    let response_json = r["records"]["response"]
                        .as_str()
                        .and_then(|h| h.strip_prefix("object:"))
                        .and_then(|digest| ai_personas::neural::store::bytes(&db, digest).ok())
                        .and_then(|bytes| {
                            if let Ok(parsed) = serde_json::from_slice::<Value>(&bytes) {
                                serde_json::to_string_pretty(&parsed).ok()
                            } else {
                                String::from_utf8(bytes).ok()
                            }
                        })
                        .or_else(|| {
                            r["proposed"]
                                .is_object()
                                .then(|| serde_json::to_string_pretty(&r["proposed"]).ok())
                                .flatten()
                        });
                    Ok((r, response_json))
                })
                .map_err(|e| e.to_string())
                .and_then(|(r, response_json)| {
                    if r["source"] != t.source || r["invocation"] != t.call || r["work"] != t.work {
                        Err("The recorded notice changed. Reopen it from the timeline.".into())
                    } else {
                        Ok(LoadedReport::from_value(r, response_json))
                    }
                });
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }
    fn poll(&mut self) -> Option<Action> {
        let rx = self.pending.as_ref()?;
        self.report = match rx.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Disconnected) => Some(Err("Decision reader stopped".into())),
            Err(mpsc::TryRecvError::Empty) => return None,
        };
        self.pending = None;
        self.heading_gen = None;
        self.heading.clear();
        let (call, input) = self.open_after_check.take()?;
        let report = &self.report.as_ref()?.as_ref().ok()?.raw;
        if report["following"]
            .as_array()?
            .iter()
            .any(|r| r["invocation"] == call && r["input"] == input)
        {
            Some(Action::Read(input))
        } else {
            self.input_changed = true;
            None
        }
    }
    fn draw(&self, ui: &mut Ui, app: &App, page: &mut Page) -> Option<Action> {
        let seq = self.target.seq;
        let p = theme::palette(ui);
        let mut action = None;
        if let Some((_, _, back_labels)) = self.back.last() {
            if theme::ghost_btn(ui, &back_labels.return_label).clicked() {
                return Some(Action::Back);
            }
            ui.add_space(4.0_f32);
        }
        let Some(result) = &self.report else {
            ui.add_space(6.0_f32);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0_f32;
                design::inline_calm_spinner(ui, 14.0_f32, p.accent);
                ui.label(
                    RichText::new(&self.labels.loading_label)
                        .size(theme::SMALL_TEXT)
                        .color(p.muted),
                );
            });
            return None;
        };
        let loaded = match result {
            Ok(loaded) => loaded,
            Err(e) => {
                let mut refresh = false;
                design::state_card(
                    ui,
                    design::StateKind::Error,
                    "Response record unavailable",
                    e,
                    |ui| {
                        if theme::tinted_btn(ui, "Check records again", theme::ACCENT).clicked() {
                            refresh = true;
                        }
                    },
                );
                return refresh.then_some(Action::Refresh);
            }
        };
        let r = &loaded.raw;
        let following_count = loaded.following_count;
        design::segmented_tabs(
            ui,
            ("refusal-tabs", seq),
            page,
            &[
                (Page::Response, "Proposal", None),
                (Page::Input, "Input & citations", None),
                (Page::Following, "What followed", following_count),
            ],
            None,
        );
        ui.add_space(8.0_f32);
        egui::ScrollArea::vertical()
            .id_salt(("refusal-page", seq, *page as u8))
            .auto_shrink([false, false])
            .show(ui, |ui| match *page {
                Page::Response => {
                    let p = theme::palette(ui);
                    let dark = ui.visuals().dark_mode;
                    let wash = p.wash(theme::CORAL);
                    let border = p.border_for(theme::CORAL);
                    let label_ink = p.ink_on(theme::CORAL, wash);
                    let reason_resp = egui::Frame::new()
                        .fill(wash)
                        .stroke(Stroke::new(1.0_f32, border))
                        .corner_radius(8)
                        .inner_margin(egui::Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(design::caption("Runtime’s reason", label_ink));
                            ui.add_space(3.0_f32);
                            let reason = s(r, "reason");
                            if !reason.trim().is_empty() {
                                document::message_markdown(ui, reason);
                            }
                        })
                        .response;
                    design::specimen_card_chrome(
                        ui.painter(),
                        reason_resp.rect,
                        8.0_f32,
                        Some(theme::CORAL),
                        p,
                        dark,
                    );
                    ui.add_space(8.0_f32);
                    panel_card(ui, None, |ui| {
                        eyebrow(ui, "Proposed · not applied");
                        ui.add_space(3.0_f32);
                        egui::Frame::new()
                            .fill(p.field)
                            .stroke(Stroke::new(0.85_f32, p.border_for(theme::CORAL)))
                            .corner_radius(6)
                            .inner_margin(egui::Margin::symmetric(9, 6))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    design::semibold(
                                        "All-or-Nothing Stage-Crew Gate · effects_adopted = false",
                                        12.0_f32,
                                    )
                                    .color(p.ink(theme::CORAL)),
                                );
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(
                                            "Zero state mutations, zero outbox dispatches, and zero synthetic \"no-change\" fallback were applied.",
                                        )
                                        .size(11.5_f32)
                                        .color(p.muted),
                                    )
                                    .wrap(),
                                );
                            });
                        ui.add_space(4.0_f32);
                        if let Some(header) = &loaded.proposed_header {
                            choices(ui, &r["proposed"], header, true, s(r, "invocation"));
                            if r["proposed"]["named_invocation"] != r["invocation"] {
                                ui.add_space(4.0_f32);
                                muted_note(
                                    ui,
                                    "The response does not name the call identified by its provider receipt.",
                                );
                            }
                        } else {
                            ui.label("No unambiguous response object. Inspect the original bytes below.");
                        }
                        if let Some(pretty) = &loaded.response_json {
                            ui.add_space(6.0_f32);
                            egui::CollapsingHeader::new("Formatted JSON")
                                .id_salt(("refusal-response-json", seq, s(r, "invocation")))
                                .show(ui, |ui| {
                                    document::code(ui, pretty, "json");
                                });
                        }
                        ui.add_space(6.0_f32);
                        design::divider_h(ui);
                        ui.add_space(6.0_f32);
                        ui.horizontal_wrapped(|ui| {
                            for (label, key) in [
                                ("Original response ↗", "response"),
                                ("Provider receipt ↗", "receipt"),
                            ] {
                                if ui.link(label).clicked() {
                                    action = Some(Action::Read(s(&r["records"], key).into()));
                                }
                            }
                            if ui.link("Notice body ↗").clicked() {
                                action = Some(Action::Read(s(r, "source").into()));
                            }
                        });
                    });
                }
                Page::Input => {
                    panel_card(ui, None, |ui| {
                        eyebrow(ui, "Experiences cited for character maintenance");
                        ui.add_space(2.0_f32);
                        if let Some(rows) = &loaded.cited_rows {
                            if rows.is_empty() {
                                ui.weak("The response cited none.");
                            }
                            for row in rows {
                                ui.horizontal_wrapped(|ui| {
                                    let brief = row.brief.as_deref().unwrap_or(&row.reference);
                                    hover_str(ui.code(brief), &row.reference);
                                    ui.label(row.observation);
                                });
                            }
                        } else {
                            ui.weak("No citation list in the response.");
                        }
                    });
                    ui.add_space(8.0_f32);
                    panel_card(ui, None, |ui| {
                        ui.label(design::semibold(&loaded.inbox_heading, 14.0_f32).color(p.text));
                        ui.add_space(3.0_f32);
                        if let (Some(heading), Some(rows)) =
                            (&loaded.selected_heading, &loaded.selected_rows)
                        {
                            ui.label(heading);
                            for row in rows {
                                ui.horizontal_wrapped(|ui| {
                                    if let Some(path) = &row.path {
                                        hover_str(
                                            ui.label(
                                                design::mono_bold(path, 13.0_f32).color(p.text),
                                            ),
                                            &row.reference,
                                        );
                                    } else {
                                        let brief = row.brief.as_deref().unwrap_or(&row.reference);
                                        hover_str(ui.code(brief), &row.reference);
                                    }
                                    if row.end_exclusive {
                                        hover_str(ui.weak(&row.detail), "End exclusive");
                                    } else {
                                        ui.weak(&row.detail);
                                    }
                                });
                            }
                        } else {
                            ui.weak("Selection register unavailable.");
                        }
                        inputs::roster(ui, app, r);
                        ui.add_space(6.0_f32);
                        muted_note(
                            ui,
                            "An event address in a note, or a file named by that event, is not the event itself.",
                        );
                        ui.add_space(4.0_f32);
                        if ui.link("Open frozen input ↗").clicked() {
                            action = Some(Action::Read(s(&r["records"], "input").into()));
                        }
                    });
                }
                Page::Following => {
                    muted_note(
                        ui,
                        "Later responses from this persona in this activity, through the next accepted choice. Receipt means the full notice appeared in that input’s inbox.",
                    );
                    if self.input_changed {
                        ui.add_space(6.0_f32);
                        let p = theme::palette(ui);
                        let wash = p.wash(theme::ACCENT);
                        egui::Frame::new()
                            .fill(wash)
                            .stroke(Stroke::new(0.85_f32, p.border_for(theme::ACCENT)))
                            .corner_radius(6)
                            .inner_margin(egui::Margin::symmetric(10, 7))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(
                                            "The later input could not be verified again. Nothing was opened.",
                                        )
                                        .size(theme::SMALL_TEXT)
                                        .color(p.ink_on(theme::ACCENT, wash)),
                                    )
                                    .wrap(),
                                );
                            });
                    }
                    let raw_following = r["following"]
                        .as_array()
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    for (row, cached) in raw_following.iter().zip(loaded.following_rows.iter()) {
                        ui.add_space(8.0_f32);
                        if let Some(gap) = row["unavailable"].as_str() {
                            panel_card(ui, None, |ui| {
                                ui.label(
                                    design::semibold("Later response unavailable", 14.0_f32)
                                        .color(p.text),
                                );
                                muted_note(ui, gap);
                            });
                            continue;
                        }
                        let accepted = row["state"] == "accepted";
                        let card_tone = if accepted { TEAL } else { theme::CORAL };
                        panel_card(ui, Some(card_tone), |ui| {
                            let p = theme::palette(ui);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                design::pill_tag(
                                    ui,
                                    if accepted {
                                        "Accepted choice"
                                    } else {
                                        "Rejected again"
                                    },
                                    card_tone,
                                    false,
                                    true,
                                );
                                ui.label(
                                    RichText::new(if row["received_notice"] == true {
                                        &self.labels.received_notice_label
                                    } else {
                                        &self.labels.no_full_notice_label
                                    })
                                    .size(theme::SMALL_TEXT)
                                    .color(p.muted),
                                );
                            });
                            ui.add_space(4.0_f32);
                            if let Some(header) = &cached.choice_header {
                                choices(ui, &row["choice"], header, false, s(row, "invocation"));
                            }
                            ui.add_space(4.0_f32);
                            if let (Some(n), Some(inspect_label)) =
                                (row["notice_event"].as_i64(), &cached.inspect_label)
                            {
                                if ui.link(inspect_label).clicked() {
                                    action = Some(Action::Follow(Target {
                                        seq: n,
                                        work: self.target.work.clone(),
                                        call: s(row, "invocation").into(),
                                        source: s(row, "notice_source").into(),
                                    }));
                                }
                            } else if let Some(choice) = row["decision"].as_str() {
                                if ui.link("Read accepted choice →").clicked() {
                                    action = Some(Action::Journal(choice.into()));
                                }
                            }
                            if inputs::show(ui, row, seq) {
                                action = Some(Action::LaterInput(
                                    s(row, "invocation").into(),
                                    s(row, "input").into(),
                                ));
                            }
                        });
                    }
                    if following_count == Some(0) {
                        ui.add_space(8.0_f32);
                        panel_card(ui, None, |ui| {
                            ui.label(
                                "No later accepted or rejected response recorded for this participation.",
                            );
                        });
                    }
                    ui.add_space(8.0_f32);
                    muted_note(
                        ui,
                        "Acceptance applies to that later choice, not to the refused proposal. It does not establish that a tool succeeded.",
                    );
                    ui.add_space(6.0_f32);
                    if theme::ghost_btn(ui, "Refresh later responses").clicked() {
                        action = Some(Action::Refresh);
                    }
                }
            });
        action
    }
}

fn choices(
    ui: &mut Ui,
    row: &Value,
    header: &CachedChoiceHeader,
    detail: bool,
    invocation: &str,
) {
    let p = theme::palette(ui);
    ui.horizontal_wrapped(|ui| {
        ui.label(design::semibold(&header.status_title, 14.0_f32).color(p.text));
        ui.label(&header.next_label);
    });
    if let Some(ops) = row["operations"].as_array() {
        if ops.is_empty() {
            ui.weak("No operations listed");
        } else {
            ui.horizontal_wrapped(|ui| {
                for op in ops {
                    hover_str(
                        ui.code(op["tool"].as_str().unwrap_or("(unnamed tool)")),
                        s(op, "id"),
                    );
                }
            });
        }
    } else {
        ui.weak("Operation list unavailable");
    }
    resources::show(ui, row, invocation);
    if detail {
        if let Some(text) = row["next_step"].as_str().filter(|t| !t.trim().is_empty()) {
            ui.add_space(4.);
            document::message_markdown(ui, text);
        }
    }
}

fn brief_address(reference: &str) -> Cow<'_, str> {
    if reference.len() <= 42 {
        return Cow::Borrowed(reference);
    }
    let prefix_end = reference
        .char_indices()
        .nth(26)
        .map_or(reference.len(), |(i, _)| i);
    let suffix_start = reference
        .char_indices()
        .rev()
        .nth(5)
        .map_or(0, |(i, _)| i);
    let mut out =
        String::with_capacity(prefix_end + '…'.len_utf8() + (reference.len() - suffix_start));
    out.push_str(&reference[..prefix_end]);
    out.push('…');
    out.push_str(&reference[suffix_start..]);
    Cow::Owned(out)
}

fn address(ui: &mut Ui, reference: &str) {
    let brief = brief_address(reference);
    hover_str(ui.code(brief.as_ref()), reference);
}

impl App {
    pub(super) fn open_rejection(&mut self, ctx: &egui::Context, seq: i64) {
        let Ok(i) = self
            .events
            .binary_search_by_key(&seq, |e| e["event"].as_i64().unwrap_or_default())
        else {
            return;
        };
        let e = &self.events[i];
        let target = Target {
            seq,
            work: s(e, "work").into(),
            call: s(e, "invocation").into(),
            source: format!("object:{}", s(e, "digest")),
        };
        let mut reader = Reader {
            target,
            labels: TargetLabels::for_seq(seq),
            back: vec![],
            page: Page::Response,
            report: None,
            pending: None,
            heading_gen: None,
            heading: String::new(),
            away: None,
            open_after_check: None,
            input_changed: false,
        };
        reader.load(ctx, &self.root);
        self.rejection = Some(reader);
    }
    pub(super) fn rejection_return(&mut self, ui: &mut Ui) {
        let Some(reader) = self.rejection.as_mut() else {
            return;
        };
        let Some((reference, editor)) = &reader.away else {
            return;
        };
        let journal =
            self.tool == Some(Tool::Activity) && self.live_board.holding_choice(reference);
        let record =
            self.tool == Some(Tool::Artifacts) && self.selected_reference == *reference;
        if !(journal || record) || self.work != reader.target.work {
            self.rejection = None;
            return;
        }
        if ui.link(&reader.labels.return_label).clicked() {
            self.tool = *editor;
            if journal {
                self.live_board
                    .show_event(&reader.target.work, reader.target.seq, self.cursor);
            }
            reader.return_from_away();
            reader.load(ui.ctx(), &self.root);
        }
    }
    pub(super) fn rejection_window(&mut self, ctx: &egui::Context) {
        if self.tool.is_none() {
            if let Some(reader) = self.rejection.as_mut().filter(|r| r.away.is_some()) {
                reader.return_from_away();
                reader.load(ctx, &self.root);
            }
        }
        if self.rejection.as_ref().is_none_or(|r| r.away.is_some()) {
            return;
        }
        let mut r = self.rejection.take().unwrap();
        let checked = r.poll();
        let mut open = true;
        if let Some(Ok(loaded)) = &r.report {
            if r.heading_gen != Some(self.home_index.generation) {
                let person = self.label(s(&loaded.raw, "persona"));
                r.heading = format!("{person}’s rejected response");
                r.heading_gen = Some(self.home_index.generation);
            }
        }
        let header_title = if r.heading.is_empty() {
            "Rejected response"
        } else {
            r.heading.as_str()
        };
        let allow_dismiss = !self.workspace_find.open;
        let spec = design::ModalSheetSpec::new("refused-response", "Rejected response")
            .header_title(header_title)
            .subtitle(&r.labels.subtitle)
            .chrome(design::ModalChrome::None)
            .default_size(egui::vec2(600.0_f32, 500.0_f32))
            .min_size(egui::vec2(300.0_f32, 220.0_f32))
            .close_on_scrim(allow_dismiss)
            .close_on_escape(allow_dismiss)
            .show_esc_hint(true);
        let mut page = r.page;
        let action =
            design::modal_sheet(ctx, &mut open, spec, |ui| r.draw(ui, self, &mut page)).flatten();
        r.page = page;
        if !open {
            return;
        }
        match action.or(checked) {
            Some(Action::LaterInput(call, input)) => {
                r.load(ctx, &self.root);
                r.open_after_check = Some((call, input));
            }
            Some(Action::Read(reference)) => {
                r.away = Some((reference.clone(), self.tool));
                self.open_resource(ctx, reference);
            }
            Some(Action::Journal(reference)) => {
                r.away = Some((reference.clone(), self.tool));
                self.open_choice_or_record(ctx, reference);
            }
            Some(Action::Follow(t)) => {
                let next_labels = TargetLabels::for_seq(t.seq);
                let prev_target = std::mem::replace(&mut r.target, t);
                let prev_labels = std::mem::replace(&mut r.labels, next_labels);
                r.back.push((prev_target, r.page, prev_labels));
                r.page = Page::Response;
                r.load(ctx, &self.root);
            }
            Some(Action::Back) => {
                if let Some((t, p, labels)) = r.back.pop() {
                    r.target = t;
                    r.page = p;
                    r.labels = labels;
                    r.load(ctx, &self.root);
                }
            }
            Some(Action::Refresh) => r.load(ctx, &self.root),
            None => (),
        }
        self.rejection = Some(r);
    }
}
