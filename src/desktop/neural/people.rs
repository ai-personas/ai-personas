use super::*;
mod briefs;
mod files;
mod images;
pub(super) use briefs::ReceivedBriefs;
pub(super) use images::VisualHistory;
mod work;
pub(super) use files::AuthoredFiles;

#[derive(Clone, Copy, Default, Hash, PartialEq, Eq)]
pub(super) enum ProfileView {
    #[default]
    Overview,
    Packages,
    Briefs,
    Images,
    Files,
    Connections,
    Requests,
    Origin,
}

pub(super) fn starting_profile_credit(person: &Value) -> String {
    match s(person, "seed_author").trim() {
        "" => "Starting profile".into(),
        author => format!("Starting profile by {author}"),
    }
}

pub(super) fn starting_description(ui: &mut Ui, person: &Value) {
    let seed = s(person, "seed").trim();
    if !seed.is_empty() {
        let copy = RichText::new(document::excerpt(seed, 320)).size(15.0_f32);
        let mut job = egui::WidgetText::from(copy).into_layout_job(
            ui.style(),
            egui::FontSelection::Default,
            egui::Align::Min,
        );
        Arc::make_mut(&mut job).wrap.max_rows = 2;
        ui.add(egui::Label::new(job).wrap()).on_hover_ui(|ui| {
            document::message_markdown(ui, seed);
        });
    }
}

/// Bounded Studio search field returning `(changed, submitted_on_enter)`.
fn search_field_sized(
    ui: &mut Ui,
    query: &mut String,
    hint: &str,
    id_salt: impl std::hash::Hash + Copy,
    width: f32,
) -> (bool, bool) {
    ui.allocate_ui_with_layout(
        egui::vec2(width, 0.0_f32),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.set_width(width);
            ui.set_max_width(width);
            let edit_id = ui.id().with(("studio-search-field", id_salt));
            let was_focused = ui.memory(|m| m.has_focus(edit_id));
            let changed = design::search_field(ui, query, hint, id_salt);
            let submitted = was_focused && ui.input(|i| i.key_pressed(egui::Key::Enter));
            (changed, submitted)
        },
    )
    .inner
}

/// Compact Studio pill toggle for Regex search mode.
fn regex_pill_toggle(ui: &mut Ui, enabled: &mut bool) -> bool {
    let p = theme::palette(ui);
    let active = *enabled;
    let rich = if active {
        design::mono_bold(".* Regex", 11.5_f32)
    } else {
        RichText::new(".* Regex").monospace().size(11.5_f32)
    };
    let galley = egui::WidgetText::from(rich).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    let pad = egui::vec2(9.0_f32, 4.5_f32);
    let desired = egui::vec2(
        (galley.size().x + pad.x * 2.0_f32).ceil(),
        (galley.size().y + pad.y * 2.0_f32).max(26.0_f32).ceil(),
    );
    let (rect, resp) = ui.allocate_exact_size(desired, egui::Sense::click());
    let hovered = resp.hovered() || resp.has_focus();
    let (fill, border, fg) = if active {
        let f = p.wash(theme::ACCENT);
        let ink = p.ink_on(theme::ACCENT, f);
        (
            f,
            if hovered { ink } else { p.border_for(theme::ACCENT) },
            ink,
        )
    } else if hovered {
        (p.hover, p.border.lerp_to_gamma(p.muted, 0.45_f32), p.text)
    } else {
        (p.field, p.border, p.muted)
    };
    ui.painter().rect(
        rect,
        6.0_f32,
        fill,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    ui.painter().galley(
        egui::pos2(
            rect.center().x - galley.size().x * 0.5_f32,
            rect.center().y - galley.size().y * 0.5_f32,
        ),
        galley,
        fg,
    );
    resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            ui.is_enabled(),
            active,
            "Regex",
        )
    });
    let resp = resp
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Interpret search query as a regular expression");
    if resp.clicked() {
        *enabled = !*enabled;
        true
    } else {
        false
    }
}

enum HighlightAction {
    Decision(String),
    Epoch(String),
    CharacterLab,
}

#[derive(Clone)]
struct ContextualShiftAxis {
    axis: String,
    base: f64,
    live: f64,
    delta: f64,
    reversed: bool,
}

struct DossierEval {
    live_eval: Option<ai_personas::persona_model::Evaluation>,
    base_eval: Option<ai_personas::persona_model::Evaluation>,
    epoch1_eval: Option<ai_personas::persona_model::Evaluation>,
    basis_code: &'static str,
    basis_label: &'static str,
    eval_work: Option<String>,
    shifts: Vec<ContextualShiftAxis>,
}

#[derive(Clone, Default)]
struct ActiveStanceData {
    invocation: String,
    work: String,
    accepted_utc: String,
    epoch: Option<u64>,
    leading_drives: Vec<String>,
    restrained_axes: Vec<String>,
}

#[derive(Clone)]
struct ProfileTension {
    top_axis: String,
    top_value: f64,
    bottom_axis: String,
    bottom_value: f64,
    spread: f64,
}

#[derive(Clone)]
struct RecentShift {
    axis: String,
    current: f64,
    delta: f64,
    reversed: bool,
}

#[derive(Clone, Default)]
struct CharacterStateData {
    basis: String,
    dominant_poles: Vec<(String, f64)>,
    restrained_poles: Vec<(String, f64)>,
    profile_tensions: Vec<ProfileTension>,
    recent_shifts: Vec<RecentShift>,
    modeled_affect: Vec<(String, f64, bool)>,
}

impl CharacterStateData {
    fn has_poles_or_tensions(&self) -> bool {
        !self.dominant_poles.is_empty()
            || !self.restrained_poles.is_empty()
            || !self.profile_tensions.is_empty()
            || !self.recent_shifts.is_empty()
    }

    fn has_any_signal(&self) -> bool {
        self.has_poles_or_tensions() || !self.modeled_affect.is_empty() || !self.basis.is_empty()
    }
}

#[derive(Clone)]
struct SituationalShiftEntry {
    axis: String,
    baseline: f64,
    current: f64,
    delta: f64,
    reversed: bool,
}

#[derive(Clone)]
struct DecisionShiftPoint {
    invocation: String,
    accepted_utc: String,
    epoch: u64,
    basis: String,
    max_abs_delta: f64,
    reversal_count: usize,
    shifts: Vec<SituationalShiftEntry>,
}

#[derive(Clone)]
struct EpochEntry {
    epoch: Option<u64>,
    kind: String,
    reason: String,
    event_ref: String,
    created_utc: String,
    hidden_units: Option<usize>,
    param_count: Option<usize>,
    param_delta: Option<isize>,
    baseline_l1_delta: Option<f64>,
    baseline_reversals: usize,
    distinct_from_prev: bool,
}

#[derive(Clone, Default)]
struct PersonaIntel {
    stance: Option<ActiveStanceData>,
    state: Option<CharacterStateData>,
    epochs: Vec<EpochEntry>,
    shift_timeline: Vec<DecisionShiftPoint>,
}

#[derive(Clone)]
struct CachedModelArch {
    hidden_units: usize,
    param_count: usize,
    pos_direct: usize,
    neg_direct: usize,
    vad_coupled: Vec<(&'static str, usize)>,
    vad_mask: [bool; 3],
}

#[derive(Clone, Default)]
struct ModelArchCacheStore {
    entries: std::collections::VecDeque<((String, String), CachedModelArch)>,
}

const MODEL_ARCH_CACHE_MAX: usize = 16;

fn model_arch_cache_id() -> egui::Id {
    egui::Id::new("persona-model-arch-cache")
}

#[derive(Clone, PartialEq, Eq)]
struct IntelKey {
    root: PathBuf,
    persona: String,
    work: String,
    epoch: u64,
    model_digest: String,
    latest_invocation: String,
    decision_count: usize,
    model_changed_count: usize,
}

#[derive(Clone)]
struct IntelCache {
    key: IntelKey,
    pending: Arc<std::sync::OnceLock<Arc<PersonaIntel>>>,
    last: Option<Arc<PersonaIntel>>,
}

#[derive(Clone)]
struct IntelCountsMemo {
    generation: u64,
    decisions_generation: u64,
    events_len: usize,
    decision_count: usize,
    latest_invocation: String,
    model_changed_count: usize,
}

const PERSONA_INTEL_CACHE_MAX: usize = 8;

fn persona_intel_counts_cache_id() -> egui::Id {
    egui::Id::new("persona-v1-intel-counts-lru")
}

fn persona_intel_cache_id() -> egui::Id {
    egui::Id::new("persona-v1-intel-lru")
}

fn profile_scroll_to_origin_id() -> egui::Id {
    egui::Id::new("profile-scroll-to-origin")
}

#[derive(Clone)]
struct PersonaIntelLru<V> {
    root: PathBuf,
    entries: std::collections::VecDeque<((String, String), V)>,
}

impl<V> Default for PersonaIntelLru<V> {
    fn default() -> Self {
        Self {
            root: PathBuf::new(),
            entries: std::collections::VecDeque::new(),
        }
    }
}

impl<V: Clone> PersonaIntelLru<V> {
    fn get(&mut self, root: &std::path::Path, persona: &str, work: &str) -> Option<V> {
        if self.root.as_path() != root {
            self.root = root.to_path_buf();
            self.entries.clear();
            return None;
        }
        let pos = self
            .entries
            .iter()
            .position(|((p, w), _)| p.as_str() == persona && w.as_str() == work)?;
        let val = self.entries[pos].1.clone();
        if pos + 1 != self.entries.len() {
            if let Some(item) = self.entries.remove(pos) {
                self.entries.push_back(item);
            }
        }
        Some(val)
    }

    fn put(&mut self, root: &std::path::Path, persona: &str, work: &str, value: V) {
        if self.root.as_path() != root {
            self.root = root.to_path_buf();
            self.entries.clear();
        }
        if let Some(pos) = self
            .entries
            .iter()
            .position(|((p, w), _)| p.as_str() == persona && w.as_str() == work)
        {
            self.entries.remove(pos);
        }
        while self.entries.len() >= PERSONA_INTEL_CACHE_MAX {
            self.entries.pop_front();
        }
        self.entries
            .push_back(((persona.to_owned(), work.to_owned()), value));
    }
}

#[derive(Clone)]
struct ModelChangedEventMeta {
    seq: i64,
    created_utc: String,
    epoch: Option<u64>,
    choice_kind: String,
    reason: String,
    model_digest: Option<String>,
}

#[derive(Clone)]
struct EpochModelStats {
    hidden_units: usize,
    param_count: usize,
    base_vals: Option<BTreeMap<String, f64>>,
    intent: String,
}

fn fast_contract() -> &'static FeatureContract {
    static CONTRACT: std::sync::OnceLock<FeatureContract> = std::sync::OnceLock::new();
    CONTRACT.get_or_init(FeatureContract::standard)
}

const EPOCH_MODEL_STATS_CACHE_MAX: usize = 128;

#[derive(Default)]
struct BoundedModelStatsCache {
    map: std::collections::HashMap<String, EpochModelStats>,
    order: std::collections::VecDeque<String>,
}

fn epoch_model_stats_cache() -> &'static std::sync::Mutex<BoundedModelStatsCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<BoundedModelStatsCache>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(BoundedModelStatsCache::default()))
}

fn read_json_object(stmt: &mut rusqlite::Statement<'_>, digest: &str) -> Option<Value> {
    use rusqlite::OptionalExtension as _;
    let bytes: Vec<u8> = stmt
        .query_row([digest], |r| r.get(0))
        .optional()
        .ok()
        .flatten()?;
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .filter(Value::is_object)
}

fn read_epoch_model_stats(
    stmt: &mut rusqlite::Statement<'_>,
    model_digest: &str,
    contract: &FeatureContract,
) -> Option<EpochModelStats> {
    if let Ok(guard) = epoch_model_stats_cache().lock() {
        if let Some(cached) = guard.map.get(model_digest) {
            return Some(cached.clone());
        }
    }
    use rusqlite::OptionalExtension as _;
    let bytes: Vec<u8> = stmt
        .query_row([model_digest], |r| r.get(0))
        .optional()
        .ok()
        .flatten()?;
    let pkg: ai_personas::persona_model::ModelPackage = serde_json::from_slice(&bytes).ok()?;
    let stats = EpochModelStats {
        hidden_units: pkg.hidden_units,
        param_count: pkg
            .parameters
            .iter()
            .filter(|param| param.value != 0.0_f64)
            .count(),
        base_vals: pkg
            .evaluate(contract, &ai_personas::persona_model::Appraisal::default())
            .ok()
            .map(|ev| ev.inclinations()),
        intent: pkg.intent.trim().to_owned(),
    };
    if let Ok(mut guard) = epoch_model_stats_cache().lock() {
        if !guard.map.contains_key(model_digest) {
            if guard.map.len() >= EPOCH_MODEL_STATS_CACHE_MAX {
                if let Some(evicted) = guard.order.pop_front() {
                    guard.map.remove(&evicted);
                }
            }
            guard.order.push_back(model_digest.to_owned());
        }
        guard.map.insert(model_digest.to_owned(), stats.clone());
    }
    Some(stats)
}

fn parse_poles(value: Option<&Value>) -> Vec<(String, f64)> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let axis = item.get("axis").and_then(Value::as_str)?.trim();
            let val = item.get("value").and_then(Value::as_f64)?;
            (!axis.is_empty() && val.is_finite()).then(|| (axis.to_owned(), val))
        })
        .collect()
}

fn parse_tensions(value: Option<&Value>) -> Vec<ProfileTension> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let top_axis = item.get("top_axis").and_then(Value::as_str)?.trim();
            let top_value = item.get("top_value").and_then(Value::as_f64)?;
            let bottom_axis = item.get("bottom_axis").and_then(Value::as_str)?.trim();
            let bottom_value = item.get("bottom_value").and_then(Value::as_f64)?;
            let spread = item
                .get("spread")
                .and_then(Value::as_f64)
                .unwrap_or(top_value - bottom_value);
            (!top_axis.is_empty()
                && !bottom_axis.is_empty()
                && top_value.is_finite()
                && bottom_value.is_finite()
                && spread.is_finite())
            .then(|| ProfileTension {
                top_axis: top_axis.to_owned(),
                top_value,
                bottom_axis: bottom_axis.to_owned(),
                bottom_value,
                spread,
            })
        })
        .collect()
}

fn parse_situational_shifts(value: Option<&Value>) -> Vec<SituationalShiftEntry> {
    let mut shifts: Vec<SituationalShiftEntry> = value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let axis = item.get("axis").and_then(Value::as_str)?.trim();
            let baseline = item.get("baseline").and_then(Value::as_f64)?;
            let current = item.get("current").and_then(Value::as_f64)?;
            let delta = item
                .get("delta")
                .and_then(Value::as_f64)
                .unwrap_or(current - baseline);
            let reversed = item
                .get("reversed_from_baseline")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| (baseline * current) < 0.0_f64 && delta.abs() >= 1e-4_f64);
            (!axis.is_empty() && baseline.is_finite() && current.is_finite() && delta.is_finite())
                .then(|| SituationalShiftEntry {
                    axis: axis.to_owned(),
                    baseline,
                    current,
                    delta,
                    reversed,
                })
        })
        .collect();
    shifts.sort_by(|a, b| {
        b.reversed
            .cmp(&a.reversed)
            .then_with(|| b.delta.abs().total_cmp(&a.delta.abs()))
    });
    shifts
}

fn parse_recent_shifts(value: Option<&Value>) -> Vec<RecentShift> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let axis = item.get("axis").and_then(Value::as_str)?.trim();
            let current = item.get("current").and_then(Value::as_f64)?;
            let delta = item.get("delta").and_then(Value::as_f64)?;
            let reversed = item
                .get("reversed_from_previous")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            (!axis.is_empty() && current.is_finite() && delta.is_finite()).then(|| RecentShift {
                axis: axis.to_owned(),
                current,
                delta,
                reversed,
            })
        })
        .collect()
}

