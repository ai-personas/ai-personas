use super::*;
use std::collections::{HashMap, HashSet};

#[derive(Clone)]
struct AssetFormatCache {
    assets_version: u64,
    assets_len: usize,
    by_ref: Arc<HashMap<String, (&'static str, Color32)>>,
}

struct CachedOpenRequest {
    id: String,
    title: String,
    requester: String,
    claimed_by: Option<String>,
}

struct CachedAmendment {
    author: String,
    text: String,
    when: Option<String>,
    revision: Option<String>,
    attachments: Value,
    has_attachments: bool,
}

struct CachedOverviewMember {
    person: String,
    reason: String,
    reason_1col: String,
    reason_2col: String,
    epoch: u64,
    my_outcomes: usize,
    my_deliveries: usize,
    has_eval: bool,
    basis_label: &'static str,
    drives: Vec<(String, f64, Option<f64>)>,
    drives_full_tip: String,
    base_sigil: design::PersonaSigilSpec,
    idle_state: Option<String>,
}

struct OverviewWorkCache {
    work: String,
    generation: u64,
    snapshot_generation: u64,
    amendments_len: usize,
    brief: String,
    brief_excerpt: String,
    brief_truncated: bool,
    ended: bool,
    social: bool,
    original_files: bool,
    brief_source: String,
    brief_materials: Value,
    amendments_current_handle: String,
    amendments: Vec<CachedAmendment>,
    open_requests: Vec<CachedOpenRequest>,
    active_human_roles: usize,
    paused_count: usize,
    complete_unreviewed_deliveries: usize,
    first_complete_unreviewed_delivery: Option<String>,
    unreviewed_deliveries: usize,
    first_unreviewed_delivery: Option<String>,
    outcomes_gap: usize,
    outcomes_active: usize,
    outcomes_complete: usize,
    outcomes_withdrawn: usize,
    members: Vec<CachedOverviewMember>,
    requester_sigils: HashMap<String, design::PersonaSigilSpec>,
    deliveries: Vec<Value>,
}

fn eval_axes(eval: &ai_personas::persona_model::Evaluation) -> Option<[f32; 12]> {
    let mut out = [0.0_f32; 12];
    let mut count = 0usize;
    for (slot, axis) in out.iter_mut().zip(design::CANONICAL_AXES.iter()) {
        if let Some(val) = eval
            .outputs
            .get(*axis)
            .map(|o| o.value)
            .filter(|v| v.is_finite())
        {
            *slot = (val as f32).clamp(-1.0_f32, 1.0_f32);
            count += 1;
        }
    }
    (count > 0).then_some(out)
}

fn eval_vad(eval: &ai_personas::persona_model::Evaluation) -> Option<[f32; 3]> {
    let read = |key: &str| {
        eval.appraisal
            .features
            .get(key)
            .and_then(|f| f.value)
            .filter(|v| v.is_finite())
            .map(|v| (v as f32).clamp(-1.0_f32, 1.0_f32))
    };
    Some([read("valence")?, read("arousal")?, read("dominance")?])
}

fn base_sigil_from_eval(
    id: &str,
    epoch: u64,
    live_eval: Option<&ai_personas::persona_model::Evaluation>,
    baseline_eval: Option<&ai_personas::persona_model::Evaluation>,
    basis_code: &str,
) -> design::PersonaSigilSpec {
    let contextual = basis_code == "contextual";
    let mut spec = design::PersonaSigilSpec::seeded(id);
    spec.inclinations = live_eval.and_then(eval_axes);
    spec.baseline = baseline_eval.and_then(eval_axes);
    spec.epoch = epoch;
    spec.vad = live_eval.filter(|_| contextual).and_then(eval_vad);
    spec.contextual = contextual;
    spec
}

fn collect_active_in_work<'a>(app: &'a App, work: &str) -> HashSet<&'a str> {
    let mut active = HashSet::new();
    if let ai_personas::neural::live::RunnerObservation::Observed { workers, .. } =
        &app.runner_observation
    {
        for (pid, w) in workers {
            if w == work {
                active.insert(pid.as_str());
            }
        }
    }
    for call in &app.snapshot.active {
        if s(call, "work") != work {
            continue;
        }
        let actor = s(call, "actor");
        if !actor.is_empty()
            && app.runner_observation.has_worker(work, actor)
            && matches!(
                call["state"].as_str(),
                Some(
                    "dispatched"
                        | "probe_dispatched"
                        | "prepared"
                        | "probe_prepared"
                        | "responded"
                )
            )
        {
            active.insert(actor);
        }
    }
    for effect in &app.snapshot.active_effects {
        if s(effect, "work") != work || effect["state"] != "dispatched" {
            continue;
        }
        let actor = s(effect, "actor");
        if !actor.is_empty()
            && (app.runner_observation.has_worker(work, actor) || effect["job"].is_string())
        {
            active.insert(actor);
        }
    }
    active
}

fn paint_human_crest(ui: &Ui, rect: egui::Rect, accent: Color32, active: bool) {
    let size = rect.width().min(rect.height());
    if !(size.is_finite() && size > 1.0_f32) {
        return;
    }
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let fill = widgets::dual_wash(p, dark, accent);
    let ink = p.ink_on(accent, fill);
    let center = rect.center();
    let r = size * 0.5_f32;
    let painter = ui.painter();
    painter.circle_filled(center, r, fill);
    let ring_alpha = if active { 0.72_f32 } else { 0.44_f32 };
    painter.circle_stroke(
        center,
        (r - 0.5_f32).max(1.0_f32),
        Stroke::new(1.0_f32, ink.gamma_multiply(ring_alpha)),
    );
    theme::paint_icon(painter, rect.shrink(size * 0.23_f32), Icon::People, ink);
}

fn paint_overview_spectrum(ui: &mut Ui, segments: &[(usize, Color32, &str)], height: f32) {
    let total: usize = segments.iter().map(|(n, _, _)| *n).sum();
    if total == 0 {
        return;
    }
    let width = ui.available_width().max(48.0_f32);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let painter = ui.painter();
    let rounding = (height * 0.5_f32).round().clamp(2.0_f32, 5.0_f32) as u8;
    painter.rect_filled(rect, rounding, p.plinth);
    painter.rect_stroke(
        rect,
        rounding,
        Stroke::new(0.75_f32, p.border),
        egui::StrokeKind::Inside,
    );
    let inner = rect.shrink(1.0_f32);
    if inner.width() > 2.0_f32 && inner.height() > 1.0_f32 {
        let active_len = segments.iter().filter(|(n, _, _)| *n > 0).count();
        let gap = 1.5_f32;
        let total_gap = gap * (active_len.saturating_sub(1) as f32);
        let usable_w = (inner.width() - total_gap).max(1.0_f32);
        let mut cursor_x = inner.left();
        let inner_r = rounding.saturating_sub(1);
        for (idx, &(count, col, _)) in segments.iter().filter(|(n, _, _)| *n > 0).enumerate() {
            let is_first = idx == 0;
            let is_last = idx + 1 == active_len;
            let seg_w = if is_last {
                (inner.right() - cursor_x).max(2.0_f32)
            } else {
                ((count as f32 / total as f32) * usable_w).max(4.0_f32)
            };
            let x1 = (cursor_x + seg_w).min(inner.right());
            let seg_rect = egui::Rect::from_min_max(
                egui::pos2(cursor_x, inner.top()),
                egui::pos2(x1, inner.bottom()),
            );
            let fill = p
                .ink(col)
                .gamma_multiply(if dark { 0.90_f32 } else { 0.85_f32 });
            let corners = egui::CornerRadius {
                nw: if is_first { inner_r } else { 0 },
                sw: if is_first { inner_r } else { 0 },
                ne: if is_last { inner_r } else { 0 },
                se: if is_last { inner_r } else { 0 },
            };
            painter.rect_filled(seg_rect, corners, fill);
            cursor_x = x1 + gap;
        }
    }
    resp.on_hover_ui(|ui| {
        for &(n, _, label) in segments {
            let pct = ((n as f64) * 100.0_f64 / (total as f64)).round() as u64;
            ui.label(format!("{label}: {n} ({pct}%)"));
        }
    });
}

