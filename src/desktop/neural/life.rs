use super::*;
use std::{
    collections::{hash_map::DefaultHasher, HashMap, HashSet, VecDeque},
    hash::{Hash, Hasher},
    path::Path,
};

const LIFE_PAGE_SIZE: usize = 40;
const LIFE_CACHE_MAX: usize = 8;

const FLAG_SOCIAL: u8 = 1 << 0;
const FLAG_CHARACTER: u8 = 1 << 1;
const FLAG_FEEDBACK: u8 = 1 << 2;
const FLAG_MEMBERSHIP: u8 = 1 << 3;

const LIFE_FILTERS: [(usize, &str); 6] = [
    (0, "All"),
    (1, "Tasks"),
    (2, "Social"),
    (3, "Character"),
    (4, "Feedback"),
    (5, "Participation"),
];

#[derive(Clone, PartialEq, Eq)]
struct LifeBaseKey {
    root: PathBuf,
    persona: String,
    events_len: usize,
    events_complete: bool,
    adoptions_len: usize,
    first_event_seq: Option<i64>,
    last_event_seq: Option<i64>,
    cursor: i64,
    decisions_generation: u64,
    last_decision_order: Option<i64>,
    meta_sig: u64,
}

struct LifeBaseEntry {
    event_idx: usize,
    flags: u8,
}

struct LifeBaseData {
    activities: HashMap<String, (String, bool)>,
    stances: HashMap<String, HashMap<String, String>>,
    candidate_intents: HashMap<String, String>,
    persona_ids: HashSet<String>,
    current_epoch: u64,
    events_complete: bool,
    epoch_milestones: Vec<(i64, u64)>,
    entries: Vec<LifeBaseEntry>,
    counts: [usize; 6],
}

impl LifeBaseData {
    fn epoch_for(&self, e: &Value) -> Option<u64> {
        if e["kind"] == "model_changed" {
            if let Some(ep) = e["body"]["epoch"].as_u64() {
                return Some(ep);
            }
        }
        if let Some(seq) = e["event"].as_i64() {
            if !self.epoch_milestones.is_empty() {
                let idx = self.epoch_milestones.partition_point(|&(ms, _)| ms <= seq);
                if idx > 0 {
                    return Some(self.epoch_milestones[idx - 1].1);
                }
                let first_ep = self.epoch_milestones[0].1;
                if self.events_complete || first_ep <= 1 {
                    return Some(first_ep.saturating_sub(1));
                }
                // Earlier epoch transitions have not finished backfilling yet;
                // never mislabel historical events with today's epoch.
                return None;
            }
        }
        (self.events_complete && self.current_epoch > 0).then_some(self.current_epoch)
    }
}

#[derive(Clone)]
struct LifeCache {
    seen_generation: u64,
    base_key: LifeBaseKey,
    base: Arc<LifeBaseData>,
    filter: usize,
    needle: String,
    filtered_indices: Arc<Vec<usize>>,
}

fn life_cache_id() -> egui::Id {
    egui::Id::new("persona-life-cache")
}

fn life_ui_state_id() -> egui::Id {
    egui::Id::new("persona-life-ui-state")
}

#[derive(Clone, Default)]
struct LifeCacheStore {
    root: PathBuf,
    entries: VecDeque<(String, LifeCache)>,
}

impl LifeCacheStore {
    fn get(&mut self, root: &Path, persona: &str) -> Option<LifeCache> {
        if self.root.as_path() != root {
            self.root = root.to_path_buf();
            self.entries.clear();
            return None;
        }
        let pos = self
            .entries
            .iter()
            .position(|(id, _)| id.as_str() == persona)?;
        let cached = self.entries[pos].1.clone();
        if pos + 1 != self.entries.len() {
            if let Some(item) = self.entries.remove(pos) {
                self.entries.push_back(item);
            }
        }
        Some(cached)
    }

    fn put(&mut self, root: &Path, persona: String, cache: LifeCache) {
        if self.root.as_path() != root {
            self.root = root.to_path_buf();
            self.entries.clear();
        }
        if let Some(pos) = self.entries.iter().position(|(id, _)| id == &persona) {
            self.entries.remove(pos);
        }
        while self.entries.len() >= LIFE_CACHE_MAX {
            self.entries.pop_front();
        }
        self.entries.push_back((persona, cache));
    }
}

#[derive(Clone, Default)]
struct LifeUiStateStore {
    root: PathBuf,
    entries: VecDeque<(String, (String, usize))>,
}

impl LifeUiStateStore {
    fn get(&mut self, root: &Path, persona: &str) -> (String, usize) {
        if self.root.as_path() != root {
            self.root = root.to_path_buf();
            self.entries.clear();
            return (String::new(), 0);
        }
        let Some(pos) = self
            .entries
            .iter()
            .position(|(id, _)| id.as_str() == persona)
        else {
            return (String::new(), 0);
        };
        let state = self.entries[pos].1.clone();
        if pos + 1 != self.entries.len() {
            if let Some(item) = self.entries.remove(pos) {
                self.entries.push_back(item);
            }
        }
        state
    }

    fn put(&mut self, root: &Path, persona: String, query: String, page: usize) {
        if self.root.as_path() != root {
            self.root = root.to_path_buf();
            self.entries.clear();
        }
        if let Some(pos) = self.entries.iter().position(|(id, _)| id == &persona) {
            self.entries.remove(pos);
        }
        while self.entries.len() >= LIFE_CACHE_MAX {
            self.entries.pop_front();
        }
        self.entries.push_back((persona, (query, page)));
    }
}

fn stance_for<'a>(base: &'a LifeBaseData, e: &Value) -> Option<&'a str> {
    let inv = e["invocation"].as_str()?;
    base.stances
        .get(inv)
        .and_then(|by_actor| by_actor.get(s(e, "actor")))
        .map(String::as_str)
}

impl App {
    fn life_meta_sig(&self) -> u64 {
        let mut h = DefaultHasher::new();
        let works = self.records("work");
        works.len().hash(&mut h);
        for r in works {
            s(&r["body"], "id").hash(&mut h);
            r["reference"]["revision"].as_i64().hash(&mut h);
            activity_title(&r["body"]).hash(&mut h);
            (r["body"]["kind"] == "social").hash(&mut h);
        }
        let personas = self.records("personas");
        personas.len().hash(&mut h);
        for r in personas {
            let id = s(&r["body"], "id");
            id.hash(&mut h);
            self.label(id).hash(&mut h);
        }
        self.snapshot.candidates.len().hash(&mut h);
        for c in &self.snapshot.candidates {
            s(c, "reference").hash(&mut h);
            s(&c["body"], "intent").hash(&mut h);
        }
        h.finish()
    }

