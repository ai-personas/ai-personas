use super::super::*;
use super::appraisal::Basis;
use super::stance::{synthesize_decision_v4_stance, LatestStance};
use ai_personas::{
    neural::{
        adoption,
        revision_uses::staircase::{self, Query as StaircaseQuery},
    },
    persona_model::{projection, Appraisal, Evaluation},
    store::sha256_bytes,
};
use rusqlite::OptionalExtension;
use std::{path::Path, sync::OnceLock};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::desktop::neural) enum InputView {
    #[default]
    Next,
    Recorded,
    Baseline,
}

#[derive(Default)]
pub(super) struct CharacterHistory {
    latest_state: Option<Value>,
    latest_eval: Option<Evaluation>,
    prior_eval: Option<Evaluation>,
}

const CHARACTER_HISTORY_CACHE_MAX: usize = 32;
const CHARACTER_HISTORY_MAX_RETRIES: u8 = 3;

#[derive(Clone)]
struct CharacterHistorySlot {
    keys: Vec<String>,
    pending: Arc<OnceLock<Option<Arc<CharacterHistory>>>>,
    last: Option<Arc<CharacterHistory>>,
    retry_after: Option<Instant>,
    retry_count: u8,
}

#[derive(Clone, Default)]
struct CharacterHistoryCache {
    entries: Vec<((PathBuf, String, String), CharacterHistorySlot)>,
}

#[derive(Clone, PartialEq, Eq)]
struct CharacterCountsKey {
    root: PathBuf,
    persona: String,
    work: String,
    events_len: usize,
    first_event_seq: Option<i64>,
    last_event_seq: Option<i64>,
    cursor: i64,
    decisions_generation: u64,
    last_decision_order: Option<i64>,
    candidates_len: usize,
    development_len: usize,
    assessments_len: usize,
    epoch: u64,
}

pub(super) struct CharacterCountsData {
    pub(super) revision_count: usize,
    pub(super) dev_questions: usize,
    pub(super) dev_decisions_task: usize,
    pub(super) dev_decisions_all: usize,
    pub(super) comparison_count: usize,
    pub(super) task_has_evolution: bool,
    pub(super) any_task_has_evolution: bool,
    pub(super) latest_stance: Option<LatestStance>,
    pub(super) latest_char_use_decision: Option<Value>,
    pub(super) recent_history_refs: Vec<(String, String)>,
    pub(super) recent_activation_indices: Vec<usize>,
}

#[derive(Clone)]
struct CachedCharacterCounts {
    key: CharacterCountsKey,
    data: Arc<CharacterCountsData>,
}

#[derive(Clone, PartialEq, Eq)]
struct SixRungProofKey {
    root: PathBuf,
    persona: String,
    epoch: u64,
    snapshot_generation: u64,
    character_numerical: String,
    has_previous: bool,
    has_epoch1: bool,
    has_epoch1_baseline: bool,
    events_len: usize,
    events_complete: bool,
    first_event_seq: Option<i64>,
    last_event_seq: Option<i64>,
    decisions_generation: u64,
    last_decision_order: Option<i64>,
    adoptions_len: usize,
    development_len: usize,
    assessments_len: usize,
    candidates_len: usize,
}

#[derive(Clone)]
struct CachedSixRungProof {
    key: SixRungProofKey,
    proof: Arc<super::evolution::SixRungProof>,
}

const CANONICAL_STAIRCASE_CACHE_MAX: usize = 32;

#[derive(Clone, PartialEq, Eq)]
struct CanonicalStaircaseKey {
    root: PathBuf,
    persona: String,
    epoch: u64,
    snapshot_generation: u64,
    decisions_generation: u64,
    adoptions_len: usize,
    development_len: usize,
    assessments_len: usize,
    candidates_len: usize,
}

#[derive(Clone)]
struct CanonicalStaircaseSlot {
    key: CanonicalStaircaseKey,
    pending: Arc<OnceLock<Option<Arc<super::evolution::SixRungProof>>>>,
    last: Option<Arc<super::evolution::SixRungProof>>,
}

#[derive(Clone, Default)]
struct CanonicalStaircaseCache {
    entries: Vec<((PathBuf, String, u64), CanonicalStaircaseSlot)>,
}

