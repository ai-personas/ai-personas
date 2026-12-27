//! Browse handoffs by edition, not by the union of the asset revisions they list.
use super::*;
use crate::desktop::renderers::probe_path;
use std::collections::{hash_map::DefaultHasher, HashMap, HashSet};
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ArtifactView {
    Retained,
    Editions,
    Workspace,
}

struct CachedEditionRow {
    delivery_index: usize,
    reference: String,
    reference_lower: String,
    title: String,
    title_lower: String,
    owner: String,
    owner_label: String,
    owner_label_lower: String,
    owner_is_persona: bool,
    owner_hue: Color32,
    scope_label: String,
    scope_tint: Color32,
    file_count_label: String,
    notice_label: Option<String>,
    notice_pending_event: bool,
    supported_excerpt: Option<String>,
    artifacts: Vec<(String, String)>,
}

struct MatchedFile {
    path: String,
    tag: &'static str,
    color: Color32,
    hover: String,
}

struct MatchedEdition {
    row_idx: usize,
    found: Option<MatchedFile>,
}

#[derive(Default)]
struct AssetPathsIndex {
    stamp: Option<(u64, usize)>,
    paths: HashMap<String, (String, String)>,
}

struct PickerRow {
    id: String,
    title: String,
    title_excerpt: String,
    deliveries: usize,
    editions_label: String,
}

#[derive(Default)]
struct PickerCache {
    checked_gen: Option<u64>,
    stamp: Option<u64>,
    rows: Vec<PickerRow>,
}

#[derive(Default)]
pub(super) struct List {
    work: String,
    query: String,
    matched_query: String,
    page: usize,
    checked_gen: Option<u64>,
    rows_stamp: Option<(u64, u64)>,
    matched_assets_stamp: Option<(u64, usize)>,
    rows: Vec<CachedEditionRow>,
    has_pending_notice: bool,
    notice_events_stamp: (usize, Option<i64>),
    matches: Vec<MatchedEdition>,
    matches_valid: bool,
    asset_paths: AssetPathsIndex,
    picker: PickerCache,
    cached_title: String,
    cached_title_short: String,
}

impl List {
    fn reset_for_work(&mut self, work: &str) {
        self.work.clear();
        self.work.push_str(work);
        self.query.clear();
        self.matched_query.clear();
        self.page = 0;
        self.checked_gen = None;
        self.rows_stamp = None;
        self.matched_assets_stamp = None;
        self.rows.clear();
        self.has_pending_notice = false;
        self.notice_events_stamp = (0, None);
        self.matches.clear();
        self.matches_valid = false;
        self.cached_title.clear();
        self.cached_title_short.clear();
    }
}

fn write_handle(buf: &mut String, record: &Value) {
    buf.clear();
    let r = &record["reference"];
    let _ = write!(buf, "{}:{}@{}", s(r, "kind"), s(r, "id"), r["revision"]);
}

impl App {
    pub(super) fn browse_editions(&mut self) {
        self.clear_file_preview();
        self.artifact_mode = ArtifactView::Editions;
        self.tool = Some(Tool::Artifacts);
    }

    /// A projected notice for navigation, not the verification done at read/save.
    pub(super) fn indexed_issue(&self, reference: &str, body: &Value) -> Option<&Value> {
        let seq = self.home_index.delivery_issue(reference)?;
        let i = self
            .events
            .binary_search_by_key(&seq, |e| e["event"].as_i64().unwrap_or(0))
            .ok()?;
        let e = &self.events[i];
        (e["actor"] == body["owner"]
            && e["work"] == body["work"]
            && e["body"]["title"] == body["title"]
            && e["body"]["scope"] == body["scope"])
            .then_some(e)
    }

    fn ensure_edition_asset_paths(&mut self) {
        let stamp = (self.snapshot.assets_version, self.snapshot.assets.len());
        if self.edition_list.asset_paths.stamp == Some(stamp) {
            return;
        }
        let map = &mut self.edition_list.asset_paths.paths;
        map.clear();
        map.reserve(self.snapshot.assets.len());
        for a in self.snapshot.assets.iter() {
            let rf = s(a, "reference");
            if !rf.is_empty() {
                let path = s(&a["body"], "path");
                map.insert(rf.to_owned(), (path.to_owned(), path.to_lowercase()));
            }
        }
        self.edition_list.asset_paths.stamp = Some(stamp);
    }

