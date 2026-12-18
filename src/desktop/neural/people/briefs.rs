//! Browse a person's received request editions without changing their work.
use super::*;
use ai_personas::neural::briefs::{Hit, Page, Query};
use regex::{Regex, RegexBuilder};
use rusqlite::{params, Connection, OptionalExtension};
use std::{collections::VecDeque, path::Path};

const PER_PAGE: usize = 3;
const MAX_CACHED_BRIEFS: usize = 16;
const BRIEF_SCOPE: &str = "Editions supplied as the governing brief in your accepted decisions with an active character, newest edition first. First match in the original request or amendments; byte offsets are within that field. No complete records or attachments. Receipt is not agreement or a new instruction.";

#[derive(Clone)]
struct BriefEdition {
    rowid: i64,
    reference: String,
    work: String,
    revision: i64,
    kind: String,
    requester: String,
    original_need: String,
    amendments: Vec<String>,
    receiving_decision: String,
    binding: &'static str,
    record: Value,
}

type BriefLoadResult = (PathBuf, String, Result<Vec<BriefEdition>, String>);

fn compile_pattern(query: &Query) -> Result<Regex, String> {
    if query.page_size == 0 {
        return Err("Use a positive brief page size".into());
    }
    if query.regex {
        Regex::new(&query.query).map_err(|e| e.to_string())
    } else {
        RegexBuilder::new(&regex::escape(&query.query))
            .case_insensitive(true)
            .build()
            .map_err(|e| e.to_string())
    }
}

fn search_cached_editions(
    editions: &[BriefEdition],
    owner: &str,
    query: &Query,
) -> Result<Page, String> {
    let pattern = compile_pattern(query)?;
    let mut items = Vec::new();
    let mut total = 0usize;
    for ed in editions {
        let mut matched = pattern
            .find(&ed.original_need)
            .map(|m| (None, ed.original_need.as_str(), m));
        if matched.is_none() {
            for (i, text) in ed.amendments.iter().enumerate() {
                if let Some(m) = pattern.find(text) {
                    matched = Some((Some(i + 1), text.as_str(), m));
                    break;
                }
            }
        }
        let Some((amendment_number, body, m)) = matched else {
            continue;
        };
        if total >= query.offset && items.len() < query.page_size {
            let start = body[..m.start()]
                .char_indices()
                .rev()
                .nth(23)
                .map_or(0, |(i, _)| i);
            let end = body[start..]
                .char_indices()
                .nth(144)
                .map_or(body.len(), |(i, _)| start + i);
            items.push(Hit {
                reference: ed.reference.clone(),
                work: ed.work.clone(),
                revision: ed.revision,
                kind: ed.kind.clone(),
                requester: ed.requester.clone(),
                amendment_count: ed.amendments.len(),
                amendment_number,
                match_bytes: [m.start(), m.end()],
                preview_bytes: [start, end],
                field_bytes: body.len(),
                preview: body[start..end].into(),
                receiving_decision: ed.receiving_decision.clone(),
                binding: ed.binding,
                record: ed.record.clone(),
            });
        }
        total += 1;
    }
    let next = query.offset.saturating_add(items.len());
    Ok(Page {
        owner: owner.into(),
        scope: BRIEF_SCOPE,
        total,
        offset: query.offset,
        next_offset: (next < total).then_some(next),
        items,
    })
}

fn resolve_binding(
    db: &Connection,
    call: &str,
    receipt_digest: Option<&str>,
    has_provider_outputs: bool,
) -> &'static str {
    if let Some(receipt) = receipt_digest {
        let receipt_types: Option<(Option<String>, Option<String>)> = db
            .prepare_cached(
                "SELECT json_type(CAST(bytes AS TEXT), '$.output_items_sha256'),
                        json_type(CAST(bytes AS TEXT), '$.private_output_items')
                 FROM objects WHERE digest = ?1",
            )
            .ok()
            .and_then(|mut s| {
                s.query_row([receipt], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()
                    .ok()
                    .flatten()
            });
        if let Some((sha_type, priv_type)) = receipt_types {
            if sha_type.as_deref() == Some("text") {
                let stored_output = has_provider_outputs
                    && db
                        .prepare_cached(
                            "SELECT EXISTS(SELECT 1 FROM provider_outputs WHERE receipt = ?1)",
                        )
                        .ok()
                        .and_then(|mut s| s.query_row([receipt], |r| r.get::<_, bool>(0)).ok())
                        .unwrap_or(false);
                if stored_output {
                    return "provider_output";
                }
            } else if priv_type.as_deref().is_some_and(|t| t != "null") {
                return "provider_output";
            }
        }
    }
    let has_completion = db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM heads WHERE kind = 'provider_completion' AND id = ?1)",
        )
        .ok()
        .and_then(|mut s| s.query_row([call], |r| r.get::<_, bool>(0)).ok())
        .unwrap_or(false);
    if has_completion {
        "provider_completion"
    } else {
        "accepted_record"
    }
}