    fn build_life_base(&self) -> LifeBaseData {
        let work_records = self.records("work");
        let mut activities: HashMap<String, (String, bool)> =
            HashMap::with_capacity(work_records.len());
        for r in work_records {
            activities.insert(
                s(&r["body"], "id").to_owned(),
                (
                    activity_title(&r["body"]).to_owned(),
                    r["body"]["kind"] == "social",
                ),
            );
        }

        let mut invitations: HashMap<&str, i64> = HashMap::new();
        for e in &self.events {
            if e["kind"] == "invitation" && e["target"] == self.persona {
                if let Some(seq) = e["event"].as_i64() {
                    invitations
                        .entry(s(e, "work"))
                        .and_modify(|first| *first = (*first).min(seq))
                        .or_insert(seq);
                }
            }
        }

        let mut stances: HashMap<String, HashMap<String, String>> = HashMap::new();
        for d in &self.character_decisions {
            let Some(inv) = d["invocation"].as_str().filter(|v| !v.is_empty()) else {
                continue;
            };
            let Some(actor) = d["actor"].as_str().filter(|v| !v.is_empty()) else {
                continue;
            };
            let Some(effect) = d["judgment"]["reason"]
                .as_str()
                .map(|raw| {
                    raw.trim()
                        .trim_matches(|c| matches!(c, '"' | '“' | '”'))
                        .trim()
                })
                .filter(|v| !v.is_empty())
            else {
                continue;
            };
            stances
                .entry(inv.to_owned())
                .or_default()
                .insert(actor.to_owned(), effect.to_owned());
        }

        let mut candidate_intents: HashMap<String, String> =
            HashMap::with_capacity(self.snapshot.candidates.len());
        for c in &self.snapshot.candidates {
            let reference = s(c, "reference");
            if reference.is_empty() {
                continue;
            }
            let intent = s(&c["body"], "intent");
            if !intent.trim().is_empty() {
                candidate_intents
                    .entry(reference.to_owned())
                    .or_insert_with(|| intent.to_owned());
            }
        }

        let mut persona_ids: HashSet<String> = HashSet::new();
        let mut current_epoch: u64 = 0;
        for r in self.records("personas") {
            let id = s(&r["body"], "id");
            if !id.is_empty() {
                persona_ids.insert(id.to_owned());
                if id == self.persona {
                    current_epoch = r["body"]["epoch"].as_u64().unwrap_or(0);
                }
            }
        }

        let mut epoch_milestones: Vec<(i64, u64)> = Vec::new();
        for rec in self.records("adoptions") {
            let b = character::adoption_body(rec);
            if b["owner"].as_str() != Some(self.persona.as_str()) {
                continue;
            }
            let Some(ep) = b["epoch"].as_u64() else {
                continue;
            };
            if let Some(seq) = b["model_changed_event"]
                .as_str()
                .and_then(|r| r.strip_prefix("experience:event-"))
                .and_then(|r| r.strip_suffix("@1"))
                .and_then(|n| n.parse::<i64>().ok())
            {
                epoch_milestones.push((seq, ep));
            }
        }
        for e in &self.events {
            if e["kind"] == "model_changed" && e["actor"] == self.persona {
                if let (Some(seq), Some(ep)) = (e["event"].as_i64(), e["body"]["epoch"].as_u64()) {
                    epoch_milestones.push((seq, ep));
                }
            }
        }
        epoch_milestones.sort_by_key(|&(seq, _)| seq);
        epoch_milestones.dedup_by_key(|(seq, _)| *seq);

        let mut entries = Vec::new();
        let mut counts = [0usize; 6];
        for (event_idx, e) in self.events.iter().enumerate().rev() {
            let kind = s(e, "kind");
            let work = s(e, "work");
            let visible = e["actor"] == self.persona
                || e["target"] == self.persona
                || (e["target"] == "*"
                    && invitations.get(work).is_some_and(|joined| {
                        e["event"].as_i64().is_some_and(|seq| seq >= *joined)
                    }));
            if !(visible
                && (is_membership_event(kind) || is_general_life_event(kind))
                && !(kind == "delivery" && e["target"] == "user"))
            {
                continue;
            }
            let social = activities.get(work).is_some_and(|(_, social)| *social);
            let mut flags = 0u8;
            if social {
                flags |= FLAG_SOCIAL;
                counts[2] += 1;
            } else {
                counts[1] += 1;
            }
            if is_character_or_health_event(kind) {
                flags |= FLAG_CHARACTER;
                counts[3] += 1;
            }
            if is_feedback_event(kind) {
                flags |= FLAG_FEEDBACK;
                counts[4] += 1;
            }
            if is_membership_event(kind) {
                flags |= FLAG_MEMBERSHIP;
                counts[5] += 1;
            }
            entries.push(LifeBaseEntry { event_idx, flags });
        }
        counts[0] = entries.len();

        LifeBaseData {
            activities,
            stances,
            candidate_intents,
            persona_ids,
            current_epoch,
            events_complete: self.snapshot.hydration.events_complete,
            epoch_milestones,
            entries,
            counts,
        }
    }

    fn filter_life_entries(
        &self,
        base: &LifeBaseData,
        filter: usize,
        needle: &str,
    ) -> Vec<usize> {
        let mut out = Vec::with_capacity(if needle.is_empty() && filter == 0 {
            base.entries.len()
        } else {
            base.entries.len().min(64)
        });
        for entry in &base.entries {
            let category_ok = match filter {
                1 => (entry.flags & FLAG_SOCIAL) == 0,
                2 => (entry.flags & FLAG_SOCIAL) != 0,
                3 => (entry.flags & FLAG_CHARACTER) != 0,
                4 => (entry.flags & FLAG_FEEDBACK) != 0,
                5 => (entry.flags & FLAG_MEMBERSHIP) != 0,
                _ => true,
            };
            if !category_ok {
                continue;
            }
            if needle.is_empty() {
                out.push(entry.event_idx);
                continue;
            }
            let Some(e) = self.events.get(entry.event_idx) else {
                continue;
            };
            let kind = s(e, "kind");
            let work = s(e, "work");
            let activity = base
                .activities
                .get(work)
                .map(|(label, _)| label.as_str())
                .unwrap_or(work);
            let b = &e["body"];
            let heading = life_event_heading(kind, b);
            let body_text = self.life_event_body(kind, b, &base.candidate_intents);
            let stance_quote = stance_for(base, e).unwrap_or("");
            let route = self.life_event_route(e, &base.persona_ids);
            if heading.to_lowercase().contains(needle)
                || body_text.to_lowercase().contains(needle)
                || activity.to_lowercase().contains(needle)
                || route.to_lowercase().contains(needle)
                || stance_quote.to_lowercase().contains(needle)
                || kind.to_lowercase().contains(needle)
            {
                out.push(entry.event_idx);
            }
        }
        out
    }