pub(super) fn repeated_file_names(files: &[Value]) -> BTreeSet<&str> {
    let mut seen = BTreeMap::new();
    let mut repeated = BTreeSet::new();
    for file in files {
        let (Some(name), Some(reference)) = (file["name"].as_str(), file["reference"].as_str()) else {
            continue;
        };
        if seen
            .insert(name, reference)
            .is_some_and(|prior| prior != reference)
        {
            repeated.insert(name);
        }
    }
    repeated
}

pub(super) fn source_file_link(
    ui: &mut Ui,
    file: &Value,
    source: &str,
    repeated: &BTreeSet<&str>,
) -> Option<(String, String)> {
    let name = file["name"].as_str()?;
    let reference = file["reference"].as_str()?;
    let (tag, tag_color) = widgets::format_pill(name);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0_f32;
        theme::badge(ui, tag, tag_color);
        let prev_wrap = ui.style().wrap_mode;
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
        let link = ui.link(name).on_hover_ui(|ui| {
            ui.label(format!("{name}\n{reference}\n{source}"));
        });
        ui.style_mut().wrap_mode = prev_wrap;
        if let Some(bytes) = file["bytes"].as_u64() {
            ui.small(size(bytes)).on_hover_ui(|ui| {
                ui.label(counted(bytes, "byte", "bytes"));
            });
        }
        if repeated.contains(name) {
            if let Some(digest) = reference.strip_prefix("object:").and_then(|s| s.get(..10)) {
                ui.weak(digest).on_hover_text(reference);
            }
        }
        link.clicked().then(|| (reference.to_owned(), name.to_owned()))
    })
    .inner
}

pub(super) fn source_file_links(
    ui: &mut Ui,
    files: &Value,
    source: &str,
) -> Option<(String, String)> {
    let files = files.as_array()?;
    let repeated = repeated_file_names(files);
    let mut selected = None;
    for (index, file) in files.iter().enumerate() {
        ui.push_id((source, index), |ui| {
            if let Some(file) = source_file_link(ui, file, source, &repeated) {
                selected = Some(file);
            }
        });
    }
    selected
}

impl App {
    pub(super) fn source_file_links(&mut self, ui: &mut Ui, files: &Value, source: &str) {
        if let Some((reference, name)) = source_file_links(ui, files, source) {
            self.open_named_resource(ui.ctx(), reference, Some((source.to_owned(), name)));
        }
    }

    fn asset_format_cache(
        &self,
        ctx: &egui::Context,
    ) -> Arc<HashMap<String, (&'static str, Color32)>> {
        let cache_id = egui::Id::new("overview-asset-format-cache");
        let version = self.snapshot.assets_version;
        let len = self.snapshot.assets.len();
        if let Some((cached_root, cached)) =
            ctx.data(|d| d.get_temp::<(PathBuf, AssetFormatCache)>(cache_id))
        {
            if cached_root == self.root
                && cached.assets_version == version
                && cached.assets_len == len
            {
                return cached.by_ref;
            }
        }
        let mut by_ref = HashMap::with_capacity(len);
        for asset in &self.snapshot.assets {
            let reference = s(asset, "reference");
            if reference.is_empty() || by_ref.contains_key(reference) {
                continue;
            }
            let path = s(&asset["body"], "path");
            let target = if path.is_empty() { reference } else { path };
            by_ref.insert(reference.to_owned(), widgets::format_pill(target));
        }
        let by_ref = Arc::new(by_ref);
        ctx.data_mut(|d| {
            d.insert_temp(
                cache_id,
                (
                    self.root.clone(),
                    AssetFormatCache {
                        assets_version: version,
                        assets_len: len,
                        by_ref: Arc::clone(&by_ref),
                    },
                ),
            );
        });
        by_ref
    }