fn load_brief_editions(db: &Connection, owner: &str) -> Result<Vec<BriefEdition>, String> {
    let _ = db.execute_batch(
        "PRAGMA query_only=ON; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-16384;",
    );
    let known: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM versions WHERE kind = 'persona' AND id = ?1)",
            [owner],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if !known {
        return Err("Choose a retained persona to inspect received briefs".into());
    }

    // Works this persona participated in, narrowed to those with accepted invocations
    // via the indexed `invocation_actor_state` index.
    let mut participated: BTreeSet<String> = BTreeSet::new();
    {
        let mut stmt = db
            .prepare("SELECT id FROM heads WHERE kind = 'participation'")
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let id: String = row.get(0).map_err(|e| e.to_string())?;
            if let Some((work, person)) = id.rsplit_once('/') {
                if person == owner && !work.is_empty() {
                    participated.insert(work.to_owned());
                }
            }
        }
    }
    if participated.is_empty() {
        return Ok(Vec::new());
    }

    let mut works: Vec<String> = Vec::new();
    {
        let mut stmt = db
            .prepare(
                "SELECT DISTINCT work FROM invocations WHERE actor = ?1 AND state = 'accepted'",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query([owner]).map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let work: String = row.get(0).map_err(|e| e.to_string())?;
            if participated.contains(&work) {
                works.push(work);
            }
        }
    }
    if works.is_empty() {
        return Ok(Vec::new());
    }

    let has_provider_outputs: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'provider_outputs')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);

    let mut work_versions_stmt = db
        .prepare(
            "SELECT v.revision, v.rowid, CAST(o.bytes AS TEXT)
             FROM versions v
             JOIN objects o ON o.digest = v.digest
             WHERE v.kind = 'work' AND v.id = ?1
             ORDER BY v.revision ASC",
        )
        .map_err(|e| e.to_string())?;

    let mut inv_stmt = db
        .prepare(
            "SELECT id, snapshot, receipt
             FROM invocations
             WHERE work = ?1 AND actor = ?2 AND state = 'accepted'
             ORDER BY created ASC, rowid ASC",
        )
        .map_err(|e| e.to_string())?;

    let mut snap_meta_stmt = db
        .prepare(
            "SELECT json_extract(
                        CAST(bytes AS TEXT),
                        '$.data.work.reference',
                        '$.model',
                        '$.data.identity.id',
                        '$.data.identity.active_model'
                    )
             FROM objects WHERE digest = ?1",
        )
        .map_err(|e| e.to_string())?;

    let mut editions: Vec<BriefEdition> = Vec::new();

    for work in &works {
        let mut versions: Vec<(i64, i64, String, Value)> = Vec::new();
        let mut remaining: BTreeSet<String> = BTreeSet::new();
        {
            let mut rows = work_versions_stmt
                .query([work.as_str()])
                .map_err(|e| e.to_string())?;
            while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                let revision: i64 = row.get(0).map_err(|e| e.to_string())?;
                let rowid: i64 = row.get(1).map_err(|e| e.to_string())?;
                let body_text: Option<String> = row.get(2).map_err(|e| e.to_string())?;
                let Some(record) = body_text
                    .as_deref()
                    .and_then(|t| serde_json::from_str::<Value>(t).ok())
                    .filter(|v| v.is_object() && v["id"] == *work)
                else {
                    continue;
                };
                let reference = format!("work:{work}@{revision}");
                remaining.insert(reference.clone());
                versions.push((revision, rowid, reference, record));
            }
        }
        if versions.is_empty() {
            continue;
        }

        // Resolve the first accepted active-character invocation per (work, revision),
        // stopping immediately once every revision of this work has a witness.
        let mut witnesses: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
        {
            let mut inv_rows = inv_stmt
                .query(params![work.as_str(), owner])
                .map_err(|e| e.to_string())?;
            while let Some(row) = inv_rows.next().map_err(|e| e.to_string())? {
                let call: String = row.get(0).map_err(|e| e.to_string())?;
                let snap_digest: String = row.get(1).map_err(|e| e.to_string())?;
                let receipt_digest: Option<String> = row.get(2).map_err(|e| e.to_string())?;

                let meta_json: Option<String> = snap_meta_stmt
                    .query_row([&snap_digest], |r| r.get(0))
                    .optional()
                    .map_err(|e| e.to_string())?
                    .flatten();
                let Some(meta_str) = meta_json else {
                    continue;
                };
                let Ok(meta) = serde_json::from_str::<Value>(&meta_str) else {
                    continue;
                };
                let Some(work_ref) = meta[0].as_str() else {
                    continue;
                };
                let Some(model) = meta[1].as_str().filter(|m| !m.is_empty()) else {
                    continue;
                };
                let snap_actor = meta[2].as_str();
                let active_model = meta[3].as_str();
                if snap_actor != Some(owner) || active_model != Some(model) {
                    continue;
                }
                if remaining.remove(work_ref) {
                    witnesses.insert(work_ref.to_owned(), (call, receipt_digest));
                    if remaining.is_empty() {
                        break;
                    }
                }
            }
        }

        for (revision, rowid, reference, record) in versions {
            let Some((call, receipt_digest)) = witnesses.remove(&reference) else {
                continue;
            };
            let Some(amendments_arr) = record["amendments"].as_array() else {
                return Err("Missing amendment list in received brief".into());
            };
            let kind = record["kind"]
                .as_str()
                .ok_or_else(|| "Missing text in received brief".to_owned())?
                .to_owned();
            let requester = record["requester"]
                .as_str()
                .ok_or_else(|| "Missing text in received brief".to_owned())?
                .to_owned();
            let original_need = record["original_need"]
                .as_str()
                .ok_or_else(|| "Missing original need in received brief".to_owned())?
                .to_owned();
            let mut amendments = Vec::with_capacity(amendments_arr.len());
            for a in amendments_arr {
                let text = a["text"]
                    .as_str()
                    .ok_or_else(|| "Missing text in received amendment".to_owned())?;
                amendments.push(text.to_owned());
            }
            let binding = resolve_binding(
                db,
                &call,
                receipt_digest.as_deref(),
                has_provider_outputs,
            );
            editions.push(BriefEdition {
                rowid,
                reference,
                work: work.clone(),
                revision,
                kind,
                requester,
                original_need,
                amendments,
                receiving_decision: format!("experience:{call}@1"),
                binding,
                record,
            });
        }
    }

    editions.sort_by_key(|e| std::cmp::Reverse(e.rowid));
    Ok(editions)
}