    pub(super) fn life_history(&mut self, ui: &mut Ui) {
        let p = theme::palette(ui);
        let ui_state_id = life_ui_state_id();
        let cache_id = life_cache_id();
        let ((mut search_query, mut page), cached) = ui.ctx().data_mut(|d| {
            (
                d.get_temp_mut_or_default::<LifeUiStateStore>(ui_state_id)
                    .get(&self.root, &self.persona),
                d.get_temp_mut_or_default::<LifeCacheStore>(cache_id)
                    .get(&self.root, &self.persona),
            )
        });

        let generation = self.home_index.generation;
        let events_len = self.events.len();
        let events_complete = self.snapshot.hydration.events_complete;
        let adoptions_len = self.records("adoptions").len();
        let first_event_seq = self.events.first().and_then(|e| e["event"].as_i64());
        let last_event_seq = self.events.last().and_then(|e| e["event"].as_i64());
        let cursor = self.cursor;
        let decisions_generation = self.decisions_generation;
        let last_decision_order = self
            .character_decisions
            .last()
            .and_then(|d| d["order"].as_i64());

        let fast_base_hit = cached.as_ref().is_some_and(|c| {
            c.seen_generation == generation
                && c.base_key.root == self.root
                && c.base_key.persona == self.persona
                && c.base_key.events_len == events_len
                && c.base_key.events_complete == events_complete
                && c.base_key.adoptions_len == adoptions_len
                && c.base_key.first_event_seq == first_event_seq
                && c.base_key.last_event_seq == last_event_seq
                && c.base_key.cursor == cursor
                && c.base_key.decisions_generation == decisions_generation
                && c.base_key.last_decision_order == last_decision_order
        });

        let (base_key, base, base_reused, gen_updated) = if fast_base_hit {
            let c = cached.as_ref().unwrap();
            (c.base_key.clone(), Arc::clone(&c.base), true, false)
        } else {
            let key = LifeBaseKey {
                root: self.root.clone(),
                persona: self.persona.clone(),
                events_len,
                events_complete,
                adoptions_len,
                first_event_seq,
                last_event_seq,
                cursor,
                decisions_generation,
                last_decision_order,
                meta_sig: self.life_meta_sig(),
            };
            if let Some(c) = cached.as_ref().filter(|c| c.base_key == key) {
                (key, Arc::clone(&c.base), true, c.seen_generation != generation)
            } else {
                (key, Arc::new(self.build_life_base()), false, true)
            }
        };

        let counts = base.counts;

        let mut next_filter = self.life_filter;
        let filter_items: [(usize, &str, usize); 6] = [
            (LIFE_FILTERS[0].0, LIFE_FILTERS[0].1, counts[0]),
            (LIFE_FILTERS[1].0, LIFE_FILTERS[1].1, counts[1]),
            (LIFE_FILTERS[2].0, LIFE_FILTERS[2].1, counts[2]),
            (LIFE_FILTERS[3].0, LIFE_FILTERS[3].1, counts[3]),
            (LIFE_FILTERS[4].0, LIFE_FILTERS[4].1, counts[4]),
            (LIFE_FILTERS[5].0, LIFE_FILTERS[5].1, counts[5]),
        ];
        let mut search_changed = false;
        let avail_bar = ui.available_width();
        if avail_bar >= 760.0_f32 {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0_f32;
                life_filter_rail(
                    ui,
                    ("persona-life-filters", self.persona.as_str()),
                    &mut next_filter,
                    &filter_items,
                );
                let search_w = ui.available_width().clamp(160.0_f32, 290.0_f32);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(search_w, 28.0_f32),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            search_changed = design::search_field(
                                ui,
                                &mut search_query,
                                "Filter timeline…",
                                ("persona-life-search-input", self.persona.as_str()),
                            );
                        },
                    );
                });
            });
        } else {
            life_filter_rail(
                ui,
                ("persona-life-filters", self.persona.as_str()),
                &mut next_filter,
                &filter_items,
            );
            ui.add_space(4.0_f32);
            search_changed = design::search_field(
                ui,
                &mut search_query,
                "Filter timeline by event, activity, participant, or text…",
                ("persona-life-search-input", self.persona.as_str()),
            );
        }
        let filter_changed = next_filter != self.life_filter;
        if filter_changed || search_changed {
            page = 0;
        }

        let needle = search_query.trim().to_lowercase();
        let filter_hit = base_reused
            && cached
                .as_ref()
                .is_some_and(|c| c.filter == next_filter && c.needle == needle);
        let filtered_indices: Arc<Vec<usize>> = if filter_hit {
            Arc::clone(&cached.as_ref().unwrap().filtered_indices)
        } else {
            Arc::new(self.filter_life_entries(&base, next_filter, &needle))
        };
        let cache_dirty = !base_reused || !filter_hit || gen_updated;
        if cache_dirty {
            let next_cache = LifeCache {
                seen_generation: generation,
                base_key,
                base: Arc::clone(&base),
                filter: next_filter,
                needle: needle.clone(),
                filtered_indices: Arc::clone(&filtered_indices),
            };
            ui.ctx().data_mut(|d| {
                d.get_temp_mut_or_default::<LifeCacheStore>(cache_id).put(
                    &self.root,
                    self.persona.clone(),
                    next_cache,
                );
            });
        }

        ui.add_space(5.0_f32);
        let total = filtered_indices.len();
        let is_filtered = next_filter != 0 || !needle.is_empty();
        if total == 0 {
            let (empty_title, empty_detail) = if is_filtered {
                (
                    "No matching timeline events",
                    "No recorded experiences match the active filter and search query.",
                )
            } else {
                (
                    "No recorded experiences yet",
                    "Timeline events will appear here as this persona participates in tasks or conversations.",
                )
            };
            design::state_card(ui, design::StateKind::Empty, empty_title, empty_detail, |ui| {
                if is_filtered
                    && ui
                        .button("Show all")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                {
                    next_filter = 0;
                    search_query.clear();
                    page = 0;
                }
            });
            self.life_filter = next_filter;
            ui.ctx().data_mut(|d| {
                d.get_temp_mut_or_default::<LifeUiStateStore>(ui_state_id).put(
                    &self.root,
                    self.persona.clone(),
                    search_query,
                    page,
                );
            });
            return;
        }

        let last_page = total.saturating_sub(1) / LIFE_PAGE_SIZE;
        page = page.min(last_page);
        let start = page * LIFE_PAGE_SIZE;
        let end = (start + LIFE_PAGE_SIZE).min(total);
        let slice = &filtered_indices[start..end];
        let range_label = if total <= LIFE_PAGE_SIZE {
            counted(total as u64, "event", "events")
        } else if start + 1 == end {
            format!("{} of {}", number((start + 1) as u64), number(total as u64))
        } else {
            format!(
                "{}–{} of {}",
                number((start + 1) as u64),
                number(end as u64),
                number(total as u64)
            )
        };

        let mut page_next = page;
        if total > LIFE_PAGE_SIZE || is_filtered || !events_complete {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0_f32;
                if total > LIFE_PAGE_SIZE {
                    let (prev, next) =
                        design::editorial_pager(ui, &range_label, page > 0, page < last_page);
                    if prev {
                        page_next = page.saturating_sub(1);
                    } else if next {
                        page_next = (page + 1).min(last_page);
                    }
                } else {
                    ui.label(
                        RichText::new(&range_label)
                            .monospace()
                            .size(11.5_f32)
                            .color(p.muted),
                    );
                }
                if !events_complete {
                    design::pill_tag(ui, "Backfilling history…", p.amber, false, false)
                        .on_hover_text(
                            "Loading earlier workspace events; historical epoch badges appear once transitions are loaded.",
                        );
                }
                if is_filtered
                    && ui
                        .small_button("Show all")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                {
                    next_filter = 0;
                    search_query.clear();
                    page_next = 0;
                }
            });
            ui.add_space(4.0_f32);
        }

        let mut selected = None;
        let scroll_out = egui::ScrollArea::vertical()
            .id_salt(("persona-life", &self.persona, next_filter, page))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let mut spine_nodes: Vec<(f32, f32, f32, f32, Color32, Option<Color32>)> =
                    Vec::with_capacity(slice.len());
                let mut last_day: Option<&str> = None;
                for (row_idx, &event_idx) in slice.iter().enumerate() {
                    let Some(e) = self.events.get(event_idx) else {
                        continue;
                    };
                    let created_utc = s(e, "created_utc");
                    let (day_part, time_part) = split_utc_date_time(created_utc);
                    if !day_part.is_empty() && last_day != Some(day_part) {
                        if row_idx > 0 {
                            ui.add_space(7.0_f32);
                        }
                        last_day = Some(day_part);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0_f32;
                            ui.add_space(22.0_f32);
                            ui.label(
                                RichText::new(day_part)
                                    .monospace()
                                    .size(10.5_f32)
                                    .color(p.muted),
                            );
                            let avail = ui.available_width();
                            if avail > 16.0_f32 {
                                let (line_r, _) = ui.allocate_exact_size(
                                    egui::vec2(avail, 10.0_f32),
                                    egui::Sense::hover(),
                                );
                                ui.painter().hline(
                                    line_r.x_range(),
                                    line_r.center().y,
                                    Stroke::new(0.7_f32, p.hairline.gamma_multiply(0.75_f32)),
                                );
                            }
                        });
                        ui.add_space(3.0_f32);
                    } else if row_idx > 0 {
                        ui.add_space(5.0_f32);
                    }
                    let b = &e["body"];
                    let work = s(e, "work");
                    let kind = s(e, "kind");
                    let (activity, social) = base
                        .activities
                        .get(work)
                        .map(|(label, s)| (label.as_str(), *s))
                        .unwrap_or((work, false));
                    let (color, outer_ring): (Color32, Option<Color32>) = match kind {
                        "model_changed" | "personal_trial_proposed" | "import" => {
                            (TEAL, Some(PURPLE))
                        }
                        "homeostasis.proposal" => (p.amber, Some(TEAL)),
                        "homeostasis.friction" | "provider_failover" => (p.amber, None),
                        "delegated_task_completed" => (TEAL, None),
                        "configuration_changed" => (theme::BLUE, None),
                        "persona_retired" => (theme::ACCENT, None),
                        "delivery_check" => {
                            let passed = b["passed"].as_bool() == Some(true)
                                || matches!(s(b, "status"), "passed" | "ok" | "succeeded");
                            if passed {
                                (TEAL, None)
                            } else {
                                (theme::ACCENT, None)
                            }
                        }
                        "invitation" => (theme::BLUE, None),
                        "invitation_response" => {
                            if b["accept"] == true {
                                (theme::GREEN, None)
                            } else {
                                (theme::ACCENT, None)
                            }
                        }
                        "reply" | "message" => (Color32::from_rgb(218, 174, 88), None),
                        "package_review" => match s(b, "verdict") {
                            "concern" => (theme::ACCENT, None),
                            "supported" => (TEAL, None),
                            _ => (PURPLE, None),
                        },
                        "agreement_proposed" => (theme::BLUE, None),
                        "agreement_response" => match s(b, "position") {
                            "endorse" => (theme::GREEN, None),
                            "dissent" => (PURPLE, None),
                            _ => (theme::BLUE, None),
                        },
                        "asset_feedback" => (PURPLE, None),
                        _ if social => (theme::GREEN, None),
                        _ => (theme::ACCENT, None),
                    };
                    let ink = p.ink(color);
                    let outer_ink = outer_ring.map(|c| p.ink(c));
                    let heading = life_event_heading(kind, b);
                    let text = self.life_event_body(kind, b, &base.candidate_intents);
                    let stance_quote = stance_for(&base, e);
                    let route = self.life_event_route(e, &base.persona_ids);
                    let epoch_num = base.epoch_for(e);
                    let sequence = e["event"].as_i64().unwrap_or_default();
                    let is_character_shift =
                        matches!(kind, "model_changed" | "personal_trial_proposed");

                    let spine_x = ui.cursor().left() + 9.0_f32;
                    let card_rect = ui
                        .push_id(sequence, |ui| {
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = 0.0_f32;
                                ui.add_space(22.0_f32);
                                let card_border = if is_character_shift {
                                    p.border_for(TEAL)
                                } else {
                                    p.border
                                };
                                let frame_resp = egui::Frame::new()
                                    .fill(p.panel)
                                    .stroke(Stroke::new(1.0_f32, card_border))
                                    .corner_radius(7)
                                    .inner_margin(egui::Margin::symmetric(10, 7))
                                    .show(ui, |ui| {
                                        ui.vertical(|ui| {
                                            ui.set_min_width(ui.available_width());
                                            ui.spacing_mut().item_spacing.y = 3.0_f32;
                                            egui::Sides::new()
                                                .shrink_left()
                                                .spacing(8.0_f32)
                                                .show(
                                                    ui,
                                                    |ui| {
                                                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                                                        ui.label(
                                                            design::semibold(
                                                                heading.as_str(),
                                                                13.5_f32,
                                                            )
                                                            .color(p.text),
                                                        );
                                                        if let Some(ep) = epoch_num {
                                                            let badge_col = if is_character_shift {
                                                                PURPLE
                                                            } else {
                                                                p.muted
                                                            };
                                                            let fill = if is_character_shift {
                                                                p.wash(PURPLE)
                                                            } else {
                                                                p.field
                                                            };
                                                            let badge_ink =
                                                                p.ink_on(badge_col, fill);
                                                            egui::Frame::new()
                                                                .fill(fill)
                                                                .stroke(Stroke::new(
                                                                    0.75_f32,
                                                                    if is_character_shift {
                                                                        p.border_for(PURPLE)
                                                                    } else {
                                                                        p.hairline
                                                                    },
                                                                ))
                                                                .corner_radius(4)
                                                                .inner_margin(
                                                                    egui::Margin::symmetric(5, 1),
                                                                )
                                                                .show(ui, |ui| {
                                                                    ui.label(
                                                                        RichText::new(format!(
                                                                            "E{ep}"
                                                                        ))
                                                                        .monospace()
                                                                        .size(10.0_f32)
                                                                        .color(badge_ink),
                                                                    );
                                                                })
                                                                .response
                                                                .on_hover_text(format!(
                                                                    "Character epoch E{ep}"
                                                                ));
                                                        }
                                                        let time_disp = if !time_part.is_empty() {
                                                            if time_part.ends_with("UTC") {
                                                                time_part.to_owned()
                                                            } else {
                                                                format!("{time_part} UTC")
                                                            }
                                                        } else {
                                                            created_utc.to_owned()
                                                        };
                                                        ui.label(
                                                            RichText::new(time_disp)
                                                                .monospace()
                                                                .size(11.0_f32)
                                                                .color(p.muted),
                                                        )
                                                        .on_hover_text(created_utc);
                                                    },
                                                    |ui| {
                                                        if theme::ghost_btn(ui, "Inspect ↗")
                                                            .clicked()
                                                        {
                                                            selected = Some(format!(
                                                                "experience:event-{sequence}@1"
                                                            ));
                                                        }
                                                    },
                                                );
                                            if !text.is_empty() {
                                                let humanized = humanize_life_text(&text);
                                                if !humanized.trim().is_empty() {
                                                    let budget = ((ui.available_width() / 6.8_f32)
                                                        * 1.9_f32)
                                                        .clamp(96.0_f32, 220.0_f32)
                                                        as usize;
                                                    let preview =
                                                        word_boundary_excerpt(&humanized, budget);
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(&preview)
                                                                .size(12.5_f32)
                                                                .color(p.text),
                                                        )
                                                        .wrap(),
                                                    )
                                                    .on_hover_ui(|ui| {
                                                        ui.set_max_width(440.0_f32);
                                                        ui.label(document::excerpt(&text, 520));
                                                    });
                                                }
                                            }
                                            if let Some(effect) = stance_quote {
                                                ui.add(
                                                    egui::Label::new(
                                                        design::italic(
                                                            format!("↳ “{effect}”"),
                                                            theme::SMALL_TEXT,
                                                        )
                                                        .color(p.ink(TEAL)),
                                                    )
                                                    .truncate(),
                                                )
                                                .on_hover_ui(|ui| {
                                                    ui.set_max_width(400.0_f32);
                                                    ui.label(format!(
                                                        "Behavioral stance on this decision:\n“{effect}”"
                                                    ));
                                                });
                                            }
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 8.0_f32;
                                                if let Some(parent) = b["reply_to"].as_str() {
                                                    if ui
                                                        .small_button("In reply to ↗")
                                                        .on_hover_cursor(
                                                            egui::CursorIcon::PointingHand,
                                                        )
                                                        .clicked()
                                                    {
                                                        selected = Some(parent.to_owned());
                                                    }
                                                }
                                                let act_human = humanize_life_text(activity);
                                                let meta = format!("{route} · {act_human}");
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(&meta).small().color(p.muted),
                                                    )
                                                    .truncate(),
                                                )
                                                .on_hover_ui(|ui| {
                                                    ui.set_max_width(420.0_f32);
                                                    ui.label(format!("{route} · {activity}"));
                                                });
                                            });
                                        });
                                    })
                                    .response;
                                if is_character_shift {
                                    let r = frame_resp.rect;
                                    ui.painter().line_segment(
                                        [
                                            egui::pos2(r.left() + 1.5_f32, r.top() + 5.0_f32),
                                            egui::pos2(r.left() + 1.5_f32, r.bottom() - 5.0_f32),
                                        ],
                                        Stroke::new(2.2_f32, ink),
                                    );
                                }
                                frame_resp.rect
                            })
                            .inner
                        })
                        .inner;

                    let dot_y = (card_rect.top() + 14.0_f32).min(card_rect.center().y);
                    spine_nodes.push((
                        spine_x,
                        card_rect.top(),
                        dot_y,
                        card_rect.bottom(),
                        ink,
                        outer_ink,
                    ));
                }

                // Paint the continuous timeline spine dynamically from each card's actual rect
                let painter = ui.painter();
                for (i, &(x, top, dot_y, bottom, ink, outer_ink)) in spine_nodes.iter().enumerate()
                {
                    let seg_top = if i == 0 {
                        if page == 0 { dot_y } else { top }
                    } else {
                        spine_nodes[i - 1].3
                    };
                    let seg_bottom = if i + 1 == spine_nodes.len() && end == total {
                        dot_y
                    } else {
                        bottom
                    };
                    if seg_bottom > seg_top {
                        painter.line_segment(
                            [egui::pos2(x, seg_top), egui::pos2(x, seg_bottom)],
                            Stroke::new(
                                1.5_f32,
                                ink.gamma_multiply(if p.dark { 0.45_f32 } else { 0.72_f32 }),
                            ),
                        );
                    }
                    let center = egui::pos2(x, dot_y);
                    if let Some(ring_col) = outer_ink {
                        // Second Heartbeat double-ring (violet outer ring + teal inner jewel)
                        painter.circle_filled(center, 7.5_f32, ring_col.gamma_multiply(0.18_f32));
                        painter.circle_stroke(center, 6.0_f32, Stroke::new(1.3_f32, ring_col));
                        painter.circle_filled(center, 4.2_f32, p.canvas);
                        painter.circle_filled(center, 3.0_f32, ink);
                    } else {
                        painter.circle_filled(center, 6.0_f32, ink.gamma_multiply(0.18_f32));
                        painter.circle_filled(center, 4.5_f32, p.canvas);
                        painter.circle_filled(center, 3.5_f32, ink);
                    }
                }

                if total > LIFE_PAGE_SIZE {
                    ui.add_space(10.0_f32);
                    let (prev, next) =
                        design::editorial_pager(ui, &range_label, page > 0, page < last_page);
                    if prev {
                        page_next = page.saturating_sub(1);
                    } else if next {
                        page_next = (page + 1).min(last_page);
                    }
                }
            });

        // Paint a soft bottom fade scrim when more cards exist below the viewport fold
        let overflows_bottom =
            scroll_out.state.offset.y + scroll_out.inner_rect.height() + 2.0_f32
                < scroll_out.content_size.y;
        let vp = scroll_out.inner_rect;
        if overflows_bottom && vp.is_finite() && vp.is_positive() {
            let fade_h = 30.0_f32.min(vp.height() * 0.25_f32);
            let fade_rect = egui::Rect::from_min_max(
                egui::pos2(vp.left(), vp.bottom() - fade_h),
                vp.max,
            );
            if fade_rect.is_finite() && fade_rect.is_positive() {
                let ramp_h = 6.0_f32.min(fade_h * 0.35_f32);
                let mid_y = (fade_rect.bottom() - ramp_h).max(fade_rect.top());
                let mut mesh = egui::Mesh::default();
                let top_c =
                    Color32::from_rgba_unmultiplied(p.canvas.r(), p.canvas.g(), p.canvas.b(), 0);
                let mid_c =
                    Color32::from_rgba_unmultiplied(p.canvas.r(), p.canvas.g(), p.canvas.b(), 245);
                let bot_c =
                    Color32::from_rgba_unmultiplied(p.canvas.r(), p.canvas.g(), p.canvas.b(), 255);
                mesh.colored_vertex(fade_rect.left_top(), top_c);
                mesh.colored_vertex(fade_rect.right_top(), top_c);
                mesh.colored_vertex(egui::pos2(fade_rect.right(), mid_y), mid_c);
                mesh.colored_vertex(egui::pos2(fade_rect.left(), mid_y), mid_c);
                mesh.colored_vertex(fade_rect.right_bottom(), bot_c);
                mesh.colored_vertex(fade_rect.left_bottom(), bot_c);
                mesh.add_triangle(0, 1, 2);
                mesh.add_triangle(0, 2, 3);
                mesh.add_triangle(3, 2, 4);
                mesh.add_triangle(3, 4, 5);
                ui.painter().with_clip_rect(vp).add(mesh);
            }
        }

        self.life_filter = next_filter;
        ui.ctx().data_mut(|d| {
            d.get_temp_mut_or_default::<LifeUiStateStore>(ui_state_id).put(
                &self.root,
                self.persona.clone(),
                search_query,
                page_next,
            );
        });
        if let Some(reference) = selected {
            self.open_resource(ui.ctx(), reference);
        }
    }

    fn life_event_body(
        &self,
        kind: &str,
        b: &Value,
        candidate_intents: &HashMap<String, String>,
    ) -> String {
        match kind {
            "invitation" | "contribution_proposal" => s(b, "contribution").into(),
            "invitation_response" => {
                if b["accept"] == true {
                    format!("Accepted · {}", s(b, "commitment"))
                } else {
                    format!("Declined · {}", s(b, "reason"))
                }
            }
            "model_changed" => format!("Epoch {} · {}", b["epoch"], s(&b["choice"], "reason")),
            "personal_trial_proposed" => {
                let cand_ref = s(b, "candidate");
                let intent = candidate_intents.get(cand_ref).map(String::as_str);
                let assess = if b["auto_assess"] == true {
                    " · auto-assessed"
                } else {
                    ""
                };
                match intent {
                    Some(intent) => format!("{intent}{assess}"),
                    None if !cand_ref.is_empty() => {
                        format!("Proposed character trial ({cand_ref}){assess}")
                    }
                    None => format!("Proposed character trial{assess}"),
                }
            }
            "package_review" => {
                let verdict = s(b, "verdict");
                let criterion = s(b, "criterion");
                match (verdict.is_empty(), criterion.is_empty()) {
                    (false, false) => format!("{} · {criterion}", title(verdict)),
                    (false, true) => title(verdict),
                    (true, false) => criterion.into(),
                    (true, true) => "Published a package finding".into(),
                }
            }
            "asset_feedback" => {
                let path = s(b, "path");
                let note = s(b, "text").trim();
                match (path.is_empty(), note.is_empty()) {
                    (false, false) => format!("{path} · {note}"),
                    (false, true) => format!("Feedback on {path}"),
                    (true, false) => note.into(),
                    (true, true) => "Shared feedback on a file".into(),
                }
            }
            "agreement_proposed" => {
                let terms_title = s(b, "title");
                let scope = s(b, "scope");
                match (terms_title.is_empty(), scope.is_empty()) {
                    (false, false) => format!("{terms_title} · {scope}"),
                    (false, true) => terms_title.into(),
                    (true, false) => scope.into(),
                    (true, true) => "Proposed agreement terms".into(),
                }
            }
            "agreement_response" => {
                let verb = match s(b, "position") {
                    "endorse" => "Endorsed",
                    "dissent" => "Dissented from",
                    "withdraw" => "Withdrew position on",
                    _ => "Responded to",
                };
                let terms_title = s(b, "title");
                if terms_title.is_empty() {
                    format!("{verb} agreement terms")
                } else {
                    format!("{verb} “{terms_title}”")
                }
            }
            "user_acceptance" => format!(
                "{} · {}",
                if b["decision"]["accepted"] == true {
                    "Accepted"
                } else {
                    "Changes requested"
                },
                s(&b["decision"], "reason")
            ),
            "persona_retired" => {
                let reason = s(b, "reason").trim();
                if reason.is_empty() {
                    "Retired from active workspace participation".into()
                } else {
                    reason.to_owned()
                }
            }
            "homeostasis.friction" => {
                let fk = title(s(b, "kind"));
                let organ = s(b, "organ");
                let detail = s(b, "detail").trim();
                let mut parts = Vec::new();
                if !fk.is_empty() {
                    parts.push(fk);
                }
                if !organ.is_empty() {
                    parts.push(organ.to_owned());
                }
                if !detail.is_empty() {
                    parts.push(detail.to_owned());
                }
                parts.join(" · ")
            }
            "homeostasis.proposal" => {
                let rfc = s(b, "rfc_id");
                let action = s(b, "proposed_action").trim();
                let organ = s(b, "source_organ");
                match (rfc.is_empty(), action.is_empty()) {
                    (false, false) => format!("{rfc} ({organ}) · {action}"),
                    (true, false) => action.to_owned(),
                    (false, true) => format!("{rfc} · {organ}"),
                    (true, true) => "Homeostasis organ evolution proposal".into(),
                }
            }
            "delegated_task_completed" => {
                let exec_surface = s(b, "execution_surface").trim();
                let surface = if exec_surface.is_empty() {
                    s(b, "surface").trim()
                } else {
                    exec_surface
                };
                let status = s(b, "status");
                let summary = b["summary"]
                    .as_str()
                    .or_else(|| b["brief_title"].as_str())
                    .or_else(|| b["title"].as_str())
                    .map(str::trim)
                    .unwrap_or("");
                match (surface.is_empty(), summary.is_empty()) {
                    (false, false) => format!("{surface} ({status}) · {summary}"),
                    (true, false) => summary.to_owned(),
                    (false, true) => format!("Workcell on {surface} · {}", title(status)),
                    (true, true) => "Delegated workcell completed".into(),
                }
            }
            "provider_failover" => {
                let from = s(b, "from_surface").trim();
                let to = s(b, "to_surface").trim();
                let reason = b["reason"]
                    .as_str()
                    .or_else(|| b["detail"].as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if !from.is_empty() && !to.is_empty() {
                    if reason.is_empty() {
                        format!("{from} → {to}")
                    } else {
                        format!("{from} → {to} · {reason}")
                    }
                } else if !reason.is_empty() {
                    reason.to_owned()
                } else {
                    "Switched provider route after failure".into()
                }
            }
            "configuration_changed" => b["summary"]
                .as_str()
                .or_else(|| b["reason"].as_str())
                .or_else(|| b["model"].as_str())
                .unwrap_or("Updated persona configuration")
                .into(),
            "delivery_check" => {
                let purpose = s(b, "purpose").trim();
                let status = s(b, "status").trim();
                let program = s(b, "program").trim();
                if !purpose.is_empty() {
                    purpose.to_owned()
                } else if !program.is_empty() {
                    format!("{program} · {status}")
                } else {
                    title(status)
                }
            }
            "import" => {
                if b["origin"] == "imported_compass" {
                    let src = s(b, "source");
                    if src.is_empty() {
                        "Imported Epoch 1 compass package".into()
                    } else {
                        format!("Imported Epoch 1 compass from {src}")
                    }
                } else {
                    b["summary"]
                        .as_str()
                        .or_else(|| b["source"].as_str())
                        .unwrap_or("Imported persona record")
                        .into()
                }
            }
            _ => b["text"]
                .as_str()
                .or(b["reason"].as_str())
                .or(b["title"].as_str())
                .unwrap_or("")
                .into(),
        }
    }

    fn life_event_route(&self, e: &Value, persona_ids: &HashSet<String>) -> String {
        let format_party = |raw: &str| -> String {
            if let Some(name) = raw.strip_prefix("operator:") {
                format!("Operator · {name}")
            } else if raw == "user" {
                "You".to_owned()
            } else if persona_ids.contains(raw) {
                self.label(raw).to_owned()
            } else if raw.is_empty() {
                String::new()
            } else {
                format!("Operator · {raw}")
            }
        };
        let author = format_party(s(e, "actor"));
        match s(e, "target") {
            "*" if s(e, "kind") == "user_message" => format!("{author} → Everyone"),
            "*" => author,
            "user" => format!("{author} → You"),
            to => format!("{author} → {}", format_party(to)),
        }
    }
}

