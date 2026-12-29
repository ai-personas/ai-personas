//! Inspect an account from its author's perspective and trace it back to the exchange.
mod map;
mod reader;
use super::*;
use ai_personas::neural::{
    self,
    relationships::{self as records, Contact, History, Kind, Page},
};
use std::{
    collections::HashMap,
    path::Path,
    sync::mpsc::{Receiver, TryRecvError},
};

const PAGE: usize = 6;

struct View {
    contacts: Arc<Vec<Value>>,
    selected: Option<Contact>,
    history: Value,
    account: Value,
    trace: Option<Value>,
}

#[allow(clippy::too_many_arguments)]
fn fetch(
    root: &Path,
    owner: &str,
    work: Option<&str>,
    chosen: Option<Contact>,
    cached: Option<Arc<Vec<Value>>>,
    encounter_offset: usize,
    revision_offset: usize,
    trace_reference: Option<&str>,
) -> neural::Result<View> {
    let db = data::open(root)?;
    let contacts = match cached {
        Some(items) => items,
        None => {
            let index = records::contacts_in_work(
                &db,
                owner,
                work,
                &Page {
                    offset: 0,
                    page_size: usize::MAX,
                },
            )?;
            Arc::new(serde_json::from_value(index["items"].clone())?)
        }
    };
    let selected = match chosen {
        Some(person) => Some(person),
        None => contacts
            .iter()
            .find(|r| r["note"]["status"] == "current")
            .or_else(|| contacts.first())
            .map(|r| serde_json::from_value(r["counterpart"].clone()))
            .transpose()?,
    };
    let mut history = Value::Null;
    let mut account = Value::Null;
    if let Some(person) = &selected {
        history = records::history_in_work(
            &db,
            owner,
            work,
            &History {
                counterpart: person.clone(),
                page: Page {
                    offset: encounter_offset,
                    page_size: PAGE,
                },
                revision_offset,
            },
        )?;
        if let Some(reference) = history["current"]["reference"].as_str() {
            account = neural::context::read(&db, reference, None, None)?["record"].take();
        }
    }
    Ok(View {
        contacts,
        selected,
        history,
        account,
        trace: trace_reference
            .map(|r| records::trace(&db, r))
            .transpose()?,
    })
}

#[derive(Default)]
pub(super) struct NameCache {
    pub(super) generation: u64,
    loaded: Option<u64>,
    personas: HashMap<String, String>,
    epochs: HashMap<String, u64>,
    works: HashMap<String, String>,
    colors: Arc<BTreeMap<String, Color32>>,
}

impl NameCache {
    fn refresh(&mut self, status: &Value, generation: u64) {
        if self.loaded == Some(generation) {
            return;
        }
        self.loaded = Some(generation);
        self.generation = generation;
        self.personas.clear();
        self.epochs.clear();
        self.works.clear();
        for p in items(status, "personas") {
            let Some(id) = p["body"]["id"].as_str() else {
                continue;
            };
            if let Some(label) = p["body"]["label"].as_str() {
                self.personas.insert(id.to_owned(), label.to_owned());
            }
            if let Some(epoch) = p["body"]["epoch"].as_u64() {
                self.epochs.insert(id.to_owned(), epoch);
            }
        }
        self.colors = Arc::new(theme::cohort_persona_colors(
            self.personas.keys().map(String::as_str),
        ));
        for w in items(status, "work") {
            let Some(id) = w["body"]["id"].as_str() else {
                continue;
            };
            let title = activity_title(&w["body"]);
            self.works.insert(id.to_owned(), title.to_owned());
        }
    }

    pub(super) fn persona<'a>(&'a self, id: &'a str) -> &'a str {
        self.personas.get(id).map(String::as_str).unwrap_or(id)
    }

    pub(super) fn has_persona(&self, id: &str) -> bool {
        self.personas.contains_key(id)
    }

    pub(super) fn persona_epoch(&self, id: &str) -> u64 {
        self.epochs.get(id).copied().unwrap_or(0)
    }

    pub(super) fn work<'a>(&'a self, id: &'a str) -> &'a str {
        self.works.get(id).map(String::as_str).unwrap_or(id)
    }

    pub(super) fn contact_label(&self, p: &Contact) -> String {
        match p.kind {
            Kind::Persona => format!("{} · Persona", self.persona(&p.id)),
            Kind::Operator => format!("{} · Operator", p.id),
        }
    }
}

struct ParsedContact {
    contact: Contact,
    label: String,
    label_lower: String,
    id_lower: String,
}

#[derive(Default)]
pub(super) struct Panel {
    map: map::Map,
    names: NameCache,
    seen_cursor: Option<i64>,
    owner: String,
    work: Option<String>,
    pub(super) profile_scope_all: bool,
    selected: Option<Contact>,
    contacts: Option<Arc<Vec<Value>>>,
    contacts_cache_key: Option<(Arc<Vec<Value>>, u64)>,
    parsed_contacts: Vec<ParsedContact>,
    result: Option<Result<View, String>>,
    pending: Option<Receiver<Result<View, String>>>,
    filter: String,
    tab: usize,
    tab_user_chosen: bool,
    encounters: usize,
    revisions: usize,
    trace_reference: Option<String>,
    trace_page: usize,
    recipient_page: usize,
    exchanges: Vec<String>,
}

enum Action {
    Agreement { work: String, edition: String },
    Refresh,
    Select(Contact),
    Reverse(String),
    Inspect(String),
    Raw(String),
    Trace(String),
    Page { encounters: usize, revisions: usize },
}