fn canonical_staircase_cache_id() -> egui::Id {
    egui::Id::new("character-lab-canonical-staircase-cache")
}

pub(in crate::desktop::neural) fn peek_cached_canonical_proof(
    ctx: &egui::Context,
    root: &Path,
    persona: &str,
    epoch: u64,
) -> Option<Arc<super::evolution::SixRungProof>> {
    ctx.data(|d| {
        let cache = d.get_temp::<CanonicalStaircaseCache>(canonical_staircase_cache_id())?;
        let slot = cache
            .entries
            .iter()
            .find(|((r, p, ep), _)| r.as_path() == root && p == persona && *ep == epoch)
            .map(|(_, s)| s)?;
        if let Some(Some(proof)) = slot.pending.get() {
            return Some(Arc::clone(proof));
        }
        slot.last.as_ref().map(Arc::clone)
    })
}

fn lookup_model_changed_ref_for_epoch(
    db: &rusqlite::Connection,
    persona: &str,
    epoch: u64,
) -> Option<(String, Option<String>, bool, Option<String>)> {
    let ep_i64 = i64::try_from(epoch).ok()?;
    let mut stmt = db
        .prepare_cached(
            "SELECT e.seq,
                    json_extract(CAST(o.bytes AS TEXT), '$.model'),
                    json_extract(CAST(o.bytes AS TEXT), '$.choice.kind'),
                    json_extract(CAST(o.bytes AS TEXT), '$.numerical')
             FROM events e
             JOIN objects o ON o.digest = e.digest
             WHERE e.kind = 'model_changed' AND e.actor = ?1 AND e.target = ?1
               AND json_valid(CAST(o.bytes AS TEXT))
               AND CASE WHEN json_valid(CAST(o.bytes AS TEXT))
                        THEN json_extract(CAST(o.bytes AS TEXT), '$.epoch') END = ?2
             ORDER BY e.seq DESC LIMIT 1",
        )
        .ok()?;
    let (seq, model, choice_kind, numerical) = stmt
        .query_row(rusqlite::params![persona, ep_i64], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })
        .optional()
        .ok()??;
    Some((
        format!("experience:event-{seq}@1"),
        model,
        choice_kind.as_deref() == Some("rollback"),
        numerical,
    ))
}

fn resolve_epoch_ref(db: &rusqlite::Connection, persona: &str, epoch: u64) -> Option<String> {
    if let Ok(Some(rec)) = adoption::head_for_epoch(db, persona, epoch) {
        return Some(rec.reference.handle());
    }
    lookup_model_changed_ref_for_epoch(db, persona, epoch).map(|(r, _, _, _)| r)
}