fn parse_modeled_affect(value: Option<&Value>) -> Vec<(String, f64, bool)> {
    let Some(obj) = value.and_then(Value::as_object) else {
        return Vec::new();
    };
    ["valence", "arousal", "dominance"]
        .into_iter()
        .filter_map(|axis| {
            let entry = obj.get(axis)?;
            let val = entry.get("value").and_then(Value::as_f64)?;
            let coupled = entry
                .get("network_coupled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            val.is_finite().then(|| (axis.to_owned(), val, coupled))
        })
        .collect()
}

fn parse_character_state(raw: &Value) -> CharacterStateData {
    let mut dominant_poles = parse_poles(raw.get("dominant_poles"));
    let mut restrained_poles = parse_poles(raw.get("restrained_poles"));
    if dominant_poles.is_empty() && restrained_poles.is_empty() {
        if let Some(incl) = raw.get("inclinations").and_then(Value::as_object) {
            let mut vals: Vec<(String, f64)> = incl
                .iter()
                .filter_map(|(axis, v)| {
                    let num = v
                        .as_f64()
                        .or_else(|| v.get("value").and_then(Value::as_f64))?;
                    Some((axis.clone(), num))
                })
                .collect();
            vals.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            dominant_poles = vals
                .iter()
                .filter(|(_, v)| *v >= 0.25)
                .take(4)
                .cloned()
                .collect();
            restrained_poles = vals
                .iter()
                .rev()
                .filter(|(_, v)| *v <= -0.20)
                .take(4)
                .cloned()
                .collect();
        }
    }
    CharacterStateData {
        basis: raw
            .get("basis")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned(),
        dominant_poles,
        restrained_poles,
        profile_tensions: parse_tensions(raw.get("profile_tensions")),
        recent_shifts: parse_recent_shifts(raw.get("recent_shifts")),
        modeled_affect: parse_modeled_affect(raw.get("modeled_affect")),
    }
}

fn load_persona_intel(
    root: &std::path::Path,
    persona_id: &str,
    preferred_work: &str,
    model_changed_events: Vec<ModelChangedEventMeta>,
) -> PersonaIntel {
    let mut intel = PersonaIntel::default();
    let Ok(db) = data::open(root) else {
        return intel;
    };
    let Ok(mut obj_stmt) = db.prepare("SELECT bytes FROM objects WHERE digest = ?1") else {
        return intel;
    };

    // 1. Latest accepted decision -> v1.0 character_state & active stance,
    //    preferring the canonical selected activity so hero & stance share one scope.
    type IntelRow = (
        String,
        String,
        String,
        i64,
        Option<String>,
        Option<String>,
    );
    let read_rows = |work_filter: Option<&str>| -> Vec<IntelRow> {
        let query = if work_filter.is_some() {
            "SELECT i.id, i.work, i.snapshot, i.updated, \
                    strftime('%Y-%m-%d %H:%M:%S UTC', i.updated, 'unixepoch'), \
                    CAST(u.bytes AS TEXT) \
             FROM invocations i \
             LEFT JOIN heads h ON h.kind = 'character_use' AND h.id = i.id \
             LEFT JOIN objects u ON u.digest = h.digest \
             WHERE i.actor = ?1 AND i.work = ?2 AND i.state = 'accepted' AND i.response IS NOT NULL \
             ORDER BY i.updated DESC, i.rowid DESC \
             LIMIT 25"
        } else {
            "SELECT i.id, i.work, i.snapshot, i.updated, \
                    strftime('%Y-%m-%d %H:%M:%S UTC', i.updated, 'unixepoch'), \
                    CAST(u.bytes AS TEXT) \
             FROM invocations i \
             LEFT JOIN heads h ON h.kind = 'character_use' AND h.id = i.id \
             LEFT JOIN objects u ON u.digest = h.digest \
             WHERE i.actor = ?1 AND i.state = 'accepted' AND i.response IS NOT NULL \
             ORDER BY i.updated DESC, i.rowid DESC \
             LIMIT 25"
        };
        let Ok(mut stmt) = db.prepare(query) else {
            return Vec::new();
        };
        let mapper = |r: &rusqlite::Row<'_>| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        };
        if let Some(work) = work_filter {
            stmt.query_map([persona_id, work], mapper)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .collect()
        } else {
            stmt.query_map([persona_id], mapper)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .collect()
        }
    };
    let rows = if !preferred_work.is_empty() {
        let scoped = read_rows(Some(preferred_work));
        if scoped.is_empty() {
            read_rows(None)
        } else {
            scoped
        }
    } else {
        read_rows(None)
    };
    {
        let mut captured_latest = false;
        let mut timeline_rev: Vec<DecisionShiftPoint> = Vec::new();
        for (invocation, work, snapshot_digest, updated, accepted_utc, usage_text) in rows {
            let accepted_label = accepted_utc.unwrap_or_else(|| time_label(updated));

            let usage = usage_text
                .as_deref()
                .and_then(|txt| serde_json::from_str::<Value>(txt).ok())
                .filter(Value::is_object);
            let mut decision_epoch = usage.as_ref().and_then(|u| u["epoch"].as_u64());
            let mut state_value = usage
                .as_ref()
                .and_then(|u| u.get("character_state"))
                .filter(|v| v.is_object())
                .cloned();
            let mut is_active_decision = usage.is_some();

            // Skip reading 50-500 KB snapshot JSON whenever `character_use` already
            // supplies `epoch` and `character_state`.
            if usage.is_none() || decision_epoch.is_none() || state_value.is_none() {
                if let Some(snap) = read_json_object(&mut obj_stmt, &snapshot_digest) {
                    let purpose = snap.get("purpose").and_then(Value::as_str);
                    let is_auxiliary_snapshot = matches!(
                        purpose,
                        Some("context_recovery" | "isolated_character_assessment")
                    ) || snap["data"]["tray_4_receipt"]["context_recovery"].is_object()
                        || snap["source_invocation"].is_string();
                    if is_auxiliary_snapshot {
                        continue;
                    }
                    if snap["model"].is_string() {
                        is_active_decision = true;
                    }
                    if decision_epoch.is_none() {
                        decision_epoch = snap["epoch"].as_u64();
                    }
                    if state_value.is_none() {
                        state_value = snap["data"]
                            .get("tray_1_compass")
                            .filter(|v| v.is_object())
                            .cloned();
                    }
                }
            }

            let has_active_signal = is_active_decision;
            if !captured_latest {
                if intel.state.is_none() {
                    if let Some(raw_state) = state_value.as_ref() {
                        let parsed = parse_character_state(raw_state);
                        if parsed.has_any_signal() {
                            intel.state = Some(parsed);
                        }
                    }
                }

                if intel.stance.is_none() {
                    if let Some(ref st) = intel.state {
                        let leading_drives: Vec<String> = st
                            .dominant_poles
                            .iter()
                            .map(|(axis, _)| axis.clone())
                            .collect();
                        let restrained_axes: Vec<String> = st
                            .restrained_poles
                            .iter()
                            .map(|(axis, _)| axis.clone())
                            .collect();
                        if !leading_drives.is_empty() || !restrained_axes.is_empty() {
                            intel.stance = Some(ActiveStanceData {
                                invocation: invocation.clone(),
                                work: work.clone(),
                                accepted_utc: accepted_label.clone(),
                                epoch: decision_epoch,
                                leading_drives,
                                restrained_axes,
                            });
                        }
                    }
                }

                if has_active_signal {
                    captured_latest = true;
                }
            }

            if has_active_signal && timeline_rev.len() < 14 {
                let basis = state_value
                    .as_ref()
                    .and_then(|st| st.get("basis"))
                    .and_then(Value::as_str)
                    .or_else(|| usage.as_ref().and_then(|u| u["basis"].as_str()))
                    .or_else(|| {
                        usage
                            .as_ref()
                            .is_some_and(|u| u["contextual"].is_object())
                            .then_some("contextual")
                    })
                    .map(str::trim)
                    .unwrap_or("baseline")
                    .to_owned();
                let mut shifts = state_value
                    .as_ref()
                    .map(|st| parse_situational_shifts(st.get("situational_shifts")))
                    .unwrap_or_default();
                let reversal_count = shifts.iter().filter(|sh| sh.reversed).count();
                let max_abs_delta = shifts
                    .iter()
                    .map(|sh| sh.delta.abs())
                    .fold(0.0_f64, f64::max);
                shifts.truncate(4);
                timeline_rev.push(DecisionShiftPoint {
                    invocation,
                    accepted_utc: accepted_label,
                    epoch: decision_epoch.unwrap_or(0),
                    basis,
                    max_abs_delta,
                    reversal_count,
                    shifts,
                });
            }

            if captured_latest && timeline_rev.len() >= 14 {
                break;
            }
        }
        timeline_rev.reverse();
        intel.shift_timeline = timeline_rev;
    }

    // 2. Epoch history trajectory (E1 -> E2 -> ... -> En) from pre-filtered
    //    `model_changed` events already in RAM, backed by immutable model digest cache.
    type PrevEpochModel = (String, Option<usize>, Option<BTreeMap<String, f64>>);
    let contract = fast_contract();
    let mut prev_model: Option<PrevEpochModel> = None;
    for ev in model_changed_events {
        let epoch = ev.epoch;
        let kind = if ev.choice_kind == "rollback" {
            "rollback".to_owned()
        } else if epoch == Some(1) {
            "initial_activation".to_owned()
        } else {
            "activation".to_owned()
        };
        let mut reason = ev.reason;
        let mut hidden_units = None;
        let mut param_count = None;
        let mut base_vals = None;
        if let Some(model_digest) = ev.model_digest.as_deref() {
            if let Some(stats) = read_epoch_model_stats(&mut obj_stmt, model_digest, contract) {
                hidden_units = Some(stats.hidden_units);
                param_count = Some(stats.param_count);
                base_vals = stats.base_vals;
                if reason.is_empty() {
                    reason = stats.intent;
                }
            }
        }
        let mut param_delta = None;
        let mut baseline_l1_delta = None;
        let mut baseline_reversals = 0usize;
        let mut distinct_from_prev = false;
        if let (Some((prev_digest, prev_params, prev_vals)), Some(cur_digest)) =
            (&prev_model, ev.model_digest.as_deref())
        {
            if prev_digest.as_str() != cur_digest {
                distinct_from_prev = true;
                param_delta = (*prev_params)
                    .zip(param_count)
                    .map(|(p0, p1)| p1 as isize - p0 as isize);
                if let (Some(v0_map), Some(v1_map)) = (prev_vals.as_ref(), base_vals.as_ref()) {
                    let mut sum = 0.0_f64;
                    let mut cnt = 0usize;
                    for ax in &contract.outputs {
                        if let (Some(&v0), Some(&v1)) = (v0_map.get(&ax.id), v1_map.get(&ax.id)) {
                            if v0.is_finite() && v1.is_finite() {
                                let d = (v1 - v0).abs();
                                sum += d;
                                cnt += 1;
                                if v0 * v1 < 0.0_f64 && d >= 1e-4_f64 {
                                    baseline_reversals += 1;
                                }
                            }
                        }
                    }
                    if cnt > 0 {
                        baseline_l1_delta = Some(sum / cnt as f64);
                    }
                }
            }
        }
        if let Some(cur_digest) = ev.model_digest {
            prev_model = Some((cur_digest, param_count, base_vals));
        }
        intel.epochs.push(EpochEntry {
            epoch,
            kind,
            reason,
            event_ref: format!("experience:event-{}@1", ev.seq),
            created_utc: ev.created_utc,
            hidden_units,
            param_count,
            param_delta,
            baseline_l1_delta,
            baseline_reversals,
            distinct_from_prev,
        });
    }

    intel
}

/// Atomic self-measured pill badge so `horizontal_wrapped` wraps intact pills cleanly.
fn info_badge(
    ui: &mut Ui,
    text: &str,
    color: Color32,
    mono: bool,
    hover: Option<&str>,
) -> egui::Response {
    let p = theme::palette(ui);
    let fill = p.wash(color);
    let ink = p.ink_on(color, fill);
    let border = p.border_for(color);
    let make_rt = || {
        let rt = RichText::new(text).size(12.0_f32).color(ink);
        if mono {
            rt.monospace()
        } else {
            rt
        }
    };
    let pad = egui::vec2(6.0_f32, 2.0_f32);
    let max_pill_w = ui
        .max_rect()
        .width()
        .min(ui.clip_rect().width())
        .clamp(88.0_f32, 340.0_f32);
    let max_text_w = (max_pill_w - pad.x * 2.0_f32).max(64.0_f32);
    let measured = egui::WidgetText::from(make_rt()).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Small,
    );
    let truncated = measured.size().x.ceil() > max_text_w;
    let galley = if truncated {
        egui::WidgetText::from(make_rt()).into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            max_text_w,
            egui::TextStyle::Small,
        )
    } else {
        measured
    };
    let size = egui::vec2(
        (galley.size().x.ceil() + pad.x * 2.0_f32).min(max_pill_w),
        galley.size().y.ceil() + pad.y * 2.0_f32,
    );
    let (rect, mut resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter().rect(
        rect,
        6,
        fill,
        Stroke::new(0.85_f32, border),
        egui::StrokeKind::Inside,
    );
    ui.painter().galley(
        egui::pos2(
            rect.left() + pad.x,
            rect.center().y - galley.size().y * 0.5_f32,
        ),
        galley,
        ink,
    );
    if let Some(tip) = hover.filter(|t| !t.is_empty()) {
        resp = resp.on_hover_text(tip);
    } else if truncated {
        resp = resp.on_hover_text(text);
    }
    resp
}

fn paint_left_accent(ui: &Ui, rect: egui::Rect, color: Color32) {
    if rect.height() > 14.0_f32 {
        let bar = egui::Rect::from_min_max(
            egui::pos2(rect.left() + 3.0_f32, rect.top() + 7.0_f32),
            egui::pos2(rect.left() + 6.5_f32, rect.bottom() - 7.0_f32),
        );
        ui.painter().rect_filled(bar, 2, color);
    }
}

pub(super) fn scroll_section<R>(
    ui: &mut Ui,
    id: impl std::hash::Hash,
    page_scrolls: bool,
    draw: impl FnOnce(&mut Ui) -> R,
) -> R {
    if page_scrolls {
        ui.push_id(id, draw).inner
    } else {
        let p = theme::palette(ui);
        let out = egui::ScrollArea::vertical()
            .id_salt(id)
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
            .auto_shrink([false, false])
            .show(ui, draw);
        let max_offset = (out.content_size.y - out.inner_rect.height()).max(0.0_f32);
        let overflows_bottom = max_offset > 4.0_f32 && out.state.offset.y < max_offset - 4.0_f32;
        if overflows_bottom {
            let vp = out.inner_rect;
            let fade_h = 14.0_f32.min(vp.height() * 0.25_f32);
            let fade_rect = egui::Rect::from_min_max(
                egui::pos2(vp.left(), vp.bottom() - fade_h),
                vp.max,
            );
            let mut mesh = egui::Mesh::default();
            mesh.colored_vertex(fade_rect.left_top(), Color32::TRANSPARENT);
            mesh.colored_vertex(fade_rect.right_top(), Color32::TRANSPARENT);
            mesh.colored_vertex(fade_rect.right_bottom(), p.canvas);
            mesh.colored_vertex(fade_rect.left_bottom(), p.canvas);
            mesh.add_triangle(0, 1, 2);
            mesh.add_triangle(0, 2, 3);
            ui.painter().with_clip_rect(vp).add(mesh);
        }
        out.inner
    }
}

#[derive(Clone, PartialEq, Eq)]
struct ProfileDossierCacheKey {
    root: PathBuf,
    snapshot_generation: u64,
    home_generation: u64,
    persona: String,
    work: String,
}

#[derive(Clone)]
struct CachedProfileHeader {
    key: ProfileDossierCacheKey,
    dossier: Arc<DossierEval>,
    packages: usize,
    open_requests: usize,
    total_requests: usize,
}

fn profile_dossier_cache_id() -> egui::Id {
    egui::Id::new("persona-profile-dossier-cache")
}

fn profile_hero_expanded_id() -> egui::Id {
    egui::Id::new("persona-profile-hero-expanded")
}

fn axis_watchmaker_code(axis: &str) -> &'static str {
    match axis {
        "exploration" => "EXP",
        "persistence" => "PER",
        "initiative" => "INI",
        "challenge" => "CHL",
        "verification" => "VER",
        "detail" => "DET",
        "collaboration" => "COL",
        "integration" => "INT",
        "revision" => "REV",
        "clarification" | "clarity" => "CLR",
        "assertiveness" => "ASR",
        "warmth" => "WRM",
        _ => "AXS",
    }
}

fn bottom_drives(eval: &ai_personas::persona_model::Evaluation, count: usize) -> Vec<(String, f64)> {
    let mut vals: Vec<(String, f64)> = eval
        .outputs
        .iter()
        .filter(|(_, o)| o.value.is_finite())
        .map(|(k, o)| (k.clone(), o.value))
        .collect();
    vals.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    vals.truncate(count);
    vals
}

fn compose_steering_summary(dossier: &DossierEval, epoch: u64) -> String {
    let Some(ev) = dossier.live_eval.as_ref() else {
        return if epoch == 0 {
            "Unborn lazy-on-invite seat · awaiting initial Epoch 1 character activation.".to_owned()
        } else {
            "Numerical character model pending evaluation.".to_owned()
        };
    };
    let top = widgets::top_drives(ev, 2);
    let low = bottom_drives(ev, 2);
    let basis_note = if dossier.basis_code == "contextual" {
        "Live contextual weather"
    } else {
        "All-Unknown Baseline (x = 0)"
    };
    let mut parts = Vec::new();
    if !top.is_empty() {
        let drive_str = top
            .iter()
            .map(|(k, v)| format!("{} ({v:+.2})", title(k)))
            .collect::<Vec<_>>()
            .join(" & ");
        parts.push(format!("Steered by {drive_str}"));
    }
    if let Some((lk, lv)) = low.first() {
        if *lv <= -0.15 {
            parts.push(format!("restrained on {} ({lv:+.2})", title(lk)));
        } else if top.first().is_none_or(|(tk, _)| tk != lk) {
            parts.push(format!("lowest on {} ({lv:+.2})", title(lk)));
        }
    }
    if let (Some((tk, tv)), Some((lk, lv))) = (top.first(), low.first()) {
        let spread = tv - lv;
        if spread >= 0.60 {
            parts.push(format!(
                "tension {} vs {} (Δ {spread:.2})",
                title(tk),
                title(lk)
            ));
        }
    }
    if parts.is_empty() {
        format!("{basis_note}.")
    } else {
        format!("{} · {basis_note}.", parts.join("; "))
    }
}