impl Panel {
    fn select(&mut self, owner: &str, work: Option<String>, person: Option<Contact>) {
        if self.owner != owner || self.work != work {
            self.map = Default::default();
            self.contacts = None;
            self.contacts_cache_key = None;
            self.parsed_contacts.clear();
        }
        self.owner = owner.into();
        self.work = work;
        self.selected = person;
        self.encounters = 0;
        self.revisions = 0;
        self.trace_reference = None;
        self.trace_page = 0;
        self.recipient_page = 0;
        self.filter.clear();
        self.exchanges.clear();
        self.tab = 0;
        self.tab_user_chosen = false;
    }
    fn load(&mut self, ctx: &egui::Context, root: &Path) {
        let (sender, rx) = mpsc::channel();
        self.pending = Some(rx);
        self.result = None;
        let (ctx, root, owner, work, chosen, cached, start, revision) = (
            ctx.clone(),
            root.to_owned(),
            self.owner.clone(),
            self.work.clone(),
            self.selected.clone(),
            self.contacts.clone(),
            self.encounters,
            self.revisions,
        );
        let trace = if self.tab == 3 {
            self.trace_reference.clone()
        } else {
            None
        };
        std::thread::spawn(move || {
            let answer = fetch(
                &root,
                &owner,
                work.as_deref(),
                chosen,
                cached,
                start,
                revision,
                trace.as_deref(),
            )
            .map_err(|e| e.to_string());
            let _ = sender.send(answer);
            ctx.request_repaint();
        });
    }
    fn poll(&mut self) {
        let Some(rx) = &self.pending else { return };
        let answer = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("The relationship reader closed.".into()),
        };
        if let Ok(view) = &answer {
            self.selected.clone_from(&view.selected);
            self.contacts = Some(view.contacts.clone());
            if !self.tab_user_chosen
                && self.tab == 0
                && view.account.is_null()
                && view.history["total"].as_u64().unwrap_or(0) > 0
            {
                self.tab = 1;
            }
        } else {
            self.contacts_cache_key = None;
            self.parsed_contacts.clear();
        }
        self.result = Some(answer);
        self.pending = None;
    }
    fn ensure_name_cache(&mut self, status: &Value, snapshot_generation: u64) {
        self.names.refresh(status, snapshot_generation);
    }
    fn ensure_parsed_contacts(&mut self, snapshot_generation: u64) {
        let Some(Ok(report)) = &self.result else {
            return;
        };
        if self
            .contacts_cache_key
            .as_ref()
            .is_some_and(|(src, cached_gen)| {
                *cached_gen == snapshot_generation && Arc::ptr_eq(src, &report.contacts)
            })
        {
            return;
        }
        let contacts = Arc::clone(&report.contacts);
        self.parsed_contacts = contacts
            .iter()
            .filter_map(|row| {
                let contact: Contact =
                    serde_json::from_value(row["counterpart"].clone()).ok()?;
                let label = self.names.contact_label(&contact);
                let label_lower = label.to_lowercase();
                let id_lower = contact.id.to_lowercase();
                Some(ParsedContact {
                    contact,
                    label,
                    label_lower,
                    id_lower,
                })
            })
            .collect();
        self.contacts_cache_key = Some((contacts, snapshot_generation));
    }
    #[allow(clippy::too_many_arguments)]
    fn show(
        &mut self,
        ui: &mut Ui,
        events: &[Value],
        page_scrolls: bool,
        paint_sigil: &dyn Fn(&Ui, egui::Rect, &str),
        color_for: &dyn Fn(&str) -> Color32,
        state_for: &dyn Fn(&str) -> Option<String>,
    ) -> Option<Action> {
        let view = match &self.result {
            Some(Ok(report)) => report,
            Some(Err(message)) => {
                ui.colored_label(theme::palette(ui).ink(theme::ACCENT), message);
                return ui.button("Try again").clicked().then_some(Action::Refresh);
            }
            None => {
                ui.horizontal(|ui| {
                    design::inline_calm_spinner(ui, 15.0_f32, theme::palette(ui).accent);
                    ui.label("Reading relationship history…");
                });
                return None;
            }
        };
        let mut action = None;
        let selected = view.selected.as_ref();
        let Some(person) = selected else {
            ui.horizontal_wrapped(|ui| {
                ui.label("No exchanges with a named counterpart have been recorded for this persona.");
                if ui
                    .small_button("Refresh")
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    action = Some(Action::Refresh);
                }
            });
            return action;
        };
        let owner = self.names.persona(&self.owner);
        let partner_is_op = map::is_non_persona(person);
        let partner = if partner_is_op {
            person.id.as_str()
        } else {
            self.names.persona(&person.id)
        };
        let owner_color = color_for(&self.owner);
        let owner_scope_state = state_for(&self.owner);
        let partner_scope_state = (!partner_is_op).then(|| state_for(&person.id)).flatten();
        let row = view.contacts.iter().find(|r| {
            r["counterpart"]["id"] == person.id && r["counterpart"]["kind"] == role(person.kind)
        });
        let activity_count = row.and_then(|r| r["activity_count"].as_u64()).unwrap_or(0);
        let section_id = (
            "relationship-content",
            &self.owner,
            &person.id,
            role(person.kind),
            self.tab,
        );
        people::scroll_section(ui, section_id, page_scrolls, |ui| {
            card(ui).show(ui, |ui| {
                ui.set_min_width((ui.available_width() - 1.0_f32).max(0.0_f32));
                let p = theme::palette(ui);
                let partner_color = if partner_is_op {
                    map::operator_neutral_ink(p)
                } else {
                    color_for(&person.id)
                };
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                    let (owner_rect, _) =
                        ui.allocate_exact_size(egui::vec2(34.0_f32, 34.0_f32), egui::Sense::hover());
                    paint_sigil(ui, owner_rect, &self.owner);
                    ui.label(RichText::new("→").monospace().size(13.0_f32).color(p.muted));
                    let (partner_rect, _) =
                        ui.allocate_exact_size(egui::vec2(34.0_f32, 34.0_f32), egui::Sense::hover());
                    if partner_is_op {
                        map::paint_operator_crest(ui, partner_rect, p);
                    } else {
                        paint_sigil(ui, partner_rect, &person.id);
                    }
                    ui.label(
                        design::semibold(format!("{owner}’s view of"), 17.5_f32).color(p.text),
                    );
                    if !self.parsed_contacts.is_empty() {
                        let contact_count = self.parsed_contacts.len() as u64;
                        let btn = peer_selector_pill(
                            ui,
                            partner,
                            partner_color,
                            partner_is_op,
                            contact_count,
                        );
                        let popup_w = 250.0_f32
                            .min((ui.ctx().content_rect().width() - 24.0_f32).max(170.0_f32));
                        egui::Popup::from_toggle_button_response(&btn)
                            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                            .width(popup_w)
                            .show(|ui| {
                                ui.spacing_mut().item_spacing.y = 3.0_f32;
                                if self.parsed_contacts.len() > 3 || !self.filter.is_empty() {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.filter)
                                            .hint_text("Find a name or role")
                                            .desired_width(f32::INFINITY),
                                    );
                                }
                                let term = self.filter.trim().to_lowercase();
                                let mut any_match = false;
                                egui::ScrollArea::vertical()
                                    .id_salt(("relationship-contact-list", &self.owner))
                                    .max_height(240.0_f32)
                                    .show(ui, |ui| {
                                        for entry in &self.parsed_contacts {
                                            if term.is_empty()
                                                || entry.label_lower.contains(&term)
                                                || entry.id_lower.contains(&term)
                                            {
                                                any_match = true;
                                                let entry_is_op =
                                                    map::is_non_persona(&entry.contact);
                                                let dot_col = if entry_is_op {
                                                    map::operator_neutral_ink(p)
                                                } else {
                                                    p.ink(color_for(&entry.contact.id))
                                                };
                                                let clicked = ui
                                                    .horizontal(|ui| {
                                                        let (dot_r, _) = ui.allocate_exact_size(
                                                            egui::vec2(8.0_f32, 16.0_f32),
                                                            egui::Sense::hover(),
                                                        );
                                                        if entry_is_op {
                                                            ui.painter().circle_stroke(
                                                                dot_r.center(),
                                                                3.0_f32,
                                                                Stroke::new(1.1_f32, dot_col),
                                                            );
                                                        } else {
                                                            ui.painter().circle_filled(
                                                                dot_r.center(),
                                                                3.2_f32,
                                                                dot_col,
                                                            );
                                                        }
                                                        ui.selectable_label(
                                                            selected == Some(&entry.contact),
                                                            entry.label.as_str(),
                                                        )
                                                        .on_hover_cursor(
                                                            egui::CursorIcon::PointingHand,
                                                        )
                                                        .clicked()
                                                    })
                                                    .inner;
                                                if clicked {
                                                    action =
                                                        Some(Action::Select(entry.contact.clone()));
                                                    ui.close();
                                                }
                                            }
                                        }
                                        if !any_match {
                                            ui.weak("No matching contacts.");
                                        }
                                    });
                            });
                    } else {
                        ui.label(
                            design::semibold(partner, 17.5_f32).color(if partner_is_op {
                                p.text
                            } else {
                                p.ink(partner_color)
                            }),
                        );
                    }
                    if !partner_is_op
                        && ui
                            .small_button("Switch viewpoint")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_ui(|ui| {
                                ui.label(format!("Read {partner}’s view of {owner}"));
                            })
                            .clicked()
                    {
                        action = Some(Action::Reverse(person.id.clone()));
                    }
                    if ui
                        .small_button("Refresh")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        action = Some(Action::Refresh);
                    }
                });
                if let Some(row) = row {
                    ui.add_space(5.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        theme::badge(ui, &format!("{} sent", row["sent"]), owner_color);
                        if partner_is_op {
                            neutral_glass_badge(ui, &format!("{} received", row["received"]));
                        } else {
                            theme::badge(
                                ui,
                                &format!("{} received", row["received"]),
                                partner_color,
                            );
                        }
                        ui.small(format!(
                            "{} activity-wide  ·  {} {}",
                            row["shared_in_activity"],
                            row["activity_count"],
                            if row["activity_count"] == 1 {
                                "activity"
                            } else {
                                "activities"
                            }
                        ));
                        if ui.available_width() > 225.0_f32 {
                            ui.add_space(12.0_f32);
                            reader::markers(ui, &view.history, &mut action);
                        }
                    });
                }
                // Quiet scope & status strip matching `people.rs` hero ribbon (`☾ Stopped · stays asleep` / `Quiet`).
                let scope_label = match self.work.as_deref() {
                    Some(wid) => map::truncate_words_clean(self.names.work(wid), 56),
                    None => "All activities".to_owned(),
                };
                let mut scope_parts = vec![format!("Scope · {scope_label}")];
                if let Some(st) = owner_scope_state.as_deref().filter(|t| !t.is_empty()) {
                    scope_parts.push(st.to_owned());
                }
                if let Some(pst) = partner_scope_state.as_deref().filter(|t| !t.is_empty()) {
                    scope_parts.push(format!("{partner}: {pst}"));
                }
                ui.add_space(4.0_f32);
                ui.label(
                    RichText::new(scope_parts.join("  ·  "))
                        .size(11.5_f32)
                        .color(p.muted),
                );
            });
            ui.add_space(6.0_f32);
            let history = &view.history;
            let p = theme::palette(ui);
            let partner_color = if partner_is_op {
                map::operator_neutral_ink(p)
            } else {
                color_for(&person.id)
            };
            let mut tabs: Vec<(usize, &str, Option<usize>)> = vec![
                (0, "Peer note", None),
                (
                    1,
                    "Encounters",
                    Some(history["total"].as_u64().unwrap_or(0) as usize),
                ),
                (
                    2,
                    "Revisions",
                    Some(history["revision_count"].as_u64().unwrap_or(0) as usize),
                ),
            ];
            let current_trace_ref = history["current"]["reference"].as_str();
            if current_trace_ref.is_some() {
                tabs.push((3, "Decision trace", None));
            }
            if design::segmented_tabs(
                ui,
                ("relationship-tabs", &self.owner, &person.id),
                &mut self.tab,
                &tabs,
                Some(owner_color),
            ) {
                self.tab_user_chosen = true;
                if self.tab == 3 {
                    if let Some(r) = current_trace_ref {
                        action = Some(Action::Trace(r.to_owned()));
                    }
                }
            }
            ui.add_space(6.0_f32);
            design::divider_h(ui);
            ui.add_space(8.0_f32);
            match self.tab {
                1 => {
                    if activity_count == 1 {
                        if let Some(first_work) = items(history, "encounters")
                            .next()
                            .map(|e| s(e, "work"))
                            .filter(|w| !w.is_empty())
                        {
                            let shared_work = self.names.work(first_work);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!(
                                        "Activity · {}",
                                        map::truncate_words_clean(shared_work, 110)
                                    ))
                                    .size(theme::SMALL_TEXT)
                                    .color(p.muted),
                                )
                                .wrap(),
                            )
                            .on_hover_text(shared_work);
                            ui.add_space(6.0_f32);
                        }
                    }
                    for entry in items(history, "encounters") {
                        let ref_str = s(entry, "reference");
                        ui.push_id(ref_str, |ui| {
                            row_card(ui).show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                let ev = reader::event(events, ref_str);
                                let dir_kind = s(entry, "direction");
                                ui.horizontal_wrapped(|ui| {
                                    match dir_kind {
                                        "sent" => {
                                            theme::badge(
                                                ui,
                                                &format!("From {owner}"),
                                                owner_color,
                                            );
                                        }
                                        "received" => {
                                            if partner_is_op {
                                                neutral_glass_badge(
                                                    ui,
                                                    &format!("From {partner}"),
                                                );
                                            } else {
                                                theme::badge(
                                                    ui,
                                                    &format!("From {partner}"),
                                                    partner_color,
                                                );
                                            }
                                        }
                                        _ => {
                                            let shared_label = format!("Shared by {partner}");
                                            neutral_glass_badge(ui, &shared_label);
                                        }
                                    }
                                    ui.label(
                                        design::semibold(title(s(entry, "kind")), 15.0_f32)
                                            .color(p.text),
                                    );
                                    ui.label(
                                        RichText::new(s(entry, "created_utc"))
                                            .monospace()
                                            .size(11.0_f32)
                                            .color(p.muted),
                                    );
                                });
                                if let Some(ev) = ev {
                                    let body = &ev["body"];
                                    if let Some(extract) = [
                                        "text",
                                        "reason",
                                        "title",
                                        "contribution",
                                        "finding",
                                        "description",
                                    ]
                                    .iter()
                                    .find_map(|key| {
                                        body[*key].as_str().filter(|v| !v.trim().is_empty())
                                    }) {
                                        let (speaker_name, speaker_col) = match dir_kind {
                                            "sent" => (owner.to_owned(), p.ink(owner_color)),
                                            "received" => (
                                                partner.to_owned(),
                                                if partner_is_op {
                                                    map::operator_neutral_ink(p)
                                                } else {
                                                    p.ink(partner_color)
                                                },
                                            ),
                                            _ => {
                                                let raw_sender = reader::sender(&self.names, ev);
                                                let short = raw_sender
                                                    .strip_suffix(" · operator")
                                                    .unwrap_or(&raw_sender)
                                                    .to_owned();
                                                let actor_id = s(ev, "actor");
                                                let actor_is_op = ev["invocation"].is_null()
                                                    || matches!(
                                                        actor_id.to_ascii_lowercase().as_str(),
                                                        "user" | "studio-evaluator" | "operator"
                                                    );
                                                let col = if actor_is_op {
                                                    map::operator_neutral_ink(p)
                                                } else {
                                                    p.ink(color_for(actor_id))
                                                };
                                                (short, col)
                                            }
                                        };
                                        let clean = map::strip_inline_markdown(extract);
                                        ui.add_space(3.0_f32);
                                        map::paint_speaker_quote(
                                            ui,
                                            &speaker_name,
                                            speaker_col,
                                            &clean,
                                            2,
                                            theme::SMALL_TEXT,
                                            p.text,
                                            true,
                                        )
                                        .on_hover_ui(|ui| {
                                            ui.label(format!(
                                                "{speaker_name}: “{}”",
                                                map::truncate_words_clean(&clean, 480)
                                            ));
                                        });
                                    }
                                }
                                if activity_count != 1 {
                                    let work = self.names.work(s(entry, "work"));
                                    ui.add_space(2.0_f32);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(map::truncate_words_clean(work, 120))
                                                .small()
                                                .color(p.muted),
                                        )
                                        .wrap(),
                                    )
                                    .on_hover_text(work);
                                }
                                ui.add_space(4.0_f32);
                                ui.horizontal_wrapped(|ui| {
                                    link(ui, "Open exchange ↗", &entry["reference"], &mut action);
                                    link(ui, "In reply to ↗", &entry["linked_to"], &mut action);
                                });
                            });
                            ui.add_space(6.0_f32);
                        });
                    }
                    let total = history["total"].as_u64().unwrap_or(0) as usize;
                    let old_page = self.encounters / PAGE;
                    let mut page = old_page;
                    widgets::pager(ui, &mut page, total, PAGE, "encounters");
                    if page != old_page {
                        action = Some(Action::Page {
                            encounters: page * PAGE,
                            revisions: self.revisions,
                        });
                    }
                }
                2 => {
                    if history["revision_count"] == 0 {
                        ui.weak("No peer note yet.");
                    }
                    for revision in items(history, "revisions") {
                        ui.push_id(s(revision, "reference"), |ui| {
                            row_card(ui).show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        design::semibold(
                                            format!("Revision {}", revision["revision"]),
                                            15.0_f32,
                                        )
                                        .color(p.text),
                                    );
                                    let retired = revision["status"] == "retired";
                                    design::pill_tag(
                                        ui,
                                        if retired {
                                            "Retired"
                                        } else {
                                            "Saved peer note"
                                        },
                                        if retired { p.muted } else { owner_color },
                                        false,
                                        false,
                                    );
                                    if revision["reference"] == history["current"]["reference"] {
                                        theme::badge(ui, "Latest", TEAL);
                                    }
                                    if ui
                                        .small_button("Decision trace")
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        action =
                                            Some(Action::Trace(s(revision, "reference").into()));
                                    }
                                    link(
                                        ui,
                                        "Read this revision ↗",
                                        &revision["reference"],
                                        &mut action,
                                    );
                                });
                                ui.add_space(3.0_f32);
                                let work = self.names.work(s(revision, "work"));
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(map::truncate_words_clean(work, 120))
                                            .size(theme::SMALL_TEXT)
                                            .color(p.muted),
                                    )
                                    .wrap(),
                                )
                                .on_hover_text(work);
                            });
                            ui.add_space(6.0_f32);
                        });
                    }
                    let total = history["revision_count"].as_u64().unwrap_or(0) as usize;
                    let old_page = self.revisions / PAGE;
                    let mut page = old_page;
                    widgets::pager(ui, &mut page, total, PAGE, "revisions");
                    if page != old_page {
                        action = Some(Action::Page {
                            encounters: self.encounters,
                            revisions: page * PAGE,
                        });
                    }
                }
                3 => {
                    if let Some(trace) = &view.trace {
                        let rev = s(trace, "reference").rsplit('@').next().unwrap_or_default();
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                design::semibold(format!("Revision {rev}"), 15.0_f32).color(p.text),
                            );
                            theme::badge(
                                ui,
                                &format!("{} cue decisions", trace["cue_decisions"]),
                                PURPLE,
                            );
                            theme::badge(
                                ui,
                                &format!("{} full-body decisions", trace["body_decisions"]),
                                TEAL,
                            );
                        });
                        if let Some(reads) = trace["recipient_inputs"]
                            .as_array()
                            .filter(|v| !v.is_empty())
                        {
                            ui.add_space(6.0_f32);
                            row_card(ui).show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                egui::CollapsingHeader::new(format!(
                                    "Shared edition received in {} peer {}",
                                    reads.len(),
                                    if reads.len() == 1 {
                                        "decision"
                                    } else {
                                        "decisions"
                                    }
                                ))
                                .id_salt(("shared-edition-inputs", s(trace, "reference")))
                                .show(ui, |ui| {
                                    let max_page = reads.len().saturating_sub(1) / PAGE;
                                    self.recipient_page = self.recipient_page.min(max_page);
                                    for input in
                                        reads.iter().skip(self.recipient_page * PAGE).take(PAGE)
                                    {
                                        ui.push_id(s(input, "decision"), |ui| {
                                            ui.add_space(4.0_f32);
                                            egui::Frame::new()
                                                .fill(p.field)
                                                .stroke(Stroke::new(0.85_f32, p.border))
                                                .corner_radius(6)
                                                .inner_margin(egui::Margin::symmetric(10, 7))
                                                .show(ui, |ui| {
                                                    ui.set_min_width(ui.available_width());
                                                    ui.label(
                                                        design::semibold(
                                                            format!(
                                                                "{} · {}",
                                                                self.names.persona(s(input, "reader")),
                                                                s(input, "accepted_utc")
                                                            ),
                                                            15.0_f32,
                                                        )
                                                        .color(p.text),
                                                    );
                                                    let work = self.names.work(s(input, "work"));
                                                    wrapped_label(
                                                        ui,
                                                        RichText::new(excerpt(work, 120))
                                                            .size(theme::SMALL_TEXT)
                                                            .color(p.muted),
                                                        2,
                                                    )
                                                    .on_hover_text(work);
                                                    ui.add_space(3.0_f32);
                                                    ui.horizontal_wrapped(|ui| {
                                                        link(
                                                            ui,
                                                            "Owner’s message ↗",
                                                            &input["shared_via"],
                                                            &mut action,
                                                        );
                                                        link(
                                                            ui,
                                                            "Recipient input ↗",
                                                            &input["input"],
                                                            &mut action,
                                                        );
                                                        link(
                                                            ui,
                                                            "Recipient decision ↗",
                                                            &input["decision"],
                                                            &mut action,
                                                        );
                                                    });
                                                });
                                        });
                                    }
                                    widgets::pager(
                                        ui,
                                        &mut self.recipient_page,
                                        reads.len(),
                                        PAGE,
                                        "peer decisions",
                                    );
                                });
                            });
                        }
                        ui.add_space(6.0_f32);
                        let decisions = trace["decisions"]
                            .as_array()
                            .map(Vec::as_slice)
                            .unwrap_or_default();
                        let max_page = decisions.len().saturating_sub(1) / PAGE;
                        self.trace_page = self.trace_page.min(max_page);
                        for row in decisions.iter().skip(self.trace_page * PAGE).take(PAGE) {
                            ui.push_id(s(row, "decision"), |ui| {
                                row_card(ui).show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    let work = self.names.work(s(row, "work"));
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            design::semibold(excerpt(work, 100), 15.0_f32)
                                                .color(p.text),
                                        )
                                        .on_hover_text(work);
                                        ui.label(
                                            RichText::new(s(row, "accepted_utc"))
                                                .monospace()
                                                .size(11.0_f32)
                                                .color(p.muted),
                                        );
                                    });
                                    ui.add_space(4.0_f32);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 4.0_f32);
                                        for signal in
                                            items(row, "signals").filter_map(Value::as_str)
                                        {
                                            let (label, tone) = match signal {
                                                "authored" => ("Authored revision", TEAL),
                                                "cue" => ("Address supplied", PURPLE),
                                                "selected_body" => ("Selected body received", TEAL),
                                                "read_body" => ("Read result received", theme::BLUE),
                                                "returned_body" => {
                                                    ("Write result received", theme::GREEN)
                                                }
                                                "selected_for_next" => {
                                                    ("Selected for next input", theme::ACCENT)
                                                }
                                                "requested_read" => ("Requested read", theme::BLUE),
                                                "revised_from" => {
                                                    ("Revised from this version", PURPLE)
                                                }
                                                "cited_in_message" => {
                                                    ("Cited in peer message", theme::ACCENT)
                                                }
                                                _ => (signal, p.muted),
                                            };
                                            design::pill_tag(ui, label, tone, false, false);
                                        }
                                    });
                                    ui.add_space(5.0_f32);
                                    ui.horizontal_wrapped(|ui| {
                                        link(ui, "Open input ↗", &row["input"], &mut action);
                                        link(ui, "Open decision ↗", &row["decision"], &mut action);
                                    });
                                });
                                ui.add_space(6.0_f32);
                            });
                        }
                        widgets::pager(
                            ui,
                            &mut self.trace_page,
                            decisions.len(),
                            PAGE,
                            "decisions",
                        );
                    }
                }
                _ => {
                    let note = &view.account;
                    if note.is_null() {
                        row_card(ui).show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.label(design::semibold("No peer note yet", 15.0_f32).color(p.text));
                            ui.add_space(2.0_f32);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!(
                                        "{owner} has not written a peer note about working with {partner} yet."
                                    ))
                                    .color(p.muted),
                                )
                                .wrap(),
                            );
                            ui.add_space(6.0_f32);
                            if ui
                                .button("Browse their encounters")
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.tab = 1;
                                self.tab_user_chosen = true;
                            }
                        });
                        return;
                    }
                    row_card(ui).show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            eyebrow(
                                ui,
                                if note["status"] == "retired" {
                                    "Retired peer note"
                                } else {
                                    "Peer note"
                                },
                            );
                            ui.label(
                                RichText::new(format!(
                                    "Revision {}",
                                    history["current"]["revision"]
                                ))
                                .monospace()
                                .size(11.0_f32)
                                .color(p.muted),
                            );
                        });
                        ui.add_space(4.0_f32);
                        if note["status"] == "retired" {
                            document::message_markdown(ui, s(note, "reason"));
                        } else {
                            document::message_markdown(ui, s(note, "interpretation"));
                            ui.add_space(8.0_f32);
                            eyebrow(ui, "Scope and uncertainty");
                            document::message_markdown(ui, s(note, "scope"));
                            ui.add_space(8.0_f32);
                            eyebrow(ui, "Cited experiences");
                            ui.add_space(2.0_f32);
                            ui.horizontal_wrapped(|ui| {
                                for citation in items(note, "evidence") {
                                    let reference = s(citation, "experience");
                                    let label = format!(
                                        "{} · {}",
                                        title(s(citation, "kind")),
                                        reference
                                            .trim_start_matches("experience:")
                                            .trim_end_matches("@1")
                                    );
                                    link(ui, &label, &citation["experience"], &mut action);
                                }
                            });
                        }
                        if let Some(call) = note["decision"].as_str() {
                            ui.add_space(8.0_f32);
                            if ui
                                .small_button("Open authoring decision ↗")
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                action = Some(Action::Inspect(format!("experience:{call}@1")));
                            }
                        }
                    });
                }
            }
        });
        action
    }
}