fn resolve_e1_numerical(db: &rusqlite::Connection, persona: &str) -> Option<String> {
    if let Ok(Some(rec)) = adoption::head_for_epoch(db, persona, 1) {
        if let Some(num) = rec.body["numerical_digest"]
            .as_str()
            .or_else(|| rec.body["numerical"].as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return Some(num.to_owned());
        }
    }
    lookup_model_changed_ref_for_epoch(db, persona, 1)
        .and_then(|(_, _, _, num)| num)
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn evaluate_canonical_staircase(
    root: &Path,
    persona: &str,
    epoch: u64,
) -> Option<Arc<super::evolution::SixRungProof>> {
    if epoch == 0 {
        return Some(Arc::new(super::evolution::SixRungProof::unactivated()));
    }
    let db = data::open(root).ok()?;
    let active_adoption = adoption::head_for_epoch(&db, persona, epoch).ok().flatten();
    let active_event = lookup_model_changed_ref_for_epoch(&db, persona, epoch);

    let is_rollback = active_adoption
        .as_ref()
        .is_some_and(|rec| rec.body["transition"].as_str() == Some("rollback"))
        || active_event.as_ref().is_some_and(|(_, _, rb, _)| *rb);

    if is_rollback && epoch > 1 {
        let restored_from_epoch = active_adoption
            .as_ref()
            .and_then(|rec| rec.body["restored_from_epoch"].as_u64().filter(|&ep| ep > 0));
        let active_num = active_adoption
            .as_ref()
            .and_then(|rec| {
                rec.body["numerical_digest"]
                    .as_str()
                    .or_else(|| rec.body["numerical"].as_str())
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned)
            })
            .or_else(|| {
                active_event
                    .as_ref()
                    .and_then(|(_, _, _, n)| n.clone())
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty())
            });
        let e1_num = resolve_e1_numerical(&db, persona);
        let matches_e1 = restored_from_epoch == Some(1)
            || active_num
                .as_deref()
                .zip(e1_num.as_deref())
                .is_some_and(|(a, b)| a == b);
        if matches_e1 {
            return Some(Arc::new(
                super::evolution::SixRungProof::rolled_back_to_e1(epoch),
            ));
        }
        if let Some(restored_ep) = restored_from_epoch.filter(|&ep| ep > 1 && ep < epoch) {
            if let Some(restored_ref) = resolve_epoch_ref(&db, persona, restored_ep) {
                let query = StaircaseQuery {
                    reference: restored_ref,
                    frontier_work: None,
                };
                if let Ok(report) = staircase::evaluate(&db, Some(persona), &query) {
                    let mut proof = super::evolution::SixRungProof::from_report(&report);
                    proof.verdict_reason = format!(
                        "Epoch {epoch} restored Epoch {restored_ep}. {}",
                        proof.verdict_reason
                    );
                    return Some(Arc::new(proof));
                }
            }
        }
    }

    let reference = active_adoption
        .map(|rec| rec.reference.handle())
        .or_else(|| active_event.map(|(r, _, _, _)| r))?;
    let query = StaircaseQuery {
        reference,
        frontier_work: None,
    };
    let report = staircase::evaluate(&db, Some(persona), &query).ok()?;
    Some(Arc::new(super::evolution::SixRungProof::from_report(&report)))
}

fn spawn_canonical_staircase_eval(
    root: PathBuf,
    persona: String,
    epoch: u64,
    ctx: egui::Context,
) -> Arc<OnceLock<Option<Arc<super::evolution::SixRungProof>>>> {
    let pending = Arc::new(OnceLock::new());
    let out = Arc::clone(&pending);
    std::thread::spawn(move || {
        let proof = evaluate_canonical_staircase(&root, &persona, epoch);
        let _ = out.set(proof);
        ctx.request_repaint();
    });
    pending
}

#[derive(Clone)]
struct CachedCharacterState {
    root: PathBuf,
    persona: String,
    work: String,
    input_view: InputView,
    is_what_if: bool,
    contextual: bool,
    model_digest: String,
    baseline_model_digest: String,
    eval_model_digest: String,
    eval_appraisal: Appraisal,
    provenance_age: Option<u64>,
    events_len: usize,
    first_event_seq: Option<i64>,
    last_event_seq: Option<i64>,
    decisions_generation: u64,
    cursor: i64,
    history: Option<Arc<CharacterHistory>>,
    state: Option<Arc<Value>>,
}

fn parse_exact_handle(handle: &str) -> Option<(&str, &str, i64)> {
    let (kind, rest) = handle.split_once(':')?;
    let (id, rev) = rest.rsplit_once('@')?;
    let revision: i64 = rev.parse().ok()?;
    Some((kind, id, revision))
}

fn decode_eval_blob(eval_digest: Option<String>, eval_bytes: Option<Vec<u8>>) -> Option<Evaluation> {
    let (digest, bytes) = (eval_digest?, eval_bytes?);
    if sha256_bytes(&bytes) != digest {
        return None;
    }
    serde_json::from_slice::<Evaluation>(&bytes).ok()
}

fn decode_state_json(state_json: Option<String>) -> Option<Value> {
    state_json
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(|v| v.is_object())
}