fn normalize_prose_for_overlap(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_space = true;
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn intent_echoes_seed(intent: &str, seed: &str) -> bool {
    let norm_intent = normalize_prose_for_overlap(intent);
    let norm_seed = normalize_prose_for_overlap(seed);
    if norm_intent.is_empty() || norm_seed.is_empty() {
        return false;
    }
    if norm_intent == norm_seed
        || norm_seed.contains(&norm_intent)
        || norm_intent.contains(&norm_seed)
    {
        return true;
    }
    let p_intent: String = norm_intent.chars().take(40).collect();
    let p_seed: String = norm_seed.chars().take(40).collect();
    if p_intent.chars().count() >= 40 && p_intent == p_seed {
        return true;
    }
    let seed_words: BTreeSet<&str> = norm_seed.split_whitespace().collect();
    let intent_words: Vec<&str> = norm_intent.split_whitespace().collect();
    if intent_words.is_empty() {
        return false;
    }
    let shared = intent_words
        .iter()
        .copied()
        .filter(|w| seed_words.contains(w))
        .count();
    shared * 5 >= intent_words.len() * 3
}

impl App {
    pub(super) fn show_person(&mut self, id: &str) {
        if self.tool != Some(Tool::Profile) {
            self.profile_view = ProfileView::Overview;
        }
        self.persona = id.into();
        self.tool = Some(Tool::Profile);
        self.align_profile_activity();
    }

    pub(super) fn align_profile_activity(&mut self) {
        if self.relationships.profile_scope_all && self.work.is_empty() {
            return;
        }
        self.relationships.profile_scope_all = false;
        if self
            .home_index
            .activity(&self.work)
            .is_some_and(|a| a.members.contains(&self.persona))
        {
            return;
        }
        let latest = self
            .home_index
            .participations
            .get(&self.persona)
            .and_then(|parts| parts.first())
            .and_then(|index| self.records("participation").get(*index))
            .and_then(|r| r["body"]["work"].as_str())
            .unwrap_or_default();
        if self.work != latest {
            self.work = latest.to_owned();
        }
    }

    pub(super) fn people(&mut self, ui: &mut Ui) {
        if self.selected_person().is_null() {
            design::state_card(
                ui,
                design::StateKind::Empty,
                "No persona selected",
                "Create a persona to see their identity, character trajectory, and work here.",
                |_| {},
            );
            return;
        }
        self.align_profile_activity();
        let compact = Self::constrained_sheet_layout(ui);
        if compact {
            egui::ScrollArea::vertical()
                .id_salt(("whole-persona-profile", &self.persona, self.profile_view))
                .min_scrolled_height(1.0_f32)
                .show(ui, |ui| self.profile_page(ui, true));
        } else {
            self.profile_page(ui, false);
        }
    }

    fn resolve_dossier_eval(&self, pid: &str) -> DossierEval {
        let scoped_work = (!self.work.is_empty()
            && self
                .home_index
                .activity(&self.work)
                .is_some_and(|a| a.members.iter().any(|m| m == pid)))
        .then_some(self.work.as_str());

        let (live_eval, base_eval, basis_code, basis_label) =
            widgets::persona_live_eval(self, pid, scoped_work);

        let eval_work = if let Some(w) = scoped_work {
            Some(w.to_owned())
        } else if basis_code == "contextual" {
            let parts = self.records("participation");
            self.home_index
                .participations
                .get(pid)
                .into_iter()
                .flatten()
                .find_map(|&idx| {
                    let part = &parts.get(idx)?["body"];
                    let work = s(part, "work");
                    let prov = self
                        .snapshot
                        .appraisal_provenance
                        .get(&(work.to_owned(), pid.to_owned()));
                    let is_ctx = prov.and_then(|v| v["basis"].as_str()) == Some("contextual")
                        && part["last_evaluation"]
                            .as_str()
                            .is_some_and(|r| self.snapshot.evaluations.contains_key(r));
                    is_ctx.then(|| work.to_owned())
                })
        } else {
            None
        };

        let shifts = match (live_eval, base_eval) {
            (Some(live), Some(base)) if basis_code == "contextual" => {
                let mut list: Vec<ContextualShiftAxis> = live
                    .outputs
                    .iter()
                    .filter_map(|(axis, lo)| {
                        let bv = base.outputs.get(axis)?.value;
                        let lv = lo.value;
                        let delta = lv - bv;
                        (bv.is_finite()
                            && lv.is_finite()
                            && delta.is_finite()
                            && delta.abs() >= 0.05_f64)
                            .then(|| ContextualShiftAxis {
                                axis: axis.clone(),
                                base: bv,
                                live: lv,
                                delta,
                                reversed: bv * lv < 0.0_f64,
                            })
                    })
                    .collect();
                list.sort_by(|a, b| {
                    b.reversed
                        .cmp(&a.reversed)
                        .then_with(|| b.delta.abs().total_cmp(&a.delta.abs()))
                });
                list
            }
            _ => Vec::new(),
        };

        let epoch1_eval = self
            .snapshot
            .characters
            .get(pid)
            .and_then(|ch| ch.epoch1_baseline.clone())
            .filter(|e1| base_eval.is_none_or(|b| b.model != e1.model));

        DossierEval {
            live_eval: live_eval.cloned(),
            base_eval: base_eval.cloned(),
            epoch1_eval,
            basis_code,
            basis_label,
            eval_work,
            shifts,
        }
    }

    fn cached_profile_header(&self, ui: &Ui, pid: &str) -> CachedProfileHeader {
        let key = ProfileDossierCacheKey {
            root: self.root.clone(),
            snapshot_generation: self.snapshot_generation,
            home_generation: self.home_index.generation,
            persona: pid.to_owned(),
            work: self.work.clone(),
        };
        let cache_id = profile_dossier_cache_id();
        if let Some(hit) = ui
            .ctx()
            .data(|d| d.get_temp::<CachedProfileHeader>(cache_id))
            .filter(|c| c.key == key)
        {
            return hit;
        }
        let dossier = Arc::new(self.resolve_dossier_eval(pid));
        let packages = self
            .records("deliveries")
            .iter()
            .filter(|r| r["body"]["owner"] == pid)
            .count();
        let mut open_requests = 0usize;
        let mut total_requests = 0usize;
        for r in self.records("human_requests") {
            if r["body"]["requester"] == pid {
                total_requests += 1;
                if matches!(s(&r["body"], "state"), "open" | "in_progress") {
                    open_requests += 1;
                }
            }
        }
        let built = CachedProfileHeader {
            key,
            dossier,
            packages,
            open_requests,
            total_requests,
        };
        ui.ctx()
            .data_mut(|d| d.insert_temp(cache_id, built.clone()));
        built
    }

    fn profile_page(&mut self, ui: &mut Ui, page_scrolls: bool) {
        let initial_persona = self.persona.clone();
        let initial_work = self.work.clone();
        let mut header = self.cached_profile_header(ui, &initial_persona);
        let showed_full_heading = self.profile_heading(ui, &header.dossier);
        if self.persona != initial_persona || self.work != initial_work {
            let updated_persona = self.persona.clone();
            header = self.cached_profile_header(ui, &updated_persona);
        }
        let dossier = &header.dossier;
        let person = self.selected_person();
        let id = s(&person, "id");
        self.profile_files.observe(
            ui.ctx(),
            &self.root,
            id,
            &self.home_index,
            &self.snapshot.assets,
            &self.delta_ledger,
        );
        let packages = header.packages;
        let open = header.open_requests;
        let total_requests = header.total_requests;
        let own_request = |r: &&Value| r["body"]["requester"] == id;
        let is_open = |r: &Value| matches!(s(&r["body"], "state"), "open" | "in_progress");
        let request_label = if open > 0 {
            "Human requests · active"
        } else {
            "Human requests"
        };
        let request_count = Some(if open > 0 { open } else { total_requests });
        let person_color = self.color(id);
        if self.profile_view == ProfileView::Origin {
            self.profile_view = ProfileView::Overview;
            ui.data_mut(|d| {
                d.insert_temp(profile_scroll_to_origin_id(), (id.to_owned(), 2_u8));
            });
        }
        let tabs = [
            (ProfileView::Overview, "Summary", None),
            (ProfileView::Briefs, "Received briefs", None),
            (ProfileView::Images, "Visual history", None),
            (ProfileView::Packages, "Delivered packages", Some(packages)),
            (ProfileView::Connections, "Correspondence", None),
            (
                ProfileView::Files,
                "Authored files",
                self.profile_files.total(),
            ),
            (ProfileView::Requests, request_label, request_count),
        ];
        ui.add_space(2.0_f32);
        egui::ScrollArea::horizontal()
            .id_salt("profile-section-tabs")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                design::segmented_tabs(
                    ui,
                    "profile-section-rail",
                    &mut self.profile_view,
                    &tabs,
                    Some(person_color),
                );
            });
        ui.add_space(2.0_f32);
        design::divider_h(ui);
        let view = self.profile_view;
        let mut contents = |ui: &mut Ui| {
            ui.add_space(2.0_f32);
            match view {
                ProfileView::Overview => {
                    if !showed_full_heading && !s(&person, "seed").trim().is_empty() {
                        ui.small(RichText::new(starting_profile_credit(&person)).color(theme::palette(ui).muted));
                        starting_description(ui, &person);
                        ui.add_space(6.0_f32);
                    }
                    let pid_owned = id.to_owned();
                    let epoch = person["epoch"].as_u64().unwrap_or(0);
                    let color = self.color(id);

                    let view_w = (ui.available_width() - 4.0_f32).max(200.0_f32);

                    // Compute observed_projects & owned_delivery_indices ONCE per frame (zero Value cloning).
                    let (ribbon_action, peer_clicked, highlight_action, work_action) = {
                        let work_snap = self.prepare_profile_work_snapshot(id);
                        let ribbon_action = self.profile_telemetry_ribbon(ui, &person, &work_snap);
                        let peer_clicked = self.profile_active_collaborators_strip(ui, id);
                        let mut highlight_action = None;
                        let mut work_action = None;
                        if peer_clicked.is_none() {
                            ui.add_space(3.0_f32);
                            let avail = view_w.min(ui.available_width());
                            if avail >= 840.0_f32 {
                                let gap = 12.0_f32;
                                let left_w = ((avail - gap) * 0.52_f32).floor().max(380.0_f32);
                                let right_w = (avail - gap - left_w).floor().max(320.0_f32);
                                let prev_x = ui.spacing().item_spacing.x;
                                ui.horizontal_top(|ui| {
                                    ui.spacing_mut().item_spacing.x = gap;
                                    ui.vertical(|ui| {
                                        ui.set_width(left_w);
                                        ui.set_max_width(left_w);
                                        ui.spacing_mut().item_spacing.x = prev_x;
                                        highlight_action = self.render_v1_highlights(
                                            ui,
                                            &person,
                                            id,
                                            epoch,
                                            color,
                                            dossier,
                                        );
                                    });
                                    ui.vertical(|ui| {
                                        ui.set_width(right_w);
                                        ui.set_max_width(right_w);
                                        ui.spacing_mut().item_spacing.x = prev_x;
                                        work_action = self.profile_work_and_deliveries(
                                            ui,
                                            &person,
                                            &work_snap,
                                        );
                                    });
                                });
                            } else {
                                highlight_action = self.render_v1_highlights(
                                    ui,
                                    &person,
                                    id,
                                    epoch,
                                    color,
                                    dossier,
                                );
                                ui.add_space(4.0_f32);
                                work_action =
                                    self.profile_work_and_deliveries(ui, &person, &work_snap);
                            }
                        }
                        (ribbon_action, peer_clicked, highlight_action, work_action)
                    };
                    if let Some(peer) = peer_clicked {
                        self.show_person(&peer);
                        return;
                    }
                    if let Some(target) = ribbon_action.or(work_action) {
                        self.apply_profile_work_action(ui.ctx(), &pid_owned, target);
                    }
                    if let Some(act) = highlight_action {
                        self.apply_highlight_action(ui.ctx(), &pid_owned, act);
                    }
                    ui.add_space(10.0_f32);
                    design::divider_h(ui);
                    ui.add_space(8.0_f32);
                    self.profile_origin(ui, &person);
                }
                ProfileView::Origin => self.profile_origin(ui, &person),
                ProfileView::Packages => {
                    if packages == 0 {
                        design::state_card(
                            ui,
                            design::StateKind::Empty,
                            "No delivered packages",
                            "This persona has not issued a package yet.",
                            |_| {},
                        );
                    }
                    for delivery in self.delivered_packages(|body| body["owner"] == id) {
                        self.delivery_card(ui, &delivery);
                        ui.add_space(8.0_f32);
                    }
                }
                ProfileView::Briefs => {
                    let name = self.label(id).to_owned();
                    if let Some(decision) = self.profile_briefs.show(ui, &self.root, id, &name) {
                        self.open_choice_or_record(ui.ctx(), decision);
                    }
                }
                ProfileView::Images => {
                    let name = self.label(id).to_owned();
                    if let Some(reference) =
                        self.profile_images
                            .show(ui, &self.root, id, &name, &self.home_index)
                    {
                        self.open_choice_or_record(ui.ctx(), reference);
                    }
                }
                ProfileView::Connections => {
                    let work = (!self.work.is_empty()).then(|| self.work.clone());
                    self.show_relationships_in_work(ui, work.as_deref());
                }
                ProfileView::Files => self.profile_authored_files(ui, id, page_scrolls),
                ProfileView::Requests => {
                    let mut sorted_requests: Vec<_> = self
                        .records("human_requests")
                        .iter()
                        .filter(own_request)
                        .cloned()
                        .collect();
                    sorted_requests.sort_by_key(|r| {
                        (
                            !is_open(r),
                            std::cmp::Reverse(r["body"]["updated"].as_i64()),
                        )
                    });
                    if sorted_requests.is_empty() {
                        design::state_card(
                            ui,
                            design::StateKind::Empty,
                            "No human requests",
                            "This persona has not requested human help.",
                            |_| {},
                        );
                    }
                    for request in &sorted_requests {
                        self.render_request_card_for_profile(ui, request);
                        ui.add_space(8.0_f32);
                    }
                }
            }
        };
        if matches!(view, ProfileView::Files | ProfileView::Connections) {
            contents(ui);
        } else {
            scroll_section(ui, ("persona-portrait", id, view), page_scrolls, contents);
        }
    }

    /// Sleek `FlowLedger`-driven "Active Collaborators" micro-strip showing top 4 peers as
    /// clickable 22px trait-seeded sigils with `↑N / ↓M` flow counts.
    fn profile_active_collaborators_strip(&self, ui: &mut Ui, pid: &str) -> Option<String> {
        let summary = self.flow_ledger.persona(pid)?;
        let mut peers: BTreeMap<&str, (u32, u32)> = BTreeMap::new();
        for (peer, &sent) in &summary.sent_by_peer {
            if peer != pid && sent > 0 {
                peers.entry(peer.as_str()).or_default().0 = sent;
            }
        }
        for (peer, &recv) in &summary.recv_by_peer {
            if peer != pid && recv > 0 {
                peers.entry(peer.as_str()).or_default().1 = recv;
            }
        }
        if peers.is_empty() {
            return None;
        }
        let mut ranked: Vec<(&str, u32, u32)> = peers
            .into_iter()
            .map(|(peer, (s, r))| (peer, s, r))
            .collect();
        ranked.sort_by(|a, b| {
            (b.1 + b.2)
                .cmp(&(a.1 + a.2))
                .then_with(|| a.0.cmp(b.0))
        });
        ranked.truncate(4);

        let p = theme::palette(ui);
        let dark = p.dark;
        let owner_ink = p.ink(self.color(pid));
        let work_filter = (!self.work.is_empty()).then_some(self.work.as_str());
        let mut clicked_peer: Option<String> = None;

        ui.add_space(2.0_f32);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(7.0_f32, 4.0_f32);
            design::quiet_section_label(
                ui,
                if self.work.is_empty() {
                    "Active collaborators"
                } else {
                    "Active collaborators · All works"
                },
            );
            for (peer_id, sent, recv) in ranked {
                let peer_name = self.label(peer_id).to_owned();
                let peer_raw = self.color(peer_id);
                let (out_edge, in_edge) = self.flow_ledger.pair_summary(pid, peer_id);
                let problems = out_edge.map_or(0, |e| e.problem_count)
                    + in_edge.map_or(0, |e| e.problem_count);
                let files =
                    out_edge.map_or(0, |e| e.file_count) + in_edge.map_or(0, |e| e.file_count);
                let latest_hl = match (out_edge, in_edge) {
                    (Some(a), Some(b)) => {
                        if a.latest_created >= b.latest_created {
                            a.latest_headline.as_deref().or(b.latest_headline.as_deref())
                        } else {
                            b.latest_headline.as_deref().or(a.latest_headline.as_deref())
                        }
                    }
                    (Some(a), None) => a.latest_headline.as_deref(),
                    (None, Some(b)) => b.latest_headline.as_deref(),
                    (None, None) => None,
                };

                let chip_id = ui.id().with(("collab-chip", pid, peer_id));
                let bg_slot = ui.painter().add(egui::Shape::Noop);
                let surface = p.field;
                let peer_ink = p.ink_on(peer_raw, surface);

                let frame_resp = egui::Frame::new()
                    .fill(Color32::TRANSPARENT)
                    .stroke(Stroke::NONE)
                    .corner_radius(6)
                    .inner_margin(egui::Margin::symmetric(7, 3))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                            let (sig_rect, _) = ui.allocate_exact_size(
                                egui::vec2(22.0_f32, 22.0_f32),
                                egui::Sense::hover(),
                            );
                            self.paint_persona_sigil(ui, sig_rect, peer_id, work_filter);
                            ui.add(
                                egui::Label::new(
                                    design::semibold(
                                        widgets::short_text(&peer_name, 18),
                                        12.5_f32,
                                    )
                                    .color(p.ink_on(p.text, surface)),
                                )
                                .selectable(false),
                            );
                            ui.add(
                                egui::Label::new(
                                    design::mono_bold(format!("→{sent}"), 10.5_f32).color(
                                        if sent > 0 {
                                            p.ink_on(owner_ink, surface)
                                        } else {
                                            p.muted.gamma_multiply(if dark {
                                                0.55_f32
                                            } else {
                                                0.85_f32
                                            })
                                        },
                                    ),
                                )
                                .selectable(false),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new("/")
                                        .monospace()
                                        .size(10.0_f32)
                                        .color(p.muted),
                                )
                                .selectable(false),
                            );
                            ui.add(
                                egui::Label::new(
                                    design::mono_bold(format!("←{recv}"), 10.5_f32).color(
                                        if recv > 0 {
                                            peer_ink
                                        } else {
                                            p.muted.gamma_multiply(if dark {
                                                0.55_f32
                                            } else {
                                                0.85_f32
                                            })
                                        },
                                    ),
                                )
                                .selectable(false),
                            );
                            if problems > 0 {
                                let (pip_rect, _) = ui.allocate_exact_size(
                                    egui::vec2(6.0_f32, 6.0_f32),
                                    egui::Sense::hover(),
                                );
                                ui.painter().circle_filled(
                                    pip_rect.center(),
                                    2.8_f32,
                                    p.ink_on(p.amber, surface),
                                );
                            }
                        });
                    })
                    .response;

                let click_resp = ui
                    .interact(frame_resp.rect, chip_id, egui::Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_ui(|ui| {
                        ui.label(&peer_name);
                        let mut line = format!("→ {sent} sent · ← {recv} received (all works)");
                        if files > 0 {
                            line.push_str(&format!(" · {}", counted(u64::from(files), "file", "files")));
                        }
                        if problems > 0 {
                            line.push_str(&format!(
                                " · ⚠ {}",
                                counted(u64::from(problems), "problem", "problems")
                            ));
                        }
                        ui.label(line);
                        if let Some(hl) = latest_hl {
                            ui.weak(format!("Latest: {hl}"));
                        }
                        ui.weak("Click to open profile");
                    });
                let is_hov = click_resp.hovered() || click_resp.has_focus();
                let chip_fill = if is_hov {
                    p.field
                        .lerp_to_gamma(peer_raw, if dark { 0.16_f32 } else { 0.09_f32 })
                } else {
                    p.field
                };
                let chip_stroke = if is_hov {
                    Stroke::new(1.0_f32, p.accent)
                } else {
                    Stroke::new(0.75_f32, p.hairline)
                };
                let corner = egui::CornerRadius::same(6);
                ui.painter().set(
                    bg_slot,
                    egui::Shape::Vec(vec![
                        egui::epaint::RectShape::filled(frame_resp.rect, corner, chip_fill).into(),
                        egui::epaint::RectShape::stroke(
                            frame_resp.rect,
                            corner,
                            chip_stroke,
                            egui::StrokeKind::Inside,
                        )
                        .into(),
                    ]),
                );
                if click_resp.clicked() {
                    clicked_peer = Some(peer_id.to_owned());
                }
            }
        });
        ui.add_space(2.0_f32);
        design::divider_h(ui);
        clicked_peer
    }

    fn profile_heading(&mut self, ui: &mut Ui, dossier: &DossierEval) -> bool {
        let current = self.label(&self.persona).to_owned();
        let color = self.color(&self.persona);
        let mut selected = None;
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let person = self.selected_person();
        let pid = self.persona.clone();
        let epoch = person["epoch"].as_u64().unwrap_or(0);
        let state_text = self.persona_state(&pid);
        let contract = fast_contract();
        let model_intent = self
            .snapshot
            .characters
            .get(&pid)
            .map(|c| c.model.intent.clone())
            .unwrap_or_default();
        let seed_text = s(&person, "seed").trim().to_owned();
        let mut show_origin = false;
        let mut message_work: Option<String> = None;
        let mut wake_choice = None;
        let mut chosen_work: Option<Option<String>> = None;

        // Collect ensemble personas & this persona's activities for the top bar
        let all_people: Vec<(String, String, u64)> = self
            .records("personas")
            .iter()
            .map(|r| {
                let b = &r["body"];
                let id = s(b, "id").to_owned();
                let lbl = b["label"].as_str().unwrap_or(&id).to_owned();
                let ep = b["epoch"].as_u64().unwrap_or(0);
                (id, lbl, ep)
            })
            .collect();
        let person_works: Vec<(String, String)> = {
            let parts = self.records("participation");
            let mut seen = BTreeSet::new();
            self.home_index
                .participations
                .get(&pid)
                .into_iter()
                .flatten()
                .filter_map(|&idx| {
                    let w = s(&parts.get(idx)?["body"], "work");
                    if w.is_empty() || !seen.insert(w.to_owned()) {
                        return None;
                    }
                    let title_str = self.work_name(w);
                    let display = if title_str.is_empty() {
                        w.to_owned()
                    } else {
                        title_str
                    };
                    Some((w.to_owned(), display))
                })
                .collect()
        };
        let active_member_work = (!self.work.is_empty()
            && self
                .home_index
                .activity(&self.work)
                .is_some_and(|a| a.members.iter().any(|m| m == &pid)))
        .then(|| self.work.clone());

        // Top Bar: Horizontally scrollable Ensemble Switcher + Styled Activity Scope Pill Menu
        if all_people.len() > 1 || !person_works.is_empty() {
            let draw_ensemble_strip = |ui: &mut Ui, selected: &mut Option<String>| {
                if all_people.len() <= 1 {
                    return;
                }
                egui::ScrollArea::horizontal()
                    .id_salt("profile-ensemble-pills")
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                            ui.label(design::caption("Ensemble", p.muted));
                            for (id, name, ep) in &all_people {
                                let base_color = persona_color(id);
                                let hue = p.ink(base_color);
                                let is_cur = *id == self.persona;
                                let text = if *ep > 0 {
                                    format!("{name} · E{ep}")
                                } else {
                                    format!("{name} · E0")
                                };
                                let cur_fill = p
                                    .panel
                                    .lerp_to_gamma(hue, if dark { 0.14_f32 } else { 0.08_f32 });
                                let cur_ink = p.ink_on(base_color, cur_fill);
                                let idle_ink = p.ink_on(p.text, p.field);
                                let make_galley = |ui: &Ui, col: Color32| {
                                    let rt = if is_cur {
                                        design::semibold(text.as_str(), 12.5_f32).color(col)
                                    } else {
                                        design::medium(text.as_str(), 12.5_f32).color(col)
                                    };
                                    egui::WidgetText::from(rt).into_galley(
                                        ui,
                                        Some(egui::TextWrapMode::Extend),
                                        f32::INFINITY,
                                        egui::FontSelection::Default,
                                    )
                                };
                                let initial_col = if is_cur { cur_ink } else { idle_ink };
                                let mut galley = make_galley(ui, initial_col);
                                let sigil_d = 18.0_f32;
                                let pad_x = 7.0_f32;
                                let gap_x = 5.0_f32;
                                let pill_w = pad_x + sigil_d + gap_x + galley.size().x + pad_x;
                                let pill_h = 25.0_f32;
                                let (rect, resp) = ui.allocate_exact_size(
                                    egui::vec2(pill_w, pill_h),
                                    egui::Sense::click(),
                                );
                                let hovered = resp.hovered() || resp.has_focus();
                                let fill = if is_cur {
                                    cur_fill
                                } else if hovered {
                                    p.panel.lerp_to_gamma(
                                        hue,
                                        if dark { 0.08_f32 } else { 0.05_f32 },
                                    )
                                } else {
                                    p.field
                                };
                                let text_col = if is_cur {
                                    cur_ink
                                } else if hovered {
                                    p.ink_on(p.text, fill)
                                } else {
                                    idle_ink
                                };
                                if text_col != initial_col {
                                    galley = make_galley(ui, text_col);
                                }
                                let stroke = Stroke::new(
                                    if is_cur { 1.25_f32 } else { 0.9_f32 },
                                    if is_cur || hovered { hue } else { p.border },
                                );
                                ui.painter().rect(
                                    rect,
                                    7.0_f32,
                                    fill,
                                    stroke,
                                    egui::StrokeKind::Inside,
                                );
                                let sigil_rect = egui::Rect::from_center_size(
                                    egui::pos2(
                                        rect.left() + pad_x + sigil_d * 0.5_f32,
                                        rect.center().y,
                                    ),
                                    egui::vec2(sigil_d, sigil_d),
                                );
                                self.paint_persona_sigil(ui, sigil_rect, id, None);
                                ui.painter().galley(
                                    egui::pos2(
                                        rect.left() + pad_x + sigil_d + gap_x,
                                        rect.center().y - galley.size().y * 0.5_f32,
                                    ),
                                    galley,
                                    text_col,
                                );
                                let resp = resp
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(if *ep > 0 {
                                        format!("Switch to {name} ({id}) · Epoch {ep}")
                                    } else {
                                        format!("Switch to {name} ({id}) · E0 / Unborn lazy-on-invite seat")
                                    });
                                resp.widget_info(|| {
                                    egui::WidgetInfo::selected(
                                        egui::WidgetType::SelectableLabel,
                                        true,
                                        is_cur,
                                        name.as_str(),
                                    )
                                });
                                if resp.clicked() {
                                    *selected = Some(id.clone());
                                }
                            }
                        });
                    });
            };
            let draw_scope_menu = |ui: &mut Ui, chosen_work: &mut Option<Option<String>>| {
                let current_work_title = if self.work.is_empty() {
                    "All activities".to_owned()
                } else {
                    person_works
                        .iter()
                        .find(|(w, _)| *w == self.work)
                        .map(|(_, t)| widgets::short_text(t, 30))
                        .unwrap_or_else(|| "All activities".to_owned())
                };
                let max_text_w = (ui.available_width() - 48.0_f32).clamp(90.0_f32, 200.0_f32);
                let galley = egui::WidgetText::from(
                    RichText::new(&current_work_title).size(12.5_f32),
                )
                .into_galley(
                    ui,
                    Some(egui::TextWrapMode::Truncate),
                    max_text_w,
                    egui::FontSelection::Default,
                );
                let dot_space = 11.0_f32;
                let chev_w = 12.0_f32;
                let pad_x = 9.0_f32;
                let pill_w = (pad_x + dot_space + galley.size().x + 6.0_f32 + chev_w + pad_x).ceil();
                let pill_h = 25.0_f32;
                let (rect, resp) = ui.allocate_exact_size(
                    egui::vec2(pill_w, pill_h),
                    egui::Sense::click(),
                );
                let hovered = resp.hovered() || resp.has_focus();
                let fill = if hovered { p.hover } else { p.field };
                let border = if resp.has_focus() {
                    p.accent
                } else if hovered {
                    p.border.lerp_to_gamma(p.muted, 0.45_f32)
                } else {
                    p.border
                };
                let text_col = p.ink_on(p.text, fill);
                let dot_col = if !self.work.is_empty() && dossier.basis_code == "contextual" {
                    p.ink_on(TEAL, fill)
                } else if !self.work.is_empty() {
                    p.ink_on(p.accent, fill)
                } else {
                    p.muted
                };
                ui.painter().rect(
                    rect,
                    7.0_f32,
                    fill,
                    Stroke::new(1.0_f32, border),
                    egui::StrokeKind::Inside,
                );
                ui.painter().circle_filled(
                    egui::pos2(rect.left() + pad_x + 3.0_f32, rect.center().y),
                    2.6_f32,
                    dot_col,
                );
                let gh = galley.size().y;
                ui.painter().galley(
                    egui::pos2(rect.left() + pad_x + dot_space, rect.center().y - gh * 0.5_f32),
                    galley,
                    text_col,
                );
                let chev_rect = egui::Rect::from_center_size(
                    egui::pos2(rect.right() - pad_x - chev_w * 0.5_f32, rect.center().y),
                    egui::vec2(chev_w, chev_w),
                );
                theme::paint_icon(
                    ui.painter(),
                    chev_rect,
                    Icon::ChevronDown,
                    if hovered { p.text } else { p.muted },
                );
                resp.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        ui.is_enabled(),
                        &current_work_title,
                    )
                });
                let btn = resp
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(
                        "Scope this Persona Dossier's radar, contextual shifts, stance, and correspondence to a specific activity or all activities",
                    );
                let popup_w =
                    260.0_f32.min((ui.ctx().content_rect().width() - 24.0_f32).max(160.0_f32));
                egui::Popup::from_toggle_button_response(&btn)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .width(popup_w)
                    .show(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0_f32;
                        ui.label(design::caption("Activity scope", p.muted));
                        design::divider_h(ui);
                        if ui
                            .selectable_label(self.work.is_empty(), "All activities")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(
                                "Show workspace-wide dossier and correspondence across all activities",
                            )
                            .clicked()
                        {
                            *chosen_work = Some(None);
                            ui.close();
                        }
                        if !person_works.is_empty() {
                            design::divider_h(ui);
                        }
                        egui::ScrollArea::vertical()
                            .id_salt(("profile-activity-scope-menu", &pid))
                            .max_height(240.0_f32)
                            .show(ui, |ui| {
                                for (w_id, w_title) in &person_works {
                                    if ui
                                        .selectable_label(
                                            *w_id == self.work,
                                            widgets::short_text(w_title, 44),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text(w_title)
                                        .clicked()
                                    {
                                        *chosen_work = Some(Some(w_id.clone()));
                                        ui.close();
                                    }
                                }
                            });
                    });
            };

            if all_people.len() > 1 && !person_works.is_empty() && ui.available_width() >= 760.0_f32 {
                egui::Sides::new()
                    .height(28.0_f32)
                    .shrink_left()
                    .spacing(8.0_f32)
                    .show(
                        ui,
                        |ui| draw_ensemble_strip(ui, &mut selected),
                        |ui| {
                            draw_scope_menu(ui, &mut chosen_work);
                            ui.label(design::caption("Scope", p.muted));
                        },
                    );
            } else {
                if all_people.len() > 1 {
                    draw_ensemble_strip(ui, &mut selected);
                }
                if !person_works.is_empty() {
                    if all_people.len() > 1 {
                        ui.add_space(3.0_f32);
                    }
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        ui.label(design::caption("Scope", p.muted));
                        draw_scope_menu(ui, &mut chosen_work);
                    });
                }
            }
            ui.add_space(4.0_f32);
        }

        // Resolve whether persona is explicitly stopped on the active scoped work (for sleep guardrail + Wake CTA)
        let (is_stopped_on_work, stopped_review_choice) = active_member_work
            .as_deref()
            .and_then(|work_id| {
                let open_act = self
                    .records("work")
                    .iter()
                    .any(|r| r["body"]["id"] == work_id && r["body"]["phase"] == "open");
                self.records("participation")
                    .iter()
                    .find(|r| r["body"]["work"] == work_id && r["body"]["persona"] == pid)
                    .map(|r| {
                        let stopped = r["body"]["continuation"]["kind"] == "stop";
                        let choice = match dialogs::RecipientState::read(r, open_act) {
                            Some(dialogs::RecipientState::Review(ch)) if stopped => Some(ch),
                            _ => None,
                        };
                        (stopped, choice)
                    })
            })
            .unwrap_or((false, None));
        let display_state_text = if is_stopped_on_work {
            "☾ Stopped · stays asleep".to_owned()
        } else {
            state_text.clone()
        };

        // Auto-compact hero into a sleek ~60px identity ribbon on secondary tabs (e.g. Correspondence)
        let is_secondary_tab = self.profile_view != ProfileView::Overview;
        let expand_id = profile_hero_expanded_id();
        let user_expanded = ui
            .ctx()
            .data(|d| d.get_temp::<bool>(expand_id))
            .unwrap_or(false);
        let show_compact_ribbon = is_secondary_tab && !user_expanded;

        let hero_fill = p
            .panel
            .lerp_to_gamma(color, if dark { 0.08_f32 } else { 0.045_f32 });
        let ink = p.ink_on(color, hero_fill);
        let can_wake = self.dialog.is_none() && !self.busy;

        if show_compact_ribbon {
            let mut expand_clicked = false;
            let ribbon_resp = egui::Frame::new()
                .fill(hero_fill)
                .stroke(egui::Stroke::new(1.0_f32, p.border_for(color)))
                .shadow(p.shadow())
                .inner_margin(egui::Margin::symmetric(12, 7))
                .corner_radius(9)
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    egui::Sides::new()
                        .shrink_left()
                        .height(38.0_f32)
                        .spacing(8.0_f32)
                        .show(
                            ui,
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 7.0_f32;
                                self.persona_avatar(ui, &pid, 34.0_f32);
                                ui.label(design::safe_display_serif(&current, 22.0_f32, p.text))
                                    .on_hover_text(&pid);
                                if epoch > 0 {
                                    info_badge(ui, &format!("E{epoch}"), color, true, None);
                                } else {
                                    info_badge(ui, "E0 · Unborn", p.muted, true, None);
                                }
                                dossier_state_pill(ui, &display_state_text);
                                if let Some(ev) = dossier.live_eval.as_ref() {
                                    if ui.available_width() >= 240.0_f32 {
                                        for (ax, val) in widgets::top_drives(ev, 2) {
                                            info_badge(
                                                ui,
                                                &format!("{} {val:+.2}", axis_watchmaker_code(&ax)),
                                                if val >= 0.0 { TEAL } else { PURPLE },
                                                true,
                                                Some(&format!("{} ({val:+.3})", title(&ax))),
                                            );
                                        }
                                    }
                                }
                            },
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                if theme::ghost_btn(ui, "Expand dossier ▾")
                                    .on_hover_text("Expand full hero dossier and 12-axis compass")
                                    .clicked()
                                {
                                    expand_clicked = true;
                                }
                                if let Some(ref ch) = stopped_review_choice {
                                    if ui
                                        .add_enabled_ui(can_wake, |ui| {
                                            theme::ghost_btn(ui, "Wake on task")
                                        })
                                        .inner
                                        .on_hover_text(
                                            "Review stopped continuation and wake on this task",
                                        )
                                        .clicked()
                                    {
                                        wake_choice = Some(ch.clone());
                                    }
                                }
                                if let Some(work_id) = active_member_work.as_ref() {
                                    let msg_tip = if is_stopped_on_work {
                                        format!(
                                            "Message {current} (inbox only · won't wake a stopped persona)"
                                        )
                                    } else {
                                        format!("Send a direct message to {current}")
                                    };
                                    if theme::tinted_btn(ui, "Message", color)
                                        .on_hover_text(msg_tip)
                                        .clicked()
                                    {
                                        message_work = Some(work_id.clone());
                                    }
                                }
                            },
                        );
                });
            design::specimen_card_chrome(
                ui.painter(),
                ribbon_resp.response.rect,
                9.0_f32,
                Some(ink),
                p,
                dark,
            );
            if expand_clicked {
                ui.ctx().data_mut(|d| d.insert_temp(expand_id, true));
            }
            if let Some(ch) = wake_choice {
                self.review_continuation(ch);
            }
            if let Some(work_id) = message_work {
                self.open_home_message(&work_id, &pid);
            }
            if let Some(work_choice) = chosen_work {
                match work_choice {
                    Some(work_id) => {
                        self.relationships.profile_scope_all = false;
                        self.work = work_id;
                    }
                    None => {
                        self.relationships.profile_scope_all = true;
                        self.work.clear();
                    }
                }
            }
            if let Some(id) = selected {
                self.show_person(&id);
            }
            return false;
        }

        let avail_hero = ui.available_width();
        let compact_hero = avail_hero < 560.0_f32;
        let wide_hero = avail_hero >= 760.0_f32 && dossier.live_eval.is_some();
        let mut collapse_clicked = false;
        let hero_resp = egui::Frame::new()
            .fill(hero_fill)
            .stroke(egui::Stroke::new(1.0_f32, p.border_for(color)))
            .shadow(p.shadow())
            .inner_margin(egui::Margin::symmetric(if compact_hero { 10 } else { 14 }, 6))
            .corner_radius(10)
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_top(|ui| {
                    let right_panel_w = 304.0_f32;
                    let left_w = if wide_hero {
                        (ui.available_width() - right_panel_w - 17.0_f32).max(260.0_f32)
                    } else {
                        ui.available_width()
                    };
                    ui.vertical(|ui| {
                        ui.set_width(left_w);
                        ui.set_max_width(left_w);
                        let sigil_size = if compact_hero { 44.0_f32 } else { 54.0_f32 };
                        let sigil_gap = if compact_hero { 9.0_f32 } else { 12.0_f32 };
                        let text_w = (left_w - sigil_size - sigil_gap).max(140.0_f32);
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = sigil_gap;
                            self.persona_avatar(ui, &pid, sigil_size);
                            ui.vertical(|ui| {
                                ui.set_width(text_w);
                                ui.set_max_width(text_w);
                                ui.spacing_mut().item_spacing.y = 2.0_f32;
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                    ui.add(
                                        egui::Label::new(design::caption(
                                            "Persona dossier",
                                            ink,
                                        ))
                                        .wrap_mode(egui::TextWrapMode::Extend),
                                    );
                                    if epoch > 0 {
                                        info_badge(
                                            ui,
                                            &format!("Epoch {epoch}"),
                                            color,
                                            false,
                                            None,
                                        );
                                    } else {
                                        info_badge(
                                            ui,
                                            "E0 · Unborn",
                                            p.muted,
                                            false,
                                            Some("Lazy-on-invite seat before Epoch 1 birth"),
                                        );
                                    }
                                    let basis_tip = dossier
                                        .eval_work
                                        .as_deref()
                                        .map(|w| self.work_name(w))
                                        .filter(|t| !t.is_empty())
                                        .map(|t| {
                                            format!(
                                                "{} on activity:\n{t}",
                                                dossier.basis_label
                                            )
                                        });
                                    info_badge(
                                        ui,
                                        dossier.basis_label,
                                        if dossier.basis_code == "contextual" {
                                            TEAL
                                        } else {
                                            p.muted
                                        },
                                        false,
                                        basis_tip.as_deref(),
                                    );
                                    dossier_state_pill(ui, &display_state_text);
                                    if is_secondary_tab
                                        && theme::ghost_btn(ui, "Compact ▴").clicked()
                                    {
                                        collapse_clicked = true;
                                    }
                                });
                                ui.add(
                                    egui::Label::new(design::safe_display_serif(
                                        &current,
                                        if compact_hero { 24.0_f32 } else { 30.0_f32 },
                                        p.text,
                                    ))
                                    .truncate(),
                                )
                                .on_hover_text(&pid);
                                // Primary bio: strictly deterministic live Compass Steering Profile
                                // (never retired birth seed prose!)
                                let primary_bio = compose_steering_summary(dossier, epoch);
                                {
                                    let mut job = egui::WidgetText::from(
                                        RichText::new(&primary_bio)
                                            .size(12.5_f32)
                                            .color(p.ink_on(p.text, hero_fill)),
                                    )
                                    .into_layout_job(
                                        ui.style(),
                                        egui::FontSelection::Default,
                                        egui::Align::Min,
                                    );
                                    Arc::make_mut(&mut job).wrap.max_width = text_w;
                                    Arc::make_mut(&mut job).wrap.max_rows = 2;
                                    ui.add(egui::Label::new(job).wrap())
                                        .on_hover_text(&primary_bio);
                                }
                                let trimmed_intent = model_intent.trim();
                                let show_revision_intent = epoch > 1
                                    && !trimmed_intent.is_empty()
                                    && !intent_echoes_seed(trimmed_intent, &seed_text);
                                if show_revision_intent {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(format!(
                                                "Revision intent · {}",
                                                document::excerpt(trimmed_intent, 120)
                                            ))
                                            .size(11.0_f32)
                                            .color(p.muted),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(trimmed_intent);
                                }
                                // Subdued, collapsible Origin Seed provenance (explicitly marked Retired at E1)
                                if !seed_text.is_empty() {
                                    let author = s(&person, "seed_author").trim();
                                    let seed_hdr = if epoch >= 1 {
                                        if author.is_empty() {
                                            "Origin Seed · Retired at E1".to_owned()
                                        } else {
                                            format!("Origin Seed · Retired at E1 (by {author})")
                                        }
                                    } else {
                                        starting_profile_credit(&person)
                                    };
                                    egui::CollapsingHeader::new(
                                        RichText::new(&seed_hdr).size(11.0_f32).color(p.muted),
                                    )
                                    .id_salt(("profile-origin-seed-collapse", &pid))
                                    .default_open(false)
                                    .show(ui, |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(document::excerpt(&seed_text, 280))
                                                    .size(11.5_f32)
                                                    .color(p.muted),
                                            )
                                            .wrap(),
                                        );
                                        if ui
                                            .link(RichText::new("View full Origin archive ↓").small())
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .clicked()
                                        {
                                            show_origin = true;
                                        }
                                    });
                                }
                                if active_member_work.is_some() || !seed_text.is_empty() {
                                    ui.add_space(2.0_f32);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing.x = 7.0_f32;
                                        if let Some(work_id) = active_member_work.as_ref() {
                                            let msg_tip = if is_stopped_on_work {
                                                format!(
                                                    "Inbox only · messages alone won't wake {current} while stopped"
                                                )
                                            } else {
                                                format!("Send a direct message to {current}")
                                            };
                                            if theme::tinted_btn(ui, "Message", color)
                                                .on_hover_text(msg_tip)
                                                .clicked()
                                            {
                                                message_work = Some(work_id.clone());
                                            }
                                            if let Some(ref ch) = stopped_review_choice {
                                                if ui
                                                    .add_enabled_ui(can_wake, |ui| {
                                                        theme::ghost_btn(ui, "Wake on task")
                                                    })
                                                    .inner
                                                    .on_hover_text(format!(
                                                        "Review {current}'s stopped continuation and wake on this task"
                                                    ))
                                                    .clicked()
                                                {
                                                    wake_choice = Some(ch.clone());
                                                }
                                            }
                                            if is_stopped_on_work {
                                                ui.label(
                                                    RichText::new("Inbox only · stays asleep")
                                                        .size(11.0_f32)
                                                        .color(p.muted),
                                                );
                                            }
                                        }
                                        if !seed_text.is_empty()
                                            && ui
                                                .link(RichText::new("Origin archive ↓").small())
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .on_hover_text("Jump to retired Origin & birth seed archive")
                                                .clicked()
                                        {
                                            show_origin = true;
                                        }
                                    });
                                }
                            });
                        });
                    });

                    if wide_hero {
                        ui.add_space(10.0_f32);
                        ui.vertical(|ui| {
                            ui.set_width(right_panel_w);
                            ui.set_max_width(right_panel_w);
                            ui.spacing_mut().item_spacing.y = 2.0_f32;
                            ui.horizontal(|ui| {
                                let pad = ((right_panel_w - 286.0_f32) * 0.5_f32).max(0.0_f32);
                                if pad > 0.0_f32 {
                                    ui.add_space(pad);
                                }
                                paint_hero_mini_compass(
                                    ui,
                                    contract,
                                    dossier.live_eval.as_ref(),
                                    dossier.base_eval.as_ref(),
                                    dossier.epoch1_eval.as_ref(),
                                    dossier.basis_code == "contextual",
                                    color,
                                    p,
                                );
                            });
                            let basis_caption = if dossier.basis_code == "contextual" {
                                "Live Weather · dashed = baseline"
                            } else {
                                "All-Unknown Baseline · x = 0"
                            };
                            ui.horizontal(|ui| {
                                ui.add_space(6.0_f32);
                                ui.label(
                                    RichText::new(basis_caption)
                                        .monospace()
                                        .size(9.5_f32)
                                        .color(p.muted),
                                );
                            });
                            if dossier.basis_code == "contextual" && !dossier.shifts.is_empty() {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0_f32;
                                    for sh in dossier.shifts.iter().take(2) {
                                        let axis_title = title(&sh.axis);
                                        let code = axis_watchmaker_code(&sh.axis);
                                        let mark = if sh.reversed { " ↔" } else { "" };
                                        let label = format!(
                                            "{code} {:+.2}→{:+.2}{mark}",
                                            sh.base, sh.live
                                        );
                                        let tip = format!(
                                            "Baseline → {} shift on {axis_title}:\n\
                                             Baseline {:+.3} → Live {:+.3} (Δ {:+.3}){}",
                                            dossier.basis_label,
                                            sh.base,
                                            sh.live,
                                            sh.delta,
                                            if sh.reversed {
                                                "\nPolarity reversal across 0.0"
                                            } else {
                                                ""
                                            }
                                        );
                                        let tone = if sh.reversed {
                                            p.amber
                                        } else if sh.delta >= 0.0_f64 {
                                            TEAL
                                        } else {
                                            theme::ACCENT
                                        };
                                        info_badge(ui, &label, tone, true, Some(&tip));
                                    }
                                });
                            } else if let Some(ev) = &dossier.live_eval {
                                // Single-row top-2 / lowest-1 steering profile chips (3-char Watchmaker codes)
                                let top2 = widgets::top_drives(ev, 2);
                                let low1 = bottom_drives(ev, 1);
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0_f32;
                                    for (ax, val) in &top2 {
                                        let axis_title = title(ax);
                                        let label =
                                            format!("↑ {} {val:+.2}", axis_watchmaker_code(ax));
                                        let tip = format!(
                                            "Dominant {} drive: {axis_title} ({val:+.3})",
                                            dossier.basis_label
                                        );
                                        info_badge(
                                            ui,
                                            &label,
                                            if *val >= 0.0_f64 { TEAL } else { theme::ACCENT },
                                            true,
                                            Some(&tip),
                                        );
                                    }
                                    for (ax, val) in &low1 {
                                        if top2.iter().any(|(tk, _)| tk == ax) {
                                            continue;
                                        }
                                        let axis_title = title(ax);
                                        let prefix = if *val < 0.0 { "↓" } else { "·" };
                                        let label = format!(
                                            "{prefix} {} {val:+.2}",
                                            axis_watchmaker_code(ax)
                                        );
                                        let tip = format!(
                                            "{} {} pole: {axis_title} ({val:+.3})",
                                            if *val < 0.0 { "Restrained" } else { "Lowest" },
                                            dossier.basis_label
                                        );
                                        info_badge(ui, &label, PURPLE, true, Some(&tip));
                                    }
                                });
                            }
                        });
                    }
                });
            });
        design::specimen_card_chrome(
            ui.painter(),
            hero_resp.response.rect,
            10.0_f32,
            Some(ink),
            p,
            dark,
        );

        if collapse_clicked {
            ui.ctx().data_mut(|d| d.insert_temp(expand_id, false));
        }
        if show_origin {
            let was_overview = self.profile_view == ProfileView::Overview;
            self.profile_view = ProfileView::Overview;
            let frames = if was_overview { 1_u8 } else { 2_u8 };
            ui.data_mut(|d| {
                d.insert_temp(profile_scroll_to_origin_id(), (pid.clone(), frames));
            });
        }
        if let Some(ch) = wake_choice {
            self.review_continuation(ch);
        }
        if let Some(work_id) = message_work {
            self.open_home_message(&work_id, &pid);
        }
        if let Some(work_choice) = chosen_work {
            match work_choice {
                Some(work_id) => {
                    self.relationships.profile_scope_all = false;
                    self.work = work_id;
                }
                None => {
                    self.relationships.profile_scope_all = true;
                    self.work.clear();
                }
            }
        }
        if let Some(id) = selected {
            self.show_person(&id);
        }
        true
    }

    fn apply_highlight_action(&mut self, ctx: &egui::Context, pid: &str, action: HighlightAction) {
        match action {
            HighlightAction::Decision(reference) => {
                self.open_choice_or_record(ctx, reference);
            }
            HighlightAction::Epoch(event_ref) => {
                self.open_generation(ctx, pid.to_owned(), event_ref, None);
            }
            HighlightAction::CharacterLab => {
                self.tool = Some(Tool::Character);
            }
        }
    }

    fn persona_intel(
        &self,
        ui: &Ui,
        person: &Value,
        pid: &str,
        work_scope: &str,
        epoch: u64,
    ) -> Option<Arc<PersonaIntel>> {
        let memo_id = persona_intel_counts_cache_id();
        let generation = self.home_index.generation;
        let decisions_generation = self.decisions_generation;
        let events_len = self.events.len();
        let counts = if let Some(cached) = ui
            .data_mut(|d| {
                d.get_temp_mut_or_default::<PersonaIntelLru<IntelCountsMemo>>(memo_id)
                    .get(&self.root, pid, work_scope)
            })
            .filter(|m| {
                m.generation == generation
                    && m.decisions_generation == decisions_generation
                    && m.events_len == events_len
            }) {
            cached
        } else {
            let mut scoped_count = 0usize;
            let mut total_count = 0usize;
            let mut scoped_latest: Option<&str> = None;
            let mut any_latest: Option<&str> = None;
            for d in &self.character_decisions {
                if d["actor"] == pid {
                    total_count += 1;
                    let inv = d["invocation"].as_str();
                    if inv.is_some() {
                        any_latest = inv;
                    }
                    if work_scope.is_empty() || d["work"] == work_scope {
                        scoped_count += 1;
                        if inv.is_some() {
                            scoped_latest = inv;
                        }
                    }
                }
            }
            let decision_count = if scoped_count > 0 || work_scope.is_empty() {
                scoped_count
            } else {
                total_count
            };
            let latest_invocation = scoped_latest.or(any_latest).unwrap_or_default().to_owned();
            let model_changed_count = self
                .events
                .iter()
                .filter(|e| e["kind"] == "model_changed" && e["actor"] == pid)
                .count();
            let built = IntelCountsMemo {
                generation,
                decisions_generation,
                events_len,
                decision_count,
                latest_invocation,
                model_changed_count,
            };
            ui.data_mut(|d| {
                d.get_temp_mut_or_default::<PersonaIntelLru<IntelCountsMemo>>(memo_id)
                    .put(&self.root, pid, work_scope, built.clone());
            });
            built
        };
        let key = IntelKey {
            root: self.root.clone(),
            persona: pid.to_owned(),
            work: work_scope.to_owned(),
            epoch,
            model_digest: s(person, "model").to_owned(),
            latest_invocation: counts.latest_invocation,
            decision_count: counts.decision_count,
            model_changed_count: counts.model_changed_count,
        };
        let cache_id = persona_intel_cache_id();
        let existing = ui.data_mut(|d| {
            d.get_temp_mut_or_default::<PersonaIntelLru<IntelCache>>(cache_id)
                .get(&self.root, pid, work_scope)
        });
        if let Some(cache) = existing.as_ref().filter(|c| c.key == key) {
            if let Some(ready) = cache.pending.get() {
                return Some(Arc::clone(ready));
            }
            return cache.last.clone();
        }
        let last = existing.and_then(|c| c.pending.get().cloned().or(c.last));
        let mut model_changed_events: Vec<ModelChangedEventMeta> = self
            .events
            .iter()
            .filter(|e| e["kind"] == "model_changed" && e["actor"] == pid)
            .map(|e| {
                let body = &e["body"];
                let seq = e["event"].as_i64().unwrap_or(0);
                let created_utc = e["created_utc"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| time_label(e["created"].as_i64().unwrap_or(0)));
                ModelChangedEventMeta {
                    seq,
                    created_utc,
                    epoch: body["epoch"].as_u64().filter(|&n| n > 0),
                    choice_kind: body["choice"]["kind"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    reason: body["choice"]["reason"]
                        .as_str()
                        .map(str::trim)
                        .unwrap_or_default()
                        .to_owned(),
                    model_digest: body["model"].as_str().map(str::to_owned),
                }
            })
            .collect();
        model_changed_events.sort_by_key(|ev| ev.seq);
        model_changed_events.dedup_by_key(|ev| ev.seq);
        let pending = Arc::new(std::sync::OnceLock::new());
        let slot = Arc::clone(&pending);
        let root = self.root.clone();
        let owner = pid.to_owned();
        let scoped = work_scope.to_owned();
        let ctx = ui.ctx().clone();
        std::thread::spawn(move || {
            let loaded = Arc::new(load_persona_intel(
                &root,
                &owner,
                &scoped,
                model_changed_events,
            ));
            let _ = slot.set(loaded);
            ctx.request_repaint();
        });
        let new_cache = IntelCache {
            key,
            pending,
            last: last.clone(),
        };
        ui.data_mut(|d| {
            d.get_temp_mut_or_default::<PersonaIntelLru<IntelCache>>(cache_id).put(
                &self.root,
                pid,
                work_scope,
                new_cache,
            );
        });
        last
    }

    fn fallback_epochs(&self, pid: &str) -> Vec<EpochEntry> {
        self.events
            .iter()
            .filter(|e| e["kind"] == "model_changed" && e["actor"] == pid)
            .map(|e| {
                let body = &e["body"];
                let epoch = body["epoch"].as_u64().filter(|&n| n > 0);
                let choice_kind = body["choice"]["kind"].as_str().unwrap_or("");
                let kind = if choice_kind == "rollback" {
                    "rollback".to_owned()
                } else if epoch == Some(1) {
                    "initial_activation".to_owned()
                } else {
                    "activation".to_owned()
                };
                let reason = body["choice"]["reason"]
                    .as_str()
                    .map(str::trim)
                    .unwrap_or_default()
                    .to_owned();
                let seq = e["event"].as_i64().unwrap_or(0);
                let created_utc = e["created_utc"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| time_label(e["created"].as_i64().unwrap_or(0)));
                EpochEntry {
                    epoch,
                    kind,
                    reason,
                    event_ref: format!("experience:event-{seq}@1"),
                    created_utc,
                    hidden_units: None,
                    param_count: None,
                    param_delta: None,
                    baseline_l1_delta: None,
                    baseline_reversals: 0,
                    distinct_from_prev: false,
                }
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_v1_highlights(
        &self,
        ui: &mut Ui,
        person: &Value,
        pid: &str,
        epoch: u64,
        color: Color32,
        dossier: &DossierEval,
    ) -> Option<HighlightAction> {
        let work_scope = dossier
            .eval_work
            .as_deref()
            .unwrap_or(self.work.as_str());
        let intel = self.persona_intel(ui, person, pid, work_scope, epoch);
        let character = self.snapshot.characters.get(pid).map(Arc::as_ref);
        let mut action = None;
        ui.push_id(("v1-highlights", pid), |ui| {
            self.render_contextual_shift_card(ui, dossier);
            if let Some(a) = self.render_active_stance_card(
                ui,
                color,
                intel.as_deref(),
                dossier,
            ) {
                action = Some(a);
            }
            if let Some(a) = self.render_architecture_evolution_strip(
                ui,
                pid,
                s(person, "model"),
                epoch,
                color,
                character,
                dossier.live_eval.as_ref(),
                dossier.basis_code,
                &dossier.shifts,
                intel.as_deref(),
            ) {
                action = Some(a);
            }
        });
        action
    }

    fn render_contextual_shift_card(&self, ui: &mut Ui, dossier: &DossierEval) {
        if dossier.basis_code != "contextual" || dossier.shifts.is_empty() {
            return;
        }
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let reversals = dossier.shifts.iter().filter(|sh| sh.reversed).count();
        let accent = if reversals > 0 { p.amber } else { TEAL };
        let card_fill = p
            .panel
            .lerp_to_gamma(accent, if dark { 0.055_f32 } else { 0.04_f32 });
        let accent_ink = p.ink_on(accent, card_fill);
        let contract = fast_contract();

        let resp = egui::Frame::new()
            .fill(card_fill)
            .stroke(Stroke::new(1.0_f32, p.border_for(accent)))
            .shadow(p.shadow())
            .corner_radius(8)
            .inner_margin(egui::Margin {
                left: 15,
                right: 11,
                top: 6,
                bottom: 6,
            })
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 4.0_f32;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                    ui.label(design::caption("Baseline → contextual shift", accent_ink));
                    info_badge(ui, dossier.basis_label, TEAL, false, None);
                    if reversals > 0 {
                        info_badge(
                            ui,
                            &format!(
                                "↔ {}",
                                counted(reversals as u64, "reversal", "reversals")
                            ),
                            p.amber,
                            true,
                            Some("Inclination axes that flipped sign relative to active model baseline"),
                        );
                    }
                    if let Some(w_id) = dossier.eval_work.as_deref() {
                        let w_title = self.work_name(w_id);
                        if !w_title.is_empty() {
                            ui.label(
                                RichText::new(widgets::short_text(&w_title, 34))
                                    .small()
                                    .color(p.muted),
                            )
                            .on_hover_text(&w_title);
                        }
                    }
                });

                let row_w = ui.available_width().max(180.0_f32);
                for sh in dossier.shifts.iter().take(4) {
                    let axis_name = title(&sh.axis);
                    let meaning = contract
                        .outputs
                        .iter()
                        .find(|a| a.id == sh.axis)
                        .map(|a| a.meaning.as_str())
                        .unwrap_or("");
                    let tone = if sh.reversed {
                        p.amber
                    } else if sh.delta >= 0.0_f64 {
                        TEAL
                    } else {
                        theme::ACCENT
                    };
                    let tone_ink = p.ink_on(tone, card_fill);
                    let delta_lbl = if sh.reversed {
                        format!("↔ {:+.2}", sh.delta)
                    } else {
                        format!("{:+.2}", sh.delta)
                    };
                    let tip = format!(
                        "{axis_name}{}\nBaseline: {:+.3} → {}: {:+.3} (Δ {:+.3}){}",
                        if meaning.is_empty() {
                            String::new()
                        } else {
                            format!("\n{meaning}")
                        },
                        sh.base,
                        dossier.basis_label,
                        sh.live,
                        sh.delta,
                        if sh.reversed {
                            "\nPolarity reversal across 0.0"
                        } else {
                            ""
                        }
                    );
                    let row_resp = ui
                        .horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                            let show_endpoints = row_w >= 340.0_f32;
                            let name_w = 98.0_f32.min(row_w * 0.30_f32);
                            let vals_w = if show_endpoints {
                                154.0_f32.min(row_w * 0.46_f32)
                            } else {
                                64.0_f32
                            };
                            let track_w = (row_w - name_w - vals_w - 14.0_f32).max(44.0_f32);
                            ui.allocate_ui_with_layout(
                                egui::vec2(name_w, 18.0_f32),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            design::semibold(axis_name.as_str(), 12.0_f32)
                                                .color(p.text),
                                        )
                                        .truncate(),
                                    );
                                },
                            );
                            let (track_rect, _) = ui.allocate_exact_size(
                                egui::vec2(track_w, 16.0_f32),
                                egui::Sense::hover(),
                            );
                            paint_shift_track(
                                ui.painter(),
                                track_rect,
                                sh.base,
                                sh.live,
                                tone_ink,
                                p,
                            );
                            ui.allocate_ui_with_layout(
                                egui::vec2(vals_w, 18.0_f32),
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0_f32;
                                    ui.add(
                                        egui::Label::new(
                                            design::mono_bold(delta_lbl.as_str(), 10.5_f32)
                                                .color(tone_ink),
                                        )
                                        .wrap_mode(egui::TextWrapMode::Extend)
                                        .selectable(false),
                                    );
                                    if show_endpoints {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(format!(
                                                    "{:+.2}→{:+.2}",
                                                    sh.base, sh.live
                                                ))
                                                .monospace()
                                                .size(10.5_f32)
                                                .color(p.muted),
                                            )
                                            .wrap_mode(egui::TextWrapMode::Extend)
                                            .selectable(false),
                                        );
                                    }
                                },
                            );
                        })
                        .response;
                    row_resp.on_hover_text(tip);
                }
            })
            .response;
        paint_left_accent(ui, resp.rect, accent_ink);
        ui.add_space(4.0_f32);
    }

    fn render_active_stance_card(
        &self,
        ui: &mut Ui,
        color: Color32,
        intel: Option<&PersonaIntel>,
        dossier: &DossierEval,
    ) -> Option<HighlightAction> {
        let stance = intel.and_then(|i| i.stance.as_ref());
        let state = intel.and_then(|i| i.state.as_ref());
        let has_state_poles = state.is_some_and(CharacterStateData::has_poles_or_tensions);

        // Omit the dead placeholder card when no stance or character state poles exist.
        if stance.is_none() && !has_state_poles {
            return None;
        }

        let p = theme::palette(ui);
        let mut action = None;

        let is_contextual = state.is_some_and(|st| st.basis == "contextual");
        let accent = if is_contextual { TEAL } else { color };
        let card_fill = p.panel.lerp_to_gamma(accent, 0.045_f32);
        let accent_ink = p.ink_on(accent, card_fill);

        let resp = egui::Frame::new()
            .fill(card_fill)
            .stroke(Stroke::new(1.0_f32, p.border_for(accent)))
            .shadow(p.shadow())
            .corner_radius(8)
            .inner_margin(egui::Margin {
                left: 16,
                right: 12,
                top: 7,
                bottom: 7,
            })
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());

                // Header row: eyebrow + epoch + basis + activity/time + Decision link
                let decision_is_baseline_with_ctx_shift = state
                    .is_some_and(|st| st.basis == "baseline")
                    && dossier.basis_code == "contextual"
                    && !dossier.shifts.is_empty();
                ui.horizontal_wrapped(|ui| {
                    ui.label(design::caption("Latest decision stance", accent_ink));
                    if let Some(ep) = stance.and_then(|st| st.epoch) {
                        info_badge(ui, &format!("E{ep}"), color, false, None);
                    }
                    if let Some(st) = state.filter(|st| !st.basis.is_empty()) {
                        let (basis_text, basis_col, basis_tip) = if st.basis == "contextual" {
                            (
                                "Contextual turn",
                                TEAL,
                                Some("This decision received a contextual situational appraisal"),
                            )
                        } else if decision_is_baseline_with_ctx_shift {
                            (
                                "Baseline turn",
                                p.muted,
                                Some(
                                    "This final decision ran at active model baseline without a new appraisal; the shift card above shows this activity's latest contextual pre-decision appraisal.",
                                ),
                            )
                        } else {
                            (
                                "Baseline",
                                p.muted,
                                Some("This decision ran at the active model's baseline inclinations"),
                            )
                        };
                        info_badge(ui, basis_text, basis_col, false, basis_tip);
                    }
                    if let Some(st) = stance {
                        if !st.work.is_empty() {
                            let work_title = self.work_name(&st.work);
                            if !work_title.is_empty() {
                                ui.label(
                                    RichText::new(widgets::short_text(&work_title, 34))
                                        .small()
                                        .color(p.muted),
                                )
                                .on_hover_text(&work_title);
                            }
                        }
                        if !st.accepted_utc.is_empty() {
                            ui.label(
                                RichText::new(format!("· {}", st.accepted_utc))
                                    .small()
                                    .color(p.muted),
                            );
                        }
                        let handle = format!("experience:{}@1", st.invocation);
                        if ui
                            .link(RichText::new("Decision ↗").small())
                            .on_hover_text(format!("Inspect decision {handle}"))
                            .clicked()
                        {
                            action = Some(HighlightAction::Decision(handle));
                        }
                    } else {
                        ui.label(
                            RichText::new("No decision stance recorded on latest decision")
                                .small()
                                .color(p.muted),
                        );
                    }
                });
                if decision_is_baseline_with_ctx_shift {
                    ui.add_space(2.0_f32);
                    ui.label(
                        RichText::new(
                            "This turn evaluated at Baseline (see Baseline → Contextual Shift above for the activity's latest contextual appraisal).",
                        )
                        .size(11.0_f32)
                        .color(p.muted),
                    );
                }

                // Clean 2-column labeled grid: Leading / Restrained (max 3 per column)
                let mut leading_items: Vec<(String, Option<f64>, String)> = Vec::new();
                if let Some(st) = stance {
                    for drive in st.leading_drives.iter().take(3) {
                        let val = state.and_then(|cs| {
                            cs.dominant_poles
                                .iter()
                                .find(|(ax, _)| ax.eq_ignore_ascii_case(drive))
                                .map(|(_, v)| *v)
                        });
                        let nice = title(drive);
                        let tip = match val {
                            Some(v) => format!("Leading drive: {nice} ({v:+.3})"),
                            None => format!("Leading drive: {nice}"),
                        };
                        leading_items.push((nice, val, tip));
                    }
                }
                if leading_items.is_empty() {
                    if let Some(cs) = state {
                        for (ax, val) in cs.dominant_poles.iter().take(3) {
                            let nice = title(ax);
                            let tip = format!(
                                "Dominant pole in latest character_state: {nice} ({val:+.3})"
                            );
                            leading_items.push((nice, Some(*val), tip));
                        }
                    }
                }

                let mut restrained_items: Vec<(String, Option<f64>, String)> = Vec::new();
                if let Some(st) = stance {
                    for axis in st.restrained_axes.iter().take(3) {
                        let val = state.and_then(|cs| {
                            cs.restrained_poles
                                .iter()
                                .find(|(ax, _)| ax.eq_ignore_ascii_case(axis))
                                .map(|(_, v)| *v)
                        });
                        let nice = title(axis);
                        let tip = match val {
                            Some(v) => format!("Restrained axis: {nice} ({v:+.3})"),
                            None => format!("Restrained axis: {nice}"),
                        };
                        restrained_items.push((nice, val, tip));
                    }
                }
                if restrained_items.is_empty() {
                    if let Some(cs) = state {
                        for (ax, val) in cs.restrained_poles.iter().take(3) {
                            let nice = title(ax);
                            let tip = format!(
                                "Restrained pole in latest character_state: {nice} ({val:+.3})"
                            );
                            restrained_items.push((nice, Some(*val), tip));
                        }
                    }
                }

                if !leading_items.is_empty() || !restrained_items.is_empty() {
                    ui.add_space(5.0_f32);
                    let teal_ink = p.ink_on(TEAL, card_fill);
                    let coral_ink = p.ink_on(theme::ACCENT, card_fill);
                    let draw_col = |ui: &mut Ui,
                                    heading: &str,
                                    arrow: &str,
                                    col_ink: Color32,
                                    items: &[(String, Option<f64>, String)]| {
                        ui.spacing_mut().item_spacing.y = 3.0_f32;
                        ui.label(design::caption(heading, col_ink));
                        if items.is_empty() {
                            ui.label(RichText::new("—").size(12.0_f32).color(p.muted));
                        } else {
                            for (name, val, tip) in items {
                                let row = ui.scope(|ui| {
                                    egui::Sides::new()
                                        .height(20.0_f32)
                                        .shrink_left()
                                        .spacing(6.0_f32)
                                        .show(
                                            ui,
                                            |ui| {
                                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                                ui.label(
                                                    design::mono_bold(arrow, 11.5_f32)
                                                        .color(col_ink),
                                                );
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(name)
                                                            .size(12.5_f32)
                                                            .color(p.text),
                                                    )
                                                    .truncate(),
                                                );
                                            },
                                            |ui| {
                                                if let Some(v) = val {
                                                    ui.label(
                                                        RichText::new(format!("{v:+.2}"))
                                                            .monospace()
                                                            .size(11.0_f32)
                                                            .color(col_ink),
                                                    );
                                                }
                                            },
                                        );
                                });
                                row.response.on_hover_text(tip.as_str());
                            }
                        }
                    };

                    let grid_avail = ui.available_width();
                    if grid_avail >= 300.0_f32 {
                        let col_gap = 12.0_f32;
                        let col_w = ((grid_avail - col_gap - 1.0_f32) * 0.5_f32)
                            .floor()
                            .max(120.0_f32);
                        let prev_x = ui.spacing().item_spacing.x;
                        let row_count = leading_items.len().max(restrained_items.len()).max(1);
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                            ui.vertical(|ui| {
                                ui.set_width(col_w);
                                ui.set_max_width(col_w);
                                ui.spacing_mut().item_spacing.x = prev_x;
                                draw_col(ui, "Leading", "↑", teal_ink, &leading_items);
                            });
                            design::divider_v(ui, 16.0_f32 + row_count as f32 * 20.0_f32);
                            ui.vertical(|ui| {
                                ui.set_width(col_w);
                                ui.set_max_width(col_w);
                                ui.spacing_mut().item_spacing.x = prev_x;
                                draw_col(ui, "Restrained", "↓", coral_ink, &restrained_items);
                            });
                        });
                    } else {
                        draw_col(ui, "Leading", "↑", teal_ink, &leading_items);
                        ui.add_space(4.0_f32);
                        draw_col(ui, "Restrained", "↓", coral_ink, &restrained_items);
                    }
                }

                // Quiet single-line tension & shift summary (no pill soup)
                if let Some(cs) = state
                    .filter(|cs| !cs.profile_tensions.is_empty() || !cs.recent_shifts.is_empty())
                {
                    let mut bits: Vec<String> = Vec::new();
                    let mut tips: Vec<String> = Vec::new();
                    if let Some(tension) = cs.profile_tensions.first() {
                        let top = title(&tension.top_axis);
                        let bottom = title(&tension.bottom_axis);
                        bits.push(format!(
                            "Tension: {top} vs {bottom} (Δ{:.2})",
                            tension.spread
                        ));
                        tips.push(format!(
                            "Profile tension: {top} {:+.3} vs {bottom} {:+.3} (spread {:.3})",
                            tension.top_value, tension.bottom_value, tension.spread
                        ));
                    }
                    if let Some(shift) = cs.recent_shifts.first() {
                        let name = title(&shift.axis);
                        let mark = if shift.reversed { " ↔" } else { "" };
                        bits.push(format!("Shift: {name} {:+.2}{mark}", shift.delta));
                        tips.push(format!(
                            "Recent shift: {name} now {:+.3} (delta {:+.3}){}",
                            shift.current,
                            shift.delta,
                            if shift.reversed {
                                " — sign reversed from previous decision"
                            } else {
                                ""
                            }
                        ));
                    }
                    if !bits.is_empty() {
                        ui.add_space(5.0_f32);
                        design::divider_h(ui);
                        ui.add_space(4.0_f32);
                        ui.add(
                            egui::Label::new(
                                RichText::new(bits.join("  ·  "))
                                    .size(11.5_f32)
                                    .color(p.muted),
                            )
                            .truncate(),
                        )
                        .on_hover_text(tips.join("\n"));
                    }
                }
            })
            .response;

        paint_left_accent(ui, resp.rect, accent_ink);
        ui.add_space(4.0_f32);
        action
    }

    fn cached_model_arch(
        ui: &Ui,
        pid: &str,
        model_digest: &str,
        ch: &data::Character,
    ) -> CachedModelArch {
        let cache_id = model_arch_cache_id();
        let cached = ui.data_mut(|d| {
            let store = d.get_temp_mut_or_default::<ModelArchCacheStore>(cache_id);
            let pos = store
                .entries
                .iter()
                .position(|((p, dig), _)| p == pid && dig == model_digest)?;
            let entry = store.entries[pos].1.clone();
            if pos + 1 != store.entries.len() {
                if let Some(item) = store.entries.remove(pos) {
                    store.entries.push_back(item);
                }
            }
            Some(entry)
        });
        if let Some(hit) = cached {
            return hit;
        }
        let contract = fast_contract();
        let hidden_units = ch.model.hidden_units;
        let mut param_count = 0usize;
        let mut pos_direct = 0usize;
        let mut neg_direct = 0usize;
        for param in &ch.model.parameters {
            if param.value != 0.0_f64 {
                param_count += 1;
                if param.tensor == Tensor::Direct {
                    if param.value > 0.0_f64 {
                        pos_direct += 1;
                    } else if param.value < 0.0_f64 {
                        neg_direct += 1;
                    }
                }
            }
        }
        let connections = ch.model.appraisal_connections(contract).ok();
        let mut vad_coupled = Vec::new();
        let mut vad_mask = [false; 3];
        for (idx, axis) in ["valence", "arousal", "dominance"].into_iter().enumerate() {
            let count = connections
                .as_ref()
                .and_then(|map| map.get(axis))
                .map(BTreeSet::len)
                .unwrap_or(0);
            if count > 0 {
                vad_mask[idx] = true;
                vad_coupled.push((axis, count));
            }
        }
        let built = CachedModelArch {
            hidden_units,
            param_count,
            pos_direct,
            neg_direct,
            vad_coupled,
            vad_mask,
        };
        ui.data_mut(|d| {
            let store = d.get_temp_mut_or_default::<ModelArchCacheStore>(cache_id);
            if let Some(pos) = store
                .entries
                .iter()
                .position(|((p, dig), _)| p == pid && dig == model_digest)
            {
                store.entries.remove(pos);
            }
            while store.entries.len() >= MODEL_ARCH_CACHE_MAX {
                store.entries.pop_front();
            }
            store
                .entries
                .push_back(((pid.to_owned(), model_digest.to_owned()), built.clone()));
        });
        built
    }

    #[allow(clippy::too_many_arguments)]
    fn render_architecture_evolution_strip(
        &self,
        ui: &mut Ui,
        pid: &str,
        model_digest: &str,
        epoch: u64,
        color: Color32,
        character: Option<&data::Character>,
        live_eval: Option<&ai_personas::persona_model::Evaluation>,
        basis_code: &str,
        live_shifts: &[ContextualShiftAxis],
        intel: Option<&PersonaIntel>,
    ) -> Option<HighlightAction> {
        let p = theme::palette(ui);
        let fallback;
        let epochs: &[EpochEntry] = match intel {
            Some(i) => &i.epochs,
            None => {
                fallback = self.fallback_epochs(pid);
                &fallback
            }
        };
        let timeline: &[DecisionShiftPoint] = intel
            .map(|i| i.shift_timeline.as_slice())
            .unwrap_or(&[]);
        let total_reversals: usize = timeline.iter().map(|pt| pt.reversal_count).sum();
        let ctx_turns: usize = timeline
            .iter()
            .filter(|pt| pt.basis == "contextual")
            .count();

        let mut action = None;
        egui::Frame::new()
            .fill(p.field)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(8)
            .inner_margin(egui::Margin::symmetric(12, 6))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());

                // Row 1: Eyebrow + humanized Architecture summary + Live VAD + Epoch count
                ui.horizontal_wrapped(|ui| {
                    ui.label(design::caption(
                        "Character architecture & evolution",
                        p.muted,
                    ));

                    if let Some(ch) = character {
                        let arch = Self::cached_model_arch(ui, pid, model_digest, ch);
                        let hidden_units = arch.hidden_units;
                        let param_count = arch.param_count;
                        let wires_txt = counted(param_count as u64, "active wire", "active wires");
                        let spec = if hidden_units == 0 {
                            if arch.vad_coupled.is_empty() {
                                format!("Direct 18→12 Compass · {wires_txt}")
                            } else {
                                format!("Direct 18→12 Compass · {wires_txt} · VAD wired")
                            }
                        } else {
                            let hidden_txt =
                                counted(hidden_units as u64, "hidden unit", "hidden units");
                            if arch.vad_coupled.is_empty() {
                                format!("Layered 18→{hidden_units}→12 Compass ({hidden_txt}) · {wires_txt}")
                            } else {
                                format!("Layered 18→{hidden_units}→12 Compass · {wires_txt} · VAD wired")
                            }
                        };
                        let spec_color = if hidden_units > 0 && !arch.vad_coupled.is_empty() {
                            theme::BLUE
                        } else {
                            p.muted
                        };
                        info_badge(ui, &spec, spec_color, false, None).on_hover_ui(|ui| {
                            let vad_tag = if arch.vad_coupled.len() == 3 {
                                "VAD".to_owned()
                            } else if !arch.vad_coupled.is_empty() {
                                let letters: String = arch
                                    .vad_coupled
                                    .iter()
                                    .filter_map(|(ax, _)| {
                                        ax.chars().next().map(|c| c.to_ascii_uppercase())
                                    })
                                    .collect();
                                format!("VAD {letters}")
                            } else {
                                "VAD uncoupled".to_owned()
                            };
                            let vad_detail = if arch.vad_coupled.is_empty() {
                                "None coupled to outputs".to_owned()
                            } else {
                                arch.vad_coupled
                                    .iter()
                                    .map(|(ax, n)| {
                                        format!(
                                            "{} ({})",
                                            title(ax),
                                            counted(*n as u64, "output", "outputs")
                                        )
                                    })
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            };
                            ui.label(format!(
                                "H{hidden_units} · {} · {vad_tag}",
                                counted(param_count as u64, "param", "params")
                            ));
                            ui.weak(format!(
                                "Hidden units: {hidden_units} (ReLU)\n\
                                 Active parameters: {param_count} ({} excitatory / {} inhibitory direct)\n\
                                 VAD affect coupling: {vad_detail}",
                                arch.pos_direct, arch.neg_direct
                            ));
                        });

                        // Optional live modeled VAD affect readout (from live contextual eval or stored state)
                        let live_vad: Vec<(&'static str, f64, bool)> = if basis_code == "contextual"
                        {
                            live_eval
                                .map(|ev| {
                                    [
                                        (0usize, "V", "valence"),
                                        (1usize, "A", "arousal"),
                                        (2usize, "D", "dominance"),
                                    ]
                                    .into_iter()
                                    .filter_map(|(idx, short, key)| {
                                        let val = ev
                                            .appraisal
                                            .features
                                            .get(key)
                                            .and_then(|f| f.value)
                                            .filter(|v| v.is_finite())?;
                                        Some((short, val, arch.vad_mask[idx]))
                                    })
                                    .collect()
                                })
                                .unwrap_or_default()
                        } else {
                            Vec::new()
                        };
                        let vad_values: Vec<(&'static str, f64, bool)> = if !live_vad.is_empty() {
                            live_vad
                        } else {
                            intel
                                .and_then(|i| i.state.as_ref())
                                .map(|st| {
                                    st.modeled_affect
                                        .iter()
                                        .filter_map(|(axis, val, coupled)| {
                                            let short = match axis.as_str() {
                                                "valence" => "V",
                                                "arousal" => "A",
                                                "dominance" => "D",
                                                _ => return None,
                                            };
                                            Some((short, *val, *coupled))
                                        })
                                        .collect()
                                })
                                .unwrap_or_default()
                        };
                        if !vad_values.is_empty() {
                            let readout = vad_values
                                .iter()
                                .map(|(short, v, _)| format!("{short} {v:+.2}"))
                                .collect::<Vec<_>>()
                                .join(" · ");
                            info_badge(ui, &readout, PURPLE, true, None).on_hover_ui(|ui| {
                                ui.label("Modeled affect (VAD)");
                                for (short, v, coupled) in &vad_values {
                                    let full = match *short {
                                        "V" => "Valence",
                                        "A" => "Arousal",
                                        _ => "Dominance",
                                    };
                                    if *coupled {
                                        ui.weak(format!("{full}: {v:+.3} (network-coupled)"));
                                    } else {
                                        ui.weak(format!("{full}: {v:+.3}"));
                                    }
                                }
                            });
                        }

                        let epoch_total = epochs.len().max(epoch as usize);
                        if epoch_total > 0 {
                            info_badge(
                                ui,
                                &counted(epoch_total as u64, "epoch", "epochs"),
                                color,
                                false,
                                None,
                            );
                        }
                    } else if epoch > 0 {
                        if let Some(last_ep) = epochs.last() {
                            if let (Some(h), Some(params)) =
                                (last_ep.hidden_units, last_ep.param_count)
                            {
                                let wires_txt =
                                    counted(params as u64, "active wire", "active wires");
                                let label = if h == 0 {
                                    format!("Direct 18→12 Compass · {wires_txt}")
                                } else {
                                    format!("Layered 18→{h}→12 Compass · {wires_txt}")
                                };
                                info_badge(ui, &label, p.muted, false, None);
                            }
                        }
                        info_badge(
                            ui,
                            &counted(epochs.len().max(epoch as usize) as u64, "epoch", "epochs"),
                            color,
                            false,
                            None,
                        );
                    } else {
                        info_badge(ui, "Pending activation", p.muted, false, None);
                        ui.label(
                            RichText::new("Awaiting initial numerical character package.")
                                .small()
                                .color(p.muted),
                        );
                    }

                    if total_reversals > 0 {
                        info_badge(
                            ui,
                            &format!(
                                "↔ {}",
                                counted(total_reversals as u64, "reversal", "reversals")
                            ),
                            p.amber,
                            true,
                            None,
                        )
                        .on_hover_ui(|ui| {
                            ui.label(format!(
                                "{total_reversals} baseline→contextual polarity reversals across the latest {} recorded decisions",
                                timeline.len()
                            ));
                        });
                    }
                    if ctx_turns > 0 {
                        info_badge(
                            ui,
                            &format!("{ctx_turns}/{} ctx", timeline.len()),
                            TEAL,
                            true,
                            None,
                        )
                        .on_hover_ui(|ui| {
                            ui.label(format!(
                                "{ctx_turns} of the latest {} accepted decisions received contextual situational appraisals",
                                timeline.len()
                            ));
                        });
                    }
                });

                // Two-Heartbeats Telemetry Bands (fills card cleanly with Heartbeat 1 Daily Craft + Heartbeat 2 Tested Wisdom)
                if live_eval.is_some() || character.is_some() {
                    let vad_mask = character
                        .map(|ch| Self::cached_model_arch(ui, pid, model_digest, ch).vad_mask)
                        .unwrap_or([false, false, false]);
                    let vad_reading: [(&'static str, Option<f64>, bool); 3] = [
                        ("Valence", "valence", 0usize),
                        ("Arousal", "arousal", 1usize),
                        ("Dominance", "dominance", 2usize),
                    ]
                    .map(|(lbl, key, idx)| {
                        let val = if basis_code == "contextual" {
                            live_eval
                                .and_then(|ev| ev.appraisal.features.get(key))
                                .and_then(|f| f.value)
                                .filter(|v| v.is_finite())
                        } else {
                            None
                        }
                        .or_else(|| {
                            intel.and_then(|i| i.state.as_ref()).and_then(|st| {
                                st.modeled_affect
                                    .iter()
                                    .find(|(ax, _, _)| ax == key)
                                    .map(|(_, v, _)| *v)
                            })
                        });
                        (lbl, val, vad_mask[idx])
                    });

                    ui.add_space(4.0_f32);
                    design::divider_h(ui);
                    ui.add_space(4.0_f32);

                    // Heartbeat 1 — Daily Craft: Bipolar Compass Bars + Modeled Affect (VAD)
                    let hb_w = ui.available_width().max(200.0_f32);
                    let two_col_hb = hb_w >= 340.0_f32 && live_eval.is_some();
                    let paint_bipolar_bars = |ui: &mut Ui, ev: &ai_personas::persona_model::Evaluation| {
                        ui.label(
                            RichText::new("HEARTBEAT 1 · DAILY CRAFT COMPASS")
                                .monospace()
                                .size(9.5_f32)
                                .color(p.muted),
                        );
                        ui.add_space(2.0_f32);
                        let mut poles = widgets::top_drives(ev, 2);
                        for (lk, lv) in bottom_drives(ev, 2) {
                            if !poles.iter().any(|(k, _)| k == &lk) {
                                poles.push((lk, lv));
                            }
                        }
                        for (ax, val) in poles.iter().take(4) {
                            let is_pos = *val >= 0.0;
                            let bar_col = if is_pos { p.ink(TEAL) } else { p.ink(PURPLE) };
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                ui.allocate_ui_with_layout(
                                    egui::vec2(76.0_f32, 15.0_f32),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(title(ax))
                                                    .size(11.0_f32)
                                                    .color(p.text),
                                            )
                                            .truncate(),
                                        );
                                    },
                                );
                                let track_w = (ui.available_width() - 44.0_f32).max(40.0_f32);
                                let (tr, _) = ui.allocate_exact_size(
                                    egui::vec2(track_w, 12.0_f32),
                                    egui::Sense::hover(),
                                );
                                let cy = tr.center().y;
                                let mid_x = tr.center().x;
                                let groove = egui::Rect::from_min_max(
                                    egui::pos2(tr.left(), cy - 2.2_f32),
                                    egui::pos2(tr.right(), cy + 2.2_f32),
                                );
                                ui.painter().rect_filled(groove, 2.0_f32, p.plinth);
                                ui.painter().line_segment(
                                    [egui::pos2(mid_x, cy - 4.5_f32), egui::pos2(mid_x, cy + 4.5_f32)],
                                    Stroke::new(
                                        0.85_f32,
                                        if p.dark {
                                            Color32::from_rgb(206, 172, 108)
                                        } else {
                                            p.ink(p.amber)
                                        },
                                    ),
                                );
                                let frac = (*val as f32).clamp(-1.0_f32, 1.0_f32);
                                let x_end = mid_x + frac * (tr.width() * 0.5_f32);
                                let fill_r = egui::Rect::from_min_max(
                                    egui::pos2(mid_x.min(x_end), cy - 2.4_f32),
                                    egui::pos2(mid_x.max(x_end), cy + 2.4_f32),
                                );
                                ui.painter().rect_filled(fill_r, 2.0_f32, bar_col);
                                ui.label(
                                    RichText::new(format!("{val:+.2}"))
                                        .monospace()
                                        .size(10.5_f32)
                                        .color(bar_col),
                                );
                            });
                        }
                    };
                    let paint_vad_panel = |ui: &mut Ui| {
                        ui.label(
                            RichText::new("MODELED AFFECT (VAD)")
                                .monospace()
                                .size(9.5_f32)
                                .color(p.muted),
                        );
                        ui.add_space(2.0_f32);
                        for (lbl, val_opt, wired) in &vad_reading {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                ui.allocate_ui_with_layout(
                                    egui::vec2(62.0_f32, 15.0_f32),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(*lbl)
                                                .size(11.0_f32)
                                                .color(if *wired { p.text } else { p.muted }),
                                        );
                                    },
                                );
                                if let Some(v) = val_opt {
                                    let col = p.ink(PURPLE);
                                    let track_w = (ui.available_width() - 42.0_f32).max(28.0_f32);
                                    let (tr, _) = ui.allocate_exact_size(
                                        egui::vec2(track_w, 12.0_f32),
                                        egui::Sense::hover(),
                                    );
                                    let cy = tr.center().y;
                                    let mid_x = tr.center().x;
                                    ui.painter().rect_filled(
                                        egui::Rect::from_min_max(
                                            egui::pos2(tr.left(), cy - 2.0_f32),
                                            egui::pos2(tr.right(), cy + 2.0_f32),
                                        ),
                                        2.0_f32,
                                        p.plinth,
                                    );
                                    let x_end = mid_x
                                        + (*v as f32).clamp(-1.0_f32, 1.0_f32) * (tr.width() * 0.5_f32);
                                    ui.painter().rect_filled(
                                        egui::Rect::from_min_max(
                                            egui::pos2(mid_x.min(x_end), cy - 2.2_f32),
                                            egui::pos2(mid_x.max(x_end), cy + 2.2_f32),
                                        ),
                                        2.0_f32,
                                        col,
                                    );
                                    ui.label(
                                        RichText::new(format!("{v:+.2}"))
                                            .monospace()
                                            .size(10.0_f32)
                                            .color(col),
                                    );
                                } else {
                                    let tag = if *wired {
                                        "unknown · k=0 (wired)"
                                    } else {
                                        "unknown · k=0"
                                    };
                                    ui.label(
                                        RichText::new(tag)
                                            .monospace()
                                            .size(10.0_f32)
                                            .color(p.muted),
                                    );
                                }
                            });
                        }
                    };
                    if two_col_hb {
                        let gap = 12.0_f32;
                        let left_hb = ((hb_w - gap) * 0.56_f32).floor().max(160.0_f32);
                        let right_hb = (hb_w - gap - left_hb).floor().max(130.0_f32);
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            ui.vertical(|ui| {
                                ui.set_width(left_hb);
                                ui.set_max_width(left_hb);
                                if let Some(ev) = live_eval {
                                    paint_bipolar_bars(ui, ev);
                                }
                            });
                            ui.vertical(|ui| {
                                ui.set_width(right_hb);
                                ui.set_max_width(right_hb);
                                paint_vad_panel(ui);
                            });
                        });
                    } else {
                        if let Some(ev) = live_eval {
                            paint_bipolar_bars(ui, ev);
                            ui.add_space(5.0_f32);
                        }
                        paint_vad_panel(ui);
                    }

                    // Heartbeat 2 — Tested Wisdom: Weight Digest ≠ Wrapper Proof & Lineage
                    ui.add_space(4.0_f32);
                    design::divider_h(ui);
                    ui.add_space(3.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                        ui.label(
                            RichText::new("HEARTBEAT 2 · TESTED WISDOM")
                                .monospace()
                                .size(9.5_f32)
                                .color(p.muted),
                        );
                        if let Some(ch) = character {
                            let num_short = ch.numerical.get(..10).unwrap_or(ch.numerical.as_str());
                            if !num_short.is_empty() {
                                let distinct = !model_digest.is_empty() && ch.numerical != model_digest;
                                let digest_lbl = if distinct {
                                    format!("Weight Digest {num_short}… ≠ Wrapper")
                                } else {
                                    format!("Weight Digest {num_short}…")
                                };
                                info_badge(
                                    ui,
                                    &digest_lbl,
                                    if distinct { TEAL } else { p.muted },
                                    true,
                                    Some(&format!(
                                        "Pure numerical Weight Digest: {}\nModel Wrapper: {}",
                                        ch.numerical, model_digest
                                    )),
                                );
                            }
                        }
                        if epochs.len() <= 1 && ctx_turns == 0 {
                            info_badge(
                                ui,
                                "Healthy Exit · Steady Baseline",
                                color,
                                false,
                                Some("No unproved character edits · active numerical model stands at Epoch 1"),
                            );
                        }
                    });
                }

                // Row 2: Keep full two-track ribbon when >= 2 epochs or >= 1 contextual shift exists;
                // otherwise render a crisp compact Steady Baseline summary + Character Lab link.
                if epochs.len() >= 2 || ctx_turns >= 1 {
                    ui.add_space(3.0_f32);
                    paint_epoch_polarity_timeline_ribbon(
                        ui,
                        epochs,
                        timeline,
                        live_shifts,
                        epoch,
                        color,
                        &mut action,
                    );
                } else if !epochs.is_empty() || !timeline.is_empty() || epoch > 0 {
                    ui.add_space(3.0_f32);
                    let ep_num = epochs
                        .first()
                        .and_then(|e| e.epoch)
                        .unwrap_or(epoch.max(1));
                    let ep_kind = if ep_num <= 1 { " (initial)" } else { "" };
                    let summary = format!(
                        "Epoch {ep_num}{ep_kind} · {} · 0 contextual shifts",
                        counted(timeline.len() as u64, "baseline turn", "baseline turns"),
                    );
                    let paint_left = |ui: &mut Ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&summary)
                                    .size(11.5_f32)
                                    .color(p.muted),
                            )
                            .wrap(),
                        );
                    };
                    if ui.available_width() >= 400.0_f32 {
                        egui::Sides::new()
                            .shrink_left()
                            .height(20.0_f32)
                            .spacing(8.0_f32)
                            .show(
                                ui,
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                    paint_left(ui);
                                },
                                |ui| {
                                    if ui
                                        .link(RichText::new("Open Character Lab →").size(12.0_f32))
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text(
                                            "Inspect traits, trials, and model weights in Character Lab",
                                        )
                                        .clicked()
                                    {
                                        action = Some(HighlightAction::CharacterLab);
                                    }
                                },
                            );
                    } else {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                            paint_left(ui);
                            if ui
                                .link(RichText::new("Open Character Lab →").size(12.0_f32))
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(
                                    "Inspect traits, trials, and model weights in Character Lab",
                                )
                                .clicked()
                            {
                                action = Some(HighlightAction::CharacterLab);
                            }
                        });
                    }
                }
            });

        ui.add_space(4.0_f32);
        action
    }

    fn profile_origin(&mut self, ui: &mut Ui, person: &Value) {
        let p = theme::palette(ui);
        let id = s(person, "id");
        let color = self.color(id);
        let credit = starting_profile_credit(person);
        let seed = s(person, "seed").trim();
        let seed_retired = person["epoch"].as_u64().unwrap_or(0) >= 1;
        let baseline_eval = self
            .snapshot
            .characters
            .get(id)
            .map(|c| c.baseline.clone());
        let mut open_lab = false;
        let scroll_id = profile_scroll_to_origin_id();
        let scroll_to_origin = ui.data_mut(|d| match d.get_temp::<(String, u8)>(scroll_id) {
            Some((target_pid, n)) if target_pid == id && n > 0 => {
                let next = n - 1;
                if next == 0 {
                    d.remove_temp::<(String, u8)>(scroll_id);
                } else {
                    d.insert_temp(scroll_id, (target_pid, next));
                }
                true
            }
            Some(_) => {
                d.remove_temp::<(String, u8)>(scroll_id);
                false
            }
            None => false,
        });

        let resp = egui::Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0_f32, p.border))
            .shadow(p.shadow())
            .corner_radius(8)
            .inner_margin(egui::Margin::symmetric(16, 14))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                let mut draw_identity = |ui: &mut Ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0_f32;
                        design::quiet_section_label(
                            ui,
                            if seed_retired {
                                "Origin Seed · Retired at E1"
                            } else {
                                "Origin & founding birth seed"
                            },
                        );
                        ui.label(RichText::new(&credit).size(11.5_f32).color(p.muted));
                    });
                    if seed_retired && !seed.is_empty() {
                        ui.add_space(3.0_f32);
                        ui.label(
                            RichText::new(
                                "Historical founding seed used only to bootstrap Epoch 1; retired at Epoch 1 to historical origin provenance.",
                            )
                            .size(11.5_f32)
                            .color(p.muted),
                        );
                    }
                    ui.add_space(6.0_f32);
                    if seed.is_empty() {
                        ui.label(
                            RichText::new("No starting profile description recorded.")
                                .size(theme::SMALL_TEXT)
                                .color(p.muted),
                        );
                    } else {
                        document::markdown(ui, seed);
                    }
                    if let Some(ev) = baseline_eval.as_ref() {
                        let drives = widgets::top_drives(ev, 3);
                        if !drives.is_empty() {
                            ui.add_space(8.0_f32);
                            ui.label(design::caption("Top baseline drives", p.muted));
                            ui.add_space(2.0_f32);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 4.0_f32);
                                for (ax, val) in drives {
                                    let axis_title = title(&ax);
                                    let tone = if val >= 0.0_f64 { TEAL } else { theme::ACCENT };
                                    design::pill_tag(
                                        ui,
                                        &format!("{axis_title} {val:+.2}"),
                                        tone,
                                        true,
                                        false,
                                    )
                                    .on_hover_text(format!(
                                        "Baseline inclination: {axis_title} ({val:+.3})"
                                    ));
                                }
                            });
                        }
                    }
                    ui.add_space(10.0_f32);
                    if theme::tinted_btn(ui, "Open Character Lab →", color).clicked() {
                        open_lab = true;
                    }
                };

                if let Some(eval) = baseline_eval
                    .as_ref()
                    .filter(|ev| ev.outputs.len() >= 3)
                {
                    let avail = ui.available_width();
                    if avail > 720.0_f32 {
                        let gap = 16.0_f32;
                        let right_w = (avail * 0.44_f32).floor().clamp(280.0_f32, 400.0_f32);
                        let left_w = (avail - gap - right_w).max(260.0_f32);
                        let prev_x = ui.spacing().item_spacing.x;
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            ui.vertical(|ui| {
                                ui.set_width(left_w);
                                ui.set_max_width(left_w);
                                ui.spacing_mut().item_spacing.x = prev_x;
                                draw_identity(ui);
                            });
                            ui.vertical(|ui| {
                                ui.set_width(right_w);
                                ui.set_max_width(right_w);
                                ui.spacing_mut().item_spacing.x = prev_x;
                                signature(ui, eval, color);
                            });
                        });
                    } else {
                        draw_identity(ui);
                        ui.add_space(12.0_f32);
                        signature(ui, eval, color);
                    }
                } else {
                    draw_identity(ui);
                }
            })
            .response;
        design::specimen_card_chrome(ui.painter(), resp.rect, 8.0_f32, Some(color), p, p.dark);
        if scroll_to_origin {
            resp.scroll_to_me(Some(egui::Align::TOP));
            ui.ctx().request_repaint();
        }
        if open_lab {
            self.tool = Some(Tool::Character);
        }
    }
}