pub(super) fn work_name<'a>(status: &'a Value, id: &'a str) -> &'a str {
    items(status, "work")
        .find(|p| p["body"]["id"] == id)
        .map(|p| activity_title(&p["body"]))
        .unwrap_or(id)
}
fn role(kind: Kind) -> &'static str {
    match kind {
        Kind::Persona => "persona",
        Kind::Operator => "operator",
    }
}
fn items<'a>(value: &'a Value, field: &str) -> impl Iterator<Item = &'a Value> {
    value[field].as_array().into_iter().flatten()
}
fn wrapped_label(
    ui: &mut Ui,
    text: impl Into<egui::WidgetText>,
    max_rows: usize,
) -> egui::Response {
    let mut job = text.into().into_layout_job(
        ui.style(),
        egui::FontSelection::Default,
        egui::Align::Min,
    );
    Arc::make_mut(&mut job).wrap.max_rows = max_rows;
    ui.add(egui::Label::new(job).wrap())
}
fn neutral_glass_badge(ui: &mut Ui, text: &str) {
    let p = theme::palette(ui);
    let fill = map::operator_glass_fill(p, false);
    let ink = p.ink_on(p.muted, fill);
    let rich = RichText::new(text).size(theme::SMALL_TEXT).color(ink);
    let frame = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.8_f32, p.border))
        .inner_margin(egui::Margin::symmetric(6, 2))
        .corner_radius(6);
    let galley = egui::WidgetText::from(rich).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    let desired = galley.size() + frame.total_margin().sum();
    ui.allocate_ui_with_layout(
        desired,
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            frame.show(ui, |ui| {
                ui.add(
                    egui::Label::new(galley)
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .selectable(false),
                );
            });
        },
    );
}