fn load_decision_eval_and_state(
    db: &rusqlite::Connection,
    character_use: &str,
) -> (Option<Evaluation>, Option<Value>) {
    let Some((kind, id, revision)) = parse_exact_handle(character_use) else {
        return (None, None);
    };
    const CHAR_USE_SQL: &str = "WITH rec AS (
            SELECT
                CASE
                    WHEN json_type(CAST(o.bytes AS TEXT), '$.character_state') = 'object'
                    THEN json_extract(CAST(o.bytes AS TEXT), '$.character_state')
                END AS state_json,
                CASE
                    WHEN json_type(CAST(o.bytes AS TEXT), '$.contextual.outputs') = 'object'
                    THEN json_extract(CAST(o.bytes AS TEXT), '$.contextual.reference')
                    ELSE json_extract(CAST(o.bytes AS TEXT), '$.baseline.reference')
                END AS eval_ref
            FROM versions v
            JOIN objects o ON o.digest = v.digest
            WHERE v.kind = ?1 AND v.id = ?2 AND v.revision = ?3
              AND json_valid(CAST(o.bytes AS TEXT))
        ),
        resolved AS (
            SELECT
                state_json,
                CASE
                    WHEN typeof(eval_ref) = 'text' AND eval_ref GLOB 'object:*'
                    THEN substr(eval_ref, 8)
                END AS eval_digest
            FROM rec
        )
        SELECT resolved.state_json, oe.digest, oe.bytes
        FROM resolved
        LEFT JOIN objects oe ON oe.digest = resolved.eval_digest";
    if let Ok(mut stmt) = db.prepare_cached(CHAR_USE_SQL) {
        if let Ok(Some((state_json, eval_digest, eval_bytes))) = stmt
            .query_row(rusqlite::params![kind, id, revision], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<Vec<u8>>>(2)?,
                ))
            })
            .optional()
        {
            return (
                decode_eval_blob(eval_digest, eval_bytes),
                decode_state_json(state_json),
            );
        }
    }
    (None, None)
}

fn spawn_character_history_load(
    root: PathBuf,
    recent_refs: Vec<String>,
    ctx: egui::Context,
) -> Arc<OnceLock<Option<Arc<CharacterHistory>>>> {
    let pending = Arc::new(OnceLock::new());
    let out = Arc::clone(&pending);
    std::thread::spawn(move || {
        let loaded = data::open(&root).ok().map(|db| {
            let mut history = CharacterHistory::default();
            let mut found_latest = false;
            for char_use in &recent_refs {
                let (eval, state) = load_decision_eval_and_state(&db, char_use);
                if eval.is_none() && state.is_none() {
                    continue;
                }
                if !found_latest {
                    history.latest_state = state;
                    history.latest_eval = eval;
                    found_latest = true;
                } else {
                    history.prior_eval = eval;
                    break;
                }
            }
            Arc::new(history)
        });
        let _ = out.set(loaded);
        ctx.request_repaint();
    });
    pending
}

impl App {
    pub(super) fn evaluation(&self, view: InputView) -> Option<(Evaluation, bool)> {
        let character = self.snapshot.characters.get(&self.persona)?;
        let part = self.participation(&self.persona);
        let recorded = part["last_evaluation"]
            .as_str()
            .and_then(|r| self.snapshot.evaluations.get(r));
        let contextual = match view {
            InputView::Baseline => false,
            InputView::Recorded => true,
            InputView::Next => {
                let key = (self.work.clone(), self.persona.clone());
                match Basis::observed(&part, self.snapshot.appraisal_provenance.get(&key)) {
                    Basis::Contextual => true,
                    Basis::Baseline => false,
                    _ => return None,
                }
            }
        };
        if contextual {
            let evaluation = recorded?;
            if view == InputView::Next && evaluation.model != character.baseline.model {
                return None;
            }
            Some((evaluation.clone(), true))
        } else {
            Some((character.baseline.clone(), false))
        }
    }

    pub(super) fn sync_character_input(&mut self, ui: &Ui) {
        let manual_id = egui::Id::new((
            "character-input-manual",
            &self.root,
            &self.persona,
            &self.work,
        ));
        if let Some(chosen) = ui.data(|data| data.get_temp::<InputView>(manual_id)) {
            self.character_input = chosen;
            return;
        }
        let next_is_contextual = self
            .evaluation(InputView::Next)
            .is_some_and(|(eval, contextual)| {
                contextual && eval.appraisal.features.values().any(|f| f.value.is_some())
            });
        let recorded_is_contextual =
            self.evaluation(InputView::Recorded)
                .is_some_and(|(eval, contextual)| {
                    contextual && eval.appraisal.features.values().any(|f| f.value.is_some())
                });
        self.character_input = if next_is_contextual {
            InputView::Next
        } else if recorded_is_contextual {
            InputView::Recorded
        } else {
            InputView::Baseline
        };
    }