#[derive(Default)]
pub(in super::super) struct ReceivedBriefs {
    owner: String,
    root: PathBuf,
    term: String,
    regex: bool,
    applied_term: String,
    applied_regex: bool,
    pending_offset: usize,
    pending: Option<mpsc::Receiver<BriefLoadResult>>,
    result: Option<Result<Page, String>>,
    cache: VecDeque<((PathBuf, String), Vec<BriefEdition>)>,
}

impl ReceivedBriefs {
    fn run_query(&mut self, ctx: &egui::Context, offset: usize, force_reload: bool) {
        self.applied_term = self.term.clone();
        self.applied_regex = self.regex;
        self.pending_offset = offset;
        let cache_key = (self.root.clone(), self.owner.clone());
        if !force_reload {
            if let Some(pos) = self.cache.iter().position(|(key, _)| *key == cache_key) {
                if pos + 1 != self.cache.len() {
                    if let Some(entry) = self.cache.remove(pos) {
                        self.cache.push_back(entry);
                    }
                }
                if let Some((_, editions)) = self.cache.back() {
                    let query = Query {
                        query: self.applied_term.clone(),
                        regex: self.applied_regex,
                        offset,
                        page_size: PER_PAGE,
                    };
                    self.result = Some(search_cached_editions(editions, &self.owner, &query));
                    self.pending = None;
                    return;
                }
            }
        }
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        let (ctx, root, owner) = (ctx.clone(), self.root.clone(), self.owner.clone());
        std::thread::spawn(move || {
            let loaded = data::open(&root)
                .map_err(|e| e.to_string())
                .and_then(|db| load_brief_editions(&db, &owner));
            let _ = tx.send((root, owner, loaded));
            ctx.request_repaint();
        });
    }