fn life_filter_rail(
    ui: &mut Ui,
    id: impl std::hash::Hash,
    current: &mut usize,
    items: &[(usize, &str, usize)],
) {
    let p = theme::palette(ui);
    let rail_fill = if p.dark { p.plinth } else { p.header };
    ui.push_id(id, |ui| {
        egui::Frame::new()
            .fill(rail_fill)
            .stroke(Stroke::new(
                1.0_f32,
                if p.dark {
                    p.hairline
                } else {
                    p.border.lerp_to_gamma(p.muted, 0.60_f32)
                },
            ))
            .corner_radius(7)
            .inner_margin(egui::Margin::same(3))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(3.0_f32, 3.0_f32);
                    for &(value, label, count) in items {
                        let active = *current == value;
                        let is_empty = count == 0 && !active;
                        let is_character_lit = value == 3 && count > 0;
                        let count_text = count.to_string();
                        let label_rich = if active {
                            design::semibold(label, 12.5_f32)
                        } else {
                            design::medium(label, 12.5_f32)
                        };
                        let label_galley = egui::WidgetText::from(label_rich).into_galley(
                            ui,
                            Some(egui::TextWrapMode::Extend),
                            f32::INFINITY,
                            egui::FontSelection::Default,
                        );
                        let count_galley = egui::WidgetText::from(
                            RichText::new(&count_text).monospace().size(10.5_f32),
                        )
                        .into_galley(
                            ui,
                            Some(egui::TextWrapMode::Extend),
                            f32::INFINITY,
                            egui::FontSelection::Default,
                        );
                        let pad_x = 9.0_f32;
                        let pad_y = 4.0_f32;
                        let dot_w = if is_character_lit { 9.0_f32 } else { 0.0_f32 };
                        let count_w = count_galley.size().x + 12.0_f32;
                        let total_w =
                            (pad_x * 2.0_f32 + dot_w + label_galley.size().x + count_w).ceil();
                        let total_h = (label_galley.size().y + pad_y * 2.0_f32)
                            .max(25.0_f32)
                            .ceil();
                        let (rect, resp) = ui
                            .allocate_exact_size(egui::vec2(total_w, total_h), egui::Sense::click());
                        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                        let hovered = resp.hovered();
                        let (fill, stroke, text_col) = if active {
                            let f = p.wash(TEAL);
                            let ink = p.ink_on(TEAL, f);
                            (f, Stroke::new(1.0_f32, p.border_for(TEAL)), ink)
                        } else if hovered {
                            (p.hover.gamma_multiply(0.78_f32), Stroke::NONE, p.text)
                        } else if is_empty {
                            (
                                Color32::TRANSPARENT,
                                Stroke::NONE,
                                p.muted.gamma_multiply(if p.dark { 0.55_f32 } else { 0.85_f32 }),
                            )
                        } else if is_character_lit {
                            (Color32::TRANSPARENT, Stroke::NONE, p.text)
                        } else {
                            (Color32::TRANSPARENT, Stroke::NONE, p.muted)
                        };
                        let painter = ui.painter();
                        if fill != Color32::TRANSPARENT {
                            painter.rect_filled(rect, 5.0_f32, fill);
                        }
                        if stroke != Stroke::NONE {
                            painter.rect_stroke(rect, 5.0_f32, stroke, egui::StrokeKind::Inside);
                        }
                        let mut x = rect.left() + pad_x;
                        let cy = rect.center().y;
                        if is_character_lit {
                            painter.circle_filled(
                                egui::pos2(x + 2.5_f32, cy),
                                2.8_f32,
                                p.ink(TEAL),
                            );
                            x += dot_w;
                        }
                        let label_w = label_galley.size().x;
                        painter.galley(
                            egui::pos2(x, cy - label_galley.size().y * 0.5_f32),
                            label_galley,
                            text_col,
                        );
                        let badge_rect = egui::Rect::from_center_size(
                            egui::pos2(
                                x + label_w + 5.0_f32 + (count_galley.size().x + 8.0_f32) * 0.5_f32,
                                cy,
                            ),
                            egui::vec2(count_galley.size().x + 8.0_f32, 16.0_f32),
                        );
                        let (badge_fill, badge_ink) = if active {
                            (p.canvas.gamma_multiply(0.45_f32), text_col)
                        } else if is_character_lit {
                            let wf = p.wash(TEAL);
                            (wf, p.ink_on(TEAL, wf))
                        } else if is_empty {
                            (
                                Color32::TRANSPARENT,
                                p.muted.gamma_multiply(if p.dark { 0.45_f32 } else { 0.86_f32 }),
                            )
                        } else {
                            (p.field.gamma_multiply(0.85_f32), p.muted)
                        };
                        if badge_fill != Color32::TRANSPARENT {
                            painter.rect_filled(badge_rect, 4.0_f32, badge_fill);
                        }
                        painter.galley(
                            egui::pos2(
                                badge_rect.center().x - count_galley.size().x * 0.5_f32,
                                badge_rect.center().y - count_galley.size().y * 0.5_f32,
                            ),
                            count_galley,
                            badge_ink,
                        );
                        if resp.clicked() {
                            *current = value;
                        }
                    }
                });
            });
    });
}