fn dossier_state_pill(ui: &mut Ui, state_text: &str) {
    let text = state_text.trim();
    if text.is_empty() {
        return;
    }
    let p = theme::palette(ui);
    let lower = text.to_ascii_lowercase();
    let (tint, with_dot) = if lower.contains("thinking")
        || lower.contains("running")
        || lower.contains("model call")
        || lower.contains("tool")
        || lower.contains("dispatched")
        || lower.contains("streaming")
        || lower.contains("ready to continue")
        || lower == "participating"
    {
        (TEAL, true)
    } else if lower.contains("paused") {
        (p.amber, true)
    } else if lower.contains("wait")
        || lower.contains("cancel")
        || lower.contains("busy")
        || lower.contains("recovery")
        || lower.contains("scheduling")
    {
        (theme::ACCENT, true)
    } else if lower.contains("resume") || lower.contains("invited") {
        (PURPLE, true)
    } else {
        (p.muted, false)
    };
    design::pill_tag(ui, text, tint, false, with_dot);
}

/// Painted Persona Epoch & Polarity-Shift Timeline Ribbon showing chronological
/// model evolution (`E1 -> E2 -> ...`) synchronized above recorded baseline-vs-contextual
/// decision shift & polarity-reversal beacons.
fn paint_epoch_polarity_timeline_ribbon(
    ui: &mut Ui,
    epochs: &[EpochEntry],
    timeline: &[DecisionShiftPoint],
    live_shifts: &[ContextualShiftAxis],
    active_epoch: u64,
    color: Color32,
    action: &mut Option<HighlightAction>,
) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;

    let plate_fill = p.plinth;
    let dial_well = p.field;
    let person_ink = p.ink_on(color, plate_fill);
    let teal_ink = p.ink_on(TEAL, plate_fill);
    let gold_ink = p.ink_on(p.amber, plate_fill);
    let purple_ink = p.ink_on(PURPLE, plate_fill);
    let accent_ink = p.ink_on(theme::ACCENT, plate_fill);
    let plate_border = if dark {
        p.border.gamma_multiply(0.85_f32)
    } else {
        p.border.lerp_to_gamma(p.muted, 0.24_f32)
    };

    // Visible epochs (cap at 6 cleanly: E1 + latest 5 if longer)
    let shown_epochs: Vec<&EpochEntry> = if epochs.len() > 6 {
        std::iter::once(&epochs[0])
            .chain(epochs[epochs.len() - 5..].iter())
            .collect()
    } else {
        epochs.iter().collect()
    };

    egui::Frame::new()
        .fill(plate_fill)
        .stroke(Stroke::new(1.0_f32, plate_border))
        .corner_radius(7)
        .inner_margin(egui::Margin::symmetric(8, 4))
        .show(ui, |ui| {
            let inner_w = (ui.available_width() - 2.0_f32).max(160.0_f32);
            let (rect, resp) =
                ui.allocate_exact_size(egui::vec2(inner_w, 60.0_f32), egui::Sense::click());
            let painter = ui.painter_at(rect);

            let x_start = rect.left() + 50.0_f32;
            let x_end = (rect.right() - 8.0_f32).max(x_start + 36.0_f32);
            let y_ep = rect.top() + 18.0_f32;
            let y_base = rect.bottom() - 8.5_f32;

            // Left track captions
            painter.text(
                egui::pos2(rect.left() + 2.0_f32, y_ep),
                egui::Align2::LEFT_CENTER,
                "EPOCH",
                FontId::monospace(10.0_f32),
                p.muted,
            );
            painter.text(
                egui::pos2(rect.left() + 2.0_f32, y_base - 3.5_f32),
                egui::Align2::LEFT_CENTER,
                "SHIFTS",
                FontId::monospace(10.0_f32),
                p.muted,
            );

            // Subtle divider between Epoch track and Decision Shift track
            let y_mid = rect.top() + 33.5_f32;
            painter.line_segment(
                [egui::pos2(x_start, y_mid), egui::pos2(x_end, y_mid)],
                Stroke::new(0.6_f32, p.border.gamma_multiply(0.45_f32)),
            );

            // Compute Epoch node positions with generous side padding for centered E{n} labels
            let ep_count = shown_epochs.len();
            let ep_left = (x_start + 18.0_f32).min(x_end - 8.0_f32);
            let ep_right = (x_end - 22.0_f32).max(ep_left + 12.0_f32);
            let epoch_positions: Vec<(f32, &EpochEntry)> = shown_epochs
                .iter()
                .enumerate()
                .map(|(i, &ep)| {
                    let x = if ep_count <= 1 {
                        ep_left
                    } else {
                        egui::lerp(ep_left..=ep_right, i as f32 / (ep_count - 1) as f32)
                    };
                    (x, ep)
                })
                .collect();
            let ep_spacing = if ep_count > 1 {
                (ep_right - ep_left) / (ep_count - 1) as f32
            } else {
                x_end - x_start
            };

            // Compute Decision beacon positions
            let k = timeline.len();
            let decision_positions: Vec<(f32, f32, &DecisionShiftPoint)> = timeline
                .iter()
                .enumerate()
                .map(|(i, pt)| {
                    let x = if k <= 1 {
                        (x_start + x_end) * 0.5_f32
                    } else {
                        egui::lerp(
                            (x_start + 8.0_f32)..=(x_end - 8.0_f32),
                            i as f32 / (k - 1) as f32,
                        )
                    };
                    let stem_h = if pt.max_abs_delta >= 0.01_f64 {
                        4.5_f32
                            + 10.5_f32
                                * ((pt.max_abs_delta as f32) / 1.5_f32).clamp(0.0_f32, 1.0_f32)
                    } else {
                        0.0_f32
                    };
                    (x, y_base - stem_h, pt)
                })
                .collect();

            // Midpoint-partitioned hit-testing for Epoch nodes (zero overlap!), then Decision beacons
            let hit_epoch = |pos: egui::Pos2| -> Option<usize> {
                if pos.y > y_mid + 1.0_f32 || epoch_positions.is_empty() {
                    return None;
                }
                if pos.x < x_start - 4.0_f32 || pos.x > x_end + 4.0_f32 {
                    return None;
                }
                for (i, &(x, _)) in epoch_positions.iter().enumerate() {
                    let left_bound = if i == 0 {
                        x_start - 4.0_f32
                    } else {
                        (epoch_positions[i - 1].0 + x) * 0.5_f32
                    };
                    let right_bound = if i + 1 == epoch_positions.len() {
                        x_end + 4.0_f32
                    } else {
                        (x + epoch_positions[i + 1].0) * 0.5_f32
                    };
                    if pos.x >= left_bound && pos.x <= right_bound {
                        return Some(i);
                    }
                }
                None
            };
            let hit_decision = |pos: egui::Pos2| -> Option<usize> {
                if pos.y < y_mid - 1.0_f32 || decision_positions.is_empty() {
                    return None;
                }
                let mut best: Option<(usize, f32)> = None;
                for (i, &(x, _, _)) in decision_positions.iter().enumerate() {
                    let dx = (pos.x - x).abs();
                    if dx <= 12.0_f32 && best.is_none_or(|(_, bd)| dx < bd) {
                        best = Some((i, dx));
                    }
                }
                best.map(|(i, _)| i)
            };

            let hover_pos = resp.hover_pos();
            let hovered_ep = hover_pos.and_then(hit_epoch);
            let hovered_dec = if hovered_ep.is_none() {
                hover_pos.and_then(hit_decision)
            } else {
                None
            };

            if let Some(click_pos) = resp.interact_pointer_pos().filter(|_| resp.clicked()) {
                if let Some(idx) = hit_epoch(click_pos) {
                    *action = Some(HighlightAction::Epoch(
                        epoch_positions[idx].1.event_ref.clone(),
                    ));
                } else if let Some(idx) = hit_decision(click_pos) {
                    *action = Some(HighlightAction::Decision(
                        decision_positions[idx].2.invocation.clone(),
                    ));
                }
            }

            // ── Paint Upper Track: Epoch Evolution Rail (connectors underneath, centered E{n} above) ──
            if ep_count == 1 {
                let seg_start = epoch_positions[0].0 + 8.0_f32;
                if x_end > seg_start + 8.0_f32 {
                    painter.line_segment(
                        [egui::pos2(seg_start, y_ep), egui::pos2(x_end, y_ep)],
                        Stroke::new(1.1_f32, person_ink.gamma_multiply(0.32_f32)),
                    );
                    painter.circle_filled(
                        egui::pos2(x_end - 2.0_f32, y_ep),
                        1.8_f32,
                        person_ink.gamma_multiply(0.55_f32),
                    );
                }
            } else if ep_count >= 2 {
                for i in 0..(ep_count - 1) {
                    let (xa, _) = epoch_positions[i];
                    let (xb, ep_b) = epoch_positions[i + 1];
                    let seg_col = if ep_b.kind == "rollback" {
                        purple_ink
                    } else if ep_b.epoch.is_some_and(|n| n == active_epoch && n > 0) {
                        person_ink
                    } else {
                        teal_ink
                    };
                    let seg_start = xa + 5.5_f32;
                    let seg_end = xb - 6.0_f32;
                    if seg_end > seg_start + 4.0_f32 {
                        painter.line_segment(
                            [egui::pos2(seg_start, y_ep), egui::pos2(seg_end, y_ep)],
                            Stroke::new(1.3_f32, seg_col.gamma_multiply(0.55_f32)),
                        );
                        let tip = egui::pos2(seg_end, y_ep);
                        painter.add(egui::Shape::convex_polygon(
                            vec![
                                tip,
                                egui::pos2(tip.x - 4.5_f32, tip.y - 2.6_f32),
                                egui::pos2(tip.x - 4.5_f32, tip.y + 2.6_f32),
                            ],
                            seg_col.gamma_multiply(0.80_f32),
                            Stroke::NONE,
                        ));
                    }
                }
            } else if active_epoch > 0 {
                let lbl_rect = painter.text(
                    egui::pos2(x_start + 4.0_f32, y_ep),
                    egui::Align2::LEFT_CENTER,
                    format!("E{active_epoch} active"),
                    FontId::monospace(10.0_f32),
                    person_ink,
                );
                let seg_start = lbl_rect.right() + 6.0_f32;
                if x_end > seg_start + 8.0_f32 {
                    painter.line_segment(
                        [egui::pos2(seg_start, y_ep), egui::pos2(x_end, y_ep)],
                        Stroke::new(1.0_f32, p.border.gamma_multiply(0.50_f32)),
                    );
                }
            }

            for (i, &(x, ep)) in epoch_positions.iter().enumerate() {
                let is_cur = ep.epoch.is_some_and(|n| n == active_epoch && n > 0);
                let is_rb = ep.kind == "rollback";
                let is_hov = hovered_ep == Some(i);
                let node_ink = if is_cur {
                    person_ink
                } else if is_rb {
                    purple_ink
                } else {
                    teal_ink
                };
                let center = egui::pos2(x, y_ep);

                if is_cur {
                    painter.circle_filled(
                        center,
                        6.0_f32,
                        node_ink.gamma_multiply(if dark { 0.24_f32 } else { 0.16_f32 }),
                    );
                    painter.circle_filled(center, 4.1_f32, dial_well);
                    painter.circle_filled(center, 3.0_f32, node_ink);
                } else {
                    painter.circle_filled(center, 3.4_f32, dial_well);
                    painter.circle_stroke(center, 3.4_f32, Stroke::new(1.25_f32, node_ink));
                    painter.circle_filled(center, 1.5_f32, node_ink);
                }
                if is_hov {
                    painter.circle_stroke(center, 6.2_f32, Stroke::new(1.2_f32, accent_ink));
                }

                // Centered non-overlapping `E{n}` tag cleanly above the node
                let ep_tag = match (ep.epoch, is_rb) {
                    (Some(n), true) => format!("E{n}←"),
                    (Some(n), false) => format!("E{n}"),
                    (None, true) => "←".to_owned(),
                    (None, false) => String::new(),
                };
                if !ep_tag.is_empty() {
                    let lbl_x = x.clamp(x_start + 12.0_f32, x_end - 12.0_f32);
                    painter.text(
                        egui::pos2(lbl_x, y_ep - 9.5_f32),
                        egui::Align2::CENTER_CENTER,
                        ep_tag,
                        FontId::monospace(9.5_f32),
                        if is_hov { accent_ink } else { node_ink },
                    );
                }

                // `+Δp` / `↔N` sub-tag below node: always shown when spacing >= 58px;
                // when tighter (< 58px), show strictly on hover or active epoch (never overlapping!).
                let delta_tag: Option<String> = if ep.distinct_from_prev {
                    if let Some(d) = ep.param_delta.filter(|&d| d != 0) {
                        Some(format!("{d:+}p"))
                    } else if ep.baseline_reversals > 0 {
                        Some(format!("↔{}", ep.baseline_reversals))
                    } else {
                        None
                    }
                } else if ep_count == 1 {
                    match (ep.hidden_units, ep.param_count) {
                        (Some(h), Some(params)) => Some(format!("H{h}·{params}p")),
                        _ => None,
                    }
                } else {
                    None
                };
                let show_delta = ep_spacing >= 58.0_f32
                    || is_hov
                    || (hovered_ep.is_none() && is_cur);
                if show_delta {
                    if let Some(dtag) = delta_tag {
                        let dx = x.clamp(x_start + 18.0_f32, x_end - 18.0_f32);
                        painter.text(
                            egui::pos2(dx, y_ep + 9.5_f32),
                            egui::Align2::CENTER_CENTER,
                            dtag,
                            FontId::monospace(9.0_f32),
                            if is_hov { accent_ink } else { p.muted },
                        );
                    }
                }
            }

            // ── Paint Lower Track: Behavioral Decision & Polarity-Shift Beacons ──
            painter.line_segment(
                [egui::pos2(x_start, y_base), egui::pos2(x_end, y_base)],
                Stroke::new(0.9_f32, p.border.gamma_multiply(0.75_f32)),
            );

            if decision_positions.is_empty() {
                painter.text(
                    egui::pos2((x_start + x_end) * 0.5_f32, y_base - 4.0_f32),
                    egui::Align2::CENTER_CENTER,
                    "No recorded active decisions yet",
                    FontId::proportional(10.0_f32),
                    p.muted,
                );
            } else {
                for (i, &(x, y_top, pt)) in decision_positions.iter().enumerate() {
                    let is_hov = hovered_dec == Some(i);
                    let is_latest = i + 1 == decision_positions.len();
                    if is_hov {
                        painter.line_segment(
                            [egui::pos2(x, y_mid + 2.0_f32), egui::pos2(x, rect.bottom() - 2.0_f32)],
                            Stroke::new(1.0_f32, accent_ink.gamma_multiply(0.55_f32)),
                        );
                    }
                    if pt.reversal_count > 0 {
                        painter.line_segment(
                            [egui::pos2(x, y_base), egui::pos2(x, y_top)],
                            Stroke::new(1.7_f32, gold_ink),
                        );
                        let top_pt = egui::pos2(x, y_top);
                        painter.circle_filled(
                            top_pt,
                            5.2_f32,
                            gold_ink.gamma_multiply(if dark { 0.24_f32 } else { 0.16_f32 }),
                        );
                        let dr = if is_hov { 4.1_f32 } else { 3.4_f32 };
                        painter.add(egui::Shape::convex_polygon(
                            vec![
                                egui::pos2(x, y_top - dr),
                                egui::pos2(x + dr, y_top),
                                egui::pos2(x, y_top + dr),
                                egui::pos2(x - dr, y_top),
                            ],
                            gold_ink,
                            Stroke::new(0.7_f32, dial_well),
                        ));
                    } else if pt.basis == "contextual" && y_base - y_top >= 2.0_f32 {
                        painter.line_segment(
                            [egui::pos2(x, y_base), egui::pos2(x, y_top)],
                            Stroke::new(1.45_f32, teal_ink),
                        );
                        let top_pt = egui::pos2(x, y_top);
                        painter.circle_filled(top_pt, 3.6_f32, dial_well);
                        painter.circle_filled(
                            top_pt,
                            if is_hov { 3.3_f32 } else { 2.6_f32 },
                            teal_ink,
                        );
                    } else if pt.basis == "contextual" {
                        painter.circle_filled(
                            egui::pos2(x, y_base),
                            if is_hov { 3.1_f32 } else { 2.3_f32 },
                            teal_ink,
                        );
                    } else {
                        let c = egui::pos2(x, y_base);
                        let r = if is_hov { 3.0_f32 } else { 2.3_f32 };
                        painter.circle_filled(c, r, dial_well);
                        painter.circle_stroke(
                            c,
                            r,
                            Stroke::new(
                                1.1_f32,
                                if is_hov {
                                    accent_ink
                                } else {
                                    p.muted.gamma_multiply(0.85_f32)
                                },
                            ),
                        );
                    }
                    if is_latest {
                        painter.line_segment(
                            [
                                egui::pos2(x - 3.0_f32, y_base + 4.5_f32),
                                egui::pos2(x + 3.0_f32, y_base + 4.5_f32),
                            ],
                            Stroke::new(1.3_f32, person_ink),
                        );
                    }
                }
            }

            // Rich contextual tooltips on hover
            if let Some(idx) = hovered_ep {
                let ep = epoch_positions[idx].1;
                let ep_heading = match ep.epoch {
                    Some(n) => format!("Epoch {n}"),
                    None => "Model change".to_owned(),
                };
                let mut tip = format!(
                    "{ep_heading} · {}\n{}",
                    match ep.kind.as_str() {
                        "rollback" => "Rollback",
                        "initial_activation" => "Initial activation",
                        _ => "Activation",
                    },
                    ep.created_utc
                );
                if let (Some(h), Some(params)) = (ep.hidden_units, ep.param_count) {
                    let delta_note = match ep.param_delta {
                        Some(d) if d != 0 => format!(" ({d:+} vs prior)"),
                        _ => String::new(),
                    };
                    tip.push_str(&format!(
                        "\nArchitecture: H{h} · {}{delta_note}",
                        counted(params as u64, "param", "params")
                    ));
                }
                if let Some(l1) = ep.baseline_l1_delta {
                    if l1 >= 1e-4_f64 {
                        tip.push_str(&format!("\nBaseline shift vs prior: L1 {l1:.3}/axis"));
                        if ep.baseline_reversals > 0 {
                            tip.push_str(&format!(" · ↔{} baseline reversals", ep.baseline_reversals));
                        }
                    } else if ep.distinct_from_prev {
                        tip.push_str(
                            "\nDistinct conditional/hidden weights (baseline Δ 0.00; shifts under contextual inputs)",
                        );
                    }
                }
                if !ep.reason.is_empty() {
                    tip.push_str(&format!("\n\n{}", excerpt(&ep.reason, 220)));
                }
                tip.push_str("\n\nClick to inspect generation in Character Lab");
                resp.on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(tip);
            } else if let Some(idx) = hovered_dec {
                let pt = decision_positions[idx].2;
                let basis_word = if pt.basis == "contextual" {
                    "Contextual"
                } else {
                    "Baseline"
                };
                let ep_note = if pt.epoch > 0 {
                    format!(" · E{}", pt.epoch)
                } else {
                    String::new()
                };
                let mut lines = vec![format!(
                    "Decision #{}/{}{} · {basis_word} · {}",
                    idx + 1,
                    decision_positions.len(),
                    ep_note,
                    pt.accepted_utc
                )];
                if pt.reversal_count > 0 {
                    lines.push(format!(
                        "↔ {} baseline→contextual polarity {}",
                        pt.reversal_count,
                        if pt.reversal_count == 1 {
                            "reversal"
                        } else {
                            "reversals"
                        }
                    ));
                }
                if !pt.shifts.is_empty() {
                    for sh in &pt.shifts {
                        let rev_mark = if sh.reversed { " ↔" } else { "" };
                        lines.push(format!(
                            "· {}: {:+.2} → {:+.2} (Δ {:+.2}){rev_mark}",
                            title(&sh.axis),
                            sh.baseline,
                            sh.current,
                            sh.delta
                        ));
                    }
                } else {
                    lines.push("Evaluated at active model baseline (no situational shift)".to_owned());
                }
                lines.push("Click to inspect this decision".to_owned());
                resp.on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(lines.join("\n"));
            }
        });

    // Crisp painted legend & peak polarity-shift summary right beneath the plate
    ui.add_space(2.0_f32);
    let legend_w = ui.available_width().max(160.0_f32);
    let (leg_rect, _) =
        ui.allocate_exact_size(egui::vec2(legend_w, 15.0_f32), egui::Sense::hover());
    let lp = ui.painter_at(leg_rect);
    let ly = leg_rect.center().y;
    let mut lx = leg_rect.left() + 2.0_f32;

    // 1. Hollow circle -> Baseline
    lp.circle_filled(egui::pos2(lx + 3.0_f32, ly), 2.4_f32, dial_well);
    lp.circle_stroke(
        egui::pos2(lx + 3.0_f32, ly),
        2.4_f32,
        Stroke::new(1.0_f32, p.muted),
    );
    lx += 8.0_f32;
    let r1 = lp.text(
        egui::pos2(lx, ly),
        egui::Align2::LEFT_CENTER,
        "Baseline",
        FontId::proportional(10.0_f32),
        p.muted,
    );
    lx = r1.right() + 9.0_f32;

    // 2. Solid teal dot -> Contextual
    lp.circle_filled(egui::pos2(lx + 3.0_f32, ly), 2.6_f32, teal_ink);
    lx += 8.0_f32;
    let r2 = lp.text(
        egui::pos2(lx, ly),
        egui::Align2::LEFT_CENTER,
        "Contextual",
        FontId::proportional(10.0_f32),
        p.muted,
    );
    lx = r2.right() + 9.0_f32;

    // 3. Gold diamond -> Polarity reversal
    let dc = egui::pos2(lx + 3.5_f32, ly);
    let dr = 3.2_f32;
    lp.add(egui::Shape::convex_polygon(
        vec![
            egui::pos2(dc.x, dc.y - dr),
            egui::pos2(dc.x + dr, dc.y),
            egui::pos2(dc.x, dc.y + dr),
            egui::pos2(dc.x - dr, dc.y),
        ],
        gold_ink,
        Stroke::NONE,
    ));
    lx += 9.0_f32;
    let r3 = lp.text(
        egui::pos2(lx, ly),
        egui::Align2::LEFT_CENTER,
        "Polarity reversal",
        FontId::proportional(10.0_f32),
        p.muted,
    );

    // Right-aligned live summary (only when space permits without colliding with legend)
    if leg_rect.right() - r3.right() >= 110.0_f32 {
        let peak_timeline_shift = timeline
            .iter()
            .flat_map(|pt| pt.shifts.iter())
            .max_by(|a, b| {
                a.reversed
                    .cmp(&b.reversed)
                    .then_with(|| a.delta.abs().total_cmp(&b.delta.abs()))
            });
        let (summary_text, summary_col) = if let Some(sh) = peak_timeline_shift {
            if sh.reversed {
                (
                    format!(
                        "Peak ↔ {} {:+.2}→{:+.2}",
                        title(&sh.axis),
                        sh.baseline,
                        sh.current
                    ),
                    gold_ink,
                )
            } else {
                (
                    format!(
                        "Peak Δ {} {:+.2}→{:+.2}",
                        title(&sh.axis),
                        sh.baseline,
                        sh.current
                    ),
                    teal_ink,
                )
            }
        } else if let Some(sh) = live_shifts.first() {
            if sh.reversed {
                (
                    format!(
                        "Live ↔ {} {:+.2}→{:+.2}",
                        title(&sh.axis),
                        sh.base,
                        sh.live
                    ),
                    gold_ink,
                )
            } else {
                (
                    format!(
                        "Live Δ {} {:+.2}→{:+.2}",
                        title(&sh.axis),
                        sh.base,
                        sh.live
                    ),
                    teal_ink,
                )
            }
        } else if let (Some(first_ep), Some(last_ep)) = (epochs.first(), epochs.last()) {
            if epochs.len() > 1 {
                let p_note = match (first_ep.param_count, last_ep.param_count) {
                    (Some(p0), Some(p1)) if p1 != p0 => {
                        format!(" ({:+}p)", p1 as isize - p0 as isize)
                    }
                    _ => String::new(),
                };
                let traj = match (first_ep.epoch, last_ep.epoch) {
                    (Some(e0), Some(e1)) if e1 > e0 => format!("E{e0} → E{e1}{p_note}"),
                    _ => format!(
                        "{}{p_note}",
                        counted(epochs.len() as u64, "model change", "model changes")
                    ),
                };
                (traj, person_ink)
            } else if !timeline.is_empty() {
                (
                    format!(
                        "{} baseline",
                        counted(timeline.len() as u64, "turn", "turns")
                    ),
                    p.muted,
                )
            } else {
                (String::new(), p.muted)
            }
        } else {
            (String::new(), p.muted)
        };
        if !summary_text.is_empty() {
            let summary_galley = lp.layout_no_wrap(
                summary_text,
                FontId::monospace(10.0_f32),
                summary_col,
            );
            let avail_right = leg_rect.right() - 2.0_f32 - (r3.right() + 10.0_f32);
            if summary_galley.size().x <= avail_right {
                let gsz = summary_galley.size();
                lp.galley(
                    egui::pos2(
                        leg_rect.right() - 2.0_f32 - gsz.x,
                        ly - gsz.y * 0.5_f32,
                    ),
                    summary_galley,
                    summary_col,
                );
            }
        }
    }
}