    fn overview_work_cache(&self, ctx: &egui::Context) -> Arc<OverviewWorkCache> {
        let cache_id = egui::Id::new("activity-overview-cache");
        let generation = self.home_index.generation;
        let snapshot_generation = self.snapshot_generation;
        let record_ref = self
            .records("work")
            .iter()
            .find(|r| r["body"]["id"] == self.work);
        let amendments_len = record_ref
            .and_then(|r| r["body"]["amendments"].as_array())
            .map_or(0, Vec::len);
        if let Some((cached_root, cached)) =
            ctx.data(|d| d.get_temp::<(PathBuf, Arc<OverviewWorkCache>)>(cache_id))
        {
            if cached_root == self.root
                && cached.work == self.work
                && cached.generation == generation
                && cached.snapshot_generation == snapshot_generation
                && cached.amendments_len == amendments_len
            {
                return cached;
            }
        }

        let brief = self.task_title().to_owned();
        let brief_excerpt = document::excerpt(&brief, 180);
        let brief_truncated = brief.chars().count() > 180;
        let ended = record_ref.is_some_and(|r| r["body"]["phase"] == "dissolved");
        let social = record_ref.is_some_and(|r| r["body"]["kind"] == "social");
        let original_files = record_ref.is_some_and(|r| {
            r["body"]["materials"]
                .as_array()
                .is_some_and(|files| !files.is_empty())
        });
        let brief_source = match record_ref {
            Some(r) => format!("work:{}@1", s(&r["reference"], "id")),
            None => "work:@1".to_owned(),
        };
        let brief_materials = if original_files {
            record_ref
                .map(|r| r["body"]["materials"].clone())
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        };

        let amendments_raw = record_ref
            .and_then(|r| r["body"]["amendments"].as_array())
            .filter(|rows| !rows.is_empty());
        let (amendments_current_handle, amendments) = if let Some(rows) = amendments_raw {
            let current = record_ref.map(inbox::handle).unwrap_or_default();
            let events: Vec<&Value> = self
                .events
                .iter()
                .filter(|event| {
                    event["work"] == self.work && event["kind"] == "requirements_amended"
                })
                .collect();
            let mut cached = Vec::with_capacity(rows.len());
            for (index, amendment) in rows.iter().enumerate() {
                let event = events.get(index).copied().filter(|event| {
                    event["actor"] == amendment["author"]
                        && event["body"]["text"] == amendment["text"]
                        && event["body"]["attachments"] == amendment["attachments"]
                });
                let has_attachments = amendment["attachments"]
                    .as_array()
                    .is_some_and(|files| !files.is_empty());
                cached.push(CachedAmendment {
                    author: s(amendment, "author").to_owned(),
                    text: s(amendment, "text").to_owned(),
                    when: event
                        .and_then(|e| e["created_utc"].as_str())
                        .map(str::to_owned),
                    revision: event
                        .and_then(|e| e["body"]["reference"].as_str())
                        .map(str::to_owned),
                    attachments: if has_attachments {
                        amendment["attachments"].clone()
                    } else {
                        Value::Null
                    },
                    has_attachments,
                });
            }
            (current, cached)
        } else {
            (String::new(), Vec::new())
        };

        let mut open_requests = Vec::new();
        for r in self.records("human_requests") {
            let b = &r["body"];
            if b["work"] == self.work && matches!(s(b, "state"), "open" | "in_progress") {
                open_requests.push(CachedOpenRequest {
                    id: s(&r["reference"], "id").to_owned(),
                    title: s(b, "title").to_owned(),
                    requester: s(b, "requester").to_owned(),
                    claimed_by: b["claimed_by"].as_str().map(str::to_owned),
                });
            }
        }

        let active_human_roles = self
            .records("human_task_roles")
            .iter()
            .filter(|r| r["body"]["work"] == self.work && r["body"]["state"] == "active")
            .count();

        let deliveries: Vec<Value> = if let Some(act) = self.home_index.activity(&self.work) {
            let packages = self.records("deliveries");
            act.deliveries
                .iter()
                .filter_map(|&i| packages.get(i))
                .cloned()
                .collect()
        } else {
            self.delivered_packages(|body| body["work"] == self.work)
        };

        let mut member_bodies: Vec<&Value> = Vec::new();
        let mut member_ids: HashSet<&str> = HashSet::new();
        for r in self.records("participation") {
            let b = &r["body"];
            if b["work"] == self.work {
                member_bodies.push(b);
                if let Some(pid) = b["persona"].as_str().filter(|pid| !pid.is_empty()) {
                    member_ids.insert(pid);
                }
            }
        }
        for item in self
            .snapshot
            .active
            .iter()
            .chain(&self.snapshot.active_effects)
            .chain(&self.snapshot.uncertain_calls)
            .filter(|a| a["work"] == self.work)
        {
            let actor = s(item, "actor");
            if !actor.is_empty() {
                member_ids.insert(actor);
            }
        }

        let work_scope = format!("work:{}", self.work);
        let paused_count = self
            .records("controls")
            .iter()
            .filter(|c| {
                if c["state"] == "running" {
                    return false;
                }
                let scope = s(c, "scope");
                if scope.starts_with("job:") {
                    return false;
                }
                scope == "global"
                    || scope == "admission"
                    || scope == work_scope
                    || scope
                        .strip_prefix("persona:")
                        .is_some_and(|pid| member_ids.contains(pid))
            })
            .count();

        let mut complete_unreviewed_deliveries = 0usize;
        let mut first_complete_unreviewed_delivery: Option<String> = None;
        let mut unreviewed_deliveries = 0usize;
        let mut first_unreviewed_delivery: Option<String> = None;
        let mut owned_deliveries: HashMap<&str, usize> = HashMap::new();
        let reviews = &self.snapshot.status["delivery_reviews"];
        for d in &deliveries {
            let href = inbox::handle(d);
            let review = &reviews[&href];
            if review["decision_count"].as_u64().unwrap_or(0) == 0
                && review["accepted"].as_bool().is_none()
            {
                if matches!(s(&d["body"], "scope"), "complete" | "claimed_complete") {
                    if first_complete_unreviewed_delivery.is_none() {
                        first_complete_unreviewed_delivery = Some(href.clone());
                    }
                    complete_unreviewed_deliveries += 1;
                }
                if first_unreviewed_delivery.is_none() {
                    first_unreviewed_delivery = Some(href);
                }
                unreviewed_deliveries += 1;
            }
            let owner = s(&d["body"], "owner");
            if !owner.is_empty() {
                *owned_deliveries.entry(owner).or_insert(0) += 1;
            }
        }

        let mut outcomes_gap = 0usize;
        let mut outcomes_active = 0usize;
        let mut outcomes_complete = 0usize;
        let mut outcomes_withdrawn = 0usize;
        let mut owned_outcomes: HashMap<&str, usize> = HashMap::new();
        let ownership = &self.snapshot.status["outcome_ownership"];
        for o in self.records("outcomes") {
            if o["body"]["work"] != self.work {
                continue;
            }
            let o_ref = inbox::handle(o);
            let own_state = s(&ownership[&o_ref], "state");
            let body_state = s(&o["body"], "state");
            match (own_state, body_state) {
                ("withdrawn", _) | (_, "withdrawn") => {
                    outcomes_withdrawn += 1;
                    continue;
                }
                ("claimed_complete", _) => outcomes_complete += 1,
                ("ready_owner" | "waiting_owner", _) => outcomes_active += 1,
                _ => outcomes_gap += 1,
            }
            let owner = s(&o["body"], "owner");
            if !owner.is_empty() {
                *owned_outcomes.entry(owner).or_insert(0) += 1;
            }
        }

        let mut persona_epochs: HashMap<&str, u64> = HashMap::new();
        for r in self.records("personas") {
            if let Some(id) = r["body"]["id"].as_str() {
                persona_epochs
                    .entry(id)
                    .or_insert_with(|| r["body"]["epoch"].as_u64().unwrap_or(0));
            }
        }

        let mut live_state_actors: HashSet<&str> = HashSet::new();
        for a in &self.snapshot.active {
            let actor = s(a, "actor");
            if !actor.is_empty() {
                live_state_actors.insert(actor);
            }
        }
        for e in &self.snapshot.active_effects {
            let actor = s(e, "actor");
            if !actor.is_empty() {
                live_state_actors.insert(actor);
            }
        }
        for actor in self.snapshot.inference_recovery.keys() {
            live_state_actors.insert(actor.as_str());
        }

        let mut members = Vec::with_capacity(member_bodies.len());
        let mut member_sigil_index: HashMap<&str, design::PersonaSigilSpec> = HashMap::new();
        for member in member_bodies {
            let person = s(member, "persona");
            let reason = member["continuation"]["purpose"]
                .as_str()
                .or(member["continuation"]["reason"].as_str())
                .unwrap_or("");
            let epoch = persona_epochs.get(person).copied().unwrap_or(0);
            let my_outcomes = owned_outcomes.get(person).copied().unwrap_or(0);
            let my_deliveries = owned_deliveries.get(person).copied().unwrap_or(0);
            let (live_eval, base_eval, basis_code, basis_label) =
                widgets::persona_live_eval(self, person, Some(&self.work));
            let base_sigil = base_sigil_from_eval(person, epoch, live_eval, base_eval, basis_code);
            member_sigil_index.entry(person).or_insert(base_sigil);
            let drives: Vec<(String, f64, Option<f64>)> = live_eval
                .map(|ev| {
                    widgets::top_drives(ev, 3)
                        .into_iter()
                        .map(|(k, v)| {
                            let delta = if basis_code == "contextual" {
                                base_eval
                                    .and_then(|b| b.outputs.get(&k))
                                    .map(|b| v - b.value)
                                    .filter(|d| d.abs() >= 0.08_f64)
                            } else {
                                None
                            };
                            (title(&k), v, delta)
                        })
                        .collect()
                })
                .unwrap_or_default();
            let drives_full_tip = if drives.len() > 2 {
                drives
                    .iter()
                    .map(|(axis, val, delta)| match delta {
                        Some(d) => format!("{axis} {val:+.2} ({d:+.2})"),
                        None => format!("{axis} {val:+.2}"),
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                String::new()
            };
            let (reason_1col, reason_2col) = if reason.is_empty() {
                (String::new(), String::new())
            } else {
                (document::excerpt(reason, 220), document::excerpt(reason, 112))
            };
            let idle_state =
                (!live_state_actors.contains(person)).then(|| self.persona_state(person));
            members.push(CachedOverviewMember {
                person: person.to_owned(),
                reason: reason.to_owned(),
                reason_1col,
                reason_2col,
                epoch,
                my_outcomes,
                my_deliveries,
                has_eval: live_eval.is_some(),
                basis_label,
                drives,
                drives_full_tip,
                base_sigil,
                idle_state,
            });
        }

        let mut requester_sigils = HashMap::new();
        for req in &open_requests {
            let requester = req.requester.as_str();
            if requester.is_empty() || requester_sigils.contains_key(requester) {
                continue;
            }
            let spec = if let Some(&spec) = member_sigil_index.get(requester) {
                spec
            } else {
                let epoch = persona_epochs.get(requester).copied().unwrap_or(0);
                let (live_eval, base_eval, basis_code, _) =
                    widgets::persona_live_eval(self, requester, Some(&self.work));
                base_sigil_from_eval(requester, epoch, live_eval, base_eval, basis_code)
            };
            requester_sigils.insert(requester.to_owned(), spec);
        }

        let built = Arc::new(OverviewWorkCache {
            work: self.work.clone(),
            generation,
            snapshot_generation,
            amendments_len,
            brief,
            brief_excerpt,
            brief_truncated,
            ended,
            social,
            original_files,
            brief_source,
            brief_materials,
            amendments_current_handle,
            amendments,
            open_requests,
            active_human_roles,
            paused_count,
            complete_unreviewed_deliveries,
            first_complete_unreviewed_delivery,
            unreviewed_deliveries,
            first_unreviewed_delivery,
            outcomes_gap,
            outcomes_active,
            outcomes_complete,
            outcomes_withdrawn,
            members,
            requester_sigils,
            deliveries,
        });
        ctx.data_mut(|d| d.insert_temp(cache_id, (self.root.clone(), Arc::clone(&built))));
        built
    }

    pub(super) fn activity_overview(&mut self, ui: &mut Ui) {
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        if self.work.is_empty() {
            let empty_card = egui::Frame::new()
                .fill(p.header)
                .stroke(Stroke::new(1.0_f32, p.border))
                .corner_radius(10)
                .inner_margin(egui::Margin::symmetric(18, 16))
                .shadow(widgets::folio_shadow(dark))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        theme::glyph(ui, Icon::Task, p.ink(TEAL));
                        eyebrow(ui, "WORK BRIEF  /  GET STARTED");
                    });
                    ui.add_space(4.0_f32);
                    ui.add(
                        egui::Label::new(design::safe_display("Your workspace", 26.0_f32, p.text))
                            .wrap(),
                    );
                    ui.add_space(3.0_f32);
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "Start an activity with a need and choose the first persona to contact.",
                            )
                            .color(p.muted),
                        )
                        .wrap(),
                    );
                    ui.add_space(10.0_f32);
                    if ui.add(theme::primary("Create an activity…")).clicked() {
                        self.dialog = Some(Dialog::activity(false));
                    }
                });
            design::specimen_card_chrome(
                ui.painter(),
                empty_card.response.rect,
                10.0_f32,
                Some(TEAL),
                p,
                dark,
            );
            return;
        }

        let cache = self.overview_work_cache(ui.ctx());
        let active = self
            .snapshot
            .active
            .iter()
            .filter(|c| {
                c["work"] == self.work && self.runner_observation.has_worker(&self.work, s(c, "actor"))
            })
            .count();
        let ended = cache.ended;
        let focus_files = self.live_board.take_files_focus();
        let original_files = cache.original_files;
        let social = cache.social;
        let open_requests_count = cache.open_requests.len();
        let active_human_roles = cache.active_human_roles;
        let paused_count = cache.paused_count;
        let complete_unreviewed_deliveries = cache.complete_unreviewed_deliveries;
        let unreviewed_deliveries = cache.unreviewed_deliveries;
        let urgent_human = open_requests_count + paused_count + complete_unreviewed_deliveries;
        let outcomes_total = cache.outcomes_gap + cache.outcomes_active + cache.outcomes_complete;

        let mut open_first_complete_unreviewed = false;
        let mut open_first_unreviewed = false;
        let mut open_first_request = false;
        let mut jump_inbox = false;

        let hero_accent = if urgent_human > 0 {
            theme::ACCENT
        } else if ended {
            p.muted
        } else {
            TEAL
        };
        let hero = egui::Frame::new()
            .fill(p.header)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(10)
            .inner_margin(egui::Margin::symmetric(14, 10))
            .shadow(widgets::folio_shadow(dark))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                    theme::glyph(
                        ui,
                        if social {
                            Icon::Conversation
                        } else {
                            Icon::Task
                        },
                        p.ink(TEAL),
                    );
                    eyebrow(
                        ui,
                        if social {
                            "Social activity"
                        } else {
                            "Current activity"
                        },
                    );
                    if ended {
                        theme::badge(ui, "Ended", p.muted);
                    } else if active > 0 {
                        theme::badge(ui, &format!("{active} working now"), TEAL);
                    } else {
                        theme::badge(ui, "Open", theme::GREEN);
                    }
                    // Human vs Autonomous clarity readout matching W1/W2/W5 scoped urgent contract
                    if urgent_human > 0 {
                        let req_fill = widgets::dual_wash(p, dark, theme::ACCENT);
                        let req_ink = p.ink_on(theme::ACCENT, req_fill);
                        let req_btn = egui::Button::new(
                            design::semibold(
                                counted(urgent_human as u64, "needs you", "need you"),
                                11.5_f32,
                            )
                            .color(req_ink),
                        )
                        .small()
                        .fill(req_fill)
                        .stroke(Stroke::new(
                            0.75_f32,
                            widgets::dual_border(p, dark, theme::ACCENT),
                        ))
                        .corner_radius(5);
                        if ui
                            .add(req_btn)
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_ui(|ui| {
                                let mut parts = Vec::new();
                                if open_requests_count > 0 {
                                    parts.push(counted(
                                        open_requests_count as u64,
                                        "open request",
                                        "open requests",
                                    ));
                                }
                                if paused_count > 0 {
                                    parts.push(counted(
                                        paused_count as u64,
                                        "paused hold",
                                        "paused holds",
                                    ));
                                }
                                if complete_unreviewed_deliveries > 0 {
                                    parts.push(format!(
                                        "{} awaiting review",
                                        counted(
                                            complete_unreviewed_deliveries as u64,
                                            "complete delivery",
                                            "complete deliveries",
                                        )
                                    ));
                                }
                                ui.label(parts.join(" · "));
                            })
                            .clicked()
                        {
                            if open_requests_count > 0 {
                                open_first_request = true;
                            } else if paused_count > 0 {
                                jump_inbox = true;
                            } else {
                                open_first_complete_unreviewed = true;
                            }
                        }
                    } else if unreviewed_deliveries > 0 {
                        let rev_fill = widgets::dual_wash(p, dark, theme::BLUE);
                        let rev_ink = p.ink_on(theme::BLUE, rev_fill);
                        let rev_btn = egui::Button::new(
                            design::semibold(
                                format!(
                                    "{} awaiting review",
                                    counted(unreviewed_deliveries as u64, "delivery", "deliveries")
                                ),
                                11.5_f32,
                            )
                            .color(rev_ink),
                        )
                        .small()
                        .fill(rev_fill)
                        .stroke(Stroke::new(
                            0.75_f32,
                            widgets::dual_border(p, dark, theme::BLUE),
                        ))
                        .corner_radius(5);
                        if ui
                            .add(rev_btn)
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text("No urgent blockers · Review unreviewed delivery")
                            .clicked()
                        {
                            open_first_unreviewed = true;
                        }
                    } else if active_human_roles > 0 {
                        compact_pill(
                            ui,
                            &format!(
                                "{} · no human blockers",
                                counted(active_human_roles as u64, "human role", "human roles")
                            ),
                            theme::BLUE,
                            false,
                            "Active human operator roles declared on this activity",
                        );
                    } else {
                        compact_pill(
                            ui,
                            "Autonomous run · no human blockers",
                            TEAL,
                            false,
                            "No paused holds or open human requests; personas own execution autonomously",
                        );
                    }
                });

                ui.add_space(4.0_f32);
                ui.add(
                    egui::Label::new(design::safe_display(
                        cache.brief_excerpt.as_str(),
                        22.0_f32,
                        p.text,
                    ))
                    .wrap(),
                );
                if cache.brief_truncated {
                    ui.collapsing("Read full brief", |ui| {
                        document::markdown(ui, &cache.brief);
                    });
                }

                if original_files {
                    ui.add_space(5.0_f32);
                    if focus_files {
                        ui.scroll_to_cursor(Some(egui::Align::Min));
                    }
                    ui.label(design::semibold("Files in the original brief", 15.0_f32).color(p.text));
                    ui.add_space(2.0_f32);
                    self.source_file_links(ui, &cache.brief_materials, &cache.brief_source);
                }

                if outcomes_total > 0 {
                    ui.add_space(6.0_f32);
                    egui::Sides::new()
                        .height(18.0_f32)
                        .shrink_left()
                        .spacing(10.0_f32)
                        .show(
                            ui,
                            |ui| {
                                paint_overview_spectrum(
                                    ui,
                                    &[
                                        (cache.outcomes_gap, theme::ACCENT, "Needs follow-through"),
                                        (cache.outcomes_active, TEAL, "Active with participant"),
                                        (cache.outcomes_complete, PURPLE, "Complete"),
                                    ],
                                    6.0_f32,
                                );
                            },
                            |ui| {
                                let mut job = egui::text::LayoutJob::default();
                                let mut sep = false;
                                let mut push_count = |n: usize, lbl: &str, col: Color32| {
                                    if n == 0 {
                                        return;
                                    }
                                    if sep {
                                        job.append(
                                            " · ",
                                            0.0_f32,
                                            egui::TextFormat {
                                                font_id: egui::FontId::monospace(10.5_f32),
                                                color: p.muted,
                                                ..Default::default()
                                            },
                                        );
                                    }
                                    sep = true;
                                    job.append(
                                        &format!("{n} {lbl}"),
                                        0.0_f32,
                                        egui::TextFormat {
                                            font_id: egui::FontId::monospace(10.5_f32),
                                            color: col,
                                            ..Default::default()
                                        },
                                    );
                                };
                                push_count(cache.outcomes_gap, "gap", p.ink(theme::ACCENT));
                                push_count(cache.outcomes_active, "active", p.ink(TEAL));
                                push_count(cache.outcomes_complete, "complete", p.ink(PURPLE));
                                push_count(cache.outcomes_withdrawn, "withdrawn", p.muted);
                                ui.add(
                                    egui::Label::new(job)
                                        .wrap_mode(egui::TextWrapMode::Extend)
                                        .selectable(false),
                                );
                            },
                        );
                } else if cache.outcomes_withdrawn > 0 {
                    ui.add_space(3.0_f32);
                    ui.label(
                        RichText::new(format!(
                            "{} withdrawn",
                            counted(cache.outcomes_withdrawn as u64, "outcome", "outcomes")
                        ))
                        .size(11.0_f32)
                        .color(p.muted),
                    );
                }

                ui.add_space(7.0_f32);
                design::divider_h(ui);
                ui.add_space(6.0_f32);

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                    if self.running
                        || matches!(
                            self.runner_observation,
                            ai_personas::neural::live::RunnerObservation::Observed { .. }
                        )
                    {
                        ui.add(egui::Label::new(self.runner_status_text()).wrap());
                        self.finish_run_button(ui);
                    } else if ui
                        .add_enabled(!ended && self.can_start_run(), theme::primary("Run workspace"))
                        .on_hover_text("Run eligible turns across this workspace and keep listening for live updates while Studio is open.")
                        .clicked()
                    {
                        self.start_follow(ui.ctx(), None);
                    }
                    if self.has_resumable_participants() && self.resume_all_button(ui) {
                        self.review_resume_all();
                    }
                    if ui
                        .small_button("Intake record…")
                        .on_hover_text("Opening brief, setup observation and operator or host events")
                        .clicked()
                    {
                        self.intake = Some(intake::Window::open(ui.ctx(), &self.root, &self.work));
                    }
                    if ui.small_button("Activity thread").clicked() {
                        self.requested_activities.open(
                            ui.ctx(),
                            &self.root,
                            &self.work,
                            self.cursor,
                        );
                    }
                });
            });
        design::specimen_card_chrome(
            ui.painter(),
            hero.response.rect,
            10.0_f32,
            Some(hero_accent),
            p,
            dark,
        );

        if open_first_complete_unreviewed {
            if let Some(reference) = cache.first_complete_unreviewed_delivery.as_deref() {
                let work = self.work.clone();
                self.open_home_delivery(reference, &work);
            } else {
                self.browse_editions();
            }
            return;
        }
        if open_first_unreviewed {
            if let Some(reference) = cache.first_unreviewed_delivery.as_deref() {
                let work = self.work.clone();
                self.open_home_delivery(reference, &work);
            } else {
                self.browse_editions();
            }
            return;
        }
        if open_first_request {
            if let Some(first) = cache.open_requests.first() {
                self.show_human_request(&first.id);
                return;
            }
        }
        if jump_inbox {
            self.tool = Some(Tool::Inbox);
            return;
        }

        ui.add_space(10.0_f32);
        self.brief_amendments(ui, &cache, focus_files);

        let mut open_request = None;
        let mut open_person_id = None;
        let mut open_lab_id = None;
        {
            let active_in_work = collect_active_in_work(self, &self.work);
            if !cache.open_requests.is_empty() {
                let needs_card = egui::Frame::new()
                    .fill(p.panel)
                    .stroke(Stroke::new(
                        1.0_f32,
                        p.border.lerp_to_gamma(p.ink(theme::ACCENT), 0.32_f32),
                    ))
                    .corner_radius(8)
                    .inner_margin(egui::Margin::symmetric(14, 10))
                    .shadow(widgets::folio_shadow(dark))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                            let (crest_r, _) = ui.allocate_exact_size(
                                egui::Vec2::splat(20.0_f32),
                                egui::Sense::hover(),
                            );
                            paint_human_crest(ui, crest_r, theme::ACCENT, true);
                            ui.label(
                                design::semibold("Needs from you", 15.0_f32)
                                    .color(p.ink(theme::ACCENT)),
                            );
                            compact_pill(
                                ui,
                                &format!("{} active", cache.open_requests.len()),
                                theme::ACCENT,
                                true,
                                "Open human requests waiting on operator action",
                            );
                        });
                        ui.add_space(5.0_f32);
                        for (index, r) in cache.open_requests.iter().enumerate() {
                            if index > 0 {
                                ui.add_space(4.0_f32);
                            }
                            let requester = r.requester.as_str();
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                                if !requester.is_empty() {
                                    let (sig_rect, _) = ui.allocate_exact_size(
                                        egui::Vec2::splat(20.0_f32),
                                        egui::Sense::hover(),
                                    );
                                    if ui.is_rect_visible(sig_rect) {
                                        let mut spec = cache
                                            .requester_sigils
                                            .get(requester)
                                            .copied()
                                            .unwrap_or_else(|| {
                                                design::PersonaSigilSpec::seeded(requester)
                                            });
                                        spec.active = active_in_work.contains(requester);
                                        design::persona_sigil(
                                            ui,
                                            sig_rect,
                                            self.label(requester),
                                            persona_color(requester),
                                            &spec,
                                        );
                                    }
                                }
                                ui.label(
                                    design::semibold(self.label(requester), 15.0_f32)
                                        .color(p.ink(self.color(requester))),
                                );
                                let prev_wrap = ui.style().wrap_mode;
                                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                                let link = ui
                                    .link(r.title.as_str())
                                    .on_hover_text(r.title.as_str());
                                ui.style_mut().wrap_mode = prev_wrap;
                                if link.clicked() {
                                    open_request = Some(r.id.clone());
                                }
                                ui.label(RichText::new("→").color(p.muted));
                                if let Some(who) = r.claimed_by.as_deref() {
                                    ui.weak(format!("Taken by {who}"));
                                } else {
                                    compact_pill(
                                        ui,
                                        "Awaiting human",
                                        theme::ACCENT,
                                        false,
                                        "Not yet claimed by a human operator",
                                    );
                                }
                            });
                        }
                    });
                design::specimen_card_chrome(
                    ui.painter(),
                    needs_card.response.rect,
                    8.0_f32,
                    Some(theme::ACCENT),
                    p,
                    dark,
                );
                ui.add_space(10.0_f32);
            }

            section(
                ui,
                "People on this activity",
                &counted(cache.members.len() as u64, "persona", "personas"),
            );
            if cache.members.is_empty() {
                ui.weak("No persona has been invited to this activity.");
            }
            let columns = if ui.available_width() >= 600.0_f32 {
                2
            } else {
                1
            };
            let columns = columns.min(cache.members.len().max(1));
            let base_spacing_x = ui.spacing().item_spacing.x;
            let drive_limit = 2usize;
            for row in cache.members.chunks(columns) {
                ui.scope(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0_f32;
                    ui.columns(columns, |cols| {
                        for (col, member) in cols.iter_mut().zip(row) {
                            col.spacing_mut().item_spacing.x = base_spacing_x;
                            let person = member.person.as_str();
                            let name = self.label(person);
                            let color = self.color(person);
                            let ink = p.ink(color);
                            let live_state;
                            let state: &str = match member.idle_state.as_deref() {
                                Some(cached) => cached,
                                None => {
                                    live_state = self.persona_state(person);
                                    &live_state
                                }
                            };
                            let epoch = member.epoch;
                            let my_outcomes = member.my_outcomes;
                            let my_deliveries = member.my_deliveries;
                            let has_eval = member.has_eval;
                            let basis_label = member.basis_label;
                            let drives = &member.drives;
                            let person_card = egui::Frame::new()
                                .fill(p.panel)
                                .stroke(Stroke::new(1.0_f32, p.border))
                                .corner_radius(8)
                                .inner_margin(egui::Margin {
                                    left: 14,
                                    right: 12,
                                    top: 10,
                                    bottom: 10,
                                })
                                .shadow(widgets::folio_shadow(dark))
                                .show(col, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0_f32;
                                        let (av_rect, av_resp) = ui.allocate_exact_size(
                                            egui::vec2(34.0_f32, 34.0_f32),
                                            egui::Sense::click(),
                                        );
                                        if ui.is_rect_visible(av_rect) {
                                            let mut spec = member.base_sigil;
                                            spec.active = active_in_work.contains(person);
                                            design::persona_sigil(ui, av_rect, name, color, &spec);
                                        }
                                        if av_resp
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_ui(|ui| {
                                                ui.label(format!("Open {name} profile"));
                                            })
                                            .clicked()
                                        {
                                            open_person_id = Some(person.to_owned());
                                        }
                                        ui.vertical(|ui| {
                                            ui.set_width(ui.available_width());
                                            ui.spacing_mut().item_spacing.y = 1.0_f32;
                                            let prev_wrap = ui.style().wrap_mode;
                                            ui.style_mut().wrap_mode =
                                                Some(egui::TextWrapMode::Truncate);
                                            if ui
                                                .link(design::safe_display(name, 19.0_f32, ink))
                                                .on_hover_text(name)
                                                .clicked()
                                            {
                                                open_person_id = Some(person.to_owned());
                                            }
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(state).small().color(p.muted),
                                                )
                                                .truncate(),
                                            )
                                            .on_hover_text(state);
                                            ui.style_mut().wrap_mode = prev_wrap;
                                        });
                                    });
                                    let show_meta_row = epoch > 0
                                        || has_eval
                                        || my_outcomes > 0
                                        || my_deliveries > 0;
                                    if show_meta_row {
                                        ui.add_space(5.0_f32);
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing =
                                                egui::vec2(6.0_f32, 3.0_f32);
                                            if epoch > 1 {
                                                compact_pill(
                                                    ui,
                                                    &format!("E{epoch}"),
                                                    color,
                                                    true,
                                                    "Active character epoch",
                                                );
                                            }
                                            let stats_text = match (my_outcomes > 0, my_deliveries > 0) {
                                                (true, true) => Some(format!(
                                                    "{} · {}",
                                                    counted(my_outcomes as u64, "outcome", "outcomes"),
                                                    counted(
                                                        my_deliveries as u64,
                                                        "delivery",
                                                        "deliveries"
                                                    ),
                                                )),
                                                (true, false) => Some(counted(
                                                    my_outcomes as u64,
                                                    "outcome",
                                                    "outcomes",
                                                )),
                                                (false, true) => Some(counted(
                                                    my_deliveries as u64,
                                                    "delivery",
                                                    "deliveries",
                                                )),
                                                (false, false) => None,
                                            };
                                            if let Some(st) = stats_text {
                                                ui.label(
                                                    RichText::new(st).size(11.0_f32).color(p.muted),
                                                );
                                            }
                                            if epoch > 0 || has_eval {
                                                let prev_wrap = ui.style().wrap_mode;
                                                ui.style_mut().wrap_mode =
                                                    Some(egui::TextWrapMode::Extend);
                                                if ui
                                                    .link(RichText::new("Mind →").size(11.5_f32))
                                                    .on_hover_ui(|ui| {
                                                        ui.label(format!(
                                                            "Inspect character network in Character Lab ({basis_label})"
                                                        ));
                                                    })
                                                    .clicked()
                                                {
                                                    open_lab_id = Some(person.to_owned());
                                                }
                                                ui.style_mut().wrap_mode = prev_wrap;
                                            }
                                        });
                                        if !drives.is_empty() {
                                            ui.add_space(4.0_f32);
                                            ui.horizontal_wrapped(|ui| {
                                                ui.spacing_mut().item_spacing =
                                                    egui::vec2(5.0_f32, 3.0_f32);
                                                for (axis, val, delta) in
                                                    drives.iter().take(drive_limit)
                                                {
                                                    bipolar_stance_chip(ui, axis, *val, *delta);
                                                }
                                                if drives.len() > drive_limit {
                                                    let extra = drives.len() - drive_limit;
                                                    widgets::micro_badge(
                                                        ui,
                                                        &format!("+{extra}"),
                                                        p.muted,
                                                        &member.drives_full_tip,
                                                    );
                                                }
                                            });
                                        }
                                    }
                                    if !member.reason.is_empty() {
                                        let reason_excerpt = if columns == 1 {
                                            member.reason_1col.as_str()
                                        } else {
                                            member.reason_2col.as_str()
                                        };
                                        ui.add_space(5.0_f32);
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(reason_excerpt).size(13.0_f32),
                                            )
                                            .wrap(),
                                        )
                                        .on_hover_text(member.reason.as_str());
                                    }
                                });
                            design::specimen_card_chrome(
                                col.painter(),
                                person_card.response.rect,
                                8.0_f32,
                                None,
                                p,
                                dark,
                            );
                            let rect = person_card.response.rect.shrink(1.0_f32);
                            col.painter().line_segment(
                                [
                                    rect.left_top() + egui::vec2(1.25_f32, 8.0_f32),
                                    rect.left_bottom() + egui::vec2(1.25_f32, -8.0_f32),
                                ],
                                Stroke::new(2.5_f32, ink),
                            );
                        }
                    });
                });
                ui.add_space(6.0_f32);
            }
        }
        if let Some(id) = open_request {
            self.show_human_request(&id);
        } else if let Some(person) = open_person_id {
            self.show_person(&person);
        } else if let Some(person) = open_lab_id {
            self.persona = person;
            self.tool = Some(Tool::Character);
        }

        ui.add_space(8.0_f32);
        if self.live_board.take_delivery_focus() {
            ui.scroll_to_cursor(Some(egui::Align::Min));
        }
        ui.horizontal(|ui| {
            ui.label(design::semibold("Delivered work", 16.0_f32).color(p.text));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if !cache.deliveries.is_empty()
                    && ui
                        .link(RichText::new("Issued editions →").size(12.0_f32))
                        .on_hover_text("Browse issued editions")
                        .clicked()
                {
                    self.browse_editions();
                }
                ui.small(counted(cache.deliveries.len() as u64, "package", "packages"));
            });
        });
        ui.add_space(6.0_f32);
        if cache.deliveries.is_empty() {
            egui::Frame::new()
                .fill(p.panel)
                .stroke(Stroke::new(1.0_f32, p.border))
                .corner_radius(8)
                .inner_margin(egui::Margin::symmetric(14, 11))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new("No deliveries yet.")
                            .size(12.5_f32)
                            .color(p.muted),
                    );
                });
        }
        let inline_limit = 2usize;
        for d in cache.deliveries.iter().take(inline_limit) {
            self.delivery_card(ui, d);
            ui.add_space(7.0_f32);
        }
        if cache.deliveries.len() > inline_limit {
            ui.collapsing(
                counted(
                    (cache.deliveries.len() - inline_limit) as u64,
                    "earlier delivery",
                    "earlier deliveries",
                ),
                |ui| {
                    for (index, d) in cache.deliveries[inline_limit..].iter().enumerate() {
                        if index > 0 {
                            ui.add_space(7.0_f32);
                        }
                        self.delivery_card(ui, d);
                    }
                },
            );
        }
        ui.add_space(24.0_f32);
    }

    fn brief_amendments(&mut self, ui: &mut Ui, cache: &OverviewWorkCache, focus_files: bool) {
        if cache.amendments.is_empty() {
            return;
        }
        let p = theme::palette(ui);
        let mut selected = None;
        egui::CollapsingHeader::new(format!("Brief amendments · {}", cache.amendments.len()))
            .id_salt(("brief-amendments", &self.work))
            .default_open(true)
            .open(focus_files.then_some(true))
            .show(ui, |ui| {
                let mut focus_amendment = focus_files && !cache.original_files;
                for (index, amendment) in cache.amendments.iter().enumerate().rev() {
                    if index + 1 < cache.amendments.len() {
                        ui.add_space(4.0_f32);
                        ui.painter().hline(
                            ui.available_rect_before_wrap().x_range(),
                            ui.cursor().min.y,
                            Stroke::new(0.75_f32, p.hairline),
                        );
                        ui.add_space(4.0_f32);
                    }
                    if focus_amendment && amendment.has_attachments {
                        ui.scroll_to_cursor(Some(egui::Align::Min));
                        focus_amendment = false;
                    }
                    let revision = amendment.revision.as_deref();
                    ui.horizontal_wrapped(|ui| {
                        ui.label(design::semibold(amendment.author.as_str(), 15.0_f32).color(p.text));
                        compact_pill(ui, "Operator", theme::ACCENT, false, "Human brief amendment");
                        if let Some(when) = amendment.when.as_deref() {
                            ui.small(when);
                        }
                        if let Some(reference) = revision {
                            if let Some((_, number)) = reference.rsplit_once('@') {
                                if ui
                                    .link(format!("Brief revision {number}"))
                                    .on_hover_text(reference)
                                    .clicked()
                                {
                                    selected = Some((reference.to_owned(), None));
                                }
                            }
                        }
                    });
                    if !amendment.text.trim().is_empty() {
                        ui.add_space(2.0_f32);
                        document::message_markdown(ui, amendment.text.as_str());
                    }
                    let source = revision.unwrap_or(cache.amendments_current_handle.as_str());
                    if let Some((reference, name)) =
                        source_file_links(ui, &amendment.attachments, source)
                    {
                        selected = Some((reference, Some((source.to_owned(), name))));
                    }
                }
            });
        if let Some((reference, named)) = selected {
            self.open_named_resource(ui.ctx(), reference, named);
        }
        ui.add_space(10.0_f32);
    }

    pub(super) fn delivered_packages(&self, include: impl Fn(&Value) -> bool) -> Vec<Value> {
        let packages = self.records("deliveries");
        self.home_index
            .deliveries
            .iter()
            .filter_map(|i| packages.get(*i))
            .filter(|d| include(&d["body"]))
            .cloned()
            .collect()
    }

    pub(super) fn delivery_card(&mut self, ui: &mut Ui, d: &Value) {
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let b = &d["body"];
        let from_profile = self.tool == Some(Tool::Profile);
        let handle = inbox::handle(d);
        let check_summary = self.delivery_check_summary(&handle);
        let check_hover = check_summary
            .as_ref()
            .map(widgets::DeliveryCheckSummary::hover_text);
        let check_all_passed = check_summary
            .as_ref()
            .is_some_and(widgets::DeliveryCheckSummary::all_passed);
        let check_has_issues = check_summary
            .as_ref()
            .is_some_and(widgets::DeliveryCheckSummary::has_issues);
        let operator_accepted = self.snapshot.status["delivery_reviews"][&handle]["accepted"].as_bool();
        let accepted_without_checks = check_summary.is_none() && operator_accepted == Some(true);
        let issue_col = check_summary
            .as_ref()
            .filter(|sum| sum.has_issues())
            .map(|sum| {
                if sum.passed > 0 {
                    theme::ACCENT
                } else {
                    widgets::PEER_CONCERN_COLOR
                }
            });
        let seal_accent = if check_all_passed {
            Some(theme::GREEN)
        } else if accepted_without_checks {
            Some(theme::BLUE)
        } else {
            issue_col
        };
        let mut open_reader = false;
        let mut open_delivery = false;
        let gaps = b["remaining"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let asset_formats = self.asset_format_cache(ui.ctx());
        let mut format_counts: BTreeMap<&'static str, (usize, Color32)> = BTreeMap::new();
        let mut n = 0usize;
        for f in b["artifacts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            n += 1;
            let (tag, col) = asset_formats
                .get(f)
                .copied()
                .unwrap_or_else(|| widgets::format_pill(f));
            format_counts.entry(tag).or_insert((0, col)).0 += 1;
        }
        let card_resp = egui::Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(8)
            .inner_margin(egui::Margin::symmetric(14, 11))
            .shadow(widgets::folio_shadow(dark))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 7.0_f32;
                    if check_all_passed {
                        let hover = check_hover
                            .as_deref()
                            .unwrap_or("All recorded receiving checks passed");
                        let (med_rect, med_resp) = ui.allocate_exact_size(
                            egui::vec2(16.0_f32, 22.0_f32),
                            egui::Sense::hover(),
                        );
                        widgets::paint_seal_medallion(
                            ui.painter(),
                            med_rect.center(),
                            14.0_f32,
                            theme::GREEN,
                            p,
                            dark,
                            false,
                        );
                        med_resp.on_hover_text(hover);
                    } else if let Some(col) = issue_col {
                        let hover = check_hover.as_deref().unwrap_or("");
                        let (med_rect, med_resp) = ui.allocate_exact_size(
                            egui::vec2(16.0_f32, 22.0_f32),
                            egui::Sense::hover(),
                        );
                        widgets::paint_seal_medallion(
                            ui.painter(),
                            med_rect.center(),
                            14.0_f32,
                            col,
                            p,
                            dark,
                            true,
                        );
                        if !hover.is_empty() {
                            med_resp.on_hover_text(hover);
                        }
                    }
                    let title_resp = ui
                        .add(
                            egui::Label::new(design::safe_display(s(b, "title"), 19.5_f32, p.text))
                                .wrap()
                                .sense(egui::Sense::click()),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Click to read delivery");
                    if title_resp.clicked() {
                        open_reader = true;
                    }
                });
                ui.add_space(4.0_f32);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 4.0_f32);
                    let (label, c) = match s(b, "scope") {
                        "partial" => ("Partial delivery", theme::ACCENT),
                        "claimed_complete" => ("Complete", TEAL),
                        _ => ("Delivered", TEAL),
                    };
                    widgets::micro_badge(
                        ui,
                        label,
                        c,
                        "Issuer's declared scope for this edition",
                    );
                    if let Some(ref sum) = check_summary {
                        let hover = check_hover.as_deref().unwrap_or("");
                        if check_has_issues {
                            let col = issue_col.unwrap_or(widgets::PEER_CONCERN_COLOR);
                            let issue_lbl = if sum.total > 1 {
                                format!("! CHECK ISSUE · {}/{}", sum.issues, sum.total)
                            } else {
                                "! CHECK ISSUE".to_owned()
                            };
                            widgets::micro_badge(ui, &issue_lbl, col, hover);
                        } else if check_all_passed {
                            let ok_lbl = format!(
                                "✓ {} passed",
                                counted(sum.total as u64, "receiving check", "receiving checks")
                            );
                            widgets::micro_badge(ui, &ok_lbl, theme::GREEN, hover);
                        } else if sum.is_partially_resolved() {
                            widgets::micro_badge(
                                ui,
                                &format!("{}/{} checks passed", sum.passed, sum.total),
                                p.muted,
                                hover,
                            );
                        } else {
                            widgets::micro_badge(
                                ui,
                                &counted(sum.total as u64, "receiving check", "receiving checks"),
                                p.muted,
                                hover,
                            );
                        }
                    } else if accepted_without_checks {
                        if widgets::operator_accepted_stamp(
                            ui,
                            "ACCEPTED",
                            theme::BLUE,
                            true,
                            "Operator accepted this edition.\nNo receiving checks recorded.\nClick to inspect delivery checks & reviews.",
                        ) {
                            open_delivery = true;
                        }
                    }
                    let owner = s(b, "owner");
                    if !owner.is_empty() {
                        let (sig_rect, _) = ui.allocate_exact_size(
                            egui::Vec2::splat(18.0_f32),
                            egui::Sense::hover(),
                        );
                        let deliv_work = s(b, "work");
                        self.paint_persona_sigil(
                            ui,
                            sig_rect,
                            owner,
                            (!deliv_work.is_empty()).then_some(deliv_work),
                        );
                        ui.label(
                            design::semibold(self.label(owner), theme::SMALL_TEXT)
                                .color(p.ink(self.color(owner))),
                        );
                    } else {
                        ui.weak("by unknown");
                    }
                });
                if !format_counts.is_empty() {
                    ui.add_space(3.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(4.0_f32, 4.0_f32);
                        for (tag, (count, col)) in &format_counts {
                            let label = if *count > 1 {
                                format!("{count} {tag}")
                            } else {
                                (*tag).to_owned()
                            };
                            widgets::micro_badge(ui, &label, *col, "");
                        }
                    });
                }
                if edition_review::summary(
                    ui,
                    &self.snapshot.status["delivery_reviews"][&handle],
                ) {
                    ui.add_space(2.0_f32);
                }
                if from_profile {
                    let activity = self.work_name(s(b, "work"));
                    ui.add(
                        egui::Label::new(
                            RichText::new(document::excerpt(&activity, 100))
                                .small()
                                .color(p.muted),
                        )
                        .wrap(),
                    )
                    .on_hover_text(activity);
                }
                let supported_use = s(b, "supported_use").trim();
                if !supported_use.is_empty() {
                    ui.add_space(4.0_f32);
                    document::message_markdown(ui, supported_use);
                }
                if let Some(first) = gaps.first().and_then(Value::as_str) {
                    ui.add_space(2.0_f32);
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "Open at issue · {}",
                                document::excerpt(first, 190)
                            ))
                            .small()
                            .color(p.muted),
                        )
                        .wrap(),
                    )
                    .on_hover_text(first);
                }
                ui.add_space(5.0_f32);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                    if theme::primary_btn(ui, "Read delivery")
                        .on_hover_text("Open 1-Click Delivery Reader for the report and attached files")
                        .clicked()
                    {
                        open_reader = true;
                    }
                    if ui
                        .small_button("Delivery desk ↗")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Open full Delivery desk for verification checks, history, and export")
                        .clicked()
                    {
                        open_delivery = true;
                    }
                    if ui.small_button("Save handoff…").clicked() {
                        self.save_delivery_handoff(&handle, s(b, "title"), n);
                    }
                    if n > 1 && ui.small_button("Save files ZIP…").clicked() {
                        self.export_package(&handle, s(b, "title"));
                    }
                });
                ui.add_space(3.0_f32);
                ui.push_id(&handle, |ui| {
                    let mut contents = format!("{n} {}", if n == 1 { "file" } else { "files" });
                    if !gaps.is_empty() {
                        contents.push_str(&format!("  ·  {} open at issue", gaps.len()));
                    }
                    egui::CollapsingHeader::new(contents)
                        .default_open(self.tool == Some(Tool::Delivery))
                        .show(ui, |ui| {
                            let prev_wrap = ui.style().wrap_mode;
                            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                            self.attachment_links(ui, &b["artifacts"], Some(&handle));
                            ui.style_mut().wrap_mode = prev_wrap;
                            for gap in gaps.iter().filter_map(Value::as_str) {
                                ui.add(egui::Label::new(format!("• {gap}")).wrap());
                            }
                        })
                });
            });
        design::specimen_card_chrome(
            ui.painter(),
            card_resp.response.rect,
            8.0_f32,
            seal_accent,
            p,
            dark,
        );
        if open_reader {
            self.open_delivery_reader(ui.ctx(), &handle, None);
        } else if open_delivery {
            self.open_home_delivery(&handle, s(b, "work"));
        }
        if from_profile && self.tool == Some(Tool::Artifacts) {
            self.work = s(b, "work").into();
        }
    }
}