fn split_utc_date_time(utc: &str) -> (&str, &str) {
    let trimmed = utc.trim();
    let split = if trimmed.as_bytes().get(10) == Some(&b'T') {
        trimmed.split_once('T')
    } else {
        trimmed.split_once(' ')
    };
    if let Some((date, rest)) = split {
        let rest = rest.trim();
        let hhmm = rest
            .strip_suffix(" UTC")
            .or_else(|| rest.strip_suffix("UTC"))
            .or_else(|| rest.strip_suffix('Z'))
            .unwrap_or(rest)
            .trim();
        let short_time = hhmm.get(..5).unwrap_or(hhmm);
        if date.len() == 10
            && date.as_bytes().get(4) == Some(&b'-')
            && date.as_bytes().get(7) == Some(&b'-')
        {
            return (date, short_time);
        }
    }
    let clean = trimmed
        .strip_suffix(" UTC")
        .or_else(|| trimmed.strip_suffix('Z'))
        .unwrap_or(trimmed)
        .trim();
    ("", clean)
}

fn strip_life_markdown(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for (idx, line) in raw.lines().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        let mut l = line.trim_start();
        let hashes = l.bytes().take_while(|&b| b == b'#').count();
        if hashes > 0 && hashes <= 6 && l.as_bytes().get(hashes) == Some(&b' ') {
            l = l[hashes + 1..].trim_start();
        }
        while let Some(rest) = l.strip_prefix("- ").or_else(|| l.strip_prefix("* ")) {
            l = rest.trim_start();
        }
        let bytes = l.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'`' {
                i += 1;
                continue;
            }
            if i + 1 < bytes.len()
                && ((bytes[i] == b'*' && bytes[i + 1] == b'*')
                    || (bytes[i] == b'_' && bytes[i + 1] == b'_'))
            {
                i += 2;
                continue;
            }
            if let Some(ch) = l[i..].chars().next() {
                out.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
        }
    }
    out
}

