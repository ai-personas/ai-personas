//! Follow an issued brief through its own activity and back to the requester.
use super::*;
use ai_personas::neural::activity_requests::{history, Query};
use std::path::Path;

pub(super) enum Action {
    Inspect(String),
    OpenWork(String),
}

type RequestedActivitiesReport = Result<(Value, Option<Value>), String>;

#[derive(Default)]
pub(super) struct Window {
    work: Option<String>,
    selected: Option<String>,
    list_offset: usize,
    exchange_offset: usize,
    cursor: i64,
    reader: Option<mpsc::Receiver<RequestedActivitiesReport>>,
    report: Option<RequestedActivitiesReport>,
}

const PAGE: usize = 6;

impl Window {
    pub(super) fn open(&mut self, ctx: &egui::Context, root: &Path, work: &str, cursor: i64) {
        self.open_request(ctx, root, work, None, cursor);
    }

    pub(super) fn open_request(
        &mut self,
        ctx: &egui::Context,
        root: &Path,
        work: &str,
        request: Option<&str>,
        cursor: i64,
    ) {
        *self = Self {
            work: Some(work.into()),
            selected: request.map(str::to_owned),
            ..Self::default()
        };
        self.read(ctx, root, cursor);
    }

    fn read(&mut self, ctx: &egui::Context, root: &Path, cursor: i64) {
        let Some(work) = self.work.clone() else {
            return;
        };
        let (list_offset, exchange_offset) = (self.list_offset, self.exchange_offset);
        let requested = self.selected.clone();
        self.cursor = cursor;
        let (tx, rx) = mpsc::channel();
        self.reader = Some(rx);
        let (root, ctx) = (root.to_owned(), ctx.clone());
        std::thread::spawn(move || {
            let result = data::open(&root).and_then(|db| {
                let mut list = history(
                    &db,
                    &work,
                    None,
                    &Query {
                        request: None,
                        offset: list_offset,
                        page_size: PAGE,
                    },
                )?;
                list["tree"] = ai_personas::neural::activity_tree::describe(&db,&work)?;
                let selected = requested
                    .as_deref()
                    .or_else(|| list["items"][0]["request"].as_str());
                let detail = selected
                    .map(|request| {
                        history(
                            &db,
                            &work,
                            None,
                            &Query {
                                request: Some(request.into()),
                                offset: exchange_offset,
                                page_size: PAGE,
                            },
                        )
                    })
                    .transpose()?
                    .and_then(|r| r["items"].as_array()?.first().cloned());
                Ok((list, detail))
            });
            let _ = tx.send(result.map_err(|e| e.to_string()));
            ctx.request_repaint();
        });
    }

    pub(super) fn is_open(&self) -> bool {
        self.work.is_some()
    }