    fn sync_edition_rows_and_matches(&mut self, query_changed: bool) {
        let cur_gen = self.home_index.generation;
        let cur_assets_stamp = (self.snapshot.assets_version, self.snapshot.assets.len());
        let cur_events_stamp = (
            self.events.len(),
            self.events.first().and_then(|e| e["event"].as_i64()),
        );
        if !query_changed
            && self.edition_list.checked_gen == Some(cur_gen)
            && self.edition_list.matches_valid
            && (!self.edition_list.has_pending_notice
                || self.edition_list.notice_events_stamp == cur_events_stamp)
            && (self.edition_list.matched_query.is_empty()
                || self.edition_list.matched_assets_stamp == Some(cur_assets_stamp))
        {
            return;
        }

        let mut rows_rebuilt = false;
        if self.edition_list.checked_gen != Some(cur_gen) || self.edition_list.rows_stamp.is_none()
        {
            let deliveries = self.records("deliveries");
            let mut dh = DefaultHasher::new();
            let mut handle_buf = String::with_capacity(64);
            if let Some(activity) = self.home_index.activity(&self.work) {
                activity.deliveries.len().hash(&mut dh);
                for &index in &activity.deliveries {
                    index.hash(&mut dh);
                    if let Some(d) = deliveries.get(index) {
                        write_handle(&mut handle_buf, d);
                        handle_buf.hash(&mut dh);
                        s(&d["reference"], "digest").hash(&mut dh);
                        self.home_index.delivery_issue(&handle_buf).hash(&mut dh);
                    }
                }
            } else {
                0usize.hash(&mut dh);
            }
            let deliveries_stamp = dh.finish();

            let personas = self.records("personas");
            let mut ph = DefaultHasher::new();
            personas.len().hash(&mut ph);
            for p in personas {
                let id = s(&p["body"], "id");
                id.hash(&mut ph);
                p["reference"]["revision"].as_i64().hash(&mut ph);
                s(&p["reference"], "digest").hash(&mut ph);
                self.home_index.persona_label(id).hash(&mut ph);
            }
            let personas_stamp = ph.finish();

            let stamp = (deliveries_stamp, personas_stamp);
            if self.edition_list.rows_stamp != Some(stamp) {
                let persona_ids: HashSet<&str> = personas
                    .iter()
                    .map(|p| s(&p["body"], "id"))
                    .filter(|id| !id.is_empty())
                    .collect();
                let mut rows = Vec::new();
                let mut has_pending_notice = false;
                if let Some(activity) = self.home_index.activity(&self.work) {
                    rows.reserve(activity.deliveries.len());
                    for &index in &activity.deliveries {
                        let Some(record) = deliveries.get(index) else {
                            continue;
                        };
                        let b = &record["body"];
                        let reference = inbox::handle(record);
                        let title = s(b, "title").to_owned();
                        let owner = s(b, "owner");
                        let owner_is_persona = !owner.is_empty() && persona_ids.contains(owner);
                        let owner_label = self.label(owner).to_owned();
                        let (scope_label, scope_tint) = delivery_desk::scope(b);
                        let artifacts: Vec<(String, String)> = b["artifacts"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .map(|r| (r.to_owned(), r.to_lowercase()))
                            .collect();
                        let file_count_label = counted(
                            artifacts.len() as u64,
                            "listed file",
                            "listed files",
                        );
                        let issue_seq = self.home_index.delivery_issue(&reference);
                        let notice_seq = self
                            .indexed_issue(&reference, b)
                            .and_then(|e| e["event"].as_i64());
                        let notice_pending_event = issue_seq.is_some()
                            && notice_seq.is_none()
                            && issue_seq.is_some_and(|seq| {
                                self.events
                                    .binary_search_by_key(&seq, |e| e["event"].as_i64().unwrap_or(0))
                                    .is_err()
                            });
                        if notice_pending_event {
                            has_pending_notice = true;
                        }
                        let supported = s(b, "supported_use");
                        let supported_excerpt =
                            (!supported.is_empty()).then(|| document::excerpt(supported, 180));
                        rows.push(CachedEditionRow {
                            delivery_index: index,
                            reference_lower: reference.to_lowercase(),
                            reference,
                            title_lower: title.to_lowercase(),
                            title,
                            owner_hue: persona_color(owner),
                            owner: owner.to_owned(),
                            owner_label_lower: owner_label.to_lowercase(),
                            owner_label,
                            owner_is_persona,
                            scope_label: scope_label.to_owned(),
                            scope_tint,
                            file_count_label,
                            notice_label: notice_seq.map(|seq| format!("Notice #{seq}")),
                            notice_pending_event,
                            supported_excerpt,
                            artifacts,
                        });
                    }
                }
                self.edition_list.rows = rows;
                self.edition_list.rows_stamp = Some(stamp);
                self.edition_list.has_pending_notice = has_pending_notice;
                self.edition_list.notice_events_stamp = cur_events_stamp;
                rows_rebuilt = true;
            }
            self.edition_list.checked_gen = Some(cur_gen);
        }

        if !rows_rebuilt
            && self.edition_list.has_pending_notice
            && self.edition_list.notice_events_stamp != cur_events_stamp
        {
            let mut still_pending = false;
            let deliveries = self.snapshot.status["deliveries"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            for row in &mut self.edition_list.rows {
                if !row.notice_pending_event {
                    continue;
                }
                let Some(record) = deliveries.get(row.delivery_index) else {
                    row.notice_pending_event = false;
                    continue;
                };
                let b = &record["body"];
                let Some(seq) = self.home_index.delivery_issue(&row.reference) else {
                    row.notice_pending_event = false;
                    continue;
                };
                if let Ok(i) = self
                    .events
                    .binary_search_by_key(&seq, |e| e["event"].as_i64().unwrap_or(0))
                {
                    let e = &self.events[i];
                    let valid = e["actor"] == b["owner"]
                        && e["work"] == b["work"]
                        && e["body"]["title"] == b["title"]
                        && e["body"]["scope"] == b["scope"];
                    row.notice_label = valid.then(|| format!("Notice #{seq}"));
                    row.notice_pending_event = false;
                } else {
                    still_pending = true;
                }
            }
            self.edition_list.has_pending_notice = still_pending;
            self.edition_list.notice_events_stamp = cur_events_stamp;
        }

        let needle = self.edition_list.query.trim().to_lowercase();
        let needs_matches = rows_rebuilt
            || query_changed
            || !self.edition_list.matches_valid
            || self.edition_list.matched_query != needle
            || (!needle.is_empty()
                && self.edition_list.matched_assets_stamp != Some(cur_assets_stamp));
        if !needs_matches {
            return;
        }

        if needle.is_empty() {
            self.edition_list.matches.clear();
            self.edition_list.matches.reserve(self.edition_list.rows.len());
            for row_idx in 0..self.edition_list.rows.len() {
                self.edition_list.matches.push(MatchedEdition {
                    row_idx,
                    found: None,
                });
            }
            self.edition_list.matched_query.clear();
            self.edition_list.matched_assets_stamp = None;
            self.edition_list.matches_valid = true;
            return;
        }

        // Projected paths are for discovery only. Do not open a retained file
        // as a stand-in for this edition, even when its digest is identical.
        self.ensure_edition_asset_paths();
        let asset_paths = &self.edition_list.asset_paths.paths;
        let mut matches = Vec::new();
        for (row_idx, row) in self.edition_list.rows.iter().enumerate() {
            if row.title_lower.contains(&needle)
                || row.owner_label_lower.contains(&needle)
                || row.reference_lower.contains(&needle)
            {
                matches.push(MatchedEdition {
                    row_idx,
                    found: None,
                });
                continue;
            }
            if let Some(found) = row.artifacts.iter().find_map(|(r, r_lower)| {
                let (path, path_lower) = match asset_paths.get(r.as_str()) {
                    Some((p, p_low)) if !p.is_empty() => (p.as_str(), p_low.as_str()),
                    _ => (r.as_str(), r_lower.as_str()),
                };
                (path_lower.contains(&needle) || r_lower.contains(&needle)).then(|| {
                    let probed = probe_path(path, None);
                    MatchedFile {
                        path: path.to_owned(),
                        tag: probed.tag,
                        color: probed.color,
                        hover: format!("Open this edition to inspect {path}"),
                    }
                })
            }) {
                matches.push(MatchedEdition {
                    row_idx,
                    found: Some(found),
                });
            }
        }
        self.edition_list.matches = matches;
        self.edition_list.matched_query = needle;
        self.edition_list.matched_assets_stamp = Some(cur_assets_stamp);
        self.edition_list.matches_valid = true;
    }

    fn ensure_picker_cache(&mut self) {
        let cur_gen = self.home_index.generation;
        if self.edition_list.picker.checked_gen == Some(cur_gen) {
            return;
        }
        let mut h = DefaultHasher::new();
        self.home_index.activities.len().hash(&mut h);
        for a in &self.home_index.activities {
            a.id.hash(&mut h);
            a.title.hash(&mut h);
            a.deliveries.len().hash(&mut h);
        }
        let stamp = h.finish();
        if self.edition_list.picker.stamp != Some(stamp) {
            let mut rows: Vec<PickerRow> = self
                .home_index
                .activities
                .iter()
                .map(|a| {
                    let deliveries = a.deliveries.len();
                    PickerRow {
                        id: a.id.clone(),
                        title_excerpt: document::excerpt(&a.title, 96),
                        title: a.title.clone(),
                        deliveries,
                        editions_label: counted(deliveries as u64, "edition", "editions"),
                    }
                })
                .collect();
            // Surface activities with recorded editions first.
            rows.sort_by_key(|row| std::cmp::Reverse(row.deliveries));
            self.edition_list.picker.rows = rows;
            self.edition_list.picker.stamp = Some(stamp);
        }
        self.edition_list.picker.checked_gen = Some(cur_gen);
    }

    fn edition_activity_picker(&mut self, ui: &mut Ui) {
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        self.ensure_picker_cache();
        if self.edition_list.picker.rows.is_empty() {
            design::state_card(
                ui,
                design::StateKind::Empty,
                "No activities yet",
                "Once an activity starts and issues handoffs, its editions will appear here.",
                |_| {},
            );
            return;
        }
        let mut pick: Option<String> = None;
        let card_resp = egui::Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(8)
            .inner_margin(egui::Margin::symmetric(14, 12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width().min(680.0_f32));
                ui.label(design::semibold("Select an activity", 15.5_f32).color(p.text));
                ui.label(
                    RichText::new("Choose an activity below to inspect its issued handoff editions.")
                        .size(theme::SMALL_TEXT)
                        .color(p.muted),
                );
                ui.add_space(8.0_f32);
                egui::ScrollArea::vertical()
                    .id_salt("edition-activity-picker")
                    .max_height((ui.available_height() - 16.0_f32).max(160.0_f32))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 5.0_f32;
                        for row in &self.edition_list.picker.rows {
                            let row_w = ui.available_width().max(120.0_f32);
                            let (rect, resp) = ui.allocate_exact_size(
                                egui::vec2(row_w, 38.0_f32),
                                egui::Sense::click(),
                            );
                            let hovered = resp.hovered() || resp.has_focus();
                            let fill = if hovered { p.hover } else { p.field };
                            let border = if resp.has_focus() {
                                p.accent
                            } else if hovered {
                                p.border.lerp_to_gamma(p.muted, 0.4_f32)
                            } else {
                                p.hairline
                            };
                            ui.painter().rect(
                                rect,
                                6.0_f32,
                                fill,
                                Stroke::new(1.0_f32, border),
                                egui::StrokeKind::Inside,
                            );
                            let inner = rect.shrink2(egui::vec2(10.0_f32, 4.0_f32));
                            ui.scope_builder(
                                egui::UiBuilder::new()
                                    .max_rect(inner)
                                    .layout(egui::Layout::right_to_left(egui::Align::Center)),
                                |ui| {
                                    ui.set_clip_rect(inner.intersect(ui.clip_rect()));
                                    let tone = if row.deliveries > 0 { TEAL } else { p.muted };
                                    design::pill_tag(
                                        ui,
                                        &row.editions_label,
                                        tone,
                                        true,
                                        row.deliveries > 0,
                                    );
                                    ui.with_layout(
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    design::semibold(&row.title_excerpt, 13.5_f32)
                                                        .color(p.ink_on(p.text, fill)),
                                                )
                                                .truncate()
                                                .selectable(false)
                                                .sense(egui::Sense::hover()),
                                            );
                                        },
                                    );
                                },
                            );
                            let resp = resp
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(&row.title);
                            if resp.clicked() {
                                pick = Some(row.id.clone());
                            }
                        }
                    });
            })
            .response;
        design::specimen_card_chrome(ui.painter(), card_resp.rect, 8.0_f32, None, p, dark);
        if let Some(work_id) = pick {
            self.select_activity(&work_id);
        }
    }

    pub(super) fn edition_library(&mut self, ui: &mut Ui) {
        const PAGE: usize = 12;
        if self.edition_list.work != self.work {
            self.edition_list.reset_for_work(&self.work);
        }
        if self.work.is_empty() {
            self.edition_activity_picker(ui);
            return;
        }
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;

        let cur_title = self
            .home_index
            .activity(&self.work)
            .map(|a| a.title.as_str())
            .unwrap_or("Your workspace");
        if self.edition_list.cached_title != cur_title {
            self.edition_list.cached_title = cur_title.to_owned();
            self.edition_list.cached_title_short = widgets::short_text(cur_title, 28);
        }

        self.sync_edition_rows_and_matches(false);
        let initial_count = self.edition_list.matches.len();
        let initial_last = initial_count.saturating_sub(1) / PAGE;
        self.edition_list.page = self.edition_list.page.min(initial_last);
        let initial_page = self.edition_list.page;
        let first_idx = initial_page * PAGE + 1;
        let last_idx = ((initial_page + 1) * PAGE).min(initial_count);
        let show_switcher = self.home_index.activities.len() > 1;

        let mut changed = false;
        let mut picked: Option<String> = None;
        let mut prev_clicked = false;
        let mut next_clicked = false;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0_f32, 6.0_f32);
            let reserved = if show_switcher { 215.0_f32 } else { 0.0_f32 }
                + if initial_count == 0 {
                    0.0_f32
                } else if initial_last > 0 {
                    210.0_f32
                } else {
                    96.0_f32
                };
            let search_w = (ui.available_width() - reserved).clamp(180.0_f32, 420.0_f32);
            changed = ui
                .scope(|ui| {
                    ui.set_max_width(search_w);
                    design::search_field(
                        ui,
                        &mut self.edition_list.query,
                        "Find an edition, issuer, file or exact reference…",
                        ("edition-library-search", &self.work),
                    )
                })
                .inner;
            if show_switcher {
                egui::ComboBox::from_id_salt("edition-library-work-switch")
                    .selected_text(&self.edition_list.cached_title_short)
                    .width(200.0_f32)
                    .show_ui(ui, |ui| {
                        for a in &self.home_index.activities {
                            let label = format!(
                                "{} ({})",
                                widgets::short_text(&a.title, 36),
                                a.deliveries.len()
                            );
                            if ui
                                .selectable_label(self.work == a.id, label)
                                .on_hover_text(&a.title)
                                .clicked()
                            {
                                picked = Some(a.id.clone());
                            }
                        }
                    });
            }
            if initial_count > 0 {
                if initial_last > 0 {
                    let range_text = format!(
                        "{first_idx}–{last_idx} of {}",
                        counted(initial_count as u64, "edition", "editions")
                    );
                    let (prev, next) = design::editorial_pager(
                        ui,
                        &range_text,
                        initial_page > 0,
                        initial_page < initial_last,
                    );
                    prev_clicked = prev;
                    next_clicked = next;
                } else {
                    ui.label(
                        RichText::new(counted(initial_count as u64, "edition", "editions"))
                            .monospace()
                            .size(11.5_f32)
                            .color(p.muted),
                    );
                }
            }
        });
        if let Some(id) = picked {
            self.select_activity(&id);
            self.edition_list.reset_for_work(&self.work);
            let title = self
                .home_index
                .activity(&self.work)
                .map(|a| a.title.as_str())
                .unwrap_or("Your workspace");
            self.edition_list.cached_title = title.to_owned();
            self.edition_list.cached_title_short = widgets::short_text(title, 28);
            self.sync_edition_rows_and_matches(true);
        } else if changed {
            self.edition_list.page = 0;
            self.sync_edition_rows_and_matches(true);
        } else if prev_clicked {
            self.edition_list.page = initial_page.saturating_sub(1);
        } else if next_clicked {
            self.edition_list.page = (initial_page + 1).min(initial_last);
        }

        ui.add_space(6.0_f32);
        let count = self.edition_list.matches.len();
        if count == 0 {
            let has_query = !self.edition_list.query.trim().is_empty();
            let mut clear_q = false;
            design::state_card(
                ui,
                design::StateKind::Empty,
                if has_query {
                    "No matching editions"
                } else {
                    "No issued editions yet"
                },
                if has_query {
                    "Try a different title, persona, file path, or clear the search filter."
                } else {
                    "No handoff edition has been recorded for this activity yet."
                },
                |ui| {
                    if has_query
                        && ui
                            .small_button("Clear search")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                    {
                        clear_q = true;
                    }
                },
            );
            if clear_q {
                self.edition_list.query.clear();
                self.edition_list.page = 0;
                self.edition_list.matches_valid = false;
            }
            return;
        }

        let last = (count - 1) / PAGE;
        self.edition_list.page = self.edition_list.page.min(last);
        let page = self.edition_list.page;
        let mut open_reader = None;
        let mut open_desk = None;
        egui::ScrollArea::vertical()
            .id_salt(("edition-list", &self.work, page))
            .show(ui, |ui| {
                for matched in self
                    .edition_list
                    .matches
                    .iter()
                    .skip(page * PAGE)
                    .take(PAGE)
                {
                    let Some(row) = self.edition_list.rows.get(matched.row_idx) else {
                        continue;
                    };
                    let reference = row.reference.as_str();
                    let scope_label = row.scope_label.as_str();
                    let scope_tint = row.scope_tint;
                    ui.push_id(reference, |ui| {
                        let card_resp = card(ui)
                            .show(ui, |ui| {
                                let p = theme::palette(ui);
                                ui.set_width(ui.available_width());

                                // Card header: edition title + primary Open edition reader button + secondary Desk button
                                ui.horizontal(|ui| {
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                                            if ui
                                                .small_button("Desk ↗")
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .on_hover_text(format!("Open {reference} in Delivery desk"))
                                                .clicked()
                                            {
                                                open_desk = Some(row.reference.clone());
                                            }
                                            if theme::tinted_btn(ui, "Open edition ↗", scope_tint)
                                                .on_hover_text(reference)
                                                .clicked()
                                            {
                                                open_reader = Some(row.reference.clone());
                                            }
                                            ui.with_layout(
                                                egui::Layout::left_to_right(egui::Align::Center),
                                                |ui| {
                                                    theme::glyph(
                                                        ui,
                                                        Icon::Files,
                                                        p.ink_on(TEAL, p.panel),
                                                    );
                                                    ui.add(
                                                        egui::Label::new(
                                                            design::semibold(&row.title, 15.5_f32)
                                                                .color(p.text),
                                                        )
                                                        .wrap(),
                                                    )
                                                    .on_hover_text(reference);
                                                },
                                            );
                                        },
                                    );
                                });

                                ui.add_space(4.0_f32);

                                // Metadata row: owner Optical Astrolabe sigil + persona hue + scope + file count + notice
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(7.0_f32, 4.0_f32);
                                    if row.owner_is_persona {
                                        let (sig_rect, _) = ui.allocate_exact_size(
                                            egui::Vec2::splat(18.0_f32),
                                            egui::Sense::hover(),
                                        );
                                        self.paint_persona_sigil(
                                            ui,
                                            sig_rect,
                                            &row.owner,
                                            Some(&self.work),
                                        );
                                    }
                                    let owner_col = if row.owner_is_persona {
                                        p.ink_on(row.owner_hue, p.panel)
                                    } else {
                                        p.muted
                                    };
                                    ui.label(
                                        design::semibold(&row.owner_label, 13.0_f32)
                                            .color(owner_col),
                                    )
                                    .on_hover_text(&row.owner);

                                    design::pill_tag(ui, scope_label, scope_tint, false, true);

                                    ui.label(
                                        RichText::new(&row.file_count_label)
                                            .monospace()
                                            .size(11.5_f32)
                                            .color(p.muted),
                                    );
                                    if let Some(ref notice_label) = row.notice_label {
                                        ui.label(
                                            RichText::new(notice_label)
                                                .monospace()
                                                .size(11.5_f32)
                                                .color(p.muted),
                                        );
                                    } else {
                                        design::pill_tag(
                                            ui,
                                            "No public notice indexed",
                                            theme::ACCENT,
                                            false,
                                            false,
                                        );
                                    }
                                });

                                // Clickable styled matching-file discovery pill (always opens the edition, never bypasses it)
                                if let Some(ref found) = matched.found {
                                    ui.add_space(5.0_f32);
                                    let match_fill = p.field;
                                    let frame_resp = egui::Frame::new()
                                        .fill(match_fill)
                                        .stroke(Stroke::new(0.85_f32, p.border))
                                        .corner_radius(5)
                                        .inner_margin(egui::Margin::symmetric(8, 4))
                                        .show(ui, |ui| {
                                            ui.horizontal_wrapped(|ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                                design::pill_tag(
                                                    ui,
                                                    found.tag,
                                                    found.color,
                                                    true,
                                                    false,
                                                );
                                                ui.label(
                                                    RichText::new("Matching file")
                                                        .size(11.5_f32)
                                                        .color(p.muted),
                                                );
                                                ui.label(
                                                    RichText::new(&found.path)
                                                        .monospace()
                                                        .size(12.0_f32)
                                                        .color(p.ink_on(p.accent, match_fill)),
                                                );
                                                ui.label(
                                                    RichText::new("↗")
                                                        .size(11.5_f32)
                                                        .color(p.muted),
                                                );
                                            });
                                        })
                                        .response;
                                    let click = ui
                                        .interact(
                                            frame_resp.rect,
                                            ui.id().with(("matching-file", reference)),
                                            egui::Sense::click(),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text(&found.hover);
                                    if click.hovered() || click.has_focus() {
                                        ui.painter().rect_stroke(
                                            frame_resp.rect,
                                            5.0_f32,
                                            Stroke::new(1.0_f32, p.accent),
                                            egui::StrokeKind::Inside,
                                        );
                                    }
                                    if click.clicked() {
                                        open_reader = Some(row.reference.clone());
                                    }
                                }

                                if let Some(ref supported_excerpt) = row.supported_excerpt {
                                    ui.add_space(4.0_f32);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(supported_excerpt)
                                                .size(13.5_f32)
                                                .color(p.text),
                                        )
                                        .wrap(),
                                    );
                                }

                                ui.add_space(4.0_f32);
                                if !edition_review::summary(
                                    ui,
                                    &self.snapshot.status["delivery_reviews"][reference],
                                ) {
                                    ui.label(
                                        RichText::new("No operator decision recorded")
                                            .size(12.0_f32)
                                            .color(p.muted),
                                    );
                                }
                            })
                            .response;
                        design::specimen_card_chrome(
                            ui.painter(),
                            card_resp.rect,
                            6.0_f32,
                            Some(scope_tint),
                            p,
                            dark,
                        );
                    });
                    ui.add_space(7.0_f32);
                }
            });
        if let Some(reference) = open_reader {
            self.open_delivery_reader(ui.ctx(), &reference, None);
        } else if let Some(reference) = open_desk {
            self.open_home_delivery(&reference, &self.work.clone());
        }
    }
}