fn peer_selector_pill(
    ui: &mut Ui,
    partner: &str,
    partner_color: Color32,
    partner_is_op: bool,
    contact_count: u64,
) -> egui::Response {
    let p = theme::palette(ui);
    let dark = p.dark;
    let max_text_w = (ui.available_width() - 56.0_f32).clamp(80.0_f32, 220.0_f32);
    let galley = egui::WidgetText::from(design::semibold(partner, 15.5_f32)).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        max_text_w,
        egui::FontSelection::Default,
    );
    let dot_space = 12.0_f32;
    let chev_w = 12.0_f32;
    let pad_x = 9.0_f32;
    let pill_w = (pad_x + dot_space + galley.size().x + 6.0_f32 + chev_w + pad_x).ceil();
    let pill_h = 28.0_f32;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(pill_w, pill_h), egui::Sense::click());
    let hovered = resp.hovered() || resp.has_focus();
    let fill = if partner_is_op {
        map::operator_glass_fill(p, hovered)
    } else if hovered {
        p.panel
            .lerp_to_gamma(partner_color, if dark { 0.22_f32 } else { 0.12_f32 })
    } else {
        p.field
            .lerp_to_gamma(partner_color, if dark { 0.11_f32 } else { 0.06_f32 })
    };
    let border = if resp.has_focus() {
        p.accent
    } else if partner_is_op {
        if hovered {
            p.border.lerp_to_gamma(p.text, 0.28_f32)
        } else {
            p.border
        }
    } else if hovered {
        p.ink_on(partner_color, fill)
    } else {
        p.border_for(partner_color)
    };
    let fg = if partner_is_op {
        p.ink_on(p.text, fill)
    } else {
        p.ink_on(partner_color, fill)
    };
    ui.painter().rect(
        rect,
        7.0_f32,
        fill,
        Stroke::new(if hovered { 1.2_f32 } else { 1.0_f32 }, border),
        egui::StrokeKind::Inside,
    );
    let dot_center = egui::pos2(rect.left() + pad_x + 3.5_f32, rect.center().y);
    if partner_is_op {
        ui.painter().circle_stroke(
            dot_center,
            3.0_f32,
            Stroke::new(1.15_f32, map::operator_neutral_ink(p)),
        );
    } else {
        ui.painter().circle_filled(dot_center, 3.2_f32, fg);
    }
    ui.painter().galley(
        egui::pos2(
            rect.left() + pad_x + dot_space,
            rect.center().y - galley.size().y * 0.5_f32,
        ),
        galley,
        fg,
    );
    let chev_rect = egui::Rect::from_center_size(
        egui::pos2(rect.right() - pad_x - chev_w * 0.5_f32, rect.center().y),
        egui::vec2(chev_w, chev_w),
    );
    theme::paint_icon(
        ui.painter(),
        chev_rect,
        Icon::ChevronDown,
        if hovered { fg } else { p.muted },
    );
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), partner)
    });
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_ui(|ui| {
            ui.label(format!(
                "Switch peer ({})",
                counted(contact_count, "contact", "contacts")
            ));
        })
}

