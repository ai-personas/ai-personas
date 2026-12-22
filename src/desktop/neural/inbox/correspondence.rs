//! The recorded human return and the requester’s responses to that exact return.
use super::*;
use std::path::Path;

const PAGE: usize = 10;
const MAX_CACHED_PAGES: usize = 8;

type RawPageResult = Result<ParsedPage, String>;
type CachedPageResult = Result<Arc<ParsedPage>, String>;

#[derive(Clone, PartialEq, Eq)]
struct WatchStamp {
    reference: String,
    request_event: Option<i64>,
    relevant_event: Option<i64>,
}

#[derive(Default)]
struct RelevanceWatch {
    work: String,
    requester: String,
    initialized: bool,
    events_len: usize,
    last_seq: Option<i64>,
    high_water_seq: Option<i64>,
    relevant_seq: Option<i64>,
}

fn is_correspondence_relevant(event: &Value, work: &str, requester: &str) -> bool {
    if s(event, "work") != work {
        return false;
    }
    match s(event, "kind") {
        "message" | "reply" => {
            s(event, "target") == "user"
                && s(event, "actor") == requester
                && event["invocation"].is_string()
        }
        "user_message" | "human_request_progress" => {
            s(event, "target") == requester && event["invocation"].is_null()
        }
        "human_request" | "human_request_packet" | "human_request_withdrawn" => true,
        _ => false,
    }
}

impl RelevanceWatch {
    fn latest(&mut self, events: &[Value], work: &str, requester: &str) -> Option<i64> {
        let len = events.len();
        let last_seq = events.last().and_then(|e| e["event"].as_i64());
        if !self.initialized || self.work != work || self.requester != requester {
            self.work.clear();
            self.work.push_str(work);
            self.requester.clear();
            self.requester.push_str(requester);
            self.initialized = true;
            self.events_len = len;
            self.last_seq = last_seq;
            self.high_water_seq = last_seq;
            self.relevant_seq = None;
            return None;
        }
        if self.events_len == len && self.last_seq == last_seq {
            return self.relevant_seq;
        }
        if last_seq <= self.high_water_seq {
            self.events_len = len;
            self.last_seq = last_seq;
            return self.relevant_seq;
        }
        for ev in events.iter().rev() {
            let Some(seq) = ev["event"].as_i64() else {
                continue;
            };
            if self.high_water_seq.is_some_and(|hw| seq <= hw) {
                break;
            }
            if is_correspondence_relevant(ev, work, requester) {
                self.relevant_seq = Some(self.relevant_seq.map_or(seq, |prev| prev.max(seq)));
            }
        }
        self.high_water_seq = last_seq;
        self.last_seq = last_seq;
        self.events_len = len;
        self.relevant_seq
    }
}

#[derive(Clone)]
struct ParsedRow {
    kind: String,
    action: String,
    author: String,
    experience: String,
    packet_edition: Option<String>,
    seq: Option<i64>,
    fallback_time: Option<String>,
    resolved_utc: Option<String>,
    utc_resolved: bool,
    field_report_request: Option<String>,
    field_report_edition: Option<String>,
    text: String,
    text_non_empty: bool,
    is_long: bool,
    excerpt_360: Option<String>,
    has_edition_refs: bool,
    attachments: Value,
    has_attachments: bool,
    deliveries: Vec<String>,
    reply_to: Option<String>,
    decision: Option<String>,
}

#[derive(Clone)]
struct ParsedGroup {
    revision: String,
    revision_num: Option<String>,
    has_report: bool,
    members: Vec<ParsedRow>,
}

#[derive(Clone)]
struct ParsedPage {
    offset: usize,
    total: usize,
    counts_line: Option<String>,
    missing_line: Option<String>,
    range_label: Option<String>,
    origin_experience: Option<String>,
    groups: Vec<ParsedGroup>,
    all_utc_resolved: bool,
    utc_events_len: usize,
    utc_first_seq: Option<i64>,
}