    pub(super) fn show(
        &mut self,
        ui: &mut Ui,
        root: &Path,
        owner: &str,
        _name: &str,
    ) -> Option<String> {
        if self.owner != owner || self.root != root {
            let mut cache = std::mem::take(&mut self.cache);
            if self.root != root {
                cache.retain(|((cached_root, _), _)| cached_root.as_path() == root);
            }
            *self = Self {
                owner: owner.into(),
                root: root.into(),
                cache,
                ..Self::default()
            };
            self.run_query(ui.ctx(), 0, false);
        }
        if let Some(rx) = &self.pending {
            let reply = match rx.try_recv() {
                Ok(r) => Some(r),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some((
                    self.root.clone(),
                    self.owner.clone(),
                    Err("The brief reader stopped.".into()),
                )),
            };
            if let Some((loaded_root, loaded_owner, outcome)) = reply {
                self.pending = None;
                match outcome {
                    Ok(editions) => {
                        let same_scope = loaded_root == self.root && loaded_owner == self.owner;
                        if loaded_root == self.root {
                            let key = (loaded_root, loaded_owner);
                            if let Some(pos) = self.cache.iter().position(|(k, _)| *k == key) {
                                self.cache.remove(pos);
                            }
                            while self.cache.len() >= MAX_CACHED_BRIEFS {
                                self.cache.pop_front();
                            }
                            self.cache.push_back((key, editions));
                            if same_scope {
                                let query = Query {
                                    query: self.applied_term.clone(),
                                    regex: self.applied_regex,
                                    offset: self.pending_offset,
                                    page_size: PER_PAGE,
                                };
                                if let Some((_, cached)) = self.cache.back() {
                                    self.result =
                                        Some(search_cached_editions(cached, &self.owner, &query));
                                }
                            }
                        }
                    }
                    Err(error) => {
                        if loaded_root == self.root && loaded_owner == self.owner {
                            self.result = Some(Err(error));
                        }
                    }
                }
            }
        }

        let p = theme::palette(ui);
        ui.label(
            RichText::new(
                "Search the requests and amendments that reached this person’s decisions. Receiving a brief doesn’t mean agreeing to do the work.",
            )
            .size(12.0_f32)
            .color(p.muted),
        );
        ui.add_space(6.0_f32);

        let mut submit = false;
        let mut force_refresh = false;
        let is_loading = self.pending.is_some();
        let has_result = self.result.is_some();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 5.0_f32);
            let input_w = (ui.available_width() - 185.0_f32).clamp(160.0_f32, 540.0_f32);
            let (changed, enter_pressed) = search_field_sized(
                ui,
                &mut self.term,
                "Words from a request or amendment…",
                ("received-briefs", self.owner.as_str()),
                input_w,
            );
            let _ = regex_pill_toggle(ui, &mut self.regex);
            submit |= enter_pressed;
            if changed && self.term.is_empty() && !self.applied_term.is_empty() {
                submit = true;
            }
            let dirty = self.term != self.applied_term || self.regex != self.applied_regex;
            if dirty && !is_loading {
                if theme::tinted_btn(ui, "Search", theme::ACCENT).clicked() {
                    submit = true;
                }
            } else {
                let is_refresh = !dirty && has_result;
                let caption = if is_refresh { "Refresh" } else { "Search" };
                let mut btn = ui.add_enabled(
                    !is_loading,
                    egui::Button::new(caption).wrap_mode(egui::TextWrapMode::Extend),
                );
                if !is_loading {
                    btn = btn.on_hover_cursor(egui::CursorIcon::PointingHand);
                }
                if btn.clicked() {
                    if is_refresh {
                        force_refresh = true;
                    } else {
                        submit = true;
                    }
                }
            }
            if is_loading && has_result {
                design::inline_calm_spinner(ui, 14.0_f32, p.accent);
                ui.label(RichText::new("Updating…").size(11.5_f32).color(p.muted));
            }
        });
        if force_refresh {
            self.run_query(ui.ctx(), 0, true);
        } else if submit {
            self.run_query(ui.ctx(), 0, false);
        }
        ui.add_space(6.0_f32);

        if self.result.is_none() {
            if self.pending.is_some() {
                design::state_card(
                    ui,
                    design::StateKind::Loading,
                    "Checking received briefs",
                    "Scanning request editions supplied to accepted decisions…",
                    |_| {},
                );
            }
            return None;
        }

        let mut next: Option<usize> = None;
        let mut retry = false;
        let mut clear_search = false;
        let mut open = None;

        if let Some(res) = self.result.as_ref() {
            match res {
                Err(error) => {
                    design::state_card(
                        ui,
                        design::StateKind::Error,
                        "Received briefs unavailable",
                        error,
                        |ui| {
                            if ui
                                .small_button("Retry")
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                retry = true;
                            }
                        },
                    );
                }
                Ok(page) => {
                    if page.total == 0 {
                        let detail = if self.applied_term.is_empty() {
                            "No brief edition found in this person’s accepted decisions."
                        } else {
                            "No received brief matches these words."
                        };
                        design::state_card(
                            ui,
                            design::StateKind::Empty,
                            "No matching briefs",
                            detail,
                            |ui| {
                                if !self.term.is_empty()
                                    && ui
                                        .small_button("Clear search")
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                {
                                    clear_search = true;
                                }
                            },
                        );
                    } else {
                        let range_text = format!(
                            "{}–{} of {} · newest first",
                            page.offset + 1,
                            page.offset + page.items.len(),
                            page.total
                        );
                        let (prev_clicked, next_clicked) = design::editorial_pager(
                            ui,
                            &range_text,
                            page.offset > 0,
                            page.next_offset.is_some(),
                        );
                        if prev_clicked {
                            next = Some(page.offset.saturating_sub(PER_PAGE));
                        } else if next_clicked {
                            next = page.next_offset;
                        }
                        ui.add_space(4.0_f32);
                        design::divider_h(ui);
                        ui.add_space(8.0_f32);

                        for hit in &page.items {
                            ui.push_id((&self.owner, &hit.reference), |ui| {
                                let is_social = hit.kind == "social";
                                let kind_tint = if is_social { PURPLE } else { TEAL };
                                let kind_label = if is_social { "Conversation" } else { "Task" };
                                let resp = egui::Frame::new()
                                    .fill(p.panel)
                                    .stroke(Stroke::new(1.0_f32, p.border))
                                    .shadow(p.shadow())
                                    .corner_radius(8)
                                    .inner_margin(egui::Margin::symmetric(14, 11))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.spacing_mut().item_spacing.y = 5.0_f32;

                                        // 1. Lead with request title / excerpt FIRST
                                        let original_need =
                                            s(&hit.record, "original_need").trim();
                                        let deep_excerpt = hit.amendment_number.is_some()
                                            || hit.preview_bytes[0] > 0;
                                        if deep_excerpt {
                                            if !original_need.is_empty() {
                                                ui.add(
                                                    egui::Label::new(
                                                        design::semibold(
                                                            widgets::short_text(original_need, 116),
                                                            14.5_f32,
                                                        )
                                                        .color(p.text),
                                                    )
                                                    .wrap(),
                                                )
                                                .on_hover_text(original_need);
                                            }
                                            if let Some(n) = hit.amendment_number {
                                                ui.label(design::caption(
                                                    &format!("Match in amendment #{n}"),
                                                    p.ink(theme::ACCENT),
                                                ));
                                            }
                                            preview(ui, hit, false);
                                        } else {
                                            preview(ui, hit, true);
                                        }

                                        // 2. Quiet metadata footer (max 3 WCAG AA pills using p.ink_on) + action
                                        ui.add_space(2.0_f32);
                                        design::divider_h(ui);
                                        ui.add_space(2.0_f32);

                                        let draw_meta = |ui: &mut Ui| {
                                            ui.horizontal_wrapped(|ui| {
                                                ui.spacing_mut().item_spacing =
                                                    egui::vec2(6.0_f32, 4.0_f32);
                                                // Pill 1: Kind
                                                design::pill_tag(
                                                    ui, kind_label, kind_tint, false, false,
                                                )
                                                .on_hover_text(
                                                    "Activity type for this received brief edition",
                                                );

                                                // Pill 2: Amendments (if any) or Requester
                                                let requester = hit.requester.trim();
                                                let mut quiet_notes: Vec<String> = Vec::new();
                                                if hit.amendment_count > 0 {
                                                    design::pill_tag(
                                                        ui,
                                                        &format!(
                                                            "+{}",
                                                            counted(
                                                                hit.amendment_count as u64,
                                                                "amendment",
                                                                "amendments",
                                                            )
                                                        ),
                                                        theme::ACCENT,
                                                        true,
                                                        false,
                                                    )
                                                    .on_hover_text(
                                                        "Amendments included in this received edition",
                                                    );
                                                    if !requester.is_empty() {
                                                        quiet_notes.push(format!("From {requester}"));
                                                    }
                                                } else if !requester.is_empty() {
                                                    design::pill_tag(
                                                        ui,
                                                        &format!("From {requester}"),
                                                        theme::BLUE,
                                                        false,
                                                        false,
                                                    )
                                                    .on_hover_text(format!(
                                                        "Source requester · {requester}"
                                                    ));
                                                }

                                                // Pill 3: Revision
                                                design::pill_tag(
                                                    ui,
                                                    &format!("Rev {}", hit.revision),
                                                    p.muted,
                                                    true,
                                                    false,
                                                )
                                                .on_hover_text(&hit.reference);

                                                // Remaining secondary metadata as quiet muted text
                                                if !hit.work.trim().is_empty() {
                                                    quiet_notes.push(widgets::short_text(
                                                        hit.work.trim(),
                                                        26,
                                                    ));
                                                }
                                                if !hit.binding.trim().is_empty() {
                                                    quiet_notes.push(title(hit.binding));
                                                }
                                                if !quiet_notes.is_empty() {
                                                    ui.label(
                                                        RichText::new(quiet_notes.join(" · "))
                                                            .size(11.5_f32)
                                                            .color(p.muted),
                                                    )
                                                    .on_hover_text(format!(
                                                        "Activity scope: {}\nReceiving a brief does not imply commitment",
                                                        hit.work.trim()
                                                    ));
                                                }
                                            });
                                        };

                                        if ui.available_width() >= 440.0_f32 {
                                            egui::Sides::new()
                                                .height(22.0_f32)
                                                .shrink_left()
                                                .spacing(8.0_f32)
                                                .show(
                                                    ui,
                                                    |ui| {
                                                        ui.spacing_mut().interact_size.y = 22.0_f32;
                                                        draw_meta(ui);
                                                    },
                                                    |ui| {
                                                        if ui
                                                            .link(
                                                                RichText::new(
                                                                    "Receiving decision ↗",
                                                                )
                                                                .size(12.0_f32),
                                                            )
                                                            .on_hover_cursor(
                                                                egui::CursorIcon::PointingHand,
                                                            )
                                                            .on_hover_text(&hit.receiving_decision)
                                                            .clicked()
                                                        {
                                                            open = Some(
                                                                hit.receiving_decision.clone(),
                                                            );
                                                        }
                                                    },
                                                );
                                        } else {
                                            draw_meta(ui);
                                            if ui
                                                .link(
                                                    RichText::new("Receiving decision ↗")
                                                        .size(12.0_f32),
                                                )
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .on_hover_text(&hit.receiving_decision)
                                                .clicked()
                                            {
                                                open = Some(hit.receiving_decision.clone());
                                            }
                                        }

                                        ui.collapsing("Read this edition", |ui| {
                                            full_brief(ui, hit)
                                        });
                                    })
                                    .response;
                                design::specimen_card_chrome(
                                    ui.painter(),
                                    resp.rect,
                                    8.0_f32,
                                    Some(kind_tint),
                                    p,
                                    p.dark,
                                );
                                ui.add_space(7.0_f32);
                            });
                        }
                    }
                }
            }
        }

        if clear_search {
            self.term.clear();
            self.run_query(ui.ctx(), 0, false);
        } else if retry {
            self.run_query(ui.ctx(), 0, true);
        } else if let Some(offset) = next {
            self.run_query(ui.ctx(), offset, false);
        }
        open
    }
}