fn normalize_scope_state_label(
    raw: &str,
    stage_person: Option<&stage::model::PersonaNow>,
) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("stopped") {
        return "☾ Stopped · stays asleep".to_owned();
    }
    if matches!(
        raw,
        "No task participation" | "Activity ended" | "Left this activity" | "Declined invitation"
    ) {
        return "Quiet".to_owned();
    }
    if raw == "Participating" && !stage_person.is_some_and(|p| p.state.is_live()) {
        return "Quiet".to_owned();
    }
    if let Some(p) = stage_person {
        match p.state {
            stage::model::NowState::Stopped => return "☾ Stopped · stays asleep".to_owned(),
            stage::model::NowState::Idle
            | stage::model::NowState::Declined
            | stage::model::NowState::Departed => return "Quiet".to_owned(),
            _ => {}
        }
    }
    raw.to_owned()
}

fn row_card(ui: &Ui) -> egui::Frame {
    let p = theme::palette(ui);
    egui::Frame::new()
        .fill(p.panel)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(7)
        .inner_margin(egui::Margin::symmetric(12, 9))
        .shadow(p.shadow())
}
fn link(ui: &mut Ui, label: &str, reference: &Value, action: &mut Option<Action>) {
    if let Some(reference) = reference.as_str() {
        if ui
            .small_button(label)
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(reference)
            .clicked()
        {
            *action = Some(Action::Inspect(reference.into()));
        }
    }
}