impl ParsedPage {
    fn from_value(page: Value) -> Self {
        let total = page["total"].as_u64().unwrap_or(0) as usize;
        let reports = page["report_count"].as_u64().unwrap_or(0);
        let progress = page["progress_count"].as_u64().unwrap_or(0);
        let packets = page["packet_count"].as_u64().unwrap_or(0);
        let replies = page["reply_count"].as_u64().unwrap_or(0);
        let counts_line = if total > 0 {
            let mut counts = vec![counted(reports, "human report", "human reports")];
            if packets > 0 {
                counts.push(counted(packets, "field packet", "field packets"));
            }
            if progress > 0 {
                counts.push(counted(progress, "ownership change", "ownership changes"));
            }
            counts.push(counted(
                replies,
                "requester response",
                "requester responses",
            ));
            Some(counts.join("  ·  "))
        } else {
            None
        };
        let origin_experience = page["origin"]["experience"].as_str().map(str::to_owned);
        let missing_reports = page["unverified_report_count"].as_u64().unwrap_or(0);
        let missing_replies = page["unverified_reply_count"].as_u64().unwrap_or(0);
        let missing_line = if missing_reports + missing_replies > 0 {
            let mut missing = Vec::new();
            if missing_reports > 0 {
                missing.push(counted(missing_reports, "human return", "human returns"));
            }
            if missing_replies > 0 {
                missing.push(counted(
                    missing_replies,
                    "requester response",
                    "requester responses",
                ));
            }
            Some(format!("Incomplete evidence for {}", missing.join(" and ")))
        } else {
            None
        };
        let offset = page["offset"].as_u64().unwrap_or(0) as usize;
        let range_label = (total > PAGE).then(|| {
            format!("{}–{} of {total}", offset + 1, (offset + PAGE).min(total))
        });
        // A reply carries the authenticated exact revision of its root report,
        // including when an intervening requester message is its direct parent.
        let mut raw_groups: Vec<(String, Vec<ParsedRow>)> = Vec::new();
        for row in page["rows"].as_array().into_iter().flatten() {
            let revision = s(row, "request").to_owned();
            let kind = s(row, "kind").to_owned();
            let seq = row["sequence"].as_i64();
            let has_field_report = row["field_report"].is_object();
            let field_report_request = row["field_report"]["request"].as_str().map(str::to_owned);
            let field_report_edition = field_report_request
                .as_deref()
                .map(|r| r.rsplit_once('@').map_or(r, |v| v.1).to_owned());
            let text = s(row, "text").to_owned();
            let text_non_empty = !text.trim().is_empty();
            let is_long =
                text_non_empty && (text.chars().nth(360).is_some() || text.lines().nth(4).is_some());
            let excerpt_360 = is_long.then(|| document::excerpt(&text, 360));
            let has_edition_refs = !has_field_report
                && text_non_empty
                && (text.contains("asset:") || text.contains("delivery:"));
            let attachments = row["attachments"].clone();
            let has_attachments = attachments
                .as_array()
                .is_some_and(|items| !items.is_empty());
            let deliveries = if kind == "field_packet" {
                row["deliveries"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            } else {
                Vec::new()
            };
            let parsed_row = ParsedRow {
                kind,
                action: s(row, "action").to_owned(),
                author: s(row, "author").to_owned(),
                experience: s(row, "experience").to_owned(),
                packet_edition: row["request"].as_str().map(str::to_owned),
                seq,
                fallback_time: row["created"].as_i64().map(time_label),
                resolved_utc: None,
                utc_resolved: seq.is_none(),
                field_report_request,
                field_report_edition,
                text,
                text_non_empty,
                is_long,
                excerpt_360,
                has_edition_refs,
                attachments,
                has_attachments,
                deliveries,
                reply_to: row["reply_to"].as_str().map(str::to_owned),
                decision: row["decision"].as_str().map(str::to_owned),
            };
            if let Some((_, members)) = raw_groups.iter_mut().find(|(key, _)| *key == revision) {
                members.push(parsed_row);
            } else {
                raw_groups.push((revision, vec![parsed_row]));
            }
        }
        let mut all_utc_resolved = true;
        let groups: Vec<ParsedGroup> = raw_groups
            .into_iter()
            .map(|(revision, mut members)| {
                members.sort_by_key(|row| row.seq);
                let has_report = members.iter().any(|row| {
                    matches!(
                        row.kind.as_str(),
                        "human_report" | "human_progress" | "field_packet"
                    )
                });
                if members.iter().any(|m| !m.utc_resolved) {
                    all_utc_resolved = false;
                }
                let revision_num = revision.rsplit_once('@').map(|(_, n)| n.to_owned());
                ParsedGroup {
                    revision,
                    revision_num,
                    has_report,
                    members,
                }
            })
            .collect();
        Self {
            offset,
            total,
            counts_line,
            missing_line,
            range_label,
            origin_experience,
            groups,
            all_utc_resolved,
            utc_events_len: 0,
            utc_first_seq: None,
        }
    }

    fn needs_timestamp_sync(&self, events: &[Value]) -> bool {
        if self.all_utc_resolved {
            return false;
        }
        let first_seq = events.first().and_then(|e| e["event"].as_i64());
        self.utc_events_len != events.len() || self.utc_first_seq != first_seq
    }

    fn sync_timestamps(&mut self, events: &[Value]) {
        if !self.needs_timestamp_sync(events) {
            return;
        }
        let mut all_done = true;
        for group in &mut self.groups {
            for row in &mut group.members {
                if row.utc_resolved {
                    continue;
                }
                if let Some(seq) = row.seq {
                    if let Ok(i) = events
                        .binary_search_by_key(&seq, |e| e["event"].as_i64().unwrap_or(0))
                    {
                        row.resolved_utc = events[i]["created_utc"].as_str().map(str::to_owned);
                        row.utc_resolved = true;
                    } else {
                        all_done = false;
                    }
                } else {
                    row.utc_resolved = true;
                }
            }
        }
        self.all_utc_resolved = all_done;
        self.utc_events_len = events.len();
        self.utc_first_seq = events.first().and_then(|e| e["event"].as_i64());
    }
}

#[derive(Default)]
pub(super) struct Panel {
    request: String,
    offset: usize,
    observed: Option<WatchStamp>,
    reader: Option<mpsc::Receiver<RawPageResult>>,
    page: Option<CachedPageResult>,
    page_cache: BTreeMap<usize, Arc<ParsedPage>>,
    watch: RelevanceWatch,
}

impl Panel {
    fn update(
        &mut self,
        ctx: &egui::Context,
        root: &Path,
        reference: &str,
        stamp: WatchStamp,
        events: &[Value],
    ) {
        let Some((request, _)) = reference.rsplit_once('@') else {
            if self.observed.as_ref() != Some(&stamp) {
                *self = Self {
                    observed: Some(stamp),
                    page: Some(Err("Invalid request reference.".into())),
                    ..Default::default()
                };
            }
            return;
        };
        if self.request != request {
            let mut fresh = Self {
                request: request.into(),
                ..Default::default()
            };
            std::mem::swap(&mut fresh.watch, &mut self.watch);
            *self = fresh;
        }
        if let Some(receiver) = &self.reader {
            let result = match receiver.try_recv() {
                Ok(page) => page,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err("The correspondence reader stopped.".into())
                }
                Err(mpsc::TryRecvError::Empty) => return,
            };
            self.reader = None;
            self.page = Some(result.map(|mut parsed| {
                parsed.sync_timestamps(events);
                let offset = parsed.offset;
                self.offset = offset;
                let arc = Arc::new(parsed);
                if self.page_cache.len() >= MAX_CACHED_PAGES
                    && !self.page_cache.contains_key(&offset)
                {
                    if let Some(&evict) = self.page_cache.keys().next() {
                        self.page_cache.remove(&evict);
                    }
                }
                self.page_cache.insert(offset, Arc::clone(&arc));
                arc
            }));
        }
        if self.observed.as_ref() == Some(&stamp) {
            if let Some(Ok(page)) = self.page.as_mut() {
                if page.needs_timestamp_sync(events) {
                    Arc::make_mut(page).sync_timestamps(events);
                    self.page_cache.insert(page.offset, Arc::clone(page));
                }
            }
            return;
        }
        let stamp_changed = self.observed.is_some();
        if stamp_changed {
            self.page_cache.clear();
        }
        let previous_total = self
            .page
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .map(|page| page.total);
        self.observed = Some(stamp);
        let (tx, rx) = mpsc::channel();
        self.reader = Some(rx);
        let (ctx, root, reference, offset) = (
            ctx.clone(),
            root.to_owned(),
            reference.to_owned(),
            self.offset,
        );
        std::thread::spawn(move || {
            // `data::open` configures SQLITE_OPEN_READ_ONLY with fast read PRAGMAs
            // (query_only=ON, temp_store=MEMORY, cache_size=-16384, mmap_size).
            let result = data::open(&root)
                .and_then(|db| {
                    use ai_personas::neural::human_requests::correspondence;
                    let page = correspondence(&db, &reference, offset, PAGE)?;
                    let total = page["total"].as_u64().unwrap_or_default() as usize;
                    // Newer arrivals must not move a reader looking at an older page.
                    if let Some(old) = previous_total.filter(|old| offset > 0 && *old != total) {
                        let anchored = offset
                            .saturating_add(total)
                            .saturating_sub(old)
                            .min(total.saturating_sub(1));
                        if anchored != offset {
                            return correspondence(&db, &reference, anchored, PAGE);
                        }
                    }
                    Ok(page)
                })
                .map(ParsedPage::from_value)
                .map_err(|e| e.to_string());
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }

    fn go(&mut self, offset: usize) {
        self.offset = offset;
        if self.reader.is_none() {
            if let Some(cached) = self.page_cache.get(&offset) {
                self.page = Some(Ok(Arc::clone(cached)));
                return;
            }
        }
        self.observed = None;
        self.page = None;
        self.reader = None;
    }

    fn retry(&mut self) {
        self.page_cache.clear();
        self.observed = None;
        self.page = None;
        self.reader = None;
    }
}

impl App {
    pub(super) fn request_correspondence(
        &mut self,
        ui: &mut Ui,
        reference: &str,
        work: &str,
        requester: &str,
        show_heading: bool,
    ) {
        let request_event = self.home_index.request_event(reference);
        let relevant_event = self
            .inbox
            .correspondence
            .watch
            .latest(&self.events, work, requester);
        let stamp = WatchStamp {
            reference: reference.to_owned(),
            request_event,
            relevant_event,
        };
        self.inbox
            .correspondence
            .update(ui.ctx(), &self.root, reference, stamp, &self.events);
        let panel = &self.inbox.correspondence;
        if show_heading {
            ui.horizontal_wrapped(|ui| {
                theme::glyph(ui, Icon::Conversation, theme::palette(ui).accent);
                ui.label(
                    design::semibold("Correspondence", 20.0_f32).color(theme::palette(ui).text),
                );
                if panel.reader.is_some() {
                    design::inline_calm_spinner(ui, 13.0_f32, theme::palette(ui).accent);
                }
            });
        }
        let Some(page) = panel.page.as_ref() else {
            ui.weak("Reading this request’s correspondence…");
            return;
        };
        let page = match page {
            Ok(page) => Arc::clone(page),
            Err(reason) => {
                ui.label(
                    design::semibold("Correspondence unavailable", 15.0_f32)
                        .color(theme::palette(ui).text),
                );
                ui.add(egui::Label::new(reason).wrap());
                if ui.button("Retry correspondence").clicked() {
                    self.inbox.correspondence.retry();
                }
                return;
            }
        };
        ui.horizontal_wrapped(|ui| {
            if let Some(ref line) = page.counts_line {
                ui.small(line);
            } else {
                ui.weak("No verified human returns or requester responses yet.");
            }
            if let Some(ref origin) = page.origin_experience {
                if ui
                    .link(RichText::new("Original request").small())
                    .on_hover_text(origin)
                    .clicked()
                {
                    self.open_resource(ui.ctx(), origin.clone());
                }
            }
        });
        if let Some(ref missing_line) = page.missing_line {
            ui.small(missing_line);
        }
        if let Some(ref range) = page.range_label {
            let offset = page.offset;
            let (prev, next) =
                design::editorial_pager(ui, range, offset > 0, offset + PAGE < page.total);
            if prev {
                self.inbox.correspondence.go(offset.saturating_sub(PAGE));
            }
            if next {
                self.inbox.correspondence.go(offset + PAGE);
            }
        }
        let p = theme::palette(ui);
        for group in &page.groups {
            ui.add_space(7.0_f32);
            ui.push_id(("request-returns", group.revision.as_str()), |ui| {
                if !group.has_report {
                    if let Some(ref n) = group.revision_num {
                        if ui
                            .link(format!("Report revision {n}"))
                            .on_hover_text(&group.revision)
                            .clicked()
                        {
                            self.open_resource(ui.ctx(), group.revision.clone());
                        }
                        ui.add_space(3.0_f32);
                    }
                }
                for (i, row) in group.members.iter().enumerate() {
                    if i > 0 {
                        ui.add_space(6.0_f32);
                    }
                    let row_kind = row.kind.as_str();
                    let row_human = matches!(row_kind, "human_report" | "human_progress");
                    let row_author = row.author.as_str();
                    let rail_color = if row_human {
                        match row.action.as_str() {
                            "take" | "release" => p.muted,
                            "contribute" => TEAL,
                            "complete" => theme::GREEN,
                            "unable" => theme::ACCENT,
                            _ => PURPLE,
                        }
                    } else if !row_author.is_empty() {
                        self.color(row_author)
                    } else {
                        TEAL
                    };
                    let fill = if row_human { p.panel } else { p.field };
                    let indent = if !row_human && i > 0 { 12 } else { 0 };
                    ui.push_id(row.experience.as_str(), |ui| {
                        let card_resp = egui::Frame::new()
                            .fill(fill)
                            .stroke(Stroke::new(1.0_f32, p.border))
                            .corner_radius(7)
                            .outer_margin(egui::Margin {
                                left: indent,
                                right: 0,
                                top: 0,
                                bottom: 0,
                            })
                            .inner_margin(egui::Margin {
                                left: 14,
                                right: 11,
                                top: 9,
                                bottom: 9,
                            })
                            .show(ui, |ui| {
                                let inner_w = ui.available_width().max(120.0_f32);
                                ui.set_width(inner_w);
                                ui.set_max_width(inner_w);
                                self.correspondence_row(ui, row, requester, work);
                            })
                            .response;
                        let cr = card_resp.rect;
                        if cr.height() > 14.0_f32 {
                            ui.painter().rect_filled(
                                egui::Rect::from_min_max(
                                    egui::pos2(cr.left() + 2.0_f32, cr.top() + 6.0_f32),
                                    egui::pos2(cr.left() + 5.0_f32, cr.bottom() - 6.0_f32),
                                ),
                                1.5_f32,
                                p.ink(rail_color),
                            );
                        }
                    });
                }
            });
        }
    }