    pub(super) fn character_counts(&self, ui: &Ui, epoch: u64) -> Arc<CharacterCountsData> {
        let key = CharacterCountsKey {
            root: self.root.clone(),
            persona: self.persona.clone(),
            work: self.work.clone(),
            events_len: self.events.len(),
            first_event_seq: self.events.first().and_then(|e| e["event"].as_i64()),
            last_event_seq: self.events.last().and_then(|e| e["event"].as_i64()),
            cursor: self.cursor,
            decisions_generation: self.decisions_generation,
            last_decision_order: self
                .character_decisions
                .last()
                .and_then(|d| d["order"].as_i64()),
            candidates_len: self.snapshot.candidates.len(),
            development_len: self.records("development").len(),
            assessments_len: self.snapshot.assessments.len(),
            epoch,
        };
        let cache_id = egui::Id::new("character-lab-counts");
        if let Some(cached) = ui
            .ctx()
            .data(|d| d.get_temp::<CachedCharacterCounts>(cache_id))
        {
            if cached.key == key {
                return Arc::clone(&cached.data);
            }
        }

        let mut revision_activations = 0usize;
        let mut recent_regular = 0usize;
        let mut recent_activation_indices = Vec::new();
        for (idx, e) in self.events.iter().enumerate().rev() {
            if e["kind"] == "model_changed" && e["actor"] == self.persona {
                revision_activations += 1;
                let is_rollback = e["body"]["choice"]["kind"] == "rollback";
                if recent_regular < 3 {
                    recent_activation_indices.push(idx);
                    recent_regular += 1;
                } else if is_rollback {
                    // Never truncate rollback transitions out of the activation trail.
                    recent_activation_indices.push(idx);
                }
            }
        }
        let revision_count = if revision_activations > 0 {
            revision_activations
        } else {
            self.snapshot
                .candidates
                .iter()
                .filter(|c| c["body"]["owner"] == self.persona)
                .count()
        };
        let dev_questions = self
            .records("development")
            .iter()
            .filter(|q| q["body"]["owner"] == self.persona)
            .count();
        let comparison_count = self
            .snapshot
            .assessments
            .iter()
            .filter(|r| r["owner"] == self.persona)
            .count();

        let mut dev_decisions_task = 0usize;
        let mut dev_decisions_all = 0usize;
        let mut task_has_evolution = false;
        let mut any_task_has_evolution = epoch > 1;
        let mut latest_stance: Option<LatestStance> = None;
        let mut latest_char_use_decision: Option<Value> = None;
        let mut recent_history_refs: Vec<(String, String)> = Vec::with_capacity(3);

        for d in self.character_decisions.iter().rev() {
            if d["actor"] != self.persona {
                continue;
            }
            dev_decisions_all += 1;
            let same_work = d["work"] == self.work;
            if same_work {
                dev_decisions_task += 1;
                if latest_stance.is_none() {
                    if let Some(stance) = synthesize_decision_v4_stance(d) {
                        latest_stance = Some(LatestStance {
                            stance,
                            accepted_utc: s(d, "accepted_utc").to_owned(),
                            basis: s(d, "basis").to_owned(),
                            judgment_reason: s(&d["judgment"], "reason").trim().to_owned(),
                            response_ref: s(d, "response").to_owned(),
                            has_character_use: d["character_use"].is_string(),
                            decision: d.clone(),
                        });
                    }
                }
                if latest_char_use_decision.is_none() && d["character_use"].is_string() {
                    latest_char_use_decision = Some(d.clone());
                }
                if recent_history_refs.len() < 3 {
                    if let Some(cu) = d["character_use"].as_str() {
                        recent_history_refs.push((s(d, "invocation").to_owned(), cu.to_owned()));
                    }
                }
            }
            if !task_has_evolution || !any_task_has_evolution {
                let has_evo = matches!(
                    d["next_model"]["kind"].as_str(),
                    Some("activate" | "rollback")
                ) || d["operations"]
                    .as_array()
                    .is_some_and(|ops| ops.iter().any(|op| op["tool"] == "persona.patch"));
                if has_evo {
                    any_task_has_evolution = true;
                    if same_work {
                        task_has_evolution = true;
                    }
                }
            }
        }

        let data = Arc::new(CharacterCountsData {
            revision_count,
            dev_questions,
            dev_decisions_task,
            dev_decisions_all,
            comparison_count,
            task_has_evolution,
            any_task_has_evolution,
            latest_stance,
            latest_char_use_decision,
            recent_history_refs,
            recent_activation_indices,
        });
        ui.ctx().data_mut(|d| {
            d.insert_temp(
                cache_id,
                CachedCharacterCounts {
                    key,
                    data: Arc::clone(&data),
                },
            );
        });
        data
    }