/// Spacious 286×174 interactive 12-Axis Signed Watchmaker Compass with cool-indigo
/// restraint zone (`[-1, 0)`), brass `0.0` neutral equator, `-1 / 0 / +1` micro-labels,
/// all 12 axes labeled with crisp `>= 7:1` 3-char Watchmaker codes, spoke hover HUD,
/// and optional Epoch 1 ghost contour.
#[allow(clippy::too_many_arguments)]
fn paint_hero_mini_compass(
    ui: &mut Ui,
    contract: &FeatureContract,
    live_eval: Option<&ai_personas::persona_model::Evaluation>,
    base_eval: Option<&ai_personas::persona_model::Evaluation>,
    e1_eval: Option<&ai_personas::persona_model::Evaluation>,
    contextual: bool,
    hue: Color32,
    p: theme::Palette,
) {
    let n = contract.outputs.len();
    let (rect, resp) =
        ui.allocate_exact_size(egui::vec2(286.0_f32, 146.0_f32), egui::Sense::hover());
    if n == 0 {
        return;
    }
    let dark = p.dark;
    let painter = ui.painter_at(rect);
    let center = rect.center();
    let radius = 49.0_f32;
    let equator_r = radius * 0.57_f32;
    let inner_r = radius * 0.14_f32;
    let ink = p.ink(hue);
    let accent_ink = p.ink(theme::ACCENT);
    let amber_ink = p.ink(p.amber);
    let brass = if dark {
        Color32::from_rgb(208, 174, 108)
    } else {
        amber_ink
    };

    let dir_for = |i: usize| -> egui::Vec2 {
        let a = std::f32::consts::TAU * (i as f32) / (n as f32) - std::f32::consts::FRAC_PI_2;
        egui::vec2(a.cos(), a.sin())
    };
    let point_for = |i: usize, val: f64| -> egui::Pos2 {
        let norm = ((val as f32).clamp(-1.0_f32, 1.0_f32) + 1.0_f32) * 0.5_f32;
        let r = radius * (0.14_f32 + 0.86_f32 * norm);
        center + dir_for(i) * r
    };

    let hovered_spoke = resp.hover_pos().and_then(|pos| {
        let delta = pos - center;
        let d = delta.length();
        if d < 5.0_f32 || d > radius + 28.0_f32 {
            return None;
        }
        let raw = delta.y.atan2(delta.x) + std::f32::consts::FRAC_PI_2;
        let norm = raw.rem_euclid(std::f32::consts::TAU);
        Some(((norm / std::f32::consts::TAU) * (n as f32)).round() as usize % n)
    });

    // Recessed optical dial well + inner [-1, 0) slate-indigo restraint wash + brass 0.0 equator
    let disc_fill = if dark { p.plinth } else { p.field };
    painter.circle_filled(center, radius + 2.0_f32, disc_fill);
    let restraint_wash = if dark {
        Color32::from_rgba_unmultiplied(78, 104, 152, 28)
    } else {
        Color32::from_rgba_unmultiplied(78, 104, 152, 22)
    };
    painter.circle_filled(center, equator_r, restraint_wash);
    let light_rim = p.border.lerp_to_gamma(p.muted, 0.55_f32);
    painter.circle_stroke(
        center,
        radius + 2.0_f32,
        Stroke::new(1.0_f32, if dark { p.border } else { light_rim }),
    );
    painter.circle_stroke(
        center,
        inner_r,
        Stroke::new(
            0.7_f32,
            if dark {
                p.border.gamma_multiply(0.55_f32)
            } else {
                light_rim
            },
        ),
    );
    // Distinct brass 0.0 neutral equator ring
    painter.circle_stroke(
        center,
        equator_r,
        Stroke::new(
            1.25_f32,
            if dark {
                brass.gamma_multiply(0.82_f32)
            } else {
                brass
            },
        ),
    );
    let spoke_stroke = Stroke::new(
        0.6_f32,
        if dark {
            p.hairline.gamma_multiply(0.88_f32)
        } else {
            light_rim
        },
    );
    for i in 0..n {
        let dir = dir_for(i);
        painter.line_segment([center + dir * inner_r, center + dir * radius], spoke_stroke);
    }

    // Crisp `-1 / 0 / +1` polarity scale micro-labels along a quiet upper-right ray (15° off vertical)
    let scale_ang = -std::f32::consts::FRAC_PI_2 + 0.26_f32;
    let scale_dir = egui::vec2(scale_ang.cos(), scale_ang.sin());
    for (lbl, r_pos, col) in [
        ("-1", inner_r + 1.0_f32, p.muted),
        ("0", equator_r, brass),
        ("+1", radius - 2.0_f32, p.muted),
    ] {
        let g = painter.layout_no_wrap(lbl.to_owned(), FontId::monospace(8.5_f32), col);
        let pos = center + scale_dir * r_pos - g.size() * 0.5_f32;
        painter.galley(pos, g, col);
    }

    let read_vals = |ev: Option<&ai_personas::persona_model::Evaluation>| -> Vec<Option<f64>> {
        contract
            .outputs
            .iter()
            .map(|a| {
                ev.and_then(|e| e.outputs.get(&a.id))
                    .map(|o| o.value)
                    .filter(|v| v.is_finite())
            })
            .collect()
    };
    let live_vals = read_vals(live_eval);
    let base_vals = read_vals(base_eval);
    let e1_vals = read_vals(e1_eval);

    // Optional E1 Ghost dashed contour
    if e1_eval.is_some() {
        let e1_pts: Vec<Option<egui::Pos2>> = e1_vals
            .iter()
            .enumerate()
            .map(|(i, v)| v.map(|val| point_for(i, val)))
            .collect();
        let e1_stroke = Stroke::new(1.15_f32, p.muted.lerp_to_gamma(amber_ink, 0.45_f32));
        for i in 0..n {
            let next = (i + 1) % n;
            if let (Some(pa), Some(pb)) = (e1_pts[i], e1_pts[next]) {
                painter.extend(egui::Shape::dashed_line(&[pa, pb], e1_stroke, 3.2_f32, 2.2_f32));
            }
        }
    }

    // Optional faint baseline outline when contextual
    if contextual && base_eval.is_some() {
        let base_pts: Vec<Option<egui::Pos2>> = base_vals
            .iter()
            .enumerate()
            .map(|(i, v)| v.map(|val| point_for(i, val)))
            .collect();
        let bstroke = Stroke::new(0.95_f32, p.muted.gamma_multiply(0.55_f32));
        for i in 0..n {
            let next = (i + 1) % n;
            if let (Some(pa), Some(pb)) = (base_pts[i], base_pts[next]) {
                painter.line_segment([pa, pb], bstroke);
            }
        }
    }

    // Single-Mesh GPU active radial-gradient polygon (honest gaps on missing axes)
    let live_pts: Vec<Option<egui::Pos2>> = live_vals
        .iter()
        .enumerate()
        .map(|(i, v)| v.map(|val| point_for(i, val)))
        .collect();
    let valid_live: Vec<usize> = live_pts
        .iter()
        .enumerate()
        .filter_map(|(i, pt)| pt.map(|_| i))
        .collect();
    if valid_live.len() >= 2 {
        let mut mesh = egui::Mesh::default();
        mesh.colored_vertex(center, ink.gamma_multiply(0.05_f32));
        let rim_col = ink.gamma_multiply(if dark { 0.28_f32 } else { 0.21_f32 });
        let mut vmap = vec![0u32; n];
        for &idx in &valid_live {
            if let Some(pt) = live_pts[idx] {
                vmap[idx] = mesh.vertices.len() as u32;
                mesh.colored_vertex(pt, rim_col);
            }
        }
        for i in 0..n {
            let next = (i + 1) % n;
            if live_pts[i].is_some() && live_pts[next].is_some() {
                mesh.add_triangle(0, vmap[i], vmap[next]);
            }
        }
        if !mesh.indices.is_empty() {
            painter.add(mesh);
        }
        let contour_stroke = Stroke::new(1.85_f32, ink);
        let gap_stroke = Stroke::new(0.95_f32, ink.gamma_multiply(0.32_f32));
        for k in 0..valid_live.len() {
            let i0 = valid_live[k];
            let i1 = valid_live[(k + 1) % valid_live.len()];
            if let (Some(p0), Some(p1)) = (live_pts[i0], live_pts[i1]) {
                if (i0 + 1) % n == i1 {
                    painter.line_segment([p0, p1], contour_stroke);
                } else {
                    painter.extend(egui::Shape::dashed_line(&[p0, p1], gap_stroke, 2.5_f32, 3.0_f32));
                }
            }
        }
        for (i, pt_opt) in live_pts.iter().enumerate() {
            if let Some(pt) = pt_opt {
                let hi = hovered_spoke == Some(i);
                painter.circle_filled(
                    *pt,
                    if hi { 4.2_f32 } else { 3.0_f32 },
                    ink.gamma_multiply(if hi { 0.34_f32 } else { 0.22_f32 }),
                );
                painter.circle_filled(*pt, if hi { 2.6_f32 } else { 1.9_f32 }, ink);
                if hi {
                    painter.circle_stroke(*pt, 4.4_f32, Stroke::new(1.2_f32, accent_ink));
                }
            }
        }
    }

    // Hover ray
    if let Some(hi) = hovered_spoke {
        let dir = dir_for(hi);
        painter.line_segment(
            [center, center + dir * (radius + 2.0_f32)],
            Stroke::new(1.3_f32, accent_ink.gamma_multiply(0.75_f32)),
        );
    }

    // Label ALL 12 axes radially with crisp 3-char Watchmaker codes (>= 7:1 contrast)
    let code_ink = if dark {
        Color32::from_rgb(214, 208, 198)
    } else {
        p.text
    };
    for (idx, ax) in contract.outputs.iter().enumerate() {
        let dir = dir_for(idx);
        let is_hi = hovered_spoke == Some(idx);
        let label_col = if is_hi { accent_ink } else { code_ink };
        painter.line_segment(
            [center + dir * (radius + 2.0_f32), center + dir * (radius + 5.0_f32)],
            Stroke::new(0.95_f32, if is_hi { accent_ink } else { p.border }),
        );
        let code = axis_watchmaker_code(&ax.id);
        let galley = painter.layout_no_wrap(code.to_owned(), FontId::monospace(9.5_f32), label_col);
        let gsz = galley.size();
        let label_r = radius + 13.5_f32;
        let anchor = center + dir * label_r;
        let mut pos = egui::pos2(anchor.x - gsz.x * 0.5_f32, anchor.y - gsz.y * 0.5_f32);
        pos.x = pos.x.clamp(
            rect.left() + 2.0_f32,
            (rect.right() - 2.0_f32 - gsz.x).max(rect.left() + 2.0_f32),
        );
        pos.y = pos.y.clamp(
            rect.top() + 1.0_f32,
            (rect.bottom() - 1.0_f32 - gsz.y).max(rect.top() + 1.0_f32),
        );
        painter.galley(pos, galley, label_col);
    }

    // Inline spoke hover readout pill + rich tooltip
    if let Some(hi) = hovered_spoke {
        if let Some(ax) = contract.outputs.get(hi) {
            let axis_name = title(&ax.id);
            let live_v = live_vals[hi];
            let base_v = base_vals[hi];
            let e1_v = e1_vals[hi];
            let pill_txt = match (e1_v, live_v) {
                (Some(v1), Some(vn)) if (vn - v1).abs() >= 0.02_f64 => {
                    format!("{axis_name} {v1:+.1}→{vn:+.1}")
                }
                (_, Some(vn)) => format!("{axis_name} {vn:+.2}"),
                (_, None) => format!("{axis_name} —"),
            };
            let reversed = e1_v
                .zip(live_v)
                .is_some_and(|(a, b)| a * b < 0.0_f64 && (b - a).abs() >= 1e-4_f64);
            let pill_col = if reversed { amber_ink } else { accent_ink };
            let g = painter.layout_no_wrap(pill_txt, FontId::monospace(9.5_f32), pill_col);
            let gsz = g.size();
            let pw = (gsz.x + 10.0_f32).min(rect.width() - 4.0_f32);
            let ph = (gsz.y + 4.0_f32).max(14.0_f32);
            let hdir = dir_for(hi);
            let py = if hdir.y > 0.0_f32 {
                rect.top() + ph * 0.5_f32 + 1.0_f32
            } else {
                rect.bottom() - ph * 0.5_f32 - 1.0_f32
            };
            let prect =
                egui::Rect::from_center_size(egui::pos2(rect.center().x, py), egui::vec2(pw, ph));
            painter.rect(
                prect,
                4.0_f32,
                p.panel,
                Stroke::new(1.0_f32, pill_col.gamma_multiply(0.75_f32)),
                egui::StrokeKind::Inside,
            );
            painter.galley(
                egui::pos2(prect.center().x - gsz.x * 0.5_f32, prect.center().y - gsz.y * 0.5_f32),
                g,
                pill_col,
            );

            let mut tip = vec![format!(
                "{}   {}",
                title(&ax.id),
                live_v.map(|v| format!("{v:+.3}")).unwrap_or_else(|| "—".to_owned())
            )];
            tip.push(ax.meaning.clone());
            if contextual {
                if let (Some(lv), Some(bv)) = (live_v, base_v) {
                    tip.push(format!("Baseline: {bv:+.3} (Δ {:+.3})", lv - bv));
                }
            }
            if let (Some(lv), Some(ev1)) = (live_v, e1_v) {
                tip.push(format!("Epoch 1 ghost: {ev1:+.3} (drift {:+.3})", lv - ev1));
            }
            resp.on_hover_text(tip.join("\n"));
        }
    }
}