fn preview(ui: &mut Ui, hit: &Hit, lead: bool) {
    let p = theme::palette(ui);
    let [left, right] = hit.preview_bytes;
    let start = hit
        .match_bytes[0]
        .saturating_sub(left)
        .min(hit.preview.len());
    let end = hit
        .match_bytes[1]
        .min(right)
        .saturating_sub(left)
        .min(hit.preview.len());
    let font = if lead {
        FontId::proportional(14.5_f32)
    } else {
        egui::TextStyle::Body.resolve(ui.style())
    };
    let normal = egui::TextFormat::simple(font, p.text);
    let mut mark = normal.clone();
    let wash = p.wash(theme::ACCENT);
    mark.background = wash;
    mark.color = p.ink_on(p.text, wash);
    mark.expand_bg = 1.5_f32;
    mark.underline = egui::Stroke::new(1.5_f32, p.ink(theme::ACCENT));

    let mut text = egui::text::LayoutJob::default();
    if left > 0 {
        text.append("…", 0.0_f32, normal.clone());
    }
    if start < end
        && hit.preview.is_char_boundary(start)
        && hit.preview.is_char_boundary(end)
    {
        text.append(&hit.preview[..start], 0.0_f32, normal.clone());
        text.append(&hit.preview[start..end], 0.0_f32, mark);
        text.append(&hit.preview[end..], 0.0_f32, normal.clone());
    } else {
        text.append(&hit.preview, 0.0_f32, normal.clone());
    }
    if right < hit.field_bytes {
        text.append("…", 0.0_f32, normal);
    }
    ui.add(egui::Label::new(text).wrap());
}