fn is_relationship_event_kind(kind: &str) -> bool {
    matches!(
        kind,
        "invitation"
            | "invitation_response"
            | "message"
            | "reply"
            | "user_message"
            | "requester_message"
            | "requester_review"
            | "contribution_proposal"
            | "handoff_offered"
            | "handoff_resolved"
            | "asset_feedback"
            | "user_acceptance"
            | "requirements_amended"
            | "commitment_changed"
            | "delivery"
            | "outcome_changed"
            | "package_review"
            | "participation_left"
            | "responsibility_accepted"
            | "agreement_proposed"
            | "agreement_response"
    )
}

impl App {
    fn relationships_affected_since(&self, seen_cursor: i64) -> bool {
        if seen_cursor <= 0 || self.cursor < seen_cursor {
            return true;
        }
        let last_seq = self
            .events
            .last()
            .and_then(|e| e["event"].as_i64())
            .unwrap_or(0);
        if last_seq < self.cursor {
            return true;
        }
        if let Some(first_seq) = self.events.first().and_then(|e| e["event"].as_i64()) {
            if first_seq > seen_cursor + 1 {
                return true;
            }
        }
        let persona = self.persona.as_str();
        let trace_active =
            self.relationships.tab == 3 && self.relationships.trace_reference.is_some();
        let mut persona_works: Option<BTreeSet<&str>> = None;
        for e in self.events.iter().rev() {
            let Some(seq) = e["event"].as_i64() else {
                continue;
            };
            if seq <= seen_cursor {
                break;
            }
            let actor = s(e, "actor");
            let target = s(e, "target");
            if actor == persona || target == persona {
                return true;
            }
            let kind = s(e, "kind");
            let body = &e["body"];
            if kind == "asset_feedback" && s(body, "recipient") == persona {
                return true;
            }
            if kind == "handoff_resolved"
                && (s(body, "from") == persona || s(body, "to") == persona)
            {
                return true;
            }
            if trace_active && kind == "tool_result" && s(body, "tool") == "asset.read" {
                return true;
            }
            let work_scoped_event = is_relationship_event_kind(kind)
                && (target == "*"
                    || matches!(kind, "asset_feedback" | "handoff_resolved" | "user_acceptance"));
            if work_scoped_event {
                let works = persona_works.get_or_insert_with(|| {
                    self.records("participation")
                        .iter()
                        .filter(|p| p["body"]["persona"] == persona)
                        .map(|p| s(&p["body"], "work"))
                        .filter(|w| !w.is_empty())
                        .collect()
                });
                if works.contains(s(e, "work")) {
                    return true;
                }
            }
        }
        false
    }