    pub(in crate::desktop::neural) fn cached_six_rung_proof(
        &self,
        ui: &Ui,
        character: &data::Character,
        epoch: u64,
    ) -> Arc<super::evolution::SixRungProof> {
        let canonical_key = CanonicalStaircaseKey {
            root: self.root.clone(),
            persona: self.persona.clone(),
            epoch,
            snapshot_generation: self.snapshot_generation,
            decisions_generation: self.decisions_generation,
            adoptions_len: self.records("adoptions").len(),
            development_len: self.records("development").len(),
            assessments_len: self.snapshot.assessments.len(),
            candidates_len: self.snapshot.candidates.len(),
        };
        let slot_key = (self.root.clone(), self.persona.clone(), epoch);
        let ctx = ui.ctx().clone();
        let canonical_result: Option<(Arc<super::evolution::SixRungProof>, bool)> =
            ui.ctx().data_mut(|data| {
                let cache = data.get_temp_mut_or_insert_with(
                    canonical_staircase_cache_id(),
                    CanonicalStaircaseCache::default,
                );
                let idx = if let Some(pos) = cache.entries.iter().position(|(k, _)| *k == slot_key)
                {
                    let last_idx = cache.entries.len() - 1;
                    if pos != last_idx {
                        let item = cache.entries.remove(pos);
                        cache.entries.push(item);
                    }
                    cache.entries.len() - 1
                } else {
                    if cache.entries.len() >= CANONICAL_STAIRCASE_CACHE_MAX {
                        cache.entries.remove(0);
                    }
                    let pending = spawn_canonical_staircase_eval(
                        self.root.clone(),
                        self.persona.clone(),
                        epoch,
                        ctx.clone(),
                    );
                    cache.entries.push((
                        slot_key,
                        CanonicalStaircaseSlot {
                            key: canonical_key.clone(),
                            pending,
                            last: None,
                        },
                    ));
                    cache.entries.len() - 1
                };
                let slot = &mut cache.entries[idx].1;
                if let Some(Some(ready)) = slot.pending.get() {
                    if slot
                        .last
                        .as_ref()
                        .is_none_or(|prev| !Arc::ptr_eq(prev, ready))
                    {
                        slot.last = Some(Arc::clone(ready));
                    }
                }
                if slot.key != canonical_key {
                    slot.key = canonical_key;
                    slot.pending = spawn_canonical_staircase_eval(
                        self.root.clone(),
                        self.persona.clone(),
                        epoch,
                        ctx.clone(),
                    );
                }
                let still_loading = slot.pending.get().is_none();
                slot.last
                    .as_ref()
                    .map(|p| (Arc::clone(p), still_loading))
            });
        if let Some((proof, _still_loading)) = canonical_result {
            return proof;
        }

        let key = SixRungProofKey {
            root: self.root.clone(),
            persona: self.persona.clone(),
            epoch,
            snapshot_generation: self.snapshot_generation,
            character_numerical: character.numerical.clone(),
            has_previous: character.previous.is_some(),
            has_epoch1: character.epoch1.is_some(),
            has_epoch1_baseline: character.epoch1_baseline.is_some(),
            events_len: self.events.len(),
            events_complete: self.snapshot.hydration.events_complete,
            first_event_seq: self.events.first().and_then(|e| e["event"].as_i64()),
            last_event_seq: self.events.last().and_then(|e| e["event"].as_i64()),
            decisions_generation: self.decisions_generation,
            last_decision_order: self
                .character_decisions
                .last()
                .and_then(|d| d["order"].as_i64()),
            adoptions_len: self.records("adoptions").len(),
            development_len: self.records("development").len(),
            assessments_len: self.snapshot.assessments.len(),
            candidates_len: self.snapshot.candidates.len(),
        };
        let cache_id = egui::Id::new("character-lab-six-rung-proof");
        if let Some(cached) = ui
            .ctx()
            .data(|d| d.get_temp::<CachedSixRungProof>(cache_id))
        {
            if cached.key == key {
                return Arc::clone(&cached.proof);
            }
        }
        let mut fallback = self.six_rung_proof_summary(character, epoch);
        fallback.loading = true;
        let proof = Arc::new(fallback);
        ui.ctx().data_mut(|d| {
            d.insert_temp(
                cache_id,
                CachedSixRungProof {
                    key,
                    proof: Arc::clone(&proof),
                },
            );
        });
        proof
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn cached_character_state(
        &self,
        ui: &Ui,
        character: &data::Character,
        contract: &FeatureContract,
        eval_pair: Option<&(Evaluation, bool)>,
        is_what_if: bool,
        history: Option<&Arc<CharacterHistory>>,
        provenance_age: Option<u64>,
    ) -> Option<Arc<Value>> {
        let (evaluation, contextual) = eval_pair?;
        let view = self.character_input;
        let events_len = self.events.len();
        let first_event_seq = self.events.first().and_then(|e| e["event"].as_i64());
        let last_event_seq = self.events.last().and_then(|e| e["event"].as_i64());
        let decisions_generation = self.decisions_generation;
        let cursor = self.cursor;
        let cache_id = egui::Id::new("character-lab-state");

        if let Some(cached) = ui
            .ctx()
            .data(|d| d.get_temp::<CachedCharacterState>(cache_id))
        {
            let history_same = match (&cached.history, history) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            };
            if history_same
                && cached.root == self.root
                && cached.persona == self.persona
                && cached.work == self.work
                && cached.input_view == view
                && cached.is_what_if == is_what_if
                && cached.contextual == *contextual
                && cached.model_digest == character.numerical
                && cached.baseline_model_digest == character.baseline.model
                && cached.eval_model_digest == evaluation.model
                && cached.provenance_age == provenance_age
                && cached.events_len == events_len
                && cached.first_event_seq == first_event_seq
                && cached.last_event_seq == last_event_seq
                && cached.decisions_generation == decisions_generation
                && cached.cursor == cursor
                && cached.eval_appraisal == evaluation.appraisal
            {
                return cached.state.clone();
            }
        }

        let same_model = evaluation.model == character.baseline.model;
        let previous_eval = if is_what_if || view == InputView::Baseline {
            None
        } else if let Some(hist) = history {
            if hist.latest_eval.as_ref() == Some(evaluation) {
                hist.prior_eval.as_ref()
            } else {
                hist.latest_eval.as_ref()
            }
        } else {
            None
        };
        let mut computed: Option<Value> = if same_model {
            projection::character_state_with_history(
                &character.model,
                contract,
                evaluation,
                &character.baseline,
                *contextual,
                previous_eval,
                if is_what_if || view == InputView::Baseline {
                    None
                } else {
                    provenance_age
                },
            )
            .ok()
        } else {
            history.and_then(|h| {
                (h.latest_eval.as_ref() == Some(evaluation))
                    .then(|| h.latest_state.clone())
                    .flatten()
            })
        };
        if !is_what_if {
            if let (Some(state), Some(hist)) = (&mut computed, history) {
                if view != InputView::Baseline
                    && state.get("recent_shifts").is_none()
                    && hist.latest_eval.as_ref() == Some(evaluation)
                {
                    if let Some(saved_recent) = hist
                        .latest_state
                        .as_ref()
                        .and_then(|s| s.get("recent_shifts"))
                        .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
                    {
                        state["recent_shifts"] = saved_recent.clone();
                    }
                }
            }
        }
        let state = computed.map(Arc::new);
        ui.ctx().data_mut(|d| {
            d.insert_temp(
                cache_id,
                CachedCharacterState {
                    root: self.root.clone(),
                    persona: self.persona.clone(),
                    work: self.work.clone(),
                    input_view: view,
                    is_what_if,
                    contextual: *contextual,
                    model_digest: character.numerical.clone(),
                    baseline_model_digest: character.baseline.model.clone(),
                    eval_model_digest: evaluation.model.clone(),
                    eval_appraisal: evaluation.appraisal.clone(),
                    provenance_age,
                    events_len,
                    first_event_seq,
                    last_event_seq,
                    decisions_generation,
                    cursor,
                    history: history.cloned(),
                    state: state.clone(),
                },
            );
        });
        state
    }