fn humanize_life_text(raw: &str) -> String {
    let cleaned = strip_life_markdown(raw);
    if !cleaned.contains("object:") && !cleaned.contains('/') {
        return cleaned;
    }
    let mut out = String::with_capacity(cleaned.len());
    let mut rest = cleaned.as_str();
    while !rest.is_empty() {
        let ws_end = rest
            .find(|c: char| !c.is_whitespace())
            .unwrap_or(rest.len());
        if ws_end > 0 {
            out.push_str(&rest[..ws_end]);
            rest = &rest[ws_end..];
            continue;
        }
        let tok_end = rest
            .find(|c: char| c.is_whitespace())
            .unwrap_or(rest.len());
        let tok = &rest[..tok_end];
        rest = &rest[tok_end..];
        let trimmed_lead = tok.trim_start_matches(['(', '[', '"', '\'', '`']);
        let lead = &tok[..tok.len() - trimmed_lead.len()];
        let core = trimmed_lead.trim_end_matches(|c: char| {
            matches!(c, ')' | ']' | ',' | '.' | ';' | ':' | '"' | '\'' | '`')
        });
        let trail = &trimmed_lead[core.len()..];

        out.push_str(lead);
        if let Some(hex) = core.strip_prefix("object:") {
            let hex_prefix_len = hex.bytes().take_while(|b| b.is_ascii_hexdigit()).count();
            if hex_prefix_len >= 8 {
                let dup_artifact = out.len() >= 9
                    && out.as_bytes()[out.len() - 9..].eq_ignore_ascii_case(b"artifact ");
                if !dup_artifact {
                    out.push_str("artifact ");
                }
                out.push_str(&hex[..8]);
                if hex_prefix_len < hex.len() {
                    out.push_str(&hex[hex_prefix_len..]);
                }
            } else {
                out.push_str(core);
            }
        } else {
            let path_body = core.strip_prefix("file://").unwrap_or(core);
            if path_body.starts_with('/') && path_body.len() > 30 {
                let segs: Vec<&str> = path_body.split('/').filter(|s| !s.is_empty()).collect();
                if segs.len() >= 3 {
                    out.push('…');
                    out.push('/');
                    out.push_str(segs[segs.len() - 2]);
                    out.push('/');
                    out.push_str(segs[segs.len() - 1]);
                } else {
                    out.push_str(core);
                }
            } else {
                out.push_str(core);
            }
        }
        out.push_str(trail);
    }
    out
}