    fn relationship_scope_state(&self, id: &str, work_filter: Option<&str>) -> String {
        let stage_model = (self.error.is_none() && self.stage.model.records_generation > 0)
            .then_some(self.stage.model.as_ref());
        if let Some(wid) = work_filter {
            let stopped_on_work = self.records("participation").iter().any(|r| {
                r["body"]["work"] == wid
                    && r["body"]["persona"] == id
                    && matches!(s(&r["body"]["continuation"], "kind"), "stop" | "stopped")
            });
            if stopped_on_work {
                return "☾ Stopped · stays asleep".to_owned();
            }
            let raw = self.persona_state_in(id, wid);
            return normalize_scope_state_label(
                &raw,
                stage_model.and_then(|m| m.persona_in_work(id, wid)),
            );
        }
        if let Some(person_now) = stage_model.and_then(|m| m.persona(id)) {
            return match person_now.state {
                stage::model::NowState::Stopped => "☾ Stopped · stays asleep".to_owned(),
                stage::model::NowState::Idle
                | stage::model::NowState::Declined
                | stage::model::NowState::Departed => "Quiet".to_owned(),
                stage::model::NowState::Ready => "Ready to continue".to_owned(),
                _ => person_now.state.label().to_owned(),
            };
        }
        let open_works: BTreeSet<&str> = self
            .records("work")
            .iter()
            .filter(|r| r["body"]["phase"] == "open")
            .filter_map(|r| r["body"]["id"].as_str())
            .collect();
        let any_stopped_open = self.records("participation").iter().any(|r| {
            r["body"]["persona"] == id
                && open_works.contains(s(&r["body"], "work"))
                && matches!(s(&r["body"]["continuation"], "kind"), "stop" | "stopped")
        });
        if any_stopped_open {
            "☾ Stopped · stays asleep".to_owned()
        } else {
            "Quiet".to_owned()
        }
    }

    pub(super) fn show_relationships(&mut self, ui: &mut Ui) {
        self.show_relationships_in_work(ui, None);
    }