fn compact_pill(ui: &mut Ui, text: &str, color: Color32, monospace: bool, hint: &str) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let fill = widgets::dual_wash(p, dark, color);
    let ink = p.ink_on(color, fill);
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.75_f32, widgets::dual_border(p, dark, color)))
        .inner_margin(egui::Margin::symmetric(5, 1))
        .corner_radius(5)
        .show(ui, |ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            let rt = if monospace {
                design::mono_bold(text, 11.0_f32).color(ink)
            } else {
                design::medium(text, 11.0_f32).color(ink)
            };
            ui.add(egui::Label::new(rt).selectable(false));
        })
        .response
        .on_hover_text(hint);
}

/// Sleek miniature bipolar inclination chip: axis label, `28×6px` calibrated track with
/// `>=3:1` outline/endpoints, center `0` tick, teal (positive) / warm coral (negative) fill
/// bar, and signed monospace readout.
fn bipolar_stance_chip(ui: &mut Ui, axis: &str, value: f64, delta: Option<f64>) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let clamped = if value.is_finite() {
        value.clamp(-1.0_f64, 1.0_f64)
    } else {
        0.0_f64
    };
    let v = clamped as f32;
    let tint = if v > 0.02_f32 {
        TEAL
    } else if v < -0.02_f32 {
        theme::ACCENT
    } else {
        p.muted
    };
    let chip_bg = widgets::dual_wash(p, dark, tint);
    let ink = p.ink_on(tint, chip_bg);
    let pad = egui::vec2(6.0_f32, 3.0_f32);
    let gap = 5.0_f32;
    let track_w = 28.0_f32;
    let track_h = 6.0_f32;

    let val_text = match delta {
        Some(d) if d.is_finite() => format!("{clamped:+.2} ({d:+.2})"),
        _ => format!("{clamped:+.2}"),
    };
    let val_galley = egui::WidgetText::from(
        RichText::new(&val_text)
            .monospace()
            .size(10.0_f32)
            .color(ink),
    )
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Small,
    );
    let avail_w = ui.max_rect().width().max(120.0_f32);
    let fixed_w = pad.x * 2.0_f32 + gap * 2.0_f32 + track_w + val_galley.size().x;
    let max_axis_w = (avail_w - fixed_w).max(72.0_f32);
    let axis_ink = p.ink_on(p.text, chip_bg);
    let axis_galley = egui::WidgetText::from(RichText::new(axis).size(10.5_f32).color(axis_ink))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            max_axis_w,
            egui::TextStyle::Small,
        );

    let content_h = axis_galley
        .size()
        .y
        .max(val_galley.size().y)
        .max(track_h + 2.0_f32);
    let ideal_w = pad.x * 2.0_f32
        + axis_galley.size().x
        + gap
        + track_w
        + gap
        + val_galley.size().x;
    let total_w = ideal_w.min(avail_w.max(fixed_w + 72.0_f32));
    let total_h = content_h + pad.y * 2.0_f32;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(total_w, total_h), egui::Sense::hover());

    ui.painter().rect(
        rect,
        5,
        chip_bg,
        Stroke::new(0.75_f32, widgets::dual_border(p, dark, tint)),
        egui::StrokeKind::Inside,
    );

    let inner_clip = ui.painter().clip_rect().intersect(rect.shrink(1.0_f32));
    if inner_clip.width() > 0.0_f32 && inner_clip.height() > 0.0_f32 {
        let painter = ui.painter().with_clip_rect(inner_clip);
        let axis_x = rect.left() + pad.x;
        let axis_w = axis_galley.size().x;
        let axis_h = axis_galley.size().y;
        painter.galley(
            egui::pos2(axis_x, rect.center().y - axis_h * 0.5_f32),
            axis_galley,
            axis_ink,
        );

        let track_x = axis_x + axis_w + gap;
        let track_rect = egui::Rect::from_min_size(
            egui::pos2(track_x, rect.center().y - track_h * 0.5_f32),
            egui::vec2(track_w, track_h),
        );
        let track_bg = if dark {
            p.plinth
        } else {
            p.header.lerp_to_gamma(p.border, 0.25_f32)
        };
        // Verified >=3.5:1 against both `chip_bg` and `track_bg` in Graphite Dark & Paper Light
        let track_outline = p.muted.lerp_to_gamma(p.border, 0.25_f32);
        painter.rect_filled(track_rect, egui::CornerRadius::same(2), track_bg);

        let cx = track_rect.center().x;
        let inner_track = track_rect.shrink(0.75_f32);
        let half_w = (inner_track.width() * 0.5_f32).max(1.0_f32);
        if v.abs() > 0.01_f32 {
            let bar_len = (v.abs() * half_w).max(1.5_f32).min(half_w);
            let (fill_rect, fill_col, rounding) = if v >= 0.0_f32 {
                (
                    egui::Rect::from_min_max(
                        egui::pos2(cx, inner_track.top()),
                        egui::pos2(cx + bar_len, inner_track.bottom()),
                    ),
                    p.ink_on(TEAL, track_bg),
                    egui::CornerRadius {
                        nw: 0,
                        sw: 0,
                        ne: 1,
                        se: 1,
                    },
                )
            } else {
                (
                    egui::Rect::from_min_max(
                        egui::pos2(cx - bar_len, inner_track.top()),
                        egui::pos2(cx, inner_track.bottom()),
                    ),
                    p.ink_on(theme::ACCENT, track_bg),
                    egui::CornerRadius {
                        nw: 1,
                        sw: 1,
                        ne: 0,
                        se: 0,
                    },
                )
            };
            painter.rect_filled(fill_rect, rounding, fill_col);
        }

        painter.rect_stroke(
            track_rect,
            egui::CornerRadius::same(2),
            Stroke::new(1.0_f32, track_outline),
            egui::StrokeKind::Inside,
        );
        for end_x in [track_rect.left() + 0.5_f32, track_rect.right() - 0.5_f32] {
            painter.line_segment(
                [
                    egui::pos2(end_x, track_rect.top() - 0.75_f32),
                    egui::pos2(end_x, track_rect.bottom() + 0.75_f32),
                ],
                Stroke::new(1.0_f32, track_outline),
            );
        }

        let tick_col = p
            .muted
            .lerp_to_gamma(p.text, if dark { 0.45_f32 } else { 0.35_f32 });
        painter.line_segment(
            [
                egui::pos2(cx, track_rect.top() - 1.0_f32),
                egui::pos2(cx, track_rect.bottom() + 1.0_f32),
            ],
            Stroke::new(1.0_f32, tick_col),
        );

        let val_x = track_rect.right() + gap;
        let val_h = val_galley.size().y;
        painter.galley(
            egui::pos2(val_x, rect.center().y - val_h * 0.5_f32),
            val_galley,
            ink,
        );
    }

    resp.on_hover_ui(|ui| {
        match delta {
            Some(d) if d.is_finite() => {
                ui.label(format!(
                    "{axis}: {clamped:+.2} ({d:+.2} vs baseline)\nBipolar inclination scale: -1.00 to +1.00"
                ));
            }
            _ => {
                ui.label(format!(
                    "{axis}: {clamped:+.2}\nBipolar inclination scale: -1.00 to +1.00"
                ));
            }
        }
    });
}