fn word_boundary_excerpt(text: &str, max_chars: usize) -> String {
    let mut normalized = String::with_capacity(text.len().min(max_chars + 16));
    let mut prev_ws = true;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                normalized.push(' ');
                prev_ws = true;
            }
        } else {
            normalized.push(ch);
            prev_ws = false;
        }
    }
    let s = normalized.trim_end();
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    let mut cut_byte = 0usize;
    let mut last_space_byte = None;
    let min_space_chars = (max_chars * 3) / 5;
    for (idx, (byte_i, ch)) in s.char_indices().enumerate() {
        if idx >= max_chars {
            break;
        }
        cut_byte = byte_i + ch.len_utf8();
        if ch == ' ' && idx >= min_space_chars {
            last_space_byte = Some(byte_i);
        }
    }
    let end = last_space_byte.unwrap_or(cut_byte);
    let mut out = s[..end].trim_end().to_owned();
    out.push('…');
    out
}

fn is_membership_event(kind: &str) -> bool {
    matches!(
        kind,
        "invitation"
            | "invitation_response"
            | "commitment_changed"
            | "contribution_proposal"
            | "agreement_proposed"
            | "agreement_response"
            | "participation_left"
            | "handoff_offered"
            | "handoff_resolved"
            | "responsibility_accepted"
            | "activity_dissolved"
            | "activity_reopened"
            | "explicit_resume"
            | "persona_retired"
    )
}