    pub(super) fn work_id(&self) -> Option<&str> {
        self.work.as_deref()
    }

    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        root: &Path,
        status: &Value,
        assets: &[Value],
        cursor: i64,
        sigils: &BTreeMap<String, design::PersonaSigilSpec>,
    ) -> Option<Action> {
        let work = self.work.clone()?;
        if let Some(rx) = &self.reader {
            match rx.try_recv() {
                Ok(result) => {
                    self.report = Some(result);
                    self.reader = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.report = Some(Err("The activity reader stopped".into()));
                    self.reader = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        let p = theme::Palette::new(ctx.style().visuals.dark_mode);
        let viewport = ctx.content_rect().shrink(10.0_f32);
        let bounds = viewport.size().max(egui::vec2(300.0_f32, 220.0_f32));
        let size = egui::vec2(720.0_f32, 590.0_f32).min(bounds);
        let mut visible = true;
        let popup_open_before = egui::Popup::is_any_open(ctx);
        let win_id = egui::Id::new("requested-activities");
        let scrim_id = win_id.with("scrim");
        let scrim_layer = egui::LayerId::new(egui::Order::Foreground, scrim_id);
        let win_layer = egui::LayerId::new(egui::Order::Foreground, win_id);
        let scrim_resp = design::backdrop_scrim(ctx, scrim_id, egui::Order::Foreground);
        ctx.set_sublayer(scrim_layer, win_layer);
        let mut reload = self.reader.is_none() && self.cursor != cursor;
        let mut action = None;
        let win_resp = egui::Window::new("Requested activities")
            .id(win_id)
            .order(egui::Order::Foreground)
            .title_bar(false)
            .collapsible(false)
            .frame(
                egui::Frame::new()
                    .fill(p.panel)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .corner_radius(10)
                    .shadow(p.elevated_shadow())
                    .inner_margin(egui::Margin::symmetric(16, 14)),
            )
            .default_size(size)
            .default_pos(viewport.center() - size * 0.5_f32)
            .min_size(egui::vec2(320.0_f32, 220.0_f32).min(bounds))
            .max_size(bounds)
            .constrain_to(viewport)
            .resizable(true)
            .show(ctx, |ui| {
                // Calm frameless Studio header row with hairline divider.
                let total_badge = self
                    .report
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .map(|(list, _)| list["total"].as_u64().unwrap_or(0));
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        if theme::icon_button(ui, Icon::Close, "Close (Esc)").clicked() {
                            visible = false;
                        }
                        design::paint_keycap(ui, "ESC", p);
                        if theme::ghost_btn(ui, "Refresh").clicked() {
                            reload = true;
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0_f32;
                            ui.add(
                                egui::Label::new(design::safe_display(
                                    "Requested activities",
                                    22.0_f32,
                                    p.text,
                                ))
                                .truncate(),
                            );
                            if let Some(n) = total_badge {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(counted(n, "request", "requests"))
                                            .monospace()
                                            .size(11.0_f32)
                                            .color(p.muted_subtle()),
                                    )
                                    .truncate(),
                                );
                            }
                        });
                    });
                });
                ui.add_space(5.0_f32);
                design::divider_h(ui);
                ui.add_space(8.0_f32);

                let Some(result) = &self.report else {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0_f32;
                        design::inline_calm_spinner(ui, 14.0_f32, p.accent);
                        ui.label(
                            RichText::new("Loading requested activities…")
                                .size(theme::SMALL_TEXT)
                                .color(p.muted_subtle()),
                        );
                    });
                    return;
                };
                let (list, selected) = match result {
                    Ok(pair) => pair,
                    Err(problem) => {
                        design::state_card(
                            ui,
                            design::StateKind::Error,
                            "Could not load requested activities",
                            problem,
                            |ui| {
                                reload |=
                                    theme::tinted_btn(ui, "Try again", theme::ACCENT).clicked();
                            },
                        );
                        return;
                    }
                };
                let count = list["total"].as_u64().unwrap_or(0) as usize;
                if let Some(activities) = list["tree"]["activities"].as_array() {
                    egui::CollapsingHeader::new(
                        design::medium(
                            format!(
                                "Run scope · {}",
                                counted(activities.len() as u64, "activity", "activities")
                            ),
                            13.5_f32,
                        )
                        .color(p.text),
                    )
                    .id_salt(("requested-run-scope", &work))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("run-scope")
                            .max_height(190.0_f32)
                            .show(ui, |ui| {
                                for node in activities {
                                    ui.push_id(s(node, "work"), |ui| {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.add_space(
                                                (node["depth"].as_u64().unwrap_or(0) as f32
                                                    * 12.0_f32)
                                                    .min(60.0_f32),
                                            );
                                            theme::glyph(ui, Icon::Task, p.ink(TEAL));
                                            let need_raw = s(node, "need");
                                            if ui
                                                .link(document::excerpt(need_raw, 70))
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .on_hover_text(document::excerpt(need_raw, 240))
                                                .clicked()
                                            {
                                                action = Some(Action::OpenWork(
                                                    s(node, "work").into(),
                                                ));
                                            }
                                            for part in node["participants"]
                                                .as_array()
                                                .into_iter()
                                                .flatten()
                                            {
                                                let pid = s(part, "persona");
                                                let state = if part["pending_resume"].is_object() {
                                                    "resume requested"
                                                } else {
                                                    s(&part["continuation"], "kind")
                                                };
                                                paint_live_sigil(ui, status, sigils, pid, 16.0_f32);
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{} · {}",
                                                        person(status, pid),
                                                        state
                                                    ))
                                                    .size(theme::SMALL_TEXT)
                                                    .color(p.muted_subtle()),
                                                );
                                            }
                                        });
                                    });
                                }
                            });
                    });
                    ui.add_space(5.0_f32);
                    design::divider_h(ui);
                    ui.add_space(6.0_f32);
                }
                if count == 0 {
                    ui.add_space(4.0_f32);
                    design::state_card(
                        ui,
                        design::StateKind::Empty,
                        "No requests in this activity",
                        "A separate activity opened by a persona will appear here with its replies and deliveries.",
                        |_| {},
                    );
                    return;
                }
                if count > 1 {
                    ui.horizontal_wrapped(|ui| {
                        if let Some(next) =
                            pages(ui, "activity", "activities", self.list_offset, count)
                        {
                            self.list_offset = next;
                            self.exchange_offset = 0;
                            self.selected = None;
                            reload = true;
                        }
                        for item in list["items"].as_array().into_iter().flatten() {
                            let req = s(item, "request");
                            let is_sel = selected
                                .as_ref()
                                .is_some_and(|r| r["request"] == req);
                            let need_raw = s(item, "need");
                            let label_rich = if is_sel {
                                design::semibold(document::excerpt(need_raw, 34), 12.5_f32)
                                    .color(p.ink_on(p.text, p.selection))
                            } else {
                                design::medium(document::excerpt(need_raw, 34), 12.5_f32)
                                    .color(p.text)
                            };
                            if ui
                                .selectable_label(is_sel, label_rich)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(document::excerpt(need_raw, 240))
                                .clicked()
                            {
                                self.selected = Some(req.into());
                                self.exchange_offset = 0;
                                reload = true;
                            }
                        }
                    });
                    ui.add_space(5.0_f32);
                    design::divider_h(ui);
                    ui.add_space(6.0_f32);
                }
                let Some(route) = selected else { return };
                let parent = s(route, "parent");
                let child = s(route, "child");
                let requester = s(route, "requester");
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 7.0_f32;
                    design::quiet_section_label(ui, "Requested by");
                    paint_live_sigil(ui, status, sigils, requester, 18.0_f32);
                    ui.label(
                        design::semibold(person(status, requester), 13.5_f32)
                            .color(p.ink(persona_color(requester))),
                    );
                    if let Some(ep) = persona_epoch(status, requester) {
                        design::epoch_pill(ui, ep, persona_color(requester));
                    }
                });
                ui.add_space(6.0_f32);
                let col_width =
                    (ui.available_width() - ui.spacing().item_spacing.x) / 2.0_f32;
                let endpoints = [
                    ("Originating activity", parent, TEAL, s(route, "parent_brief")),
                    ("Requested activity", child, PURPLE, s(route, "request")),
                ];
                ui.columns(2, |cols| {
                    for (col, (name, id, color, brief)) in cols.iter_mut().zip(endpoints) {
                        let col_p = theme::palette(col);
                        egui::Frame::new()
                            .fill(col_p.field)
                            .inner_margin(10)
                            .corner_radius(7)
                            .stroke(Stroke::new(1.0_f32, col_p.hairline))
                            .show(col, |ui| {
                                ui.set_min_width((col_width - 26.0_f32).max(50.0_f32));
                                ui.set_max_width((col_width - 22.0_f32).max(60.0_f32));
                                ui.label(design::caption(
                                    name,
                                    col_p.ink_on(color, col_p.field),
                                ));
                                ui.add_space(2.0_f32);
                                let title_str = work_name(status, id);
                                ui.with_layout(
                                    egui::Layout::top_down(egui::Align::Min),
                                    |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                design::medium(
                                                    document::excerpt(title_str, 92),
                                                    13.5_f32,
                                                )
                                                .color(col_p.text),
                                            )
                                            .wrap(),
                                        )
                                        .on_hover_text(document::excerpt(title_str, 240));
                                    },
                                );
                                ui.add_space(4.0_f32);
                                ui.horizontal_wrapped(|ui| {
                                    if id == work {
                                        ui.label(
                                            RichText::new("Current workspace")
                                                .size(theme::SMALL_TEXT)
                                                .color(col_p.muted_subtle()),
                                        );
                                    } else if ui
                                        .small_button("Open activity →")
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        action = Some(Action::OpenWork(id.into()));
                                    }
                                    resource(ui, "Brief ↗", brief, &mut action);
                                });
                            });
                    }
                });
                ui.add_space(6.0_f32);
                brief_receipts(ui, status, sigils, route, &mut action);
                ui.add_space(8.0_f32);
                let correspondence = &route["correspondence"];
                let total = correspondence["total"].as_u64().unwrap_or(0) as usize;
                ui.horizontal_wrapped(|ui| {
                    design::quiet_section_label(ui, "Correspondence");
                    if let Some(next) = pages(
                        ui,
                        "exchange",
                        "exchanges",
                        self.exchange_offset,
                        total,
                    ) {
                        self.exchange_offset = next;
                        reload = true;
                    }
                });
                ui.add_space(4.0_f32);
                design::divider_h(ui);
                ui.add_space(6.0_f32);
                egui::ScrollArea::vertical()
                    .id_salt(("requested-correspondence", child, self.exchange_offset))
                    .show(ui, |ui| {
                        if total == 0 {
                            ui.label(
                                RichText::new("No correspondence has arrived on this route.")
                                    .size(theme::SMALL_TEXT)
                                    .color(p.muted_subtle()),
                            );
                        }
                        for exchange in correspondence["items"]
                            .as_array()
                            .into_iter()
                            .flatten()
                        {
                            ui.push_id(s(exchange, "experience"), |ui| {
                                draw_exchange(
                                    ui,
                                    status,
                                    sigils,
                                    assets,
                                    exchange,
                                    &mut action,
                                );
                            });
                            ui.add_space(6.0_f32);
                        }
                        ui.add_space(6.0_f32);
                    });
            });
        let win_rect = win_resp.as_ref().map(|r| r.response.rect);
        let scrim_dismiss = scrim_resp.clicked()
            && win_rect.is_none_or(|rect| {
                ctx.input(|i| i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()))
                    .is_none_or(|pos| !rect.contains(pos))
            });
        if visible
            && !popup_open_before
            && !egui::Popup::is_any_open(ctx)
            && ctx.memory(|m| m.top_modal_layer().is_none())
            && (scrim_dismiss
                || (!ctx.wants_keyboard_input()
                    && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))))
        {
            visible = false;
        }
        if !visible || action.is_some() {
            *self = Self::default();
        } else if reload {
            self.read(ctx, root, cursor);
        }
        action
    }
}