fn full_brief(ui: &mut Ui, hit: &Hit) {
    let p = theme::palette(ui);
    let accent_ink = p.ink_on(theme::ACCENT, p.field);
    egui::Frame::new()
        .fill(p.field)
        .stroke(Stroke::new(1.0_f32, p.hairline))
        .corner_radius(6)
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 5.0_f32;
            ui.label(design::caption("Original request", p.muted));
            let need = s(&hit.record, "original_need");
            if need.trim().is_empty() {
                ui.label(
                    RichText::new("No opening topic.")
                        .size(13.5_f32)
                        .color(p.muted),
                );
            } else {
                document::markdown(ui, need);
            }
            for (index, item) in hit.record["amendments"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                ui.add_space(4.0_f32);
                design::divider_h(ui);
                ui.add_space(2.0_f32);
                ui.label(design::caption(
                    &format!("Amendment {} · {}", index + 1, s(item, "author")),
                    accent_ink,
                ));
                let amend_text = s(item, "text");
                if !amend_text.trim().is_empty() {
                    document::message_markdown(ui, amend_text);
                }
            }
            ui.add_space(4.0_f32);
            design::divider_h(ui);
            ui.add_space(3.0_f32);
            let copy_id = ui.id().with(("brief-edition-copy", &hit.reference));
            let now = ui.input(|i| i.time);
            let just_copied = ui
                .ctx()
                .data(|d| d.get_temp::<f64>(copy_id))
                .is_some_and(|t| now >= t && (now - t) < 1.5_f64);
            if just_copied {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(250));
            }
            let copy_label = if just_copied {
                "Copied reference"
            } else {
                "Copy edition reference"
            };
            if theme::ghost_btn(ui, copy_label)
                .on_hover_text(&hit.reference)
                .clicked()
            {
                ui.ctx().copy_text(hit.reference.clone());
                ui.ctx().data_mut(|d| d.insert_temp(copy_id, now));
            }
        });
}