fn paint_shift_track(
    painter: &egui::Painter,
    rect: egui::Rect,
    base: f64,
    live: f64,
    tone_ink: Color32,
    p: theme::Palette,
) {
    if rect.width() <= 14.0_f32 || rect.height() <= 6.0_f32 {
        return;
    }
    let pad_x = 5.0_f32;
    let x0 = rect.left() + pad_x;
    let x1 = (rect.right() - pad_x).max(x0 + 1.0_f32);
    let cy = rect.center().y;
    let x_for = |v: f64| -> f32 {
        let clamped = if v.is_finite() {
            (v as f32).clamp(-1.0_f32, 1.0_f32)
        } else {
            0.0_f32
        };
        egui::lerp(x0..=x1, (clamped + 1.0_f32) * 0.5_f32)
    };
    let x_zero = x_for(0.0_f64);
    let trough = egui::Rect::from_min_max(
        egui::pos2(x0, cy - 2.0_f32),
        egui::pos2(x1, cy + 2.0_f32),
    );
    painter.rect_filled(trough, 2.0_f32, p.plinth);
    painter.line_segment(
        [egui::pos2(x_zero, cy - 5.0_f32), egui::pos2(x_zero, cy + 5.0_f32)],
        Stroke::new(0.9_f32, p.muted.gamma_multiply(0.65_f32)),
    );
    let xb = x_for(base);
    let xl = x_for(live);
    painter.line_segment(
        [egui::pos2(xb, cy), egui::pos2(xl, cy)],
        Stroke::new(2.2_f32, tone_ink),
    );
    // Hollow origin dot at Baseline
    painter.circle_filled(egui::pos2(xb, cy), 3.0_f32, p.panel);
    painter.circle_stroke(
        egui::pos2(xb, cy),
        3.0_f32,
        Stroke::new(1.2_f32, p.muted),
    );
    // Solid live bead at Contextual appraisal
    painter.circle_filled(egui::pos2(xl, cy), 4.8_f32, tone_ink.gamma_multiply(0.22_f32));
    painter.circle_filled(egui::pos2(xl, cy), 3.1_f32, tone_ink);
}