    pub(super) fn show_relationships_in_work(&mut self, ui: &mut Ui, work: Option<&str>) {
        let ctx = ui.ctx().clone();
        let work_scope = work.filter(|w| !w.is_empty()).map(str::to_owned);
        if self.relationships.owner != self.persona || self.relationships.work != work_scope {
            self.relationships
                .select(&self.persona, work_scope.clone(), None);
            self.relationships.seen_cursor = Some(self.cursor);
            self.relationships.load(&ctx, &self.root);
        }
        self.relationships.poll();
        if self.relationships.seen_cursor != Some(self.cursor)
            && self.relationships.pending.is_none()
        {
            let should_reload = match self.relationships.seen_cursor {
                None => true,
                Some(seen) => self.relationships_affected_since(seen),
            };
            self.relationships.seen_cursor = Some(self.cursor);
            if should_reload {
                self.relationships.contacts = None;
                let prior = self.relationships.result.take();
                self.relationships.load(&ctx, &self.root);
                self.relationships.result = prior;
            }
        }
        let profile = self.tool == Some(Tool::Profile)
            && self.profile_view == people::ProfileView::Connections;
        let page_scrolls = profile && Self::constrained_sheet_layout(ui);
        let avail_w = ui.available_width();
        let split_mode = avail_w >= 860.0_f32;
        let on_map = !split_mode && profile && !self.relationships.map.detail;
        let work_filter = work_scope.as_deref();
        self.relationships
            .ensure_name_cache(&self.snapshot.status, self.home_index.generation);
        if split_mode || !on_map {
            self.relationships
                .ensure_parsed_contacts(self.home_index.generation);
        }
        let mut state_ids: Vec<String> = vec![self.persona.clone()];
        if let Some(Ok(view)) = &self.relationships.result {
            let _ = self.persona_sigil_spec(&self.persona, work_filter);
            if let Some(sel) = view.selected.as_ref().filter(|p| p.kind == Kind::Persona) {
                let _ = self.persona_sigil_spec(&sel.id, work_filter);
                if !state_ids.iter().any(|x| x == &sel.id) {
                    state_ids.push(sel.id.clone());
                }
            }
            if split_mode || on_map {
                for row in view.contacts.iter() {
                    if row["counterpart"]["kind"] == "persona" {
                        if let Some(id) = row["counterpart"]["id"].as_str() {
                            let _ = self.persona_sigil_spec(id, work_filter);
                            if !state_ids.iter().any(|x| x == id) {
                                state_ids.push(id.to_owned());
                            }
                        }
                    }
                }
            }
        }
        let scope_states: HashMap<String, String> = state_ids
            .into_iter()
            .map(|id| {
                let st = self.relationship_scope_state(&id, work_filter);
                (id, st)
            })
            .collect();
        let cohort_colors = Arc::clone(&self.relationships.names.colors);
        let mut back_to_map = false;
        let selected = {
            let persona = &self.persona;
            let events = &self.events;
            let flow_ledger = &self.flow_ledger;
            let home_index = &self.home_index;
            let stage_model = (self.error.is_none() && self.stage.model.records_generation > 0)
                .then_some(self.stage.model.as_ref());
            let cache_key = (
                self.home_index.generation,
                self.snapshot_generation,
                self.snapshot.active.len(),
                self.snapshot.active_effects.len(),
                runner_workers_sig(&self.runner_observation),
            );
            let sigil_cache = self.persona_sigil_cache.borrow();
            let color_for = |id: &str| -> Color32 {
                stage_model
                    .and_then(|m| m.persona(id))
                    .map(|p| p.color)
                    .or_else(|| cohort_colors.get(id).copied())
                    .unwrap_or_else(|| theme::persona_color(id))
            };
            let state_for = |id: &str| -> Option<String> { scope_states.get(id).cloned() };
            let paint_sigil = |ui: &Ui, rect: egui::Rect, id: &str| {
                if !ui.is_rect_visible(rect) {
                    return;
                }
                let spec = stage_model
                    .and_then(|m| m.persona(id))
                    .filter(|p| work_filter.is_none() || p.work.as_deref() == work_filter)
                    .map(|p| p.sigil)
                    .or_else(|| {
                        if sigil_cache.key != cache_key {
                            return None;
                        }
                        match work_filter {
                            None => sigil_cache.global.get(id).copied(),
                            Some(work) => {
                                sigil_cache.by_work.get(work).and_then(|m| m.get(id)).copied()
                            }
                        }
                    })
                    .unwrap_or_else(|| design::PersonaSigilSpec::seeded(id));
                design::persona_sigil(
                    ui,
                    rect,
                    home_index.persona_label(id),
                    color_for(id),
                    &spec,
                );
            };
            let panel = &mut self.relationships;
            if split_mode {
                let split_ready = panel
                    .result
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .map(|v| (Arc::clone(&v.contacts), v.selected.clone()));
                if let Some((contacts_arc, active_contact)) = split_ready {
                    if contacts_arc.is_empty() {
                        if let Some(wid) = panel.work.as_deref() {
                            ui.weak(format!(
                                "No contacts or exchanges recorded in “{}” yet. Switch Scope to “All activities” to view workspace-wide correspondence.",
                                panel.names.work(wid)
                            ));
                        } else {
                            ui.weak("No named contacts have been recorded yet.");
                        }
                        None
                    } else {
                        let gap = 12.0_f32;
                        let left_w = ((avail_w - gap) * 0.46_f32).floor().max(360.0_f32);
                        let right_w = (avail_w - gap - left_w).max(380.0_f32);
                        let avail_h = ui.available_height().max(380.0_f32);
                        let mut map_action = None;
                        let mut dossier_action = None;
                        let prev_x = ui.spacing().item_spacing.x;
                        let render_left =
                            |ui: &mut Ui, panel: &mut Panel, out: &mut Option<Action>| {
                                ui.set_width(left_w);
                                ui.set_max_width(left_w);
                                ui.spacing_mut().item_spacing.x = prev_x;
                                *out = panel.map.show(
                                    ui,
                                    &panel.names,
                                    persona,
                                    panel.work.as_deref(),
                                    &contacts_arc,
                                    events,
                                    flow_ledger,
                                    active_contact.as_ref(),
                                    true,
                                    page_scrolls,
                                    &paint_sigil,
                                    &color_for,
                                    &state_for,
                                );
                            };
                        let render_right =
                            |ui: &mut Ui, panel: &mut Panel, out: &mut Option<Action>| {
                                ui.set_width(right_w);
                                ui.set_max_width(right_w);
                                ui.spacing_mut().item_spacing.x = prev_x;
                                *out = panel.show(
                                    ui,
                                    events,
                                    page_scrolls,
                                    &paint_sigil,
                                    &color_for,
                                    &state_for,
                                );
                            };
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            if page_scrolls {
                                ui.vertical(|ui| render_left(ui, &mut *panel, &mut map_action));
                                ui.vertical(|ui| {
                                    render_right(ui, &mut *panel, &mut dossier_action)
                                });
                            } else {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(left_w, avail_h),
                                    egui::Layout::top_down(egui::Align::Min),
                                    |ui| render_left(ui, &mut *panel, &mut map_action),
                                );
                                ui.allocate_ui_with_layout(
                                    egui::vec2(right_w, avail_h),
                                    egui::Layout::top_down(egui::Align::Min),
                                    |ui| render_right(ui, &mut *panel, &mut dossier_action),
                                );
                            }
                        });
                        map_action.or(dossier_action)
                    }
                } else {
                    match &panel.result {
                        Some(Err(error)) => {
                            ui.colored_label(ui.visuals().error_fg_color, error);
                            ui.button("Retry").clicked().then_some(Action::Refresh)
                        }
                        _ => {
                            ui.horizontal(|ui| {
                                design::inline_calm_spinner(
                                    ui,
                                    15.0_f32,
                                    theme::palette(ui).accent,
                                );
                                ui.weak("Loading contacts…");
                            });
                            None
                        }
                    }
                }
            } else if on_map {
                match &panel.result {
                    Some(Ok(view)) if view.contacts.is_empty() && panel.work.is_some() => {
                        let wid = panel.work.as_deref().unwrap_or_default();
                        ui.weak(format!(
                            "No contacts or exchanges recorded in “{}” yet. Switch Scope to “All activities” to view workspace-wide correspondence.",
                            panel.names.work(wid)
                        ));
                        None
                    }
                    Some(Ok(view)) => panel.map.show(
                        ui,
                        &panel.names,
                        persona,
                        panel.work.as_deref(),
                        &view.contacts,
                        events,
                        flow_ledger,
                        view.selected.as_ref(),
                        false,
                        page_scrolls,
                        &paint_sigil,
                        &color_for,
                        &state_for,
                    ),
                    Some(Err(error)) => {
                        ui.colored_label(ui.visuals().error_fg_color, error);
                        ui.button("Retry").clicked().then_some(Action::Refresh)
                    }
                    None => {
                        ui.horizontal(|ui| {
                            design::inline_calm_spinner(ui, 15.0_f32, theme::palette(ui).accent);
                            ui.weak("Loading contacts…");
                        });
                        None
                    }
                }
            } else if profile && ui.link("← All contacts").clicked() {
                panel.map.detail = false;
                panel.exchanges.clear();
                back_to_map = true;
                None
            } else {
                panel.show(ui, events, page_scrolls, &paint_sigil, &color_for, &state_for)
            }
        };
        if back_to_map {
            return;
        }
        let allow_escape = self.dialog.is_none() && !self.workspace_find.open;
        let reading = reader::show(
            &ctx,
            &self.relationships.names,
            &self.events,
            &mut self.relationships.exchanges,
            allow_escape,
        );
        match reading.or(selected) {
            Some(Action::Inspect(reference))
                if reader::event(&self.events, &reference).is_some() =>
            {
                if self.relationships.exchanges.last() != Some(&reference) {
                    self.relationships.exchanges.push(reference);
                }
                return;
            }
            Some(Action::Inspect(reference) | Action::Raw(reference)) => {
                self.relationships.exchanges.clear();
                self.open_resource(&ctx, reference);
                return;
            }
            Some(Action::Agreement { work, edition }) => {
                self.relationships.exchanges.clear();
                self.select_activity(&work);
                self.show_agreements(Some(edition));
                return;
            }
            Some(Action::Trace(reference)) => {
                self.relationships.tab = 3;
                self.relationships.trace_reference = Some(reference);
                self.relationships.trace_page = 0;
                self.relationships.recipient_page = 0;
            }
            Some(Action::Refresh) => {
                self.relationships.contacts = None;
            }
            Some(Action::Select(person)) => {
                let work = self.relationships.work.clone();
                self.relationships.select(&self.persona, work, Some(person));
                if on_map {
                    self.relationships.map.detail = true;
                    self.relationships.tab = 1;
                }
            }
            Some(Action::Reverse(next)) => {
                let old = Contact::persona(&self.persona);
                let work = self.relationships.work.clone();
                self.persona = next;
                self.relationships.select(&self.persona, work, Some(old));
                if profile {
                    self.relationships.map.detail = true;
                    self.relationships.tab = 1;
                }
            }
            Some(Action::Page {
                encounters,
                revisions,
            }) => {
                self.relationships.encounters = encounters;
                self.relationships.revisions = revisions;
            }
            None => return,
        }
        self.relationships.load(&ctx, &self.root);
    }
}