fn work_name<'a>(status: &'a Value, id: &'a str) -> &'a str {
    status["work"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["body"]["id"] == id)
        .map(|r| activity_title(&r["body"]))
        .unwrap_or(id)
}
fn person<'a>(status: &'a Value, id: &'a str) -> &'a str {
    status["personas"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["body"]["id"] == id)
        .and_then(|r| r["body"]["label"].as_str())
        .unwrap_or(id)
}
fn pages(
    ui: &mut Ui,
    singular: &str,
    plural: &str,
    offset: usize,
    total: usize,
) -> Option<usize> {
    let p = theme::palette(ui);
    if total <= PAGE {
        ui.label(
            RichText::new(counted(total as u64, singular, plural))
                .monospace()
                .size(11.0_f32)
                .color(p.muted_subtle()),
        );
        return None;
    }
    let has_newer = offset > 0;
    let has_older = offset + PAGE < total;
    let mut newer_resp = ui.add_enabled(
        has_newer,
        egui::Button::new(design::medium("← Newer", 12.0_f32))
            .small()
            .wrap_mode(egui::TextWrapMode::Extend),
    );
    if has_newer {
        newer_resp = newer_resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    let next = newer_resp.clicked();
    ui.label(
        RichText::new(format!(
            "{}–{} of {total}",
            offset + 1,
            (offset + PAGE).min(total)
        ))
        .monospace()
        .size(11.0_f32)
        .color(p.muted_subtle()),
    );
    let mut older_resp = ui.add_enabled(
        has_older,
        egui::Button::new(design::medium("Older →", 12.0_f32))
            .small()
            .wrap_mode(egui::TextWrapMode::Extend),
    );
    if has_older {
        older_resp = older_resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    let prev = older_resp.clicked();
    if next {
        Some(offset.saturating_sub(PAGE))
    } else if prev {
        Some(offset + PAGE)
    } else {
        None
    }
}
fn resource(ui: &mut Ui, label: &str, r: &str, action: &mut Option<Action>) {
    if !r.is_empty()
        && ui
            .small_button(label)
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(r)
            .clicked()
    {
        *action = Some(Action::Inspect(r.to_owned()));
    }
}

fn persona_epoch(status: &Value, id: &str) -> Option<u64> {
    status["personas"]
        .as_array()?
        .iter()
        .find(|r| r["body"]["id"] == id)
        .and_then(|r| r["body"]["epoch"].as_u64())
        .filter(|&e| e > 0)
}

fn is_known_persona(status: &Value, id: &str) -> bool {
    !id.is_empty()
        && status["personas"]
            .as_array()
            .is_some_and(|list| list.iter().any(|r| r["body"]["id"] == id))
}

fn paint_live_sigil(
    ui: &mut Ui,
    status: &Value,
    sigils: &BTreeMap<String, design::PersonaSigilSpec>,
    id: &str,
    size: f32,
) {
    let p = theme::palette(ui);
    let (rect, resp) = ui.allocate_exact_size(egui::Vec2::splat(size), egui::Sense::hover());
    if let Some(spec) = sigils.get(id) {
        design::persona_sigil(ui, rect, person(status, id), persona_color(id), spec);
        resp.on_hover_text(id);
    } else if is_known_persona(status, id) {
        let mut fallback = design::PersonaSigilSpec::seeded(id);
        fallback.epoch = persona_epoch(status, id).unwrap_or(0);
        design::persona_sigil(ui, rect, person(status, id), persona_color(id), &fallback);
        resp.on_hover_text(id);
    } else {
        ui.painter().rect_filled(rect, 5, p.field);
        ui.painter().rect_stroke(
            rect,
            5,
            Stroke::new(0.75_f32, p.hairline),
            egui::StrokeKind::Inside,
        );
        theme::paint_icon(
            ui.painter(),
            rect.shrink((size * 0.22_f32).max(3.0_f32)),
            Icon::People,
            p.text,
        );
        resp.on_hover_text(person(status, id));
    }
}

fn brief_receipts(
    ui: &mut Ui,
    status: &Value,
    sigils: &BTreeMap<String, design::PersonaSigilSpec>,
    route: &Value,
    action: &mut Option<Action>,
) {
    let p = theme::palette(ui);
    let report = &route["brief_receipts"];
    let people = report["invitees"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let received = people
        .iter()
        .filter(|row| row["first_supplied"].is_object())
        .count();
    egui::CollapsingHeader::new(
        design::medium(
            format!("Brief receipts · {received} of {} received", people.len()),
            13.5_f32,
        )
        .color(p.text),
    )
    .id_salt(("founding-brief-receipts", s(route, "request")))
    .default_open(true)
    .show(ui, |ui| {
        let source = &report["starting_edition"];
        if let Some(reference) = source["reference"].as_str() {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("Starting edition")
                        .size(theme::SMALL_TEXT)
                        .color(p.muted_subtle()),
                );
                if ui
                    .link(document::excerpt(s(source, "title"), 66))
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(reference)
                    .clicked()
                {
                    *action = Some(Action::Inspect(reference.into()));
                }
            });
        }
        ui.horizontal_wrapped(|ui| {
            let who = s(route, "requester");
            paint_live_sigil(ui, status, sigils, who, 22.0_f32);
            ui.label(
                design::semibold(person(status, who), 13.5_f32)
                    .color(p.ink(persona_color(who))),
            );
            if let Some(ep) = persona_epoch(status, who) {
                design::epoch_pill(ui, ep, persona_color(who));
            }
            theme::badge(ui, "Sent brief", TEAL);
            resource(ui, "Requesting choice ↗", s(route, "decision"), action);
        });
        egui::ScrollArea::vertical()
            .max_height(146.0_f32)
            .id_salt(("founding-invitees", s(route, "request")))
            .show(ui, |ui| {
                for row in people {
                    let who = s(row, "recipient");
                    let supplied = &row["first_supplied"];
                    ui.horizontal_wrapped(|ui| {
                        paint_live_sigil(ui, status, sigils, who, 22.0_f32);
                        ui.label(
                            design::semibold(person(status, who), 13.5_f32)
                                .color(p.ink(persona_color(who))),
                        );
                        if let Some(ep) = persona_epoch(status, who) {
                            design::epoch_pill(ui, ep, persona_color(who));
                        }
                        if let Some(choice) = supplied["decision"].as_str() {
                            if supplied["opening_revision"] == true {
                                theme::badge(ui, "Received opening", theme::GREEN);
                            } else {
                                theme::badge(ui, "Received amended", p.amber);
                            }
                            resource(ui, "Receiving choice ↗", choice, action);
                        } else {
                            theme::badge(ui, "Not yet received", p.muted);
                        }
                        resource(ui, "Invitation ↗", s(row, "invitation"), action);
                    });
                }
            });
    });
}
pub(super) fn label(kind: &str) -> Option<(&'static str, Color32)> {
    match kind {
        "request_delivery" => Some(("Delivery returned", TEAL)),
        "request_reply" => Some(("Reply returned", TEAL)),
        "request_joined" => Some(("Invitation accepted", TEAL)),
        "request_declined" => Some(("Invitation declined", theme::ACCENT)),
        "request_left" => Some(("Participant left", theme::ACCENT)),
        "requester_message" | "request_message_sent" => Some(("Requester message", PURPLE)),
        "requester_review" | "request_review_sent" => Some(("Requester review", PURPLE)),
        _ => None,
    }
}
fn draw_exchange(
    ui: &mut Ui,
    status: &Value,
    sigils: &BTreeMap<String, design::PersonaSigilSpec>,
    assets: &[Value],
    item: &Value,
    action: &mut Option<Action>,
) {
    let p = theme::palette(ui);
    let (name, color) = label(s(item, "kind")).unwrap_or(("Exchange", TEAL));
    let body = &item["body"];
    let author = s(item, "author");
    let recipient = s(item, "recipient");
    let surface = p.field;
    let card_resp = egui::Frame::new()
        .fill(surface)
        .stroke(Stroke::NONE)
        .corner_radius(7)
        .inner_margin(egui::Margin {
            left: 14,
            right: 12,
            top: 10,
            bottom: 10,
        })
        .show(ui, |ui| {
            ui.set_width((ui.available_width() - 2.0_f32).max(0.0_f32));
            ui.horizontal_wrapped(|ui| {
                theme::badge(ui, name, color);
                paint_live_sigil(ui, status, sigils, author, 22.0_f32);
                ui.label(
                    design::semibold(person(status, author), 13.5_f32).color(
                        if is_known_persona(status, author) {
                            p.ink_on(persona_color(author), surface)
                        } else {
                            p.text
                        },
                    ),
                );
                if let Some(ep) = persona_epoch(status, author) {
                    design::epoch_pill(ui, ep, persona_color(author));
                }
                ui.label(RichText::new("→").color(p.muted_subtle()));
                if !recipient.is_empty() && recipient != "*" {
                    paint_live_sigil(ui, status, sigils, recipient, 18.0_f32);
                }
                ui.label(design::medium(person(status, recipient), 13.5_f32).color(p.text));
                ui.label(
                    RichText::new(time_label(item["time"].as_i64().unwrap_or(0)))
                        .monospace()
                        .size(10.5_f32)
                        .color(p.muted_subtle()),
                );
            });
            if let Some(accepted) = body["review"]["accepted"].as_bool() {
                ui.add_space(3.0_f32);
                let verdict_tone = if accepted { theme::GREEN } else { theme::CORAL };
                ui.label(
                    design::semibold(
                        if accepted {
                            "Edition accepted"
                        } else {
                            "Edition declined"
                        },
                        13.0_f32,
                    )
                    .color(p.ink_on(verdict_tone, surface)),
                );
            }
            if let Some(title_str) = body["title"].as_str().filter(|t| !t.trim().is_empty()) {
                ui.add_space(2.0_f32);
                ui.add(
                    egui::Label::new(
                        design::semibold(document::excerpt(title_str, 160), 14.0_f32).color(p.text),
                    )
                    .wrap(),
                );
            }
            if let Some(text) = body["text"]
                .as_str()
                .or_else(|| body["supported_use"].as_str())
                .or_else(|| body["reason"].as_str())
            {
                document::message_markdown(ui, text);
                if let Some(r) = message_links::show(
                    ui,
                    text,
                    assets,
                    status["deliveries"]
                        .as_array()
                        .map(Vec::as_slice)
                        .unwrap_or(&[]),
                ) {
                    *action = Some(Action::Inspect(r));
                }
            }
            let remaining: Vec<&str> = body["remaining"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|gap| !gap.trim().is_empty())
                .collect();
            if !remaining.is_empty() {
                ui.add_space(4.0_f32);
                design::quiet_section_label(ui, "Remaining");
                for gap in remaining {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0_f32;
                        ui.label(RichText::new("•").color(p.muted_subtle()));
                        ui.vertical(|ui| {
                            ui.set_width(ui.available_width().max(1.0_f32));
                            document::message_markdown(ui, gap);
                        });
                    });
                }
            }
            ui.add_space(4.0_f32);
            ui.horizontal_wrapped(|ui| {
                let delivery = body["delivery"]
                    .as_str()
                    .or_else(|| body["review"]["delivery"].as_str())
                    .unwrap_or("");
                resource(ui, "Open exact delivery ↗", delivery, action);
                for file in item["resources"].as_array().into_iter().flatten() {
                    let r = s(file, "reference");
                    let file_name = file["path"]
                        .as_str()
                        .and_then(|path| path.rsplit('/').next())
                        .unwrap_or(r);
                    resource(ui, &format!("{} ↗", excerpt(file_name, 40)), r, action);
                }
                let source = body["source"]
                    .as_str()
                    .or_else(|| body["sent"].as_str())
                    .unwrap_or("");
                resource(ui, "Sent exchange ↗", source, action);
                resource(ui, "Inbox event ↗", s(item, "experience"), action);
                if let Some(r) = item["first_supplied"].as_str() {
                    resource(ui, "First decision with this exchange ↗", r, action);
                } else {
                    ui.label(
                        RichText::new("In inbox only")
                            .size(theme::SMALL_TEXT)
                            .color(p.muted_subtle()),
                    );
                }
            });
        });
    let cr = card_resp.response.rect;
    ui.painter().rect_filled(
        egui::Rect::from_min_max(
            egui::pos2(cr.left() + 2.0_f32, cr.top() + 8.0_f32),
            egui::pos2(cr.left() + 4.5_f32, cr.bottom() - 8.0_f32),
        ),
        1.5_f32,
        p.ink_on(color, surface).gamma_multiply(0.76_f32),
    );
}