fn signature(
    ui: &mut Ui,
    baseline: &ai_personas::persona_model::Evaluation,
    color: Color32,
) {
    let p = theme::palette(ui);
    let contract = fast_contract();
    let axis_count = contract.outputs.len();
    design::section_header(
        ui,
        "Character at baseline",
        Some(&counted(axis_count as u64, "axis", "axes")),
    );
    egui::Frame::new()
        .fill(p.plinth)
        .stroke(Stroke::new(1.0_f32, p.hairline))
        .corner_radius(7)
        .inner_margin(egui::Margin::symmetric(8, 6))
        .show(ui, |ui| {
            let well_w = ui.available_width().max(180.0_f32);
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(well_w, 224.0_f32), egui::Sense::hover());
            let painter = ui.painter_at(rect);
            let center = rect.center();
            let side_pad = if rect.width() < 320.0_f32 {
                54.0_f32
            } else {
                72.0_f32
            };
            let radius =
                ((rect.width() * 0.5_f32 - side_pad).min(rect.height() * 0.5_f32 - 30.0_f32))
                    .clamp(38.0_f32, 70.0_f32);

            widgets::paint_radar(
                &painter,
                center,
                radius,
                contract,
                Some(baseline),
                None,
                color,
                p,
                true,
            );

            if let Some(hover_pos) = response.hover_pos() {
                let n = axis_count.max(1);
                let hovered = contract.outputs.iter().enumerate().find_map(|(i, axis)| {
                    let val = baseline.outputs.get(&axis.id).map_or(0.0_f64, |o| o.value);
                    let angle = std::f32::consts::TAU * i as f32 / n as f32
                        - std::f32::consts::FRAC_PI_2;
                    let norm = ((val as f32).clamp(-1.0_f32, 1.0_f32) + 1.0_f32) * 0.5_f32;
                    let r = radius * (0.14_f32 + 0.86_f32 * norm);
                    let endpoint = center + egui::vec2(angle.cos() * r, angle.sin() * r);
                    (hover_pos.distance(endpoint) < 15.0_f32)
                        .then(|| format!("{}  {val:+.3}", title(&axis.id)))
                });
                if let Some(tip) = hovered {
                    response.on_hover_text(tip);
                }
            }
        });
    ui.add_space(4.0_f32);
    ui.label(
        RichText::new(
            "Each inclination runs from −1 near the centre across the dashed 0.0 ring to +1 at the rim.",
        )
        .size(11.5_f32)
        .color(p.muted),
    );
}