    fn correspondence_row(&mut self, ui: &mut Ui, row: &ParsedRow, requester: &str, work: &str) {
        let p = theme::palette(ui);
        let kind = row.kind.as_str();
        let human = matches!(kind, "human_report" | "human_progress");
        let (label, color) = match (kind, row.action.as_str()) {
            ("human_progress" | "human_report", "take") => ("Request taken", p.muted),
            ("human_progress" | "human_report", "release") => ("Request released", p.muted),
            ("human_report", "contribute") => ("Contributor observation", TEAL),
            ("human_report", "complete") => ("Reported complete", theme::GREEN),
            ("human_report", "unable") => ("Reported unable", theme::ACCENT),
            ("human_report", _) => ("Progress report", PURPLE),
            ("requester_message", _) => ("Requester message", TEAL),
            ("requester_reply", _) => ("Requester reply", TEAL),
            ("field_packet", _) => ("Field packet issued", TEAL),
            _ => return,
        };
        let author = row.author.as_str();
        let stamp = row
            .resolved_utc
            .as_deref()
            .or(row.fallback_time.as_deref());
        ui.horizontal_wrapped(|ui| {
            theme::badge(ui, label, color);
            if human {
                let (crest, _) =
                    ui.allocate_exact_size(egui::Vec2::splat(20.0_f32), egui::Sense::hover());
                ui.painter().rect(
                    crest,
                    5,
                    p.header,
                    Stroke::new(0.85_f32, p.border),
                    egui::StrokeKind::Inside,
                );
                theme::paint_icon(
                    ui.painter(),
                    crest.shrink(4.5_f32),
                    Icon::People,
                    p.ink(theme::ACCENT),
                );
                ui.label(design::semibold(format!("Operator {author}"), 14.5_f32).color(p.text))
                    .on_hover_text(author);
            } else {
                if !author.is_empty() {
                    let (sig_rect, _) =
                        ui.allocate_exact_size(egui::Vec2::splat(22.0_f32), egui::Sense::hover());
                    self.paint_persona_sigil(
                        ui,
                        sig_rect,
                        author,
                        (!work.is_empty()).then_some(work),
                    );
                }
                let who = self.label(author);
                ui.label(design::semibold(who, 14.5_f32).color(p.ink(self.color(author))))
                    .on_hover_text(author);
            }
            if let Some(time) = stamp {
                ui.small(RichText::new(time).color(p.muted));
            }
        });
        if let (Some(ref reference), Some(ref edition)) =
            (&row.field_report_request, &row.field_report_edition)
        {
            ui.small(format!("Offline field report · Request edition {edition}"))
                .on_hover_text(reference);
        }
        if row.text_non_empty {
            let id = ui.make_persistent_id("full-correspondence-text");
            let full = !row.is_long || ui.data(|d| d.get_temp::<bool>(id).unwrap_or(false));
            if full {
                document::message_markdown(ui, &row.text);
            } else {
                let excerpt_str = row.excerpt_360.as_deref().unwrap_or(&row.text);
                ui.add(
                    egui::Label::new(excerpt_str)
                        .wrap()
                        .selectable(true),
                );
            }
            if row.has_edition_refs {
                if let Some(r) = self.message_editions(ui, &row.text) {
                    self.open_message_edition(ui.ctx(), r);
                }
            }
            if row.is_long
                && ui
                    .link(if full { "Show less" } else { "Read full text" })
                    .clicked()
            {
                ui.data_mut(|d| d.insert_temp(id, !full));
            }
        }
        let source = row.experience.as_str();
        if row.has_attachments {
            self.source_file_links(ui, &row.attachments, source);
        }
        if kind == "field_packet" {
            if let (Some(seq), Some(ref edition)) = (row.seq, &row.packet_edition) {
                if ui
                    .link(format!("Packet changes at #{seq}"))
                    .on_hover_text(edition)
                    .clicked()
                {
                    self.open_packet_changes(ui.ctx(), seq, edition, work);
                }
            }
            for delivery in &row.deliveries {
                if ui
                    .link("Open this issued delivery")
                    .on_hover_text(delivery)
                    .clicked()
                {
                    self.open_issued_package(ui.ctx(), delivery);
                }
            }
        }
        ui.horizontal_wrapped(|ui| {
            let title = if human {
                "Open report"
            } else if kind == "field_packet" {
                "Open publication"
            } else {
                "Open response"
            };
            if ui.link(title).on_hover_text(source).clicked() {
                self.open_resource(ui.ctx(), source.to_owned());
            }
            if human {
                if let Some(seq) = row.seq {
                    if ui
                        .link("Open receipt")
                        .on_hover_text(format!(
                            "Check when {} received this return and which files were supplied",
                            self.label(requester)
                        ))
                        .clicked()
                    {
                        self.open_message_receipt(ui.ctx(), seq);
                    }
                }
            } else {
                if let Some(ref parent) = row.reply_to {
                    if ui.link("In reply to").on_hover_text(parent).clicked() {
                        self.open_resource(ui.ctx(), parent.clone());
                    }
                }
                if let Some(ref decision) = row.decision {
                    if ui
                        .link("Authored decision")
                        .on_hover_text(decision)
                        .clicked()
                    {
                        self.open_resource(ui.ctx(), decision.clone());
                    }
                }
            }
        });
    }
}