fn is_character_or_health_event(kind: &str) -> bool {
    matches!(
        kind,
        "model_changed"
            | "personal_trial_proposed"
            | "homeostasis.friction"
            | "homeostasis.proposal"
            | "provider_failover"
            | "configuration_changed"
            | "import"
    )
}

fn is_general_life_event(kind: &str) -> bool {
    matches!(
        kind,
        "message"
            | "reply"
            | "user_message"
            | "user_acceptance"
            | "requirements_amended"
            | "delivery"
            | "delivery_check"
            | "package_review"
            | "asset_feedback"
            | "model_changed"
            | "personal_trial_proposed"
            | "homeostasis.friction"
            | "homeostasis.proposal"
            | "delegated_task_completed"
            | "provider_failover"
            | "configuration_changed"
            | "import"
    )
}

fn is_feedback_event(kind: &str) -> bool {
    matches!(
        kind,
        "user_message"
            | "user_acceptance"
            | "requirements_amended"
            | "package_review"
            | "asset_feedback"
            | "delivery_check"
    )
}

fn life_event_heading(kind: &str, b: &Value) -> String {
    match kind {
        "personal_trial_proposed" => "Personal trial proposed".to_owned(),
        "package_review" => "Package review".to_owned(),
        "asset_feedback" => "File feedback".to_owned(),
        "agreement_proposed" => "Agreement proposed".to_owned(),
        "agreement_response" => match s(b, "position") {
            "endorse" => "Agreement endorsed",
            "dissent" => "Agreement dissented",
            "withdraw" => "Agreement position withdrawn",
            _ => "Agreement response",
        }
        .to_owned(),
        "persona_retired" => "Persona retired".to_owned(),
        "homeostasis.friction" => "Homeostasis friction".to_owned(),
        "homeostasis.proposal" => "Homeostasis RFC".to_owned(),
        "delegated_task_completed" => "Delegated workcell completed".to_owned(),
        "provider_failover" => "Provider failover".to_owned(),
        "configuration_changed" => "Configuration changed".to_owned(),
        "delivery_check" => "Delivery check".to_owned(),
        "import" => {
            if b["origin"] == "imported_compass" {
                "Imported compass".to_owned()
            } else {
                "Import".to_owned()
            }
        }
        _ => title(kind),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn modern_runtime_events_are_indexed_in_life_chronicle() {
        assert!(is_membership_event("persona_retired"));
        for kind in [
            "homeostasis.friction",
            "homeostasis.proposal",
            "delegated_task_completed",
            "provider_failover",
            "configuration_changed",
            "delivery_check",
            "import",
        ] {
            assert!(is_general_life_event(kind), "missing {kind}");
        }
        assert!(is_character_or_health_event("homeostasis.proposal"));
        assert!(is_character_or_health_event("homeostasis.friction"));
    }

    #[test]
    fn epoch_for_does_not_stamp_historical_events_with_current_epoch_while_backfilling() {
        let base_incomplete = LifeBaseData {
            activities: HashMap::new(),
            stances: HashMap::new(),
            candidate_intents: HashMap::new(),
            persona_ids: HashSet::new(),
            current_epoch: 4,
            events_complete: false,
            epoch_milestones: vec![(500, 4)],
            entries: Vec::new(),
            counts: [0; 6],
        };
        let old_ev = json!({"event": 120, "kind": "message"});
        let recent_ev = json!({"event": 550, "kind": "message"});
        assert_eq!(base_incomplete.epoch_for(&old_ev), None);
        assert_eq!(base_incomplete.epoch_for(&recent_ev), Some(4));

        let base_no_milestones_backfilling = LifeBaseData {
            epoch_milestones: Vec::new(),
            ..base_incomplete
        };
        assert_eq!(base_no_milestones_backfilling.epoch_for(&old_ev), None);
    }
}