    pub(super) fn character_history_from_refs(
        &self,
        ui: &Ui,
        recent_refs: &[(String, String)],
    ) -> Option<Arc<CharacterHistory>> {
        if recent_refs.is_empty() {
            return None;
        }
        let cache_id = egui::Id::new("character-lab-history-cache");
        let slot_key = (self.root.clone(), self.persona.clone(), self.work.clone());
        let owned_refs = || -> (Vec<String>, Vec<String>) {
            let keys = recent_refs.iter().map(|(inv, _)| inv.clone()).collect();
            let refs = recent_refs.iter().map(|(_, char_use)| char_use.clone()).collect();
            (keys, refs)
        };
        let ctx = ui.ctx().clone();
        let now = Instant::now();
        let mut repaint_after = None;
        let result = ui.data_mut(|data| {
            let cache = data.get_temp_mut_or_insert_with(cache_id, CharacterHistoryCache::default);
            let idx = if let Some(pos) = cache.entries.iter().position(|(k, _)| *k == slot_key) {
                let last_idx = cache.entries.len() - 1;
                if pos != last_idx {
                    let item = cache.entries.remove(pos);
                    cache.entries.push(item);
                }
                cache.entries.len() - 1
            } else {
                if cache.entries.len() >= CHARACTER_HISTORY_CACHE_MAX {
                    cache.entries.remove(0);
                }
                let (keys, refs) = owned_refs();
                cache.entries.push((
                    slot_key,
                    CharacterHistorySlot {
                        keys,
                        pending: spawn_character_history_load(
                            self.root.clone(),
                            refs,
                            ctx.clone(),
                        ),
                        last: None,
                        retry_after: None,
                        retry_count: 0,
                    },
                ));
                cache.entries.len() - 1
            };
            let holder = &mut cache.entries[idx].1;
            match holder.pending.get() {
                Some(Some(loaded)) => {
                    if holder
                        .last
                        .as_ref()
                        .is_none_or(|prev| !Arc::ptr_eq(prev, loaded))
                    {
                        holder.last = Some(Arc::clone(loaded));
                    }
                    holder.retry_after = None;
                    holder.retry_count = 0;
                }
                Some(None) => {
                    if holder.retry_count >= CHARACTER_HISTORY_MAX_RETRIES {
                        holder.retry_after = None;
                    } else if holder.retry_after.is_none() {
                        holder.retry_after = Some(now + Duration::from_secs(2));
                    }
                }
                None => {}
            }
            let keys_match = holder.keys.len() == recent_refs.len()
                && holder
                    .keys
                    .iter()
                    .zip(recent_refs.iter())
                    .all(|(k, (inv, _))| k == inv);
            let retry_due = matches!(holder.pending.get(), Some(None))
                && holder.retry_count < CHARACTER_HISTORY_MAX_RETRIES
                && holder.retry_after.is_some_and(|at| now >= at);
            if !keys_match {
                let (keys, refs) = owned_refs();
                holder.keys = keys;
                holder.retry_after = None;
                holder.retry_count = 0;
                holder.pending =
                    spawn_character_history_load(self.root.clone(), refs, ctx.clone());
            } else if retry_due {
                let (keys, refs) = owned_refs();
                holder.keys = keys;
                holder.retry_after = None;
                holder.retry_count = holder.retry_count.saturating_add(1);
                holder.pending =
                    spawn_character_history_load(self.root.clone(), refs, ctx.clone());
            } else if holder.retry_count < CHARACTER_HISTORY_MAX_RETRIES {
                if let Some(at) = holder.retry_after {
                    repaint_after = Some(at.saturating_duration_since(now));
                }
            }
            holder.last.clone()
        });
        if let Some(delay) = repaint_after {
            ctx.request_repaint_after(delay);
        }
        result
    }
}
