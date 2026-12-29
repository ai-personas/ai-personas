//! Deterministic Six-Rung Proof Staircase evaluator over immutable SQLite records.
//! Zero LLM calls and zero scalar maturity scores: every rung is verified
//! independently from retained receipts, forward arithmetic, matched assessments,
//! follow-ups, deliveries, and cross-frontier activity.
use super::{judgment, subject};
use crate::neural::adoption::{self, AdoptionRecord, AdoptionStatus};
use crate::neural::{
    assessment, character, character_paths, context, experience, failure, store, Result,
};
use crate::persona_model::{
    projection, round3, Appraisal, Evaluation, FeatureContract, ModelPackage, Tensor,
};
use clap::Args;
use rusqlite::{params, Connection, OptionalExtension};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Prompt-visible inclination shift threshold at 3-decimal display resolution
/// (stopping sub-display-resolution `+1e-7` zero-prompt-change bypasses).
const MIN_VISIBLE_SHIFT: f64 = 0.005;
const VISIBLE_SHIFT_TOLERANCE: f64 = 1e-9;
const SAMPLE_CHARACTER_USE_LIMIT: usize = 12;

#[derive(Clone, Debug, Args, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Query {
    /// Exact adoption:<id>@rev, model_changed experience, accepted activation/rollback decision, or candidate:<id>@1.
    pub reference: String,
    /// Optional explicit frontier activity ID (or work:<id>@rev) to evaluate cross-frontier transfer on.
    #[arg(long)]
    #[serde(default)]
    pub frontier_work: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RungStatus {
    Verified,
    NotObserved,
    Failed,
    MissingEvidence,
    Unrun,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TransferOutcome {
    HelpfulTransfer,
    NoObservableShift,
    Overcorrection,
    MissedCue,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConfoundCell {
    #[serde(alias = "m0_baseline")]
    E1Baseline,
    #[serde(alias = "m0_evolving")]
    E1Evolving,
    #[serde(alias = "m1_baseline")]
    E2PlusBaseline,
    #[serde(alias = "m1_evolving")]
    E2PlusEvolving,
    BareEngine,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StaircaseVerdict {
    SupportedBenefit,
    NoEffect,
    Regression,
    InsufficientOpportunity,
    MissingEvidence,
    Unrun,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AxisShift {
    pub axis: String,
    pub max_abs_delta: f64,
    pub sample_before: f64,
    pub sample_after: f64,
    pub sample_source: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FrontierWorkSummary {
    pub work: String,
    pub kind: String,
    pub live_uses: usize,
    pub contextual_uses: usize,
    pub contextual_uses_with_shift: usize,
    pub follow_ups_supported: usize,
    pub follow_ups_regressed: usize,
    pub contrary_evidence_count: usize,
    pub deliveries_accepted: usize,
    pub deliveries_rejected: usize,
    #[serde(default)]
    pub independent_reviews_supported: usize,
    #[serde(default)]
    pub independent_reviews_concern: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Rung1WeightsMoved {
    pub status: RungStatus,
    pub owner_bound: bool,
    pub initial_birth: bool,
    pub wrapper_digest_before: Option<String>,
    pub wrapper_digest_after: String,
    pub weight_digest_before: Option<String>,
    pub weight_digest_after: String,
    pub wrapper_changed: Option<bool>,
    pub weight_digest_changed: Option<bool>,
    pub wrapper_only_change: bool,
    pub hidden_units_before: Option<usize>,
    pub hidden_units_after: usize,
    pub parameter_diff_count: usize,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Rung2NeedleShifted {
    pub status: RungStatus,
    pub appraisals_evaluated: usize,
    pub appraisals_with_shift: usize,
    pub baseline_shifted: bool,
    pub baseline_max_abs_delta: f64,
    pub max_abs_delta: f64,
    pub shifted_axes: Vec<AxisShift>,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Rung3ReachedLiveDesk {
    pub status: RungStatus,
    pub adopted: bool,
    pub epoch: Option<u64>,
    pub cache_flush_recorded: bool,
    pub invalidated_contextual_evaluations: usize,
    pub accepted_turns_in_epoch: usize,
    pub verified_live_turns: usize,
    pub original_use_receipts: usize,
    pub verified_contextual_turns: usize,
    pub verified_baseline_turns: usize,
    pub live_turns_with_needle_shift: usize,
    pub unverified_turns: usize,
    pub sample_character_uses: Vec<String>,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Rung4DivergedBlind {
    pub status: RungStatus,
    pub verified_assessments: Vec<String>,
    pub unverified_assessments: usize,
    pub total_cases: usize,
    pub divergent_cases: usize,
    #[serde(default)]
    pub unshifted_divergent_cases: usize,
    pub divergent_fields: BTreeMap<String, usize>,
    pub replay_cases: usize,
    pub hypothetical_cases: usize,
    pub counterexample_present: bool,
    pub bare_engine_control_present: bool,
    pub bare_engine_divergent_cases: usize,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Rung5CraftImproved {
    pub status: RungStatus,
    pub confound_cell: ConfoundCell,
    pub provider_changed: bool,
    pub provider_models_before: Vec<String>,
    pub provider_models_after: Vec<String>,
    pub evolving_resources_used: bool,
    pub rolled_back: bool,
    pub rolled_back_by: Option<String>,
    pub verified_follow_ups: usize,
    pub unverified_follow_ups: usize,
    pub follow_ups_supported: usize,
    #[serde(default)]
    pub independent_follow_ups_supported: usize,
    pub follow_ups_regressed: usize,
    pub contrary_evidence_count: usize,
    pub deliveries_total: usize,
    pub deliveries_accepted: usize,
    pub deliveries_rejected: usize,
    pub independent_reviews_supported: usize,
    pub independent_reviews_concern: usize,
    pub independent_reviews_inconclusive: usize,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Rung6CarriedToNewFrontier {
    pub status: RungStatus,
    pub origin_work: Option<String>,
    pub requested_frontier_work: Option<String>,
    pub transfer_outcome: Option<TransferOutcome>,
    pub frontier_works: Vec<FrontierWorkSummary>,
    pub total_frontier_live_uses: usize,
    pub total_frontier_contextual_uses: usize,
    pub total_frontier_shifts: usize,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StaircaseReport {
    pub reference: String,
    pub owner: String,
    pub transition: String,
    pub adopted: bool,
    pub epoch: Option<u64>,
    pub adoption_reference: Option<String>,
    pub adoption_status: Option<AdoptionStatus>,
    pub model_changed_event: Option<String>,
    pub decision: Option<String>,
    pub candidate: Option<String>,
    pub development: Option<String>,
    pub before_package: Option<String>,
    pub after_package: String,
    pub rung_1: Rung1WeightsMoved,
    pub rung_2: Rung2NeedleShifted,
    pub rung_3: Rung3ReachedLiveDesk,
    pub rung_4: Rung4DivergedBlind,
    pub rung_5: Rung5CraftImproved,
    pub rung_6: Rung6CarriedToNewFrontier,
    pub verdict: StaircaseVerdict,
    pub verdict_reason: String,
    pub scope: String,
}

struct ResolvedTarget {
    owner: String,
    transition: String,
    adopted: bool,
    initial_birth: bool,
    reverts_to_epoch_1: bool,
    epoch: Option<u64>,
    before_digest: Option<String>,
    after_digest: String,
    adoption_reference: Option<String>,
    adoption_record: Option<AdoptionRecord>,
    model_changed_event: Option<String>,
    decision: Option<String>,
    switch_invocation: Option<String>,
    switch_work: Option<String>,
    candidate: Option<String>,
    development: Option<String>,
}

#[derive(Default)]
struct WorkStats {
    live_uses: usize,
    contextual_uses: usize,
    contextual_uses_with_shift: usize,
    any_uses_with_shift: usize,
    follow_ups_supported: usize,
    independent_follow_ups_supported: usize,
    matched_independent_follow_ups_supported: usize,
    follow_ups_regressed: usize,
    contrary_evidence_count: usize,
    unaddressed_contrary_evidence: usize,
    deliveries_total: usize,
    deliveries_accepted: usize,
    deliveries_rejected: usize,
    effective_deliveries_accepted: usize,
    effective_deliveries_rejected: usize,
    matched_effective_deliveries_accepted: usize,
    independent_reviews_supported: usize,
    independent_reviews_concern: usize,
    independent_reviews_inconclusive: usize,
    effective_reviews_supported: usize,
    unresolved_reviews_concern: usize,
    matched_effective_reviews_supported: usize,
}

fn is_visible_axis_shift(before: f64, after: f64) -> bool {
    round3(before) != round3(after)
        && (after - before).abs() >= MIN_VISIBLE_SHIFT - VISIBLE_SHIFT_TOLERANCE
}

fn arms_received_distinct_compass(
    contract: &FeatureContract,
    before: &ModelPackage,
    after: &ModelPackage,
    appraisal: &Appraisal,
) -> Result<bool> {
    let base_appraisal = Appraisal::default();
    let before_base = before
        .evaluate(contract, &base_appraisal)
        .map_err(failure)?;
    let after_base = after
        .evaluate(contract, &base_appraisal)
        .map_err(failure)?;
    let contextual = appraisal.features.values().any(|f| f.value.is_some());
    let before_eval = if contextual {
        before.evaluate(contract, appraisal).map_err(failure)?
    } else {
        before_base.clone()
    };
    let after_eval = if contextual {
        after.evaluate(contract, appraisal).map_err(failure)?
    } else {
        after_base.clone()
    };
    let visible_shift = contract.outputs.iter().any(|axis| {
        let b_now = clean_zero(before_eval.outputs.get(&axis.id).map_or(0.0, |o| o.value));
        let a_now = clean_zero(after_eval.outputs.get(&axis.id).map_or(0.0, |o| o.value));
        if is_visible_axis_shift(b_now, a_now) {
            return true;
        }
        if contextual {
            let b_base = clean_zero(before_base.outputs.get(&axis.id).map_or(0.0, |o| o.value));
            let a_base = clean_zero(after_base.outputs.get(&axis.id).map_or(0.0, |o| o.value));
            if is_visible_axis_shift(b_base, a_base) {
                return true;
            }
        }
        false
    });
    if !visible_shift {
        return Ok(false);
    }
    let weather_status = if contextual { "contextual" } else { "baseline" };
    let before_compass = projection::blind_twin_compass(
        contract,
        &before_base,
        contextual.then_some(&before_eval),
        weather_status,
    );
    let after_compass = projection::blind_twin_compass(
        contract,
        &after_base,
        contextual.then_some(&after_eval),
        weather_status,
    );
    Ok(before_compass != after_compass)
}

struct NeedleAccumulator<'a> {
    contract: &'a FeatureContract,
    before: &'a ModelPackage,
    after: &'a ModelPackage,
    appraisals_evaluated: usize,
    appraisals_with_shift: usize,
    baseline_shifted: bool,
    baseline_max_abs_delta: f64,
    max_abs_delta: f64,
    shifts: BTreeMap<String, AxisShift>,
}

impl<'a> NeedleAccumulator<'a> {
    fn new(
        contract: &'a FeatureContract,
        before: &'a ModelPackage,
        after: &'a ModelPackage,
    ) -> Self {
        Self {
            contract,
            before,
            after,
            appraisals_evaluated: 0,
            appraisals_with_shift: 0,
            baseline_shifted: false,
            baseline_max_abs_delta: 0.0,
            max_abs_delta: 0.0,
            shifts: BTreeMap::new(),
        }
    }

    fn evaluate_appraisal(
        &mut self,
        source: &str,
        appraisal: &Appraisal,
        is_baseline: bool,
    ) -> Result<bool> {
        let before_eval = self
            .before
            .evaluate(self.contract, appraisal)
            .map_err(failure)?;
        let after_eval = self
            .after
            .evaluate(self.contract, appraisal)
            .map_err(failure)?;
        self.appraisals_evaluated += 1;
        let mut shifted = false;
        for axis in &self.contract.outputs {
            let b = clean_zero(before_eval.outputs.get(&axis.id).map_or(0.0, |o| o.value));
            let a = clean_zero(after_eval.outputs.get(&axis.id).map_or(0.0, |o| o.value));
            let abs_delta = clean_zero((a - b).abs());
            if is_visible_axis_shift(b, a) {
                shifted = true;
                if abs_delta > self.max_abs_delta {
                    self.max_abs_delta = abs_delta;
                }
                if is_baseline && abs_delta > self.baseline_max_abs_delta {
                    self.baseline_max_abs_delta = abs_delta;
                }
                let replace = self
                    .shifts
                    .get(&axis.id)
                    .is_none_or(|prev| abs_delta > prev.max_abs_delta);
                if replace {
                    self.shifts.insert(
                        axis.id.clone(),
                        AxisShift {
                            axis: axis.id.clone(),
                            max_abs_delta: abs_delta,
                            sample_before: b,
                            sample_after: a,
                            sample_source: source.to_owned(),
                        },
                    );
                }
            }
        }
        if shifted {
            self.appraisals_with_shift += 1;
            if is_baseline {
                self.baseline_shifted = true;
            }
        }
        Ok(shifted)
    }
}

fn clean_zero(v: f64) -> f64 {
    if v == 0.0 {
        0.0
    } else {
        v
    }
}

fn decision_invocation(decision: &str) -> &str {
    decision
        .strip_prefix("experience:")
        .and_then(|rest| rest.strip_suffix("@1"))
        .unwrap_or(decision)
}

fn normalize_work_id(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_prefix = trimmed.strip_prefix("work:").unwrap_or(trimmed);
    without_prefix
        .split_once('@')
        .map(|(id, _)| id)
        .unwrap_or(without_prefix)
        .to_owned()
}

fn development_id(handle: &str) -> Option<&str> {
    let rest = handle.strip_prefix("development:")?;
    let (id, _) = rest.rsplit_once('@')?;
    (!id.is_empty()).then_some(id)
}

fn event_seq(reference: &str) -> Option<i64> {
    reference
        .strip_prefix("experience:event-")
        .and_then(|rest| rest.strip_suffix("@1"))
        .and_then(|digits| digits.parse::<i64>().ok())
}

fn candidate_development(db: &Connection, candidate_ref: &str) -> Option<String> {
    let rec = store::exact(db, candidate_ref).ok()?;
    if rec.reference.kind != "candidate" {
        return None;
    }
    rec.body["development"].as_str().map(str::to_owned)
}

fn resolve_target(db: &Connection, who: Option<&str>, reference: &str) -> Result<ResolvedTarget> {
    if reference.starts_with("adoption:") {
        let subject = subject::resolve(db, who, reference)?;
        let rec = store::exact(db, reference)?;
        let mut adoption: AdoptionRecord = serde_json::from_value(rec.body)?;
        // Refresh status/supersession from the current head for `(owner, epoch)`
        // so stale `@1` handles cannot mask later rollbacks.
        if let Some(head_rec) = adoption::head_for_epoch(db, &adoption.owner, adoption.epoch)?
            .filter(|h| h.reference.revision > rec.reference.revision)
        {
            if let Ok(head_adoption) = serde_json::from_value::<AdoptionRecord>(head_rec.body) {
                if head_adoption.owner == adoption.owner
                    && head_adoption.epoch == adoption.epoch
                    && head_adoption.wrapper_digest == adoption.wrapper_digest
                    && head_adoption.prior_wrapper_digest == adoption.prior_wrapper_digest
                {
                    adoption = head_adoption;
                }
            }
        }
        let is_imported_compass = subject.detail["imported_compass"].as_bool() == Some(true);
        let transition = subject.detail["kind"]
            .as_str()
            .unwrap_or("activation")
            .to_owned();
        let initial_birth = transition == "initial_activation" || subject.alternate.is_none();
        let switch_invocation = if is_imported_compass {
            None
        } else {
            Some(decision_invocation(&adoption.decision).to_owned())
        };
        let decision = Some(
            subject.detail["decision"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| adoption.decision.clone()),
        );
        let switch_work = (!adoption.work.trim().is_empty()).then(|| adoption.work.clone());
        let candidate = adoption
            .candidate
            .clone()
            .or_else(|| subject.detail["candidate"].as_str().map(str::to_owned));
        let development = adoption
            .development
            .clone()
            .or_else(|| candidate.as_deref().and_then(|c| candidate_development(db, c)));
        return Ok(ResolvedTarget {
            owner: adoption.owner.clone(),
            transition,
            adopted: true,
            initial_birth,
            reverts_to_epoch_1: false,
            epoch: Some(adoption.epoch),
            before_digest: subject.alternate,
            after_digest: subject.supplied,
            adoption_reference: Some(rec.reference.handle()),
            model_changed_event: Some(adoption.model_changed_event.clone()),
            decision,
            switch_invocation,
            switch_work,
            candidate,
            development,
            adoption_record: Some(adoption),
        });
    }

    if reference.starts_with("candidate:") {
        match subject::resolve(db, who, reference) {
            Ok(subject) => {
                let after_digest = subject
                    .alternate
                    .ok_or_else(|| failure("Candidate is missing proposed character package"))?;
                let decision = subject.detail["proposal_decision"]
                    .as_str()
                    .map(str::to_owned);
                let switch_invocation = decision
                    .as_deref()
                    .map(|d| decision_invocation(d).to_owned());
                let development = subject.detail["development"].as_str().map(str::to_owned);
                return Ok(ResolvedTarget {
                    owner: subject.owner,
                    transition: "candidate".into(),
                    adopted: false,
                    initial_birth: false,
                    reverts_to_epoch_1: false,
                    epoch: None,
                    before_digest: Some(subject.supplied),
                    after_digest,
                    adoption_reference: None,
                    adoption_record: None,
                    model_changed_event: None,
                    decision,
                    switch_invocation,
                    switch_work: None,
                    candidate: Some(reference.to_owned()),
                    development,
                });
            }
            Err(err) => {
                if let Ok(rec) = store::exact(db, reference) {
                    if rec.reference.kind == "candidate"
                        && rec.reference.handle() == reference
                        && rec.body["predecessor"].is_null()
                    {
                        let owner = rec.body["owner"]
                            .as_str()
                            .ok_or_else(|| failure("Candidate has no owner"))?
                            .to_owned();
                        if who.is_some_and(|p| p != owner) {
                            return Err(failure("Choose an exact candidate owned by the observer"));
                        }
                        let verified = subject::issued_candidate(db, &owner, reference)?;
                        let after_digest = verified.body["model"]
                            .as_str()
                            .ok_or_else(|| failure("Candidate has no package"))?
                            .to_owned();
                        let call: Option<String> = db
                            .query_row(
                                "SELECT invocation FROM versions WHERE kind='candidate' AND id=?1 AND revision=?2",
                                params![verified.reference.id, verified.reference.revision],
                                |r| r.get::<_, Option<String>>(0),
                            )
                            .optional()?
                            .flatten();
                        let decision = call.as_deref().map(|c| format!("experience:{c}@1"));
                        let development = verified.body["development"].as_str().map(str::to_owned);
                        return Ok(ResolvedTarget {
                            owner,
                            transition: "initial_candidate".into(),
                            adopted: false,
                            initial_birth: true,
                            reverts_to_epoch_1: false,
                            epoch: None,
                            before_digest: None,
                            after_digest,
                            adoption_reference: None,
                            adoption_record: None,
                            model_changed_event: None,
                            decision,
                            switch_invocation: call,
                            switch_work: None,
                            candidate: Some(reference.to_owned()),
                            development,
                        });
                    }
                }
                return Err(err);
            }
        }
    }

    let subject = subject::resolve(db, who, reference)?;
    let is_imported_compass = subject.detail["imported_compass"].as_bool() == Some(true);
    let epoch = subject
        .epoch
        .ok_or_else(|| failure("Model switch is missing recorded epoch"))?;
    let transition = subject.detail["kind"]
        .as_str()
        .unwrap_or("activation")
        .to_owned();
    let initial_birth = transition == "initial_activation" || subject.alternate.is_none();
    let decision = subject.detail["decision"].as_str().map(str::to_owned);
    let switch_invocation = if is_imported_compass {
        None
    } else {
        decision
            .as_deref()
            .map(|d| decision_invocation(d).to_owned())
    };
    let switch_work = subject.detail["work"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    let model_changed_event = subject.detail["reference"].as_str().map(str::to_owned);
    let candidate = subject.detail["candidate"].as_str().map(str::to_owned);

    let mut adoption_reference = None;
    let mut adoption_record = None;
    if let Some(rec) = adoption::head_for_epoch(db, &subject.owner, epoch)? {
        if let Ok(parsed) = serde_json::from_value::<AdoptionRecord>(rec.body) {
            if parsed.owner == subject.owner
                && parsed.epoch == epoch
                && parsed.wrapper_digest == subject.supplied
                && parsed.prior_wrapper_digest == subject.alternate
            {
                adoption_reference = Some(rec.reference.handle());
                adoption_record = Some(parsed);
            }
        }
    }
    let development = adoption_record
        .as_ref()
        .and_then(|a| a.development.clone())
        .or_else(|| candidate.as_deref().and_then(|c| candidate_development(db, c)));

    Ok(ResolvedTarget {
        owner: subject.owner,
        transition,
        adopted: true,
        initial_birth,
        reverts_to_epoch_1: false,
        epoch: Some(epoch),
        before_digest: subject.alternate,
        after_digest: subject.supplied,
        adoption_reference,
        adoption_record,
        model_changed_event,
        decision,
        switch_invocation,
        switch_work,
        candidate,
        development,
    })
}

fn canonical_param_map(pkg: &ModelPackage) -> BTreeMap<(Tensor, usize, usize), f64> {
    let mut map = BTreeMap::new();
    for p in &pkg.parameters {
        if p.value != 0.0 {
            map.insert((p.tensor, p.row, p.column), clean_zero(p.value));
        }
    }
    map
}

fn parameter_diff_count(before: &ModelPackage, after: &ModelPackage) -> usize {
    let before_map = canonical_param_map(before);
    let after_map = canonical_param_map(after);
    let keys: BTreeSet<(Tensor, usize, usize)> = before_map
        .keys()
        .chain(after_map.keys())
        .copied()
        .collect();
    keys.into_iter()
        .filter(|key| {
            before_map.get(key).map(|v| v.to_bits()) != after_map.get(key).map(|v| v.to_bits())
        })
        .count()
}

fn epoch_1_numerical_digest(
    db: &Connection,
    owner: &str,
    contract: &FeatureContract,
) -> Result<Option<String>> {
    if let Ok(origin) = store::exact(db, &format!("persona:{owner}@1")) {
        if origin.body["epoch"].as_u64() == Some(1) {
            if let Some(model_digest) = origin.body["model"].as_str().filter(|s| !s.is_empty()) {
                if let Ok(pkg) = character_paths::package(db, model_digest, owner) {
                    return Ok(Some(pkg.numerical_digest(contract).map_err(failure)?));
                }
            }
        }
    }
    let mut stmt = db.prepare_cached(
        "SELECT e.digest
         FROM events e
         JOIN objects o ON o.digest = e.digest
         WHERE e.actor = ?1 AND e.target = ?1 AND e.kind = 'model_changed'
           AND json_valid(CAST(o.bytes AS TEXT))
           AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT), '$.epoch') END = 1
         ORDER BY e.seq ASC LIMIT 1",
    )?;
    if let Some(digest) = stmt
        .query_row([owner], |r| r.get::<_, String>(0))
        .optional()?
    {
        let body: Value = store::object(db, &digest)?;
        if let Some(model_digest) = body["model"].as_str().filter(|s| !s.is_empty()) {
            if let Ok(pkg) = character_paths::package(db, model_digest, owner) {
                return Ok(Some(pkg.numerical_digest(contract).map_err(failure)?));
            }
        }
        if let Some(num) = body["numerical"].as_str().filter(|s| !s.is_empty()) {
            return Ok(Some(num.to_owned()));
        }
    }
    Ok(None)
}

fn evaluate_rung_1(
    target: &ResolvedTarget,
    contract: &FeatureContract,
    before_pkg: Option<&ModelPackage>,
    after_pkg: &ModelPackage,
) -> Result<Rung1WeightsMoved> {
    let wrapper_digest_after = after_pkg.digest().map_err(failure)?;
    let weight_digest_after = after_pkg.numerical_digest(contract).map_err(failure)?;
    let wrapper_digest_before = before_pkg
        .map(|p| p.digest().map_err(failure))
        .transpose()?;
    let weight_digest_before = before_pkg
        .map(|p| p.numerical_digest(contract).map_err(failure))
        .transpose()?;
    let owner_bound = after_pkg.persona == target.owner
        && wrapper_digest_after == target.after_digest
        && before_pkg.is_none_or(|p| {
            p.persona == target.owner
                && wrapper_digest_before.as_deref() == target.before_digest.as_deref()
        });
    let wrapper_changed = wrapper_digest_before
        .as_deref()
        .map(|b| b != wrapper_digest_after.as_str());
    let weight_digest_changed = weight_digest_before
        .as_deref()
        .map(|b| b != weight_digest_after.as_str());
    let wrapper_only_change =
        wrapper_changed == Some(true) && weight_digest_changed == Some(false);
    let diff_count = before_pkg.map_or(0, |before| parameter_diff_count(before, after_pkg));
    let hidden_units_before = before_pkg.map(|p| p.hidden_units);
    let hidden_units_after = after_pkg.hidden_units;

    let (status, reason) = if !owner_bound {
        (
            RungStatus::Failed,
            "Character package failed single-owner or canonical digest binding".to_owned(),
        )
    } else if target.initial_birth {
        (
            RungStatus::NotObserved,
            "Initial character birth (E1) establishes a starting compass and never counts as maturation".to_owned(),
        )
    } else if target.transition == "rollback" {
        (
            RungStatus::NotObserved,
            "Rollback restores an earlier character package rather than introducing a new maturation edit (never counts as maturation)".to_owned(),
        )
    } else if target.reverts_to_epoch_1 {
        (
            RungStatus::NotObserved,
            "Revised weights match Epoch 1's canonical numerical digest (reversion to starting baseline never counts as maturation)".to_owned(),
        )
    } else if weight_digest_changed == Some(true) {
        (
            RungStatus::Verified,
            format!(
                "{diff_count} canonical parameter(s) moved and inner weight digest changed (wrapper hash verified separately from weight digest)"
            ),
        )
    } else if wrapper_only_change {
        (
            RungStatus::Failed,
            "Wrapper hash changed while inner numerical weight digest remained identical (no literal weight movement)".to_owned(),
        )
    } else {
        (
            RungStatus::Failed,
            "Prior and revised character packages have identical canonical weights".to_owned(),
        )
    };

    Ok(Rung1WeightsMoved {
        status,
        owner_bound,
        initial_birth: target.initial_birth,
        wrapper_digest_before,
        wrapper_digest_after,
        weight_digest_before,
        weight_digest_after,
        wrapper_changed,
        weight_digest_changed,
        wrapper_only_change,
        hidden_units_before,
        hidden_units_after,
        parameter_diff_count: diff_count,
        reason,
    })
}

fn extract_probe_appraisal_from_case(db: &Connection, case: &Value) -> Option<Appraisal> {
    if let Some(raw) = case.get("probe_appraisal").filter(|v| v.is_object()) {
        if let Ok(appraisal) = serde_json::from_value::<Appraisal>(raw.clone()) {
            return Some(appraisal);
        }
    }
    if let Some(digest) = case["original_evaluation"]
        .as_str()
        .and_then(|r| r.strip_prefix("object:"))
    {
        if let Ok(eval) = store::object::<Evaluation>(db, digest) {
            return Some(eval.appraisal);
        }
    }
    None
}

fn collect_candidate_probes(
    db: &Connection,
    candidate_ref: &str,
) -> (Vec<(String, Appraisal)>, Option<String>) {
    let mut probes = Vec::new();
    let mut protection_decision = None;
    let Ok(record) = store::exact(db, candidate_ref) else {
        return (probes, protection_decision);
    };
    if record.reference.kind != "candidate" {
        return (probes, protection_decision);
    }
    let raw_probes = &record.body["probes"];
    if let Some(items) = raw_probes.as_array() {
        for (idx, item) in items.iter().enumerate() {
            let appraisal_val = item
                .get("before")
                .and_then(|v| v.get("appraisal"))
                .or_else(|| item.get("after").and_then(|v| v.get("appraisal")))
                .or_else(|| item.get("appraisal"));
            if let Some(val) = appraisal_val {
                if let Ok(appraisal) = serde_json::from_value::<Appraisal>(val.clone()) {
                    probes.push((format!("candidate_probe[{idx}]"), appraisal));
                }
            }
        }
    } else if let Some(obj) = raw_probes.as_object() {
        if let Some(prot) = obj.get("protection").filter(|v| v.is_object()) {
            protection_decision = prot["decision"].as_str().map(str::to_owned);
        }
        for key in ["trigger", "protection", "auto_contextual_probe"] {
            if let Some(case) = obj.get(key).filter(|v| v.is_object()) {
                if let Some(appraisal) = extract_probe_appraisal_from_case(db, case) {
                    probes.push((format!("candidate_probe:{key}"), appraisal));
                }
            }
        }
        if let Some(extras) = obj.get("extra_decisions").and_then(Value::as_array) {
            for (idx, case) in extras.iter().enumerate() {
                if let Some(appraisal) = extract_probe_appraisal_from_case(db, case) {
                    probes.push((format!("candidate_probe:extra[{idx}]"), appraisal));
                }
            }
        }
    }
    (probes, protection_decision)
}

fn model_changed_cache_flush(
    db: &Connection,
    model_changed_event: Option<&str>,
) -> Result<(bool, usize, Option<i64>)> {
    let Some(event_ref) = model_changed_event else {
        return Ok((false, 0, None));
    };
    let Some(seq) = event_seq(event_ref) else {
        return Ok((false, 0, None));
    };
    let row: Option<(String, String)> = db
        .query_row(
            "SELECT kind, digest FROM events WHERE seq=?1 AND kind IN ('model_changed', 'import')",
            [seq],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((kind, digest)) = row else {
        return Ok((false, 0, Some(seq)));
    };
    let body: Value = store::object(db, &digest)?;
    if kind == "import" {
        return Ok((
            body["origin"].as_str() == Some("imported_compass")
                && body["epoch"].as_u64() == Some(1),
            0,
            Some(seq),
        ));
    }
    match body
        .get("invalidated_contextual_evaluations")
        .and_then(Value::as_array)
    {
        Some(entries) => Ok((true, entries.len(), Some(seq))),
        None => Ok((false, 0, Some(seq))),
    }
}

fn receipt_provider_identity(
    db: &Connection,
    receipt_digest: &str,
) -> (Option<String>, Option<String>) {
    let Ok(attempt) = store::object::<Value>(db, receipt_digest) else {
        return (None, None);
    };
    let reported_model = attempt["reported_model"]
        .as_str()
        .or_else(|| attempt["requested_model"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let effort = attempt["reported_effort"]
        .as_str()
        .or_else(|| attempt["audit"]["wire_reasoning_effort"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());
    let normalized = reported_model
        .as_deref()
        .map(|model| {
            let norm_model = model.to_ascii_lowercase();
            let norm_effort = effort.as_deref().unwrap_or("default");
            format!("{norm_model}@{norm_effort}")
        })
        .or_else(|| {
            attempt["audit"]["configuration_sha256"]
                .as_str()
                .map(str::to_owned)
        });
    (normalized, reported_model)
}

fn snapshot_uses_evolving_resources(snapshot: &context::Snapshot) -> bool {
    if snapshot
        .supplied_references
        .iter()
        .any(|r| r.starts_with("asset:") || r.starts_with("installation:"))
    {
        return true;
    }
    context::supplied_resources(&snapshot.data)
        .iter()
        .any(|source| {
            matches!(source.via, "workspace.open" | "asset.find")
                || source.value["reference"]
                    .as_str()
                    .is_some_and(|r| r.starts_with("asset:") || r.starts_with("installation:"))
        })
}

fn call_ran_evolving_tool(db: &Connection, call: &str) -> Result<bool> {
    let mut stmt = db.prepare_cached(
        "SELECT CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT), '$.tool') END
         FROM events e
         JOIN objects o ON o.digest = e.digest
         WHERE e.invocation = ?1 AND e.kind = 'tool_result'",
    )?;
    let mut rows = stmt.query([call])?;
    while let Some(row) = rows.next()? {
        let tool: Option<String> = row.get(0)?;
        if matches!(
            tool.as_deref(),
            Some(
                "asset.find"
                    | "asset.import"
                    | "workspace.open"
                    | "workspace.write"
                    | "workspace.edit"
                    | "command.local"
                    | "command.run"
                    | "compute.run"
                    | "workcell.dispatch"
                    | "web.search"
                    | "web.browse"
                    | "web.fetch"
            )
        ) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn prior_provider_identities(
    db: &Connection,
    target: &ResolvedTarget,
) -> Result<(BTreeSet<String>, BTreeSet<String>)> {
    let mut configs = BTreeSet::new();
    let mut models = BTreeSet::new();
    // Exclude `switch_invocation` from the prior-epoch craft baseline so an
    // operator upgrade immediately before activation cannot mask provider drift.
    if let (Some(epoch), Some(before_digest)) = (target.epoch, target.before_digest.as_deref()) {
        if epoch > 1 {
            let prior_epoch = i64::try_from(epoch - 1)
                .map_err(|_| failure("Prior character epoch is out of range"))?;
            let mut stmt = db.prepare_cached(
                "SELECT i.id, i.receipt
                 FROM invocations i
                 JOIN objects s ON i.snapshot = s.digest
                 WHERE i.state = 'accepted'
                   AND i.actor = ?1
                   AND i.receipt IS NOT NULL
                   AND json_valid(CAST(s.bytes AS TEXT))
                   AND CASE WHEN json_valid(CAST(s.bytes AS TEXT)) THEN json_extract(CAST(s.bytes AS TEXT), '$.model') END = ?2
                   AND CASE WHEN json_valid(CAST(s.bytes AS TEXT)) THEN json_extract(CAST(s.bytes AS TEXT), '$.epoch') END = ?3",
            )?;
            let mut rows = stmt.query(params![target.owner, before_digest, prior_epoch])?;
            while let Some(row) = rows.next()? {
                let call_id: String = row.get(0)?;
                if target.switch_invocation.as_deref() == Some(call_id.as_str()) {
                    continue;
                }
                let digest: String = row.get(1)?;
                let (cfg, model) = receipt_provider_identity(db, &digest);
                if let Some(c) = cfg {
                    configs.insert(c);
                }
                if let Some(m) = model {
                    models.insert(m);
                }
            }
        }
    }
    Ok((configs, models))
}

fn assessment_matches_candidate_revision(
    db: &Connection,
    target: &ResolvedTarget,
    body: &Value,
) -> bool {
    let comp_kind = body["comparison_kind"]
        .as_str()
        .unwrap_or("candidate_revision");
    if comp_kind != "candidate_revision" {
        return false;
    }
    if let Some(cand) = target.candidate.as_deref() {
        if body["candidate"].as_str() == Some(cand) {
            return true;
        }
    }
    let Some(before_digest) = target.before_digest.as_deref() else {
        return false;
    };
    if body["predecessor"].as_str() != Some(before_digest) {
        return false;
    }
    if let Some(cand_ref) = body["candidate"].as_str() {
        if let Ok(cand) = store::exact(db, cand_ref) {
            if cand.reference.kind == "candidate"
                && cand.body["owner"].as_str() == Some(target.owner.as_str())
                && cand.body["model"].as_str() == Some(target.after_digest.as_str())
            {
                return true;
            }
        }
    }
    body["observations"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|case| {
            let arms = case["arms"].as_array();
            let has_before = arms.is_some_and(|a| {
                a.iter().any(|arm| {
                    arm["arm"].as_str() == Some("active")
                        && arm["model"].as_str() == Some(before_digest)
                })
            });
            let has_after = arms.is_some_and(|a| {
                a.iter().any(|arm| {
                    arm["arm"].as_str() == Some("candidate")
                        && arm["model"].as_str() == Some(target.after_digest.as_str())
                })
            });
            has_before && has_after
        })
}

fn case_appraisal(db: &Connection, case: &Value) -> Option<Appraisal> {
    if let Some(digest) = case["matched_input"]
        .as_str()
        .and_then(|r| r.strip_prefix("object:"))
    {
        if let Ok(fixed) = store::object::<Value>(db, digest) {
            if let Ok(appraisal) = serde_json::from_value::<Appraisal>(fixed["appraisal"].clone()) {
                return Some(appraisal);
            }
        }
    }
    serde_json::from_value::<Appraisal>(case["probe"]["appraisal"].clone()).ok()
}

fn compare_structured_arms(
    arm_a: &Value,
    arm_b: &Value,
    field_counts: Option<&mut BTreeMap<String, usize>>,
) -> bool {
    const FIELDS: [&str; 4] = [
        "judgment",
        "proposed_action",
        "communication",
        "remaining_uncertainty",
    ];
    let mut diverged = false;
    let mut field_counts = field_counts;
    for field in FIELDS {
        let a = arm_a["response"][field].as_str().unwrap_or("").trim();
        let b = arm_b["response"][field].as_str().unwrap_or("").trim();
        if a != b {
            diverged = true;
            if let Some(counts) = field_counts.as_deref_mut() {
                *counts.entry(field.to_owned()).or_insert(0) += 1;
            }
        }
    }
    diverged
}

fn handle_work_id(db: &Connection, owner: &str, handle: &str) -> Option<String> {
    if handle.starts_with("experience:") {
        if let Ok(meta) = experience::metadata(db, Some(owner), handle) {
            if let Some(w) = meta["work"].as_str().filter(|s| !s.is_empty()) {
                return Some(w.to_owned());
            }
        }
        return None;
    }
    if handle.starts_with("work:") {
        let w = normalize_work_id(handle);
        return (!w.is_empty()).then_some(w);
    }
    let rec = store::exact(db, handle).ok()?;
    rec.body["work"]
        .as_str()
        .or_else(|| rec.body["origin_work"].as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn is_strict_package_ancestor(
    db: &Connection,
    owner: &str,
    start: Option<&str>,
    target_ancestor: &str,
) -> bool {
    let mut visited = BTreeSet::new();
    let mut cursor = start.map(str::to_owned);
    while let Some(digest) = cursor {
        if digest == target_ancestor {
            return true;
        }
        if !visited.insert(digest.clone()) {
            break;
        }
        cursor = character_paths::package(db, &digest, owner)
            .ok()
            .and_then(|pkg| pkg.predecessor);
    }
    false
}

fn detect_rollback(
    db: &Connection,
    target: &ResolvedTarget,
) -> Result<(bool, Option<String>, BTreeSet<String>)> {
    let mut rolled_back = false;
    let mut rolled_back_by = None;
    let mut rollback_evidence_works = BTreeSet::new();

    if let Some(adoption) = &target.adoption_record {
        if adoption.status == AdoptionStatus::RolledBack
            || adoption.superseded_by_adoption.is_some()
        {
            rolled_back = true;
            rolled_back_by = adoption.superseded_by_adoption.clone();
            for ev in &adoption.status_evidence {
                if let Some(w) = handle_work_id(db, &target.owner, ev) {
                    rollback_evidence_works.insert(w);
                }
            }
        }
    }

    if let Some(epoch) = target.epoch {
        // Always resolve the current `adoption::head_for_epoch` so stale `@1`
        // handles cannot evade multi-hop rollback detection.
        if let Some(head_rec) = adoption::head_for_epoch(db, &target.owner, epoch)? {
            if let Ok(head) = serde_json::from_value::<AdoptionRecord>(head_rec.body) {
                if head.owner == target.owner
                    && head.epoch == epoch
                    && (head.status == AdoptionStatus::RolledBack
                        || head.superseded_by_adoption.is_some())
                {
                    rolled_back = true;
                    if rolled_back_by.is_none() {
                        rolled_back_by = head.superseded_by_adoption.clone();
                    }
                    for ev in &head.status_evidence {
                        if let Some(w) = handle_work_id(db, &target.owner, ev) {
                            rollback_evidence_works.insert(w);
                        }
                    }
                }
            }
        }

        if let Ok(epoch_i64) = i64::try_from(epoch) {
            let later_switches: Vec<(i64, String, Option<i64>)> = {
                let mut stmt = db.prepare_cached(
                    "SELECT e.seq, e.digest,
                            CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT), '$.epoch') END
                     FROM events e
                     JOIN objects o ON o.digest = e.digest
                     WHERE e.actor = ?1 AND e.target = ?1 AND e.kind = 'model_changed'
                       AND json_valid(CAST(o.bytes AS TEXT))
                       AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT), '$.epoch') END > ?2
                     ORDER BY e.seq ASC",
                )?;
                let rows = stmt.query_map(params![target.owner, epoch_i64], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            for (seq, digest, later_epoch_i64) in later_switches {
                let body: Value = store::object(db, &digest)?;
                if body["choice"]["kind"].as_str() != Some("rollback") {
                    continue;
                }
                let later_epoch = later_epoch_i64.and_then(|e| u64::try_from(e).ok());
                let expected_model = body["choice"]["expected_model"]
                    .as_str()
                    .map(|s| s.strip_prefix("object:").unwrap_or(s));
                let restored_model = body["model"]
                    .as_str()
                    .or_else(|| body["choice"]["model"].as_str())
                    .map(|s| s.strip_prefix("object:").unwrap_or(s));
                let later_adoption = later_epoch
                    .and_then(|ep| adoption::head_for_epoch(db, &target.owner, ep).ok().flatten());
                let later_adoption_restored_earlier = later_adoption
                    .as_ref()
                    .and_then(|r| serde_json::from_value::<AdoptionRecord>(r.body.clone()).ok())
                    .and_then(|a| a.restored_from_epoch)
                    .is_some_and(|restored_ep| restored_ep < epoch);
                let event_restored_earlier = body["restored_from_epoch"]
                    .as_u64()
                    .is_some_and(|restored_ep| restored_ep < epoch);
                let direct_next_rollback = later_epoch == epoch.checked_add(1)
                    && expected_model == Some(target.after_digest.as_str());
                let ancestor_rollback = restored_model.is_some_and(|rm| {
                    rm != target.after_digest.as_str()
                        && is_strict_package_ancestor(
                            db,
                            &target.owner,
                            target.before_digest.as_deref(),
                            rm,
                        )
                });
                if later_adoption_restored_earlier
                    || event_restored_earlier
                    || direct_next_rollback
                    || ancestor_rollback
                {
                    rolled_back = true;
                    if rolled_back_by.is_none() {
                        rolled_back_by = Some(
                            later_adoption
                                .map(|r| r.reference.handle())
                                .unwrap_or_else(|| format!("experience:event-{seq}@1")),
                        );
                    }
                    for ev in body["choice"]["evidence"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                    {
                        if let Some(w) = handle_work_id(db, &target.owner, ev) {
                            rollback_evidence_works.insert(w);
                        }
                    }
                }
            }
        }
    }

    Ok((rolled_back, rolled_back_by, rollback_evidence_works))
}

fn work_kind_label(db: &Connection, work_id: &str) -> Result<String> {
    let Some(record) = store::head(db, "work", work_id)? else {
        return Ok("unknown".to_owned());
    };
    Ok(record.body["kind"]
        .as_str()
        .unwrap_or("task")
        .to_owned())
}

fn record_cited_package_reviews(body: &Value, delivery_handle: &str, out: &mut BTreeSet<(String, String)>) {
    // Inspect ONLY `body["reviews"]` (never `body["evidence"]`, which retains voided older-edition reviews).
    let val = &body["reviews"];
    let iter = val
        .as_str()
        .into_iter()
        .chain(val.as_array().into_iter().flatten().filter_map(Value::as_str));
    for raw in iter {
        if raw.starts_with("package_review:") && raw.contains('@') {
            out.insert((delivery_handle.to_owned(), raw.to_owned()));
        }
    }
}

struct EpochInvocationRow {
    call: String,
    work: String,
    snapshot_digest: String,
    receipt: Option<String>,
    response: Option<String>,
}

#[derive(Default)]
struct IndependentReviewCounts {
    supported: usize,
    concern: usize,
    inconclusive: usize,
}

#[derive(Default)]
struct IndependentReviewSummary {
    total: IndependentReviewCounts,
    by_delivery: BTreeMap<String, IndependentReviewCounts>,
    latest_supported_pos_by_delivery: BTreeMap<String, (Option<i64>, i64)>,
}

struct EpochWindow {
    owner: String,
    epoch: Option<u64>,
    model_changed_seq: Option<i64>,
    next_epoch_switch_seq: Option<i64>,
    switch_version_rowid: Option<i64>,
    next_switch_version_rowid: Option<i64>,
}

struct CreditedDelivery {
    handle: String,
    work: String,
    body: Value,
    provider_matched: bool,
}

type MemberSet = BTreeSet<(String, String)>;
type LatestReviewEntry = (i64, String, String, Option<i64>);

fn is_independent_rung_5_review(
    db: &Connection,
    review_body: &Value,
    target_owner: &str,
    delivery_body: &Value,
) -> bool {
    if !store::is_independent_package_review(review_body, Some(target_owner)) {
        return false;
    }
    if let Some(del_owner) = delivery_body["owner"].as_str().filter(|s| !s.is_empty()) {
        if !store::is_independent_package_review(review_body, Some(del_owner)) {
            return false;
        }
    }
    if review_body["author_kind"].as_str() == Some("operator") {
        return true;
    }
    let Some(author) = review_body["author"].as_str().filter(|s| !s.is_empty()) else {
        return false;
    };
    if let Some(artifacts) = delivery_body["artifacts"].as_array() {
        for item in artifacts {
            let Some(asset_ref) = item.as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            if let Ok(asset) = store::exact(db, asset_ref) {
                if asset.reference.kind == "asset"
                    && asset.body["last_content_author"].as_str() == Some(author)
                {
                    return false;
                }
            }
        }
    }
    true
}

fn version_rowid_and_event_seq(
    db: &Connection,
    kind: &str,
    id: &str,
    revision: i64,
) -> Result<(i64, Option<i64>)> {
    let mut stmt = db.prepare_cached(
        "SELECT rowid, invocation FROM versions WHERE kind=?1 AND id=?2 AND revision=?3",
    )?;
    let row: Option<(i64, Option<String>)> = stmt
        .query_row(params![kind, id, revision], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let Some((ver_rowid, ver_inv)) = row else {
        return Ok((0, None));
    };
    let seq = if let Some(call) = ver_inv.as_deref() {
        let mut ev_stmt =
            db.prepare_cached("SELECT MAX(seq) FROM events WHERE invocation=?1 AND kind=?2")?;
        ev_stmt
            .query_row(params![call, kind], |r| r.get::<_, Option<i64>>(0))
            .optional()?
            .flatten()
    } else {
        None
    };
    Ok((ver_rowid, seq))
}

fn count_independent_reviews_summary(
    db: &Connection,
    owner: &str,
    epoch_deliveries: &BTreeMap<String, (String, Value)>,
    cited_package_reviews: &BTreeSet<(String, String)>,
    verified_epoch_calls: Option<&BTreeSet<String>>,
    epoch_window: Option<&EpochWindow>,
) -> Result<IndependentReviewSummary> {
    let mut summary = IndependentReviewSummary::default();
    if epoch_deliveries.is_empty() {
        return Ok(summary);
    }
    let mut latest_by_delivery_author: BTreeMap<(String, String, String), LatestReviewEntry> =
        BTreeMap::new();
    let mut cached_delivery_members: BTreeMap<String, Option<MemberSet>> = BTreeMap::new();

    let mut consider_review = |delivery_ref: &str,
                               review: &store::Record,
                               del_work: &str,
                               del_body: &Value|
     -> Result<()> {
        if !del_work.is_empty()
            && review.body["work"]
                .as_str()
                .is_some_and(|w| w != del_work)
        {
            return Ok(());
        }
        let expected_members = cached_delivery_members
            .entry(delivery_ref.to_owned())
            .or_insert_with(|| store::delivery_member_set(db, del_body));
        // Enforce empty-artifact symmetry across both post-issue and cited pre-issue loops.
        let Some(expected) = expected_members.as_ref() else {
            return Ok(());
        };
        if store::review_member_set(&review.body).as_ref() != Some(expected) {
            return Ok(());
        }
        if !is_independent_rung_5_review(db, &review.body, owner, del_body) {
            return Ok(());
        }
        let review_handle = review.reference.handle();
        if let (Some(calls), Some(window)) = (verified_epoch_calls, epoch_window) {
            if !is_after_switch_start(db, &review_handle, calls, window)? {
                return Ok(());
            }
        }
        let Some(verdict) = review.body["verdict"]
            .as_str()
            .filter(|v| matches!(*v, "supported" | "concern" | "inconclusive"))
        else {
            return Ok(());
        };
        let (ver_rowid, ev_seq) = version_rowid_and_event_seq(
            db,
            &review.reference.kind,
            &review.reference.id,
            review.reference.revision,
        )?;
        let author_kind = review.body["author_kind"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("persona")
            .to_owned();
        let author_id = review.body["author"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(&review_handle)
            .to_owned();
        let key = (delivery_ref.to_owned(), author_kind, author_id);
        let replace = latest_by_delivery_author.get(&key).is_none_or(|prev| {
            ver_rowid > prev.0 || (ver_rowid == prev.0 && review_handle > prev.1)
        });
        if replace {
            latest_by_delivery_author.insert(
                key,
                (ver_rowid, review_handle, verdict.to_owned(), ev_seq),
            );
        }
        Ok(())
    };

    for review in store::list(db, "package_review")? {
        let Some(delivery_ref) = review.body["subject"]["delivery"].as_str() else {
            continue;
        };
        let Some((del_work, del_body)) = epoch_deliveries.get(delivery_ref) else {
            continue;
        };
        consider_review(delivery_ref, &review, del_work, del_body)?;
    }

    for (del_handle, rev_ref) in cited_package_reviews {
        let Some((del_work, del_body)) = epoch_deliveries.get(del_handle) else {
            continue;
        };
        let Ok(review) = store::exact(db, rev_ref) else {
            continue;
        };
        if review.reference.kind != "package_review" || review.reference.handle() != *rev_ref {
            continue;
        }
        consider_review(del_handle, &review, del_work, del_body)?;
    }

    for ((del_handle, _, _), (ver_rowid, _, verdict, ev_seq)) in latest_by_delivery_author {
        let entry = summary.by_delivery.entry(del_handle.clone()).or_default();
        match verdict.as_str() {
            "supported" => {
                summary.total.supported += 1;
                entry.supported += 1;
                let pos = summary
                    .latest_supported_pos_by_delivery
                    .entry(del_handle)
                    .or_insert((None, 0));
                if let Some(s) = ev_seq {
                    pos.0 = Some(pos.0.map_or(s, |prev| prev.max(s)));
                }
                pos.1 = pos.1.max(ver_rowid);
            }
            "concern" => {
                summary.total.concern += 1;
                entry.concern += 1;
            }
            "inconclusive" => {
                summary.total.inconclusive += 1;
                entry.inconclusive += 1;
            }
            _ => {}
        }
    }

    Ok(summary)
}

#[cfg_attr(not(test), allow(dead_code))]
fn count_independent_reviews_for_deliveries(
    db: &Connection,
    owner: &str,
    epoch_deliveries: &BTreeMap<String, (String, Value)>,
    cited_package_reviews: &BTreeSet<(String, String)>,
) -> Result<IndependentReviewCounts> {
    Ok(count_independent_reviews_summary(
        db,
        owner,
        epoch_deliveries,
        cited_package_reviews,
        None,
        None,
    )?
    .total)
}

fn next_epoch_switch_boundary(
    db: &Connection,
    owner: &str,
    epoch: Option<u64>,
) -> Result<(Option<i64>, Option<i64>)> {
    let Some(ep) = epoch.and_then(|e| i64::try_from(e).ok()) else {
        return Ok((None, None));
    };
    let mut stmt = db.prepare_cached(
        "SELECT e.seq, e.invocation
         FROM events e
         JOIN objects o ON o.digest = e.digest
         WHERE e.actor = ?1 AND e.target = ?1 AND e.kind = 'model_changed'
           AND json_valid(CAST(o.bytes AS TEXT))
           AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT), '$.epoch') END > ?2
         ORDER BY e.seq ASC LIMIT 1",
    )?;
    let row: Option<(i64, Option<String>)> = stmt
        .query_row(params![owner, ep], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let Some((next_seq, next_inv)) = row else {
        return Ok((None, None));
    };
    let next_ver_rowid: Option<i64> = if let Some(call) = next_inv.as_deref() {
        let mut vstmt = db.prepare_cached(
            "SELECT MAX(rowid) FROM versions WHERE kind='persona' AND id=?1 AND invocation=?2",
        )?;
        vstmt
            .query_row(params![owner, call], |r| r.get::<_, Option<i64>>(0))
            .optional()?
            .flatten()
    } else {
        None
    };
    Ok((Some(next_seq), next_ver_rowid))
}

fn invocation_in_window(
    db: &Connection,
    call: &str,
    verified_epoch_calls: &BTreeSet<String>,
    window: &EpochWindow,
    enforce_upper_bound: bool,
) -> Result<Option<bool>> {
    if verified_epoch_calls.contains(call) {
        return Ok(Some(true));
    }
    let mut stmt = db.prepare_cached(
        "SELECT i.actor,
                CASE WHEN json_valid(CAST(s.bytes AS TEXT)) THEN json_extract(CAST(s.bytes AS TEXT), '$.epoch') END,
                CASE WHEN json_valid(CAST(s.bytes AS TEXT)) THEN json_extract(CAST(s.bytes AS TEXT), '$.observation_through') END
         FROM invocations i
         JOIN objects s ON s.digest = i.snapshot
         WHERE i.id = ?1",
    )?;
    let inv_row: Option<(String, Option<i64>, Option<i64>)> = stmt
        .query_row([call], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    if let Some((inv_actor, inv_epoch_opt, obs_through_opt)) = inv_row {
        if inv_actor == window.owner {
            if let Some(inv_ep) = inv_epoch_opt.and_then(|e| u64::try_from(e).ok()) {
                return Ok(Some(if enforce_upper_bound {
                    window.epoch == Some(inv_ep)
                } else {
                    window.epoch.is_some_and(|ep| inv_ep >= ep)
                }));
            }
        }
        let mut ev_stmt =
            db.prepare_cached("SELECT MIN(seq), MAX(seq) FROM events WHERE invocation = ?1")?;
        let (min_seq, max_seq): (Option<i64>, Option<i64>) = ev_stmt
            .query_row([call], |r| Ok((r.get(0)?, r.get(1)?)))?;
        if let (Some(min_s), Some(max_s)) = (min_seq, max_seq) {
            let after_start = window.model_changed_seq.is_some_and(|sw| max_s > sw);
            let before_end = !enforce_upper_bound
                || window.next_epoch_switch_seq.is_none_or(|next| min_s <= next);
            return Ok(Some(after_start && before_end));
        }
        if let Some(obs) = obs_through_opt {
            let after_start = window.model_changed_seq.is_some_and(|sw| obs >= sw);
            let before_end = !enforce_upper_bound
                || window.next_epoch_switch_seq.is_none_or(|next| obs < next);
            return Ok(Some(after_start && before_end));
        }
        return Ok(Some(false));
    }
    let mut ev_stmt =
        db.prepare_cached("SELECT MIN(seq), MAX(seq) FROM events WHERE invocation = ?1")?;
    let (min_seq, max_seq): (Option<i64>, Option<i64>) =
        ev_stmt.query_row([call], |r| Ok((r.get(0)?, r.get(1)?)))?;
    if let (Some(min_s), Some(max_s)) = (min_seq, max_seq) {
        let after_start = window.model_changed_seq.is_some_and(|sw| max_s > sw);
        let before_end = !enforce_upper_bound
            || window.next_epoch_switch_seq.is_none_or(|next| min_s <= next);
        return Ok(Some(after_start && before_end));
    }
    Ok(None)
}

fn handle_in_window(
    db: &Connection,
    item: &str,
    verified_epoch_calls: &BTreeSet<String>,
    window: &EpochWindow,
    enforce_upper_bound: bool,
) -> Result<bool> {
    if let Some(seq) = event_seq(item) {
        let after_start = window.model_changed_seq.is_some_and(|sw| seq > sw);
        let before_end = !enforce_upper_bound
            || window.next_epoch_switch_seq.is_none_or(|next| seq <= next);
        return Ok(after_start && before_end);
    }
    if let Some(call) = item
        .strip_prefix("experience:")
        .and_then(|s| s.strip_suffix("@1"))
    {
        return Ok(invocation_in_window(
            db,
            call,
            verified_epoch_calls,
            window,
            enforce_upper_bound,
        )?
        .unwrap_or(false));
    }
    let Some((kind, rest)) = item.split_once(':') else {
        return Ok(false);
    };
    let Some((id, rev_str)) = rest.rsplit_once('@') else {
        return Ok(false);
    };
    let Ok(rev) = rev_str.parse::<i64>() else {
        return Ok(false);
    };
    let mut stmt = db.prepare_cached(
        "SELECT rowid, invocation FROM versions WHERE kind=?1 AND id=?2 AND revision=?3",
    )?;
    let row: Option<(i64, Option<String>)> = stmt
        .query_row(params![kind, id, rev], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let Some((ver_rowid, ver_inv)) = row else {
        return Ok(false);
    };
    if let Some(call) = ver_inv.as_deref() {
        if let Some(in_win) = invocation_in_window(
            db,
            call,
            verified_epoch_calls,
            window,
            enforce_upper_bound,
        )? {
            return Ok(in_win);
        }
    }
    let after_start = window.switch_version_rowid.is_some_and(|sw| ver_rowid > sw);
    let before_end = !enforce_upper_bound
        || window
            .next_switch_version_rowid
            .is_none_or(|next| ver_rowid <= next);
    Ok(after_start && before_end)
}

fn is_post_switch_handle(
    db: &Connection,
    item: &str,
    verified_epoch_calls: &BTreeSet<String>,
    window: &EpochWindow,
) -> Result<bool> {
    handle_in_window(db, item, verified_epoch_calls, window, true)
}

fn is_after_switch_start(
    db: &Connection,
    item: &str,
    verified_epoch_calls: &BTreeSet<String>,
    window: &EpochWindow,
) -> Result<bool> {
    handle_in_window(db, item, verified_epoch_calls, window, false)
}

fn handle_position(db: &Connection, handle: &str) -> Result<(Option<i64>, Option<i64>)> {
    if let Some(seq) = event_seq(handle) {
        return Ok((Some(seq), None));
    }
    if let Some(call) = handle
        .strip_prefix("experience:")
        .and_then(|s| s.strip_suffix("@1"))
    {
        let mut stmt = db.prepare_cached("SELECT MAX(seq) FROM events WHERE invocation=?1")?;
        let seq: Option<i64> = stmt
            .query_row([call], |r| r.get::<_, Option<i64>>(0))
            .optional()?
            .flatten();
        return Ok((seq, None));
    }
    let Some((kind, rest)) = handle.split_once(':') else {
        return Ok((None, None));
    };
    let Some((id, rev_str)) = rest.rsplit_once('@') else {
        return Ok((None, None));
    };
    let Ok(rev) = rev_str.parse::<i64>() else {
        return Ok((None, None));
    };
    let mut stmt = db.prepare_cached(
        "SELECT rowid, invocation FROM versions WHERE kind=?1 AND id=?2 AND revision=?3",
    )?;
    let row: Option<(i64, Option<String>)> = stmt
        .query_row(params![kind, id, rev], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let Some((ver_rowid, ver_inv)) = row else {
        return Ok((None, None));
    };
    let seq = if let Some(call) = ver_inv.as_deref() {
        let mut ev_stmt = db.prepare_cached("SELECT MAX(seq) FROM events WHERE invocation=?1")?;
        ev_stmt
            .query_row([call], |r| r.get::<_, Option<i64>>(0))
            .optional()?
            .flatten()
    } else {
        None
    };
    Ok((seq, Some(ver_rowid)))
}

fn outcome_event_is_negative(db: &Connection, owner: &str, outcome_kind: &str, body: &Value) -> bool {
    if matches!(
        outcome_kind,
        "decision_rejected"
            | "decision_canceled"
            | "activity_dissolved"
            | "request_declined"
            | "participation_left"
            | "request_left"
            | "handoff_declined"
    ) {
        return true;
    }
    if outcome_kind == "user_acceptance"
        && (body["decision"]["accepted"].as_bool() == Some(false)
            || body["accepted"].as_bool() == Some(false))
    {
        return true;
    }
    if outcome_kind == "package_review" {
        let review_body = body["reference"]
            .as_str()
            .and_then(|r| store::exact(db, r).ok())
            .map(|rec| rec.body);
        let source = review_body.as_ref().unwrap_or(body);
        if source["verdict"].as_str() != Some("supported") {
            return true;
        }
        if !store::is_independent_package_review(source, Some(owner)) {
            return true;
        }
    }
    if outcome_kind == "asset_feedback"
        && matches!(
            body["kind"].as_str(),
            Some("warning" | "issue" | "error" | "problem" | "concern")
        )
    {
        return true;
    }
    if matches!(
        outcome_kind,
        "agreement_response" | "invitation_response" | "handoff_resolved"
    ) && (body["accepted"].as_bool() == Some(false)
        || body["accept"].as_bool() == Some(false)
        || body["declined"].as_bool() == Some(true))
    {
        return true;
    }
    false
}

fn follow_up_outcome_is_independent_positive(
    db: &Connection,
    owner: &str,
    obs: &Value,
    comparison: &Value,
) -> bool {
    let has_visible_shift = comparison["changed_outputs"]
        .as_array()
        .is_some_and(|rows| {
            rows.iter().any(|row| {
                row["before"]
                    .as_f64()
                    .zip(row["after"].as_f64())
                    .is_some_and(|(b, a)| is_visible_axis_shift(b, a))
            })
        });
    if !has_visible_shift {
        return false;
    }
    let decision_work = obs["decision_work"].as_str().unwrap_or("");
    let outcome_work = obs["outcome_work"].as_str().unwrap_or("");
    if decision_work.is_empty() || decision_work != outcome_work {
        return false;
    }
    let outcome_author = obs["outcome_author"].as_str().unwrap_or("");
    if outcome_author.is_empty() || outcome_author == owner {
        return false;
    }
    let outcome_kind = comparison["outcome_kind"].as_str().unwrap_or("");
    if outcome_kind.is_empty() || matches!(outcome_kind, "tool_result" | "model_changed") {
        return false;
    }
    let Some(outcome_ref) = obs["outcome"].as_str().filter(|s| !s.is_empty()) else {
        return false;
    };
    let Ok(read) = experience::read(db, Some(owner), outcome_ref) else {
        return false;
    };
    let record = &read["record"];
    if record["actor"].as_str() != Some(outcome_author)
        || record["work"].as_str() != Some(outcome_work)
        || record["kind"].as_str() != Some(outcome_kind)
    {
        return false;
    }
    !outcome_event_is_negative(db, owner, outcome_kind, &record["body"])
}

pub fn evaluate(db: &Connection, who: Option<&str>, query: &Query) -> Result<StaircaseReport> {
    let mut target = resolve_target(db, who, &query.reference)?;
    let contract = FeatureContract::standard();
    let after_pkg = character_paths::package(db, &target.after_digest, &target.owner)?;
    let before_pkg = target
        .before_digest
        .as_deref()
        .map(|d| character_paths::package(db, d, &target.owner))
        .transpose()?;
    let after_numerical = after_pkg.numerical_digest(&contract).map_err(failure)?;
    let epoch1_numerical = epoch_1_numerical_digest(db, &target.owner, &contract)?;
    target.reverts_to_epoch_1 = !target.initial_birth
        && epoch1_numerical
            .as_deref()
            .is_some_and(|e1| e1 == after_numerical.as_str());
    let non_maturation_revert = target.transition == "rollback" || target.reverts_to_epoch_1;

    // Rung 1: Weights Literally Moved
    let rung_1 = evaluate_rung_1(&target, &contract, before_pkg.as_ref(), &after_pkg)?;

    // Rung 2 accumulator (populated from baseline + candidate probes + assessments + live contextual turns)
    let mut needle = before_pkg
        .as_ref()
        .map(|before| NeedleAccumulator::new(&contract, before, &after_pkg));
    if let Some(acc) = needle.as_mut() {
        acc.evaluate_appraisal("baseline_all_unknown", &Appraisal::default(), true)?;
    }

    let mut protection_decision = None;
    if let Some(cand_ref) = target.candidate.as_deref() {
        let (candidate_probes, prot_dec) = collect_candidate_probes(db, cand_ref);
        protection_decision = prot_dec;
        if let Some(acc) = needle.as_mut() {
            for (label, appraisal) in candidate_probes {
                let _ = acc.evaluate_appraisal(&label, &appraisal, false);
            }
        }
    }

    // Rung 3: Reached the Live Desk (plus live turn appraisals -> Rung 2, provider & evolving resources -> Rung 5, per-work -> Rung 6)
    let (cache_flush_recorded, invalidated_contextual_evaluations, model_changed_seq) =
        model_changed_cache_flush(db, target.model_changed_event.as_deref())?;

    let mut accepted_turns_in_epoch = 0usize;
    let mut verified_live_turns = 0usize;
    let mut original_use_receipts = 0usize;
    let mut verified_contextual_turns = 0usize;
    let mut verified_baseline_turns = 0usize;
    let mut live_turns_with_needle_shift = 0usize;
    let mut unverified_turns = 0usize;
    let mut sample_character_uses = Vec::new();
    let mut verified_epoch_calls = BTreeSet::new();
    let mut call_provider_id: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut work_stats: BTreeMap<String, WorkStats> = BTreeMap::new();
    let mut after_provider_configs = BTreeSet::new();
    let mut after_provider_models = BTreeSet::new();
    let mut first_after_provider_config: Option<String> = None;
    let mut evolving_resources_used = false;

    if let Some(epoch_num) = target.epoch {
        let epoch_i64 =
            i64::try_from(epoch_num).map_err(|_| failure("Recorded epoch is out of range"))?;
        let mut stmt = db.prepare_cached(
            "SELECT i.id, i.work, i.snapshot, i.receipt, i.response
             FROM invocations i
             JOIN objects s ON i.snapshot = s.digest
             WHERE i.state = 'accepted'
               AND i.actor = ?1
               AND json_valid(CAST(s.bytes AS TEXT))
               AND CASE WHEN json_valid(CAST(s.bytes AS TEXT)) THEN json_extract(CAST(s.bytes AS TEXT), '$.model') END = ?2
               AND CASE WHEN json_valid(CAST(s.bytes AS TEXT)) THEN json_extract(CAST(s.bytes AS TEXT), '$.epoch') END = ?3
             ORDER BY i.rowid ASC",
        )?;
        let rows: Vec<EpochInvocationRow> = stmt
            .query_map(params![target.owner, target.after_digest, epoch_i64], |r| {
                Ok(EpochInvocationRow {
                    call: r.get(0)?,
                    work: r.get(1)?,
                    snapshot_digest: r.get(2)?,
                    receipt: r.get(3)?,
                    response: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        for EpochInvocationRow {
            call,
            work,
            snapshot_digest,
            receipt: receipt_opt,
            response: response_opt,
        } in rows
        {
            accepted_turns_in_epoch += 1;
            let (Some(receipt), Some(response)) = (receipt_opt, response_opt) else {
                unverified_turns += 1;
                continue;
            };
            let supplied = match character::verified_supply(db, &call, &receipt, &response) {
                Ok(Some(v)) => v,
                _ => {
                    unverified_turns += 1;
                    continue;
                }
            };
            if supplied["owner"].as_str() != Some(target.owner.as_str())
                || supplied["package"].as_str() != Some(target.after_digest.as_str())
                || supplied["epoch"].as_u64() != Some(epoch_num)
            {
                unverified_turns += 1;
                continue;
            }
            match character::original_use(db, &call, &supplied) {
                Ok(Some(use_ref)) => {
                    original_use_receipts += 1;
                    if sample_character_uses.len() < SAMPLE_CHARACTER_USE_LIMIT {
                        sample_character_uses.push(use_ref);
                    }
                }
                Ok(None) => {}
                Err(_) => {
                    unverified_turns += 1;
                    continue;
                }
            }

            verified_live_turns += 1;
            verified_epoch_calls.insert(call.clone());

            let (cfg, model) = receipt_provider_identity(db, &receipt);
            call_provider_id.insert(call.clone(), cfg.clone());
            if let Some(c) = cfg {
                if first_after_provider_config.is_none() {
                    first_after_provider_config = Some(c.clone());
                }
                after_provider_configs.insert(c);
            }
            if let Some(m) = model {
                after_provider_models.insert(m);
            }

            if !evolving_resources_used {
                if let Ok(snapshot) = store::object::<context::Snapshot>(db, &snapshot_digest) {
                    if snapshot_uses_evolving_resources(&snapshot) {
                        evolving_resources_used = true;
                    }
                }
                if !evolving_resources_used && call_ran_evolving_tool(db, &call)? {
                    evolving_resources_used = true;
                }
            }

            let is_contextual = supplied["contextual"]["outputs"].is_object();
            let turn_shifted = if is_contextual {
                verified_contextual_turns += 1;
                if let (Some(acc), Ok(appraisal)) = (
                    needle.as_mut(),
                    serde_json::from_value::<Appraisal>(supplied["contextual"]["appraisal"].clone()),
                ) {
                    acc.evaluate_appraisal(
                        &format!("live_turn:experience:{call}@1"),
                        &appraisal,
                        false,
                    )
                    .unwrap_or(false)
                } else {
                    false
                }
            } else {
                verified_baseline_turns += 1;
                needle.as_ref().is_some_and(|acc| acc.baseline_shifted)
            };

            if turn_shifted {
                live_turns_with_needle_shift += 1;
            }
            let stats = work_stats.entry(work).or_default();
            stats.live_uses += 1;
            if is_contextual {
                stats.contextual_uses += 1;
                if turn_shifted {
                    stats.contextual_uses_with_shift += 1;
                }
            }
            if turn_shifted {
                stats.any_uses_with_shift += 1;
            }
        }
    }

    let (rung_3_status, rung_3_reason) = if !target.adopted {
        (
            RungStatus::Unrun,
            "Candidate has not been activated onto a live desk yet".to_owned(),
        )
    } else if unverified_turns > 0 && verified_live_turns == 0 {
        (
            RungStatus::Failed,
            format!(
                "All {unverified_turns} accepted turn(s) in this epoch failed input or character_use verification"
            ),
        )
    } else if verified_live_turns == 0 {
        (
            RungStatus::NotObserved,
            "Activated epoch has no accepted live turns yet".to_owned(),
        )
    } else if unverified_turns > 0 {
        (
            RungStatus::Failed,
            format!(
                "{unverified_turns} turn(s) in this epoch failed character supply or original character_use verification"
            ),
        )
    } else if original_use_receipts == 0 {
        (
            RungStatus::MissingEvidence,
            format!(
                "{verified_live_turns} live turn(s) verified, but no original character_use receipt is bound"
            ),
        )
    } else if !cache_flush_recorded {
        (
            RungStatus::MissingEvidence,
            "Live supply verified, but model_changed event is missing invalidated_contextual_evaluations cache-flush record".to_owned(),
        )
    } else {
        (
            RungStatus::Verified,
            format!(
                "{verified_live_turns} live turn(s) ({original_use_receipts} original character_use receipt(s)) verified on the live desk; cache flush recorded ({invalidated_contextual_evaluations} invalidated)"
            ),
        )
    };

    let rung_3 = Rung3ReachedLiveDesk {
        status: rung_3_status,
        adopted: target.adopted,
        epoch: target.epoch,
        cache_flush_recorded,
        invalidated_contextual_evaluations,
        accepted_turns_in_epoch,
        verified_live_turns,
        original_use_receipts,
        verified_contextual_turns,
        verified_baseline_turns,
        live_turns_with_needle_shift,
        unverified_turns,
        sample_character_uses,
        reason: rung_3_reason,
    };

    // Rung 4: Choices Diverged Blind (and feed assessment appraisals -> Rung 2)
    let mut verified_assessments = Vec::new();
    let mut unverified_assessments = 0usize;
    let mut total_cases = 0usize;
    let mut divergent_cases = 0usize;
    let mut unshifted_divergent_cases = 0usize;
    let mut divergent_fields = BTreeMap::new();
    let mut replay_cases = 0usize;
    let mut hypothetical_cases = 0usize;
    let mut protection_case_tested = false;
    let mut explicit_counterexample_probe = false;
    let mut shifting_assessment_cases = 0usize;
    let mut non_shifting_assessment_cases = 0usize;
    let mut bare_engine_control_present = false;
    let mut bare_engine_divergent_cases = 0usize;

    for record in store::list(db, "assessment")? {
        if record.body["owner"].as_str() != Some(target.owner.as_str())
            || record.body["completed"] != true
        {
            continue;
        }
        let comp_kind = record.body["comparison_kind"]
            .as_str()
            .unwrap_or("candidate_revision");

        if comp_kind == "current_character"
            && record.body["active_model"].as_str() == Some(target.after_digest.as_str())
        {
            if assessment::verify(db, &record).is_ok() {
                bare_engine_control_present = true;
                for case in record.body["observations"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    let arms = case["arms"].as_array();
                    let active_arm = arms
                        .into_iter()
                        .flatten()
                        .find(|a| a["arm"].as_str() == Some("active"));
                    let bare_arm = arms
                        .into_iter()
                        .flatten()
                        .find(|a| a["arm"].as_str() == Some("no_character"));
                    if let (Some(a), Some(b)) = (active_arm, bare_arm) {
                        if compare_structured_arms(a, b, None) {
                            bare_engine_divergent_cases += 1;
                        }
                    }
                }
            }
            continue;
        }

        if !assessment_matches_candidate_revision(db, &target, &record.body) {
            continue;
        }

        if assessment::verify(db, &record).is_err() {
            unverified_assessments += 1;
            continue;
        }

        let handle = record.reference.handle();
        verified_assessments.push(handle.clone());

        for (case_idx, case) in record.body["observations"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            total_cases += 1;
            if case["origin"]["kind"].as_str() == Some("hypothetical") {
                hypothetical_cases += 1;
            } else {
                replay_cases += 1;
            }
            if case["probe"]["probe_role"].as_str() == Some("counterexample_non_goal") {
                explicit_counterexample_probe = true;
            }
            if let (Some(prot), Some(replay_ref)) = (
                protection_decision.as_deref(),
                case["probe"]["replay_decision"].as_str(),
            ) {
                if prot == replay_ref {
                    protection_case_tested = true;
                }
            }

            let maybe_appraisal = case_appraisal(db, case);

            if let (Some(acc), Some(appraisal)) = (needle.as_mut(), maybe_appraisal.as_ref()) {
                let _ = acc.evaluate_appraisal(
                    &format!("assessment:{handle}#case-{case_idx}"),
                    appraisal,
                    false,
                );
            }
            let case_shifted = if let (Some(before), Some(appraisal)) =
                (before_pkg.as_ref(), maybe_appraisal.as_ref())
            {
                arms_received_distinct_compass(&contract, before, &after_pkg, appraisal)
                    .unwrap_or(false)
            } else {
                false
            };
            if case_shifted {
                shifting_assessment_cases += 1;
            } else {
                non_shifting_assessment_cases += 1;
            }

            let arms = case["arms"].as_array();
            let active_arm = arms
                .into_iter()
                .flatten()
                .find(|a| a["arm"].as_str() == Some("active"));
            let candidate_arm = arms
                .into_iter()
                .flatten()
                .find(|a| a["arm"].as_str() == Some("candidate"));
            let bare_arm = arms
                .into_iter()
                .flatten()
                .find(|a| a["arm"].as_str() == Some("no_character"));

            if let (Some(active), Some(cand)) = (active_arm, candidate_arm) {
                if case_shifted {
                    if compare_structured_arms(active, cand, Some(&mut divergent_fields)) {
                        divergent_cases += 1;
                    }
                } else if compare_structured_arms(active, cand, None) {
                    unshifted_divergent_cases += 1;
                }
            }
            if let Some(bare) = bare_arm {
                bare_engine_control_present = true;
                if let Some(cand) = candidate_arm {
                    if compare_structured_arms(cand, bare, None) {
                        bare_engine_divergent_cases += 1;
                    }
                }
            }
        }
    }

    let counterexample_present = explicit_counterexample_probe
        || protection_case_tested
        || (shifting_assessment_cases > 0 && non_shifting_assessment_cases > 0);

    let (rung_4_status, rung_4_reason) = if target.initial_birth {
        let note = if bare_engine_control_present {
            format!(
                "Initial birth (E1) has no prior character twin; bare-engine control observed ({bare_engine_divergent_cases} divergent case(s))"
            )
        } else {
            "Initial birth (E1) has no prior character for active-vs-candidate blind comparison".to_owned()
        };
        (RungStatus::NotObserved, note)
    } else if unverified_assessments > 0 && verified_assessments.is_empty() {
        (
            RungStatus::Failed,
            format!("{unverified_assessments} matching assessment(s) failed receipt/input verification"),
        )
    } else if verified_assessments.is_empty() {
        (
            RungStatus::Unrun,
            "No completed verified active-vs-candidate blind comparison exists for this revision".to_owned(),
        )
    } else if divergent_cases == 0 {
        let noise_note = if unshifted_divergent_cases > 0 {
            format!(
                " ({unshifted_divergent_cases} unshifted case(s) showed stochastic phrasing noise only)"
            )
        } else {
            String::new()
        };
        (
            RungStatus::NotObserved,
            format!(
                "Verified blind comparison ran across {total_cases} case(s), but structured responses did not diverge on any case with a prompt-visible compass shift{noise_note}"
            ),
        )
    } else {
        (
            RungStatus::Verified,
            format!(
                "Structured responses diverged in {divergent_cases}/{total_cases} verified blind comparison case(s) with distinct visible compasses (unshifted_stochastic_noise={unshifted_divergent_cases}, counterexample_present={counterexample_present}, bare_engine_control_present={bare_engine_control_present})"
            ),
        )
    };

    let rung_4 = Rung4DivergedBlind {
        status: rung_4_status,
        verified_assessments,
        unverified_assessments,
        total_cases,
        divergent_cases,
        unshifted_divergent_cases,
        divergent_fields,
        replay_cases,
        hypothetical_cases,
        counterexample_present,
        bare_engine_control_present,
        bare_engine_divergent_cases,
        reason: rung_4_reason,
    };

    // Finalize Rung 2 after all appraisal sources (baseline, probes, live turns, assessments) ran
    let rung_2 = if let Some(acc) = needle {
        let mut shifted_axes: Vec<AxisShift> = acc.shifts.into_values().collect();
        shifted_axes.sort_by(|a, b| {
            b.max_abs_delta
                .total_cmp(&a.max_abs_delta)
                .then_with(|| a.axis.cmp(&b.axis))
        });
        let (status, reason) = if rung_1.weight_digest_changed != Some(true) {
            (
                RungStatus::Failed,
                "Inner numerical weights did not change, so no compass needle can shift".to_owned(),
            )
        } else if acc.appraisals_with_shift > 0 && !shifted_axes.is_empty() {
            (
                RungStatus::Verified,
                format!(
                    "{} output axis(es) shifted across {}/{} evaluated appraisal(s) (max |delta| = {:.4}, baseline_shifted = {})",
                    shifted_axes.len(),
                    acc.appraisals_with_shift,
                    acc.appraisals_evaluated,
                    acc.max_abs_delta,
                    acc.baseline_shifted
                ),
            )
        } else if acc.appraisals_evaluated <= 1 {
            (
                RungStatus::MissingEvidence,
                "Only the all-unknown baseline was evaluated and did not shift; supply probes, assessment cases, or contextual turns to test conditional weights".to_owned(),
            )
        } else {
            (
                RungStatus::NotObserved,
                format!(
                    "Weights moved, but zero output needles shifted by a prompt-visible amount (>= {MIN_VISIBLE_SHIFT:.3} at 3-decimal display resolution) across all {} evaluated appraisal(s)",
                    acc.appraisals_evaluated
                ),
            )
        };
        Rung2NeedleShifted {
            status,
            appraisals_evaluated: acc.appraisals_evaluated,
            appraisals_with_shift: acc.appraisals_with_shift,
            baseline_shifted: acc.baseline_shifted,
            baseline_max_abs_delta: acc.baseline_max_abs_delta,
            max_abs_delta: acc.max_abs_delta,
            shifted_axes,
            reason,
        }
    } else {
        Rung2NeedleShifted {
            status: RungStatus::NotObserved,
            appraisals_evaluated: 0,
            appraisals_with_shift: 0,
            baseline_shifted: false,
            baseline_max_abs_delta: 0.0,
            max_abs_delta: 0.0,
            shifted_axes: Vec::new(),
            reason: "Initial character birth (E1) has no prior compass to compute a needle shift against".to_owned(),
        }
    };

    // Rung 5: Craft Actually Improved (follow-ups, deliveries, acceptances, independent reviews, confounds, rollbacks)
    let (before_provider_configs, before_provider_models) = prior_provider_identities(db, &target)?;
    let provider_changed = after_provider_configs.len() > 1
        || (!before_provider_configs.is_empty()
            && !after_provider_configs.is_empty()
            && !after_provider_configs.is_subset(&before_provider_configs));
    let matched_provider_ids: Option<BTreeSet<String>> = if !provider_changed {
        None
    } else if !before_provider_configs.is_empty() {
        Some(before_provider_configs.clone())
    } else {
        first_after_provider_config.map(|p| {
            let mut s = BTreeSet::new();
            s.insert(p);
            s
        })
    };
    let is_call_provider_matched = |call: &str| -> bool {
        let Some(matched) = matched_provider_ids.as_ref() else {
            return true;
        };
        call_provider_id
            .get(call)
            .and_then(Option::as_deref)
            .is_some_and(|p| matched.contains(p))
    };
    let (rolled_back, rolled_back_by, rollback_evidence_works) = detect_rollback(db, &target)?;

    let mut verified_follow_ups = 0usize;
    let mut unverified_follow_ups = 0usize;
    let mut follow_ups_supported = 0usize;
    let mut independent_follow_ups_supported = 0usize;
    let mut matched_independent_follow_ups_supported = 0usize;
    let mut follow_ups_regressed = 0usize;
    let mut contrary_evidence_handles = BTreeSet::new();
    let mut dev_origin_work: Option<String> = None;

    let target_dev_id = target.development.as_deref().and_then(development_id);
    let switch_version_rowid: Option<i64> = if let Some(call) = target.switch_invocation.as_deref() {
        let mut stmt = db.prepare_cached(
            "SELECT MAX(rowid) FROM versions WHERE kind='persona' AND id=?1 AND invocation=?2",
        )?;
        stmt.query_row(params![target.owner, call], |r| r.get::<_, Option<i64>>(0))
            .optional()?
            .flatten()
    } else if target.epoch == Some(1) {
        let mut stmt = db.prepare_cached(
            "SELECT rowid FROM versions WHERE kind='persona' AND id=?1 AND revision=1",
        )?;
        stmt.query_row([&target.owner], |r| r.get(0)).optional()?
    } else {
        None
    };
    let (next_epoch_switch_seq, next_switch_version_rowid) =
        next_epoch_switch_boundary(db, &target.owner, target.epoch)?;
    let epoch_window = EpochWindow {
        owner: target.owner.clone(),
        epoch: target.epoch,
        model_changed_seq,
        next_epoch_switch_seq,
        switch_version_rowid,
        next_switch_version_rowid,
    };

    for dev_record in store::list(db, "development")? {
        if dev_record.body["owner"].as_str() != Some(target.owner.as_str()) {
            continue;
        }
        let matches_dev_id = target_dev_id == Some(dev_record.reference.id.as_str());
        let matches_adoption = dev_record.body["adoptions"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|a| {
                let epoch_match = target.epoch.is_some() && a["epoch"].as_u64() == target.epoch;
                let model_match = a["model"].as_str() == Some(target.after_digest.as_str());
                let cand_match = target.candidate.is_some()
                    && a["candidate"].as_str() == target.candidate.as_deref();
                let dec_match = target.switch_invocation.is_some()
                    && a["decision"].as_str() == target.switch_invocation.as_deref();
                (epoch_match && model_match) || cand_match || dec_match
            });
        if !matches_dev_id && !matches_adoption {
            continue;
        }
        if dev_origin_work.is_none() {
            dev_origin_work = dev_record.body["origin_work"].as_str().map(str::to_owned);
        }

        if let Some(epoch_num) = target.epoch {
            for (idx, entry) in dev_record.body["follow_ups"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                let obs = &entry["observation"];
                let nc = &obs["numerical_comparison"];
                let matches_entry = if nc["epoch"].is_u64() {
                    nc["epoch"].as_u64() == Some(epoch_num)
                        && nc["after"].as_str() == Some(target.after_digest.as_str())
                        && target
                            .switch_invocation
                            .as_deref()
                            .is_none_or(|c| obs["adoption"].as_str().is_none_or(|a| a == c))
                } else {
                    target.switch_invocation.is_some()
                        && obs["adoption"].as_str() == target.switch_invocation.as_deref()
                };
                if !matches_entry {
                    continue;
                }
                match judgment::inspect_follow_up(
                    db,
                    &target.owner,
                    &dev_record.reference.handle(),
                    idx,
                ) {
                    Ok(comparison)
                        if comparison["epoch"].as_u64() == Some(epoch_num)
                            && comparison["after"].as_str()
                                == Some(target.after_digest.as_str()) =>
                    {
                        verified_follow_ups += 1;
                        let fu_work = obs["decision_work"]
                            .as_str()
                            .or_else(|| entry["work"].as_str())
                            .map(str::to_owned);
                        match entry["disposition"].as_str() {
                            Some("supported") => {
                                follow_ups_supported += 1;
                                let is_independent = follow_up_outcome_is_independent_positive(
                                    db,
                                    &target.owner,
                                    obs,
                                    &comparison,
                                );
                                let is_matched = is_independent
                                    && obs["decision"]
                                        .as_str()
                                        .is_some_and(&is_call_provider_matched);
                                if is_independent {
                                    independent_follow_ups_supported += 1;
                                }
                                if is_matched {
                                    matched_independent_follow_ups_supported += 1;
                                }
                                if let Some(w) = fu_work {
                                    let ws = work_stats.entry(w).or_default();
                                    ws.follow_ups_supported += 1;
                                    if is_independent {
                                        ws.independent_follow_ups_supported += 1;
                                    }
                                    if is_matched {
                                        ws.matched_independent_follow_ups_supported += 1;
                                    }
                                }
                            }
                            Some("regressed") => {
                                follow_ups_regressed += 1;
                                if let Some(w) = fu_work {
                                    work_stats.entry(w).or_default().follow_ups_regressed += 1;
                                }
                            }
                            _ => {}
                        }
                    }
                    _ => {
                        unverified_follow_ups += 1;
                    }
                }
            }
        }

        for source in [
            dev_record.body["retained_contrary_evidence"].as_array(),
            dev_record.body["interpretation"]["contrary_evidence"].as_array(),
        ]
        .into_iter()
        .flatten()
        {
            for item in source.iter().filter_map(Value::as_str) {
                if is_post_switch_handle(db, item, &verified_epoch_calls, &epoch_window)? {
                    contrary_evidence_handles.insert(item.to_owned());
                }
            }
        }
    }

    let contrary_evidence_count = contrary_evidence_handles.len();
    for handle in &contrary_evidence_handles {
        if let Some(w) = handle_work_id(db, &target.owner, handle) {
            work_stats.entry(w).or_default().contrary_evidence_count += 1;
        }
    }

    // Post-adoption deliveries (including specialist team deliveries), operator acceptances,
    // and independent package reviews with post-switch attribution and multi-edition resolution.
    let (credited_deliveries, cited_package_reviews) =
        if target.adopted && !verified_epoch_calls.is_empty() {
            collect_credited_deliveries(
                db,
                &target,
                &verified_epoch_calls,
                &epoch_window,
                &call_provider_id,
                matched_provider_ids.as_ref(),
            )?
        } else {
            (Vec::new(), BTreeSet::new())
        };

    let deliveries_total = credited_deliveries.len();
    let mut epoch_deliveries: BTreeMap<String, (String, Value)> = BTreeMap::new();
    let mut deliveries_by_work: BTreeMap<String, Vec<&CreditedDelivery>> = BTreeMap::new();
    for del in &credited_deliveries {
        if !del.work.is_empty() {
            work_stats
                .entry(del.work.clone())
                .or_default()
                .deliveries_total += 1;
        }
        deliveries_by_work
            .entry(del.work.clone())
            .or_default()
            .push(del);
        epoch_deliveries.insert(del.handle.clone(), (del.work.clone(), del.body.clone()));
    }

    let operator_reviews = if epoch_deliveries.is_empty() {
        BTreeMap::new()
    } else {
        store::delivery_reviews(db)?
    };
    let review_summary = count_independent_reviews_summary(
        db,
        &target.owner,
        &epoch_deliveries,
        &cited_package_reviews,
        Some(&verified_epoch_calls),
        Some(&epoch_window),
    )?;

    let mut deliveries_accepted = 0usize;
    let mut deliveries_rejected = 0usize;
    let mut effective_deliveries_accepted = 0usize;
    let mut effective_deliveries_rejected = 0usize;
    let mut matched_effective_deliveries_accepted = 0usize;
    let mut effective_reviews_supported = 0usize;
    let mut unresolved_reviews_concern = 0usize;
    let mut matched_effective_reviews_supported = 0usize;
    // Latest positive independent resolution `(max_event_seq, max_ver_rowid)` per work
    // to determine whether earlier post-switch contrary evidence was subsequently addressed.
    let mut work_positive_resolution: BTreeMap<String, (Option<i64>, Option<i64>)> =
        BTreeMap::new();

    for (work_id, work_deliveries) in &deliveries_by_work {
        let current_brief = if work_id.is_empty() {
            None
        } else {
            store::head(db, "work", work_id)?.map(|h| h.reference.handle())
        };

        let mut latest_reviewed_op_idx: Option<usize> = None;
        for (idx, del) in work_deliveries.iter().enumerate() {
            if let Some(op_rev) = operator_reviews.get(&del.handle) {
                if op_rev["accepted"] == true {
                    deliveries_accepted += 1;
                    latest_reviewed_op_idx = Some(idx);
                    if !work_id.is_empty() {
                        work_stats
                            .entry(work_id.clone())
                            .or_default()
                            .deliveries_accepted += 1;
                    }
                } else if op_rev["accepted"] == false {
                    deliveries_rejected += 1;
                    latest_reviewed_op_idx = Some(idx);
                    if !work_id.is_empty() {
                        work_stats
                            .entry(work_id.clone())
                            .or_default()
                            .deliveries_rejected += 1;
                    }
                }
            }
            if let Some(rc) = review_summary.by_delivery.get(&del.handle) {
                if !work_id.is_empty() {
                    let ws = work_stats.entry(work_id.clone()).or_default();
                    ws.independent_reviews_supported += rc.supported;
                    ws.independent_reviews_concern += rc.concern;
                    ws.independent_reviews_inconclusive += rc.inconclusive;
                }
            }
        }

        // Latest/current-brief operator outcome per work so iterative multi-edition
        // refinement isn't permanently trapped on an earlier superseded draft rejection.
        if let Some(idx) = latest_reviewed_op_idx {
            let del = work_deliveries[idx];
            if let Some(op_rev) = operator_reviews.get(&del.handle) {
                if op_rev["accepted"] == true {
                    effective_deliveries_accepted += 1;
                    if del.provider_matched {
                        matched_effective_deliveries_accepted += 1;
                    }
                    if !work_id.is_empty() {
                        let ws = work_stats.entry(work_id.clone()).or_default();
                        ws.effective_deliveries_accepted += 1;
                        if del.provider_matched {
                            ws.matched_effective_deliveries_accepted += 1;
                        }
                        if let Some(acc_ref) = op_rev["reference"].as_str() {
                            let (acc_seq, acc_rowid) =
                                acceptance_position(db, work_id, acc_ref)?;
                            let (del_seq, del_rowid) = handle_position(db, &del.handle)?;
                            let pos = work_positive_resolution
                                .entry(work_id.clone())
                                .or_insert((None, None));
                            if let Some(s) = acc_seq.or(del_seq) {
                                pos.0 = Some(pos.0.map_or(s, |prev| prev.max(s)));
                            }
                            if let Some(r) = acc_rowid.or(del_rowid) {
                                pos.1 = Some(pos.1.map_or(r, |prev| prev.max(r)));
                            }
                        }
                    }
                } else if op_rev["accepted"] == false {
                    let reviewed_brief = op_rev["reviewed_brief"].as_str();
                    let brief_at_review = op_rev["brief_at_review"].as_str();
                    let brief_amended = reviewed_brief.is_some_and(|rb| {
                        brief_at_review.is_some_and(|bar| bar != rb)
                            || current_brief.as_deref().is_some_and(|cb| cb != rb)
                    });
                    let has_newer_delivery = idx + 1 < work_deliveries.len();
                    let superseded_by_brief_change = brief_amended
                        && (has_newer_delivery
                            || brief_at_review.is_some_and(|bar| reviewed_brief != Some(bar)));
                    if !superseded_by_brief_change {
                        effective_deliveries_rejected += 1;
                        if !work_id.is_empty() {
                            work_stats
                                .entry(work_id.clone())
                                .or_default()
                                .effective_deliveries_rejected += 1;
                        }
                    }
                }
            }
        }

        // Peer package reviews: earlier drafts superseded by a later operator-accepted or
        // cleanly peer-supported edition in the same work do not leave stale unresolved concerns.
        for (idx, del) in work_deliveries.iter().enumerate() {
            let superseded_by_later_edition = work_deliveries[idx + 1..].iter().any(|later| {
                let later_op = operator_reviews.get(&later.handle);
                let later_accepted = later_op.is_some_and(|r| r["accepted"] == true);
                let later_rejected = later_op.is_some_and(|r| r["accepted"] == false);
                let later_clean_peer = !later_rejected
                    && review_summary
                        .by_delivery
                        .get(&later.handle)
                        .is_some_and(|rc| rc.supported > 0 && rc.concern == 0);
                later_accepted || later_clean_peer
            });
            if superseded_by_later_edition {
                continue;
            }
            let Some(rc) = review_summary.by_delivery.get(&del.handle) else {
                continue;
            };
            let op_accepted = operator_reviews
                .get(&del.handle)
                .is_some_and(|r| r["accepted"] == true);
            effective_reviews_supported += rc.supported;
            if rc.supported > 0 && del.provider_matched {
                matched_effective_reviews_supported += rc.supported;
            }
            if !op_accepted {
                unresolved_reviews_concern += rc.concern;
            }
            if !work_id.is_empty() {
                let ws = work_stats.entry(work_id.clone()).or_default();
                ws.effective_reviews_supported += rc.supported;
                if rc.supported > 0 && del.provider_matched {
                    ws.matched_effective_reviews_supported += rc.supported;
                }
                if !op_accepted {
                    ws.unresolved_reviews_concern += rc.concern;
                }
                if rc.supported > 0 && rc.concern == 0 {
                    if let Some(&(rev_seq, rev_rowid)) = review_summary
                        .latest_supported_pos_by_delivery
                        .get(&del.handle)
                    {
                        let pos = work_positive_resolution
                            .entry(work_id.clone())
                            .or_insert((None, None));
                        if let Some(s) = rev_seq {
                            pos.0 = Some(pos.0.map_or(s, |prev| prev.max(s)));
                        }
                        if rev_rowid > 0 {
                            pos.1 = Some(pos.1.map_or(rev_rowid, |prev| prev.max(rev_rowid)));
                        }
                    }
                }
            }
        }
    }

    let mut unaddressed_contrary_evidence = 0usize;
    for handle in &contrary_evidence_handles {
        let w_opt = handle_work_id(db, &target.owner, handle);
        let (h_seq, h_rowid) = handle_position(db, handle)?;
        let addressed = w_opt
            .as_deref()
            .and_then(|w| work_positive_resolution.get(w))
            .is_some_and(|&(res_seq, res_rowid)| {
                let seq_after = h_seq
                    .zip(res_seq)
                    .is_some_and(|(hs, rs)| rs > hs);
                let rowid_after = h_rowid
                    .zip(res_rowid)
                    .is_some_and(|(hr, rr)| rr > hr);
                seq_after || rowid_after
            });
        if !addressed {
            unaddressed_contrary_evidence += 1;
            if let Some(w) = w_opt {
                work_stats
                    .entry(w)
                    .or_default()
                    .unaddressed_contrary_evidence += 1;
            }
        }
    }

    let IndependentReviewCounts {
        supported: independent_reviews_supported,
        concern: independent_reviews_concern,
        inconclusive: independent_reviews_inconclusive,
    } = review_summary.total;

    let confound_cell = if !target.initial_birth
        && !non_maturation_revert
        && rung_1.weight_digest_changed == Some(true)
    {
        if evolving_resources_used {
            ConfoundCell::E2PlusEvolving
        } else {
            ConfoundCell::E2PlusBaseline
        }
    } else if evolving_resources_used {
        ConfoundCell::E1Evolving
    } else {
        ConfoundCell::E1Baseline
    };

    let rung_5_inputs = Rung5Inputs {
        confound_cell,
        provider_changed,
        rolled_back,
        verified_live_turns,
        unverified_follow_ups,
        follow_ups_supported,
        independent_follow_ups_supported,
        matched_independent_follow_ups_supported,
        follow_ups_regressed,
        unaddressed_contrary_evidence,
        deliveries_total,
        deliveries_accepted,
        effective_deliveries_accepted,
        effective_deliveries_rejected,
        matched_effective_deliveries_accepted,
        independent_reviews_supported,
        effective_reviews_supported,
        unresolved_reviews_concern,
        matched_effective_reviews_supported,
    };
    let (rung_5_status, rung_5_reason) = evaluate_rung_5_status(&target, &rung_5_inputs);

    let rung_5 = Rung5CraftImproved {
        status: rung_5_status,
        confound_cell,
        provider_changed,
        provider_models_before: before_provider_models.into_iter().collect(),
        provider_models_after: after_provider_models.into_iter().collect(),
        evolving_resources_used,
        rolled_back,
        rolled_back_by,
        verified_follow_ups,
        unverified_follow_ups,
        follow_ups_supported,
        independent_follow_ups_supported,
        follow_ups_regressed,
        contrary_evidence_count,
        deliveries_total,
        deliveries_accepted,
        deliveries_rejected,
        independent_reviews_supported,
        independent_reviews_concern,
        independent_reviews_inconclusive,
        reason: rung_5_reason,
    };

    // Rung 6: Carried to New Frontier
    let requested_frontier_work = query
        .frontier_work
        .as_deref()
        .map(normalize_work_id)
        .filter(|s| !s.is_empty());
    let rung_6 = evaluate_rung_6(
        db,
        &Rung6Context {
            target: &target,
            rung_2_status: rung_2.status,
            rolled_back,
            provider_changed,
            dev_origin_work,
            requested_frontier_work,
            work_stats: &work_stats,
            rollback_evidence_works: &rollback_evidence_works,
        },
    )?;

    // Overall scientific verdict (six honorable outcomes, zero scalar maturity scores)
    let (verdict, verdict_reason) = compute_verdict(
        &target, &rung_1, &rung_2, &rung_3, &rung_4, &rung_5, &rung_6,
    );

    Ok(StaircaseReport {
        reference: query.reference.clone(),
        owner: target.owner,
        transition: target.transition,
        adopted: target.adopted,
        epoch: target.epoch,
        adoption_reference: target.adoption_reference,
        adoption_status: target.adoption_record.map(|a| a.status),
        model_changed_event: target.model_changed_event,
        decision: target.decision,
        candidate: target.candidate,
        development: target.development,
        before_package: target.before_digest.map(|d| format!("object:{d}")),
        after_package: format!("object:{}", target.after_digest),
        rung_1,
        rung_2,
        rung_3,
        rung_4,
        rung_5,
        rung_6,
        verdict,
        verdict_reason,
        scope: "Deterministic six-rung causal audit over immutable runtime records (zero LLM calls, zero scalar maturity scores). Each rung stands independently; clearing rung k never grants rung k+1.".to_owned(),
    })
}

fn acceptance_position(
    db: &Connection,
    work: &str,
    acceptance_ref: &str,
) -> Result<(Option<i64>, Option<i64>)> {
    let (_, ver_rowid) = handle_position(db, acceptance_ref)?;
    let mut stmt = db.prepare_cached(
        "SELECT MAX(e.seq)
         FROM events e
         JOIN objects o ON o.digest = e.digest
         WHERE e.work = ?1 AND e.kind = 'user_acceptance'
           AND json_valid(CAST(o.bytes AS TEXT))
           AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT), '$.reference') END = ?2",
    )?;
    let ev_seq: Option<i64> = stmt
        .query_row(params![work, acceptance_ref], |r| r.get::<_, Option<i64>>(0))
        .optional()?
        .flatten();
    Ok((ev_seq, ver_rowid))
}

type CreditedDeliveriesResult = (Vec<CreditedDelivery>, BTreeSet<(String, String)>);

fn collect_credited_deliveries(
    db: &Connection,
    target: &ResolvedTarget,
    verified_epoch_calls: &BTreeSet<String>,
    epoch_window: &EpochWindow,
    call_provider_id: &BTreeMap<String, Option<String>>,
    matched_provider_ids: Option<&BTreeSet<String>>,
) -> Result<CreditedDeliveriesResult> {
    let mut credited = Vec::new();
    let mut cited_package_reviews = BTreeSet::new();
    let mut stmt = db.prepare_cached(
        "SELECT id, revision, digest, invocation
         FROM versions
         WHERE kind = 'delivery' AND invocation IS NOT NULL
         ORDER BY rowid ASC",
    )?;
    let rows: Vec<(String, i64, String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut asset_inv_stmt = db.prepare_cached(
        "SELECT invocation FROM versions WHERE kind = 'asset' AND id = ?1 AND revision = ?2",
    )?;

    for (del_id, del_rev, del_digest, del_invocation) in rows {
        let Ok(del_body) = store::object::<Value>(db, &del_digest) else {
            continue;
        };
        let Some(artifacts) = del_body["artifacts"].as_array() else {
            continue;
        };
        if artifacts.is_empty() {
            continue;
        }
        let mut authored_by_target_in_epoch = false;
        let mut any_artifact_in_epoch_window = false;
        let mut contributing_calls: Vec<String> = Vec::new();
        for item in artifacts {
            let Some(asset_ref) = item.as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            let Ok(asset) = store::exact(db, asset_ref) else {
                continue;
            };
            if asset.reference.kind != "asset" || asset.reference.handle() != asset_ref {
                continue;
            }
            let asset_inv: Option<String> = asset_inv_stmt
                .query_row(
                    params![asset.reference.id, asset.reference.revision],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
            if asset.body["last_content_author"].as_str() == Some(target.owner.as_str()) {
                if let Some(call) = asset_inv
                    .as_deref()
                    .filter(|c| verified_epoch_calls.contains(*c))
                {
                    authored_by_target_in_epoch = true;
                    contributing_calls.push(call.to_owned());
                }
            }
            if is_post_switch_handle(db, asset_ref, verified_epoch_calls, epoch_window)? {
                any_artifact_in_epoch_window = true;
            }
        }

        let owner_issued_in_epoch = del_body["owner"].as_str() == Some(target.owner.as_str())
            && verified_epoch_calls.contains(&del_invocation);
        if owner_issued_in_epoch {
            // Require at least one post-switch delivered artifact (closing stale E1 re-delivery replay).
            if !authored_by_target_in_epoch && !any_artifact_in_epoch_window {
                continue;
            }
            contributing_calls.push(del_invocation);
        } else if !authored_by_target_in_epoch {
            // Non-owner team deliveries credit only personas who authored >=1 delivered artifact in this epoch.
            continue;
        }

        let provider_matched = match matched_provider_ids {
            None => true,
            Some(matched) => contributing_calls.iter().any(|c| {
                call_provider_id
                    .get(c)
                    .and_then(Option::as_deref)
                    .is_some_and(|p| matched.contains(p))
            }),
        };

        let del_handle = format!("delivery:{del_id}@{del_rev}");
        let del_work = del_body["work"].as_str().unwrap_or("").to_owned();
        record_cited_package_reviews(&del_body, &del_handle, &mut cited_package_reviews);
        credited.push(CreditedDelivery {
            handle: del_handle,
            work: del_work,
            body: del_body,
            provider_matched,
        });
    }

    Ok((credited, cited_package_reviews))
}

struct Rung5Inputs {
    confound_cell: ConfoundCell,
    provider_changed: bool,
    rolled_back: bool,
    verified_live_turns: usize,
    unverified_follow_ups: usize,
    follow_ups_supported: usize,
    independent_follow_ups_supported: usize,
    matched_independent_follow_ups_supported: usize,
    follow_ups_regressed: usize,
    unaddressed_contrary_evidence: usize,
    deliveries_total: usize,
    deliveries_accepted: usize,
    effective_deliveries_accepted: usize,
    effective_deliveries_rejected: usize,
    matched_effective_deliveries_accepted: usize,
    independent_reviews_supported: usize,
    effective_reviews_supported: usize,
    unresolved_reviews_concern: usize,
    matched_effective_reviews_supported: usize,
}

fn evaluate_rung_5_status(target: &ResolvedTarget, inputs: &Rung5Inputs) -> (RungStatus, String) {
    let positive_craft = inputs.independent_follow_ups_supported > 0
        || inputs.effective_deliveries_accepted > 0
        || inputs.effective_reviews_supported > 0;
    let matched_positive_craft = inputs.matched_independent_follow_ups_supported > 0
        || inputs.matched_effective_deliveries_accepted > 0
        || inputs.matched_effective_reviews_supported > 0;
    let provider_confounds_craft = inputs.provider_changed && !matched_positive_craft;

    if !target.adopted {
        (
            RungStatus::Unrun,
            "Candidate has not been activated onto live work yet".to_owned(),
        )
    } else if target.initial_birth {
        (
            RungStatus::NotObserved,
            "Initial character birth (E1) establishes a starting baseline rather than a craft improvement over a prior character".to_owned(),
        )
    } else if target.transition == "rollback" || target.reverts_to_epoch_1 {
        (
            RungStatus::NotObserved,
            if target.transition == "rollback" {
                "Rollback restores a prior character package rather than establishing new maturation craft improvement".to_owned()
            } else {
                "Weights match Epoch 1's canonical baseline; reversion to starting weights cannot claim maturation craft improvement".to_owned()
            },
        )
    } else if inputs.rolled_back {
        (
            RungStatus::Failed,
            "Adopted revision was subsequently rolled back".to_owned(),
        )
    } else if inputs.follow_ups_regressed > 0 {
        (
            RungStatus::Failed,
            format!(
                "{} verified follow-up(s) recorded regression under this adopted model",
                inputs.follow_ups_regressed
            ),
        )
    } else if inputs.effective_deliveries_rejected > 0
        && inputs.effective_deliveries_rejected >= inputs.effective_deliveries_accepted
    {
        (
            RungStatus::Failed,
            format!(
                "Unresolved post-adoption operator rejections ({}) equal or outnumber accepted works ({})",
                inputs.effective_deliveries_rejected, inputs.effective_deliveries_accepted
            ),
        )
    } else if inputs.unresolved_reviews_concern > 0
        && ((inputs.unresolved_reviews_concern >= inputs.effective_reviews_supported
            && inputs.effective_deliveries_accepted == 0)
            || inputs.unresolved_reviews_concern
                > inputs.effective_reviews_supported + inputs.effective_deliveries_accepted)
    {
        (
            RungStatus::Failed,
            format!(
                "{} unresolved independent package review concern(s) outweigh independent peer/operator craft support (supported={}, accepted={})",
                inputs.unresolved_reviews_concern,
                inputs.effective_reviews_supported,
                inputs.effective_deliveries_accepted
            ),
        )
    } else if inputs.unverified_follow_ups > 0 {
        (
            RungStatus::MissingEvidence,
            format!(
                "{} follow-up record(s) failed provenance verification; complete provenance is required before certifying craft improvement",
                inputs.unverified_follow_ups
            ),
        )
    } else if inputs.effective_deliveries_rejected > 0 {
        (
            RungStatus::MissingEvidence,
            format!(
                "{} unresolved operator delivery rejection(s) remain alongside accepted work(s)",
                inputs.effective_deliveries_rejected
            ),
        )
    } else if inputs.unresolved_reviews_concern > 0 {
        (
            RungStatus::MissingEvidence,
            format!(
                "{} unresolved independent package review concern(s) remain unaddressed",
                inputs.unresolved_reviews_concern
            ),
        )
    } else if inputs.unaddressed_contrary_evidence > 0 {
        (
            RungStatus::MissingEvidence,
            format!(
                "{} post-switch contrary evidence handle(s) remain unaddressed without subsequent independent delivery acceptance or peer support",
                inputs.unaddressed_contrary_evidence
            ),
        )
    } else if inputs.verified_live_turns == 0 {
        (
            RungStatus::Unrun,
            "No verified post-adoption live turns have occurred yet".to_owned(),
        )
    } else if provider_confounds_craft {
        (
            RungStatus::MissingEvidence,
            "Base reasoning model or effort changed across or within the epoch without matched-provider craft evidence to isolate compass benefit".to_owned(),
        )
    } else if positive_craft {
        let provider_note = if inputs.provider_changed {
            ", matched_provider_subset=true"
        } else {
            ""
        };
        (
            RungStatus::Verified,
            format!(
                "Verified independent craft support recorded (independent_follow_ups_supported={}/{}, deliveries_accepted={}/{}, independent_reviews_supported={}, confound_cell={:?}{provider_note})",
                inputs.independent_follow_ups_supported,
                inputs.follow_ups_supported,
                inputs.deliveries_accepted,
                inputs.deliveries_total,
                inputs.independent_reviews_supported,
                inputs.confound_cell
            ),
        )
    } else if inputs.follow_ups_supported > 0 {
        (
            RungStatus::MissingEvidence,
            format!(
                "{} self-reported follow-up(s) recorded, but none cite a non-negative external/independent outcome in the same work with a prompt-visible needle shift; independent craft evidence is required",
                inputs.follow_ups_supported
            ),
        )
    } else {
        (
            RungStatus::MissingEvidence,
            format!(
                "{} live turn(s) observed, but no verified independent follow-up judgment, operator delivery acceptance, or independent package review is recorded yet",
                inputs.verified_live_turns
            ),
        )
    }
}

struct Rung6Context<'a> {
    target: &'a ResolvedTarget,
    rung_2_status: RungStatus,
    rolled_back: bool,
    provider_changed: bool,
    dev_origin_work: Option<String>,
    requested_frontier_work: Option<String>,
    work_stats: &'a BTreeMap<String, WorkStats>,
    rollback_evidence_works: &'a BTreeSet<String>,
}

fn evaluate_rung_6(db: &Connection, ctx: &Rung6Context<'_>) -> Result<Rung6CarriedToNewFrontier> {
    let origin_work = ctx
        .dev_origin_work
        .clone()
        .or_else(|| ctx.target.switch_work.clone());
    let mut origin_works = BTreeSet::new();
    if let Some(w) = &ctx.dev_origin_work {
        origin_works.insert(w.clone());
    }
    if let Some(w) = &ctx.target.switch_work {
        origin_works.insert(w.clone());
    }

    if let Some(req) = &ctx.requested_frontier_work {
        if origin_works.contains(req) {
            return Err(failure(format!(
                "Requested frontier_work '{req}' matches the revision's origin activity; choose a distinct non-origin task activity"
            )));
        }
    }

    let mut requested_social_excluded = false;
    let mut excluded_social_works = 0usize;
    let mut frontier_work_ids: Vec<String> = Vec::new();
    if let Some(req) = &ctx.requested_frontier_work {
        if work_kind_label(db, req)? == "social" {
            requested_social_excluded = true;
            excluded_social_works += 1;
        } else {
            frontier_work_ids.push(req.clone());
        }
    } else {
        for w in ctx.work_stats.keys() {
            if origin_works.contains(w) {
                continue;
            }
            if work_kind_label(db, w)? == "social" {
                excluded_social_works += 1;
                continue;
            }
            frontier_work_ids.push(w.clone());
        }
    }

    let mut frontier_works = Vec::with_capacity(frontier_work_ids.len());
    let mut total_frontier_live_uses = 0usize;
    let mut total_frontier_contextual_uses = 0usize;
    let mut total_frontier_shifts = 0usize;
    let mut frontier_any_shifts = 0usize;
    let mut frontier_follow_ups_supported = 0usize;
    let mut frontier_independent_follow_ups_supported = 0usize;
    let mut frontier_matched_independent_follow_ups_supported = 0usize;
    let mut frontier_follow_ups_regressed = 0usize;
    let mut frontier_contrary_evidence = 0usize;
    let mut frontier_unaddressed_contrary = 0usize;
    let mut frontier_deliveries_total = 0usize;
    let mut frontier_effective_deliveries_accepted = 0usize;
    let mut frontier_effective_deliveries_rejected = 0usize;
    let mut frontier_matched_effective_deliveries_accepted = 0usize;
    let mut frontier_effective_reviews_supported = 0usize;
    let mut frontier_unresolved_reviews_concern = 0usize;
    let mut frontier_matched_effective_reviews_supported = 0usize;
    let mut frontier_triggered_rollback = false;

    for w in frontier_work_ids {
        let kind = work_kind_label(db, &w)?;
        let stats = ctx.work_stats.get(&w);
        let live_uses = stats.map_or(0, |s| s.live_uses);
        let contextual_uses = stats.map_or(0, |s| s.contextual_uses);
        let contextual_uses_with_shift = stats.map_or(0, |s| s.contextual_uses_with_shift);
        let any_uses_with_shift = stats.map_or(0, |s| s.any_uses_with_shift);
        let fu_sup = stats.map_or(0, |s| s.follow_ups_supported);
        let fu_ind_sup = stats.map_or(0, |s| s.independent_follow_ups_supported);
        let fu_matched_ind_sup = stats.map_or(0, |s| s.matched_independent_follow_ups_supported);
        let fu_reg = stats.map_or(0, |s| s.follow_ups_regressed);
        let contrary = stats.map_or(0, |s| s.contrary_evidence_count);
        let unaddr_contrary = stats.map_or(0, |s| s.unaddressed_contrary_evidence);
        let del_tot = stats.map_or(0, |s| s.deliveries_total);
        let del_acc = stats.map_or(0, |s| s.deliveries_accepted);
        let del_rej = stats.map_or(0, |s| s.deliveries_rejected);
        let eff_del_acc = stats.map_or(0, |s| s.effective_deliveries_accepted);
        let eff_del_rej = stats.map_or(0, |s| s.effective_deliveries_rejected);
        let matched_eff_del_acc = stats.map_or(0, |s| s.matched_effective_deliveries_accepted);
        let rev_sup = stats.map_or(0, |s| s.independent_reviews_supported);
        let rev_con = stats.map_or(0, |s| s.independent_reviews_concern);
        let eff_rev_sup = stats.map_or(0, |s| s.effective_reviews_supported);
        let unres_rev_con = stats.map_or(0, |s| s.unresolved_reviews_concern);
        let matched_eff_rev_sup = stats.map_or(0, |s| s.matched_effective_reviews_supported);

        if ctx.rollback_evidence_works.contains(&w) {
            frontier_triggered_rollback = true;
        }
        total_frontier_live_uses += live_uses;
        total_frontier_contextual_uses += contextual_uses;
        total_frontier_shifts += contextual_uses_with_shift;
        frontier_any_shifts += any_uses_with_shift;
        frontier_follow_ups_supported += fu_sup;
        frontier_independent_follow_ups_supported += fu_ind_sup;
        frontier_matched_independent_follow_ups_supported += fu_matched_ind_sup;
        frontier_follow_ups_regressed += fu_reg;
        frontier_contrary_evidence += contrary;
        frontier_unaddressed_contrary += unaddr_contrary;
        frontier_deliveries_total += del_tot;
        frontier_effective_deliveries_accepted += eff_del_acc;
        frontier_effective_deliveries_rejected += eff_del_rej;
        frontier_matched_effective_deliveries_accepted += matched_eff_del_acc;
        frontier_effective_reviews_supported += eff_rev_sup;
        frontier_unresolved_reviews_concern += unres_rev_con;
        frontier_matched_effective_reviews_supported += matched_eff_rev_sup;

        frontier_works.push(FrontierWorkSummary {
            work: w,
            kind,
            live_uses,
            contextual_uses,
            contextual_uses_with_shift,
            follow_ups_supported: fu_sup,
            follow_ups_regressed: fu_reg,
            contrary_evidence_count: contrary,
            deliveries_accepted: del_acc,
            deliveries_rejected: del_rej,
            independent_reviews_supported: rev_sup,
            independent_reviews_concern: rev_con,
        });
    }

    let frontier_positive_craft = frontier_independent_follow_ups_supported > 0
        || frontier_effective_deliveries_accepted > 0
        || frontier_effective_reviews_supported > 0;
    let frontier_matched_positive_craft = frontier_matched_independent_follow_ups_supported > 0
        || frontier_matched_effective_deliveries_accepted > 0
        || frontier_matched_effective_reviews_supported > 0;
    let frontier_provider_confounds = ctx.provider_changed && !frontier_matched_positive_craft;

    let (rung_6_status, transfer_outcome, rung_6_reason) = if !ctx.target.adopted {
        (
            RungStatus::Unrun,
            None,
            "Candidate has not been activated onto any live activity yet".to_owned(),
        )
    } else if ctx.target.initial_birth {
        (
            RungStatus::NotObserved,
            None,
            "Initial character birth (E1) has no prior patch to evaluate cross-frontier transfer".to_owned(),
        )
    } else if ctx.target.transition == "rollback" || ctx.target.reverts_to_epoch_1 {
        (
            RungStatus::NotObserved,
            None,
            "Rollback or reversion to Epoch 1 baseline cannot claim cross-frontier maturation transfer".to_owned(),
        )
    } else if requested_social_excluded {
        (
            RungStatus::NotObserved,
            None,
            "Requested frontier activity is a social fellowship room (kind=social) and is excluded from task-transfer frontiers".to_owned(),
        )
    } else if total_frontier_live_uses == 0 {
        let social_note = if excluded_social_works > 0 {
            format!(" ({excluded_social_works} social fellowship room(s) excluded)")
        } else {
            String::new()
        };
        (
            RungStatus::NotObserved,
            None,
            format!(
                "No live uses have occurred yet in a distinct non-origin task frontier activity{social_note}"
            ),
        )
    } else if frontier_follow_ups_regressed > 0
        || frontier_effective_deliveries_rejected > 0
        || (frontier_unresolved_reviews_concern > 0
            && ((frontier_unresolved_reviews_concern >= frontier_effective_reviews_supported
                && frontier_effective_deliveries_accepted == 0)
                || frontier_unresolved_reviews_concern
                    > frontier_effective_reviews_supported
                        + frontier_effective_deliveries_accepted))
        || (ctx.rolled_back && (frontier_triggered_rollback || frontier_contrary_evidence > 0))
    {
        (
            RungStatus::Failed,
            Some(TransferOutcome::Overcorrection),
            format!(
                "Frontier activity recorded regression, rejection, or unresolved peer concern (follow_ups_regressed={frontier_follow_ups_regressed}, effective_deliveries_rejected={frontier_effective_deliveries_rejected}, unresolved_reviews_concern={frontier_unresolved_reviews_concern}, contrary_evidence={frontier_contrary_evidence})"
            ),
        )
    } else if frontier_any_shifts == 0 && ctx.rung_2_status == RungStatus::Verified {
        (
            RungStatus::NotObserved,
            Some(TransferOutcome::MissedCue),
            format!(
                "Persona worked across {total_frontier_live_uses} turn(s) in a frontier activity, but the revised weights never shifted inclinations visibly on frontier weather (contextual_uses={total_frontier_contextual_uses}, contextual_shifts=0)"
            ),
        )
    } else if frontier_any_shifts == 0 {
        (
            RungStatus::NotObserved,
            Some(TransferOutcome::NoObservableShift),
            format!(
                "Frontier activity ran {total_frontier_live_uses} live turn(s) without any prompt-visible inclination shift"
            ),
        )
    } else if frontier_unresolved_reviews_concern > 0 || frontier_unaddressed_contrary > 0 {
        (
            RungStatus::MissingEvidence,
            Some(TransferOutcome::NoObservableShift),
            format!(
                "Frontier activity has unresolved peer concern(s) ({frontier_unresolved_reviews_concern}) or unaddressed contrary evidence ({frontier_unaddressed_contrary})"
            ),
        )
    } else if frontier_positive_craft {
        if frontier_provider_confounds {
            (
                RungStatus::MissingEvidence,
                Some(TransferOutcome::HelpfulTransfer),
                "Frontier transfer showed positive outcomes with shifted inclinations, but base reasoning model/effort changed without matched-provider frontier evidence".to_owned(),
            )
        } else {
            (
                RungStatus::Verified,
                Some(TransferOutcome::HelpfulTransfer),
                format!(
                    "Compass shift carried to {} frontier activity(ies) with supporting independent craft outcomes (live_uses={total_frontier_live_uses}, contextual_shifts={total_frontier_shifts}, independent_follow_ups_supported={frontier_independent_follow_ups_supported}, deliveries_accepted={frontier_effective_deliveries_accepted}, peer_reviews_supported={frontier_effective_reviews_supported})",
                    frontier_works.len()
                ),
            )
        }
    } else {
        let extra = if frontier_deliveries_total > 0 {
            format!(", deliveries_awaiting_review={frontier_deliveries_total}")
        } else if frontier_follow_ups_supported > 0 {
            format!(", self_reported_follow_ups={frontier_follow_ups_supported}")
        } else {
            String::new()
        };
        (
            RungStatus::MissingEvidence,
            Some(TransferOutcome::NoObservableShift),
            format!(
                "Frontier activity had {total_frontier_live_uses} live turn(s) (shifted={frontier_any_shifts}{extra}), awaiting verified independent follow-up, operator delivery acceptance, or independent package review"
            ),
        )
    };

    Ok(Rung6CarriedToNewFrontier {
        status: rung_6_status,
        origin_work,
        requested_frontier_work: ctx.requested_frontier_work.clone(),
        transfer_outcome,
        frontier_works,
        total_frontier_live_uses,
        total_frontier_contextual_uses,
        total_frontier_shifts,
        reason: rung_6_reason,
    })
}

fn compute_verdict(
    target: &ResolvedTarget,
    rung_1: &Rung1WeightsMoved,
    rung_2: &Rung2NeedleShifted,
    rung_3: &Rung3ReachedLiveDesk,
    rung_4: &Rung4DivergedBlind,
    rung_5: &Rung5CraftImproved,
    rung_6: &Rung6CarriedToNewFrontier,
) -> (StaircaseVerdict, String) {
    if target.initial_birth {
        return (
            StaircaseVerdict::Unrun,
            "Initial character birth (E1) establishes a starting compass rather than a maturation claim".to_owned(),
        );
    }

    if target.transition == "rollback" {
        return (
            StaircaseVerdict::Unrun,
            "Rollback restores an earlier character package rather than advancing maturation".to_owned(),
        );
    }

    if target.reverts_to_epoch_1 {
        return (
            StaircaseVerdict::NoEffect,
            "Revised weights revert to Epoch 1's canonical numerical baseline and cannot earn a maturation verdict".to_owned(),
        );
    }

    let rung_5_provenance_only = rung_5.status == RungStatus::Failed
        && rung_5.unverified_follow_ups > 0
        && !rung_5.rolled_back
        && rung_5.follow_ups_regressed == 0
        && rung_5.deliveries_rejected == 0
        && rung_5.independent_reviews_concern == 0
        && rung_5.contrary_evidence_count == 0;

    if rung_5.rolled_back
        || rung_5.follow_ups_regressed > 0
        || (rung_5.status == RungStatus::Failed && !rung_5_provenance_only)
        || rung_6.transfer_outcome == Some(TransferOutcome::Overcorrection)
    {
        return (
            StaircaseVerdict::Regression,
            "Observed rollback, regressed follow-up, rejected delivery, or frontier overcorrection under this revision".to_owned(),
        );
    }

    if rung_1.status == RungStatus::Failed {
        return (
            StaircaseVerdict::NoEffect,
            rung_1.reason.clone(),
        );
    }

    if rung_2.status == RungStatus::NotObserved || rung_2.status == RungStatus::Failed {
        return (
            StaircaseVerdict::NoEffect,
            rung_2.reason.clone(),
        );
    }

    if !target.adopted {
        if rung_4.status == RungStatus::NotObserved {
            return (
                StaircaseVerdict::NoEffect,
                "Unadopted candidate did not diverge in verified blind comparison".to_owned(),
            );
        }
        return (
            StaircaseVerdict::Unrun,
            "Candidate has not been activated onto a live desk yet; Rungs 3, 5, and 6 remain unrun".to_owned(),
        );
    }

    if rung_3.status == RungStatus::Failed
        || rung_4.status == RungStatus::Failed
        || rung_5_provenance_only
    {
        return (
            StaircaseVerdict::MissingEvidence,
            if rung_5_provenance_only {
                rung_5.reason.clone()
            } else {
                "One or more live supply receipts or blind comparison records failed provenance verification".to_owned()
            },
        );
    }

    if rung_3.accepted_turns_in_epoch == 0
        || (rung_3.status == RungStatus::Verified
            && rung_2.status == RungStatus::Verified
            && rung_3.live_turns_with_needle_shift == 0)
    {
        return (
            StaircaseVerdict::InsufficientOpportunity,
            "Adopted revision has not yet encountered live turns where the edited weights shifted inclinations".to_owned(),
        );
    }

    if rung_4.status == RungStatus::NotObserved && rung_5.status != RungStatus::Verified {
        return (
            StaircaseVerdict::NoEffect,
            "Verified blind comparison showed no behavioral divergence and live craft showed no supported benefit".to_owned(),
        );
    }

    let rungs_1_to_5_verified = rung_1.status == RungStatus::Verified
        && rung_2.status == RungStatus::Verified
        && rung_3.status == RungStatus::Verified
        && rung_4.status == RungStatus::Verified
        && rung_5.status == RungStatus::Verified;

    if rungs_1_to_5_verified {
        if rung_6.requested_frontier_work.is_some() && rung_6.status != RungStatus::Verified {
            return match rung_6.transfer_outcome {
                None | Some(TransferOutcome::MissedCue) => (
                    StaircaseVerdict::InsufficientOpportunity,
                    rung_6.reason.clone(),
                ),
                Some(TransferOutcome::Overcorrection) => (
                    StaircaseVerdict::Regression,
                    rung_6.reason.clone(),
                ),
                Some(TransferOutcome::NoObservableShift) => {
                    if rung_6.status == RungStatus::MissingEvidence {
                        (StaircaseVerdict::MissingEvidence, rung_6.reason.clone())
                    } else {
                        (StaircaseVerdict::NoEffect, rung_6.reason.clone())
                    }
                }
                Some(TransferOutcome::HelpfulTransfer) => (
                    StaircaseVerdict::MissingEvidence,
                    rung_6.reason.clone(),
                ),
            };
        }
        if rung_6.status == RungStatus::Verified {
            return (
                StaircaseVerdict::SupportedBenefit,
                "All six rungs verified: literal weights moved, compass needles shifted, live desk receipts verified, blind twins diverged, craft improved without provider confound, and helpful transfer reached a new frontier".to_owned(),
            );
        }
        return (
            StaircaseVerdict::SupportedBenefit,
            format!(
                "Rungs 1-5 verified in-domain without provider confound ({:?}); Rung 6 frontier status is {:?} ({})",
                rung_5.confound_cell, rung_6.status, rung_6.reason
            ),
        );
    }

    if rung_6.transfer_outcome == Some(TransferOutcome::MissedCue)
        && rung_5.status == RungStatus::MissingEvidence
    {
        return (
            StaircaseVerdict::InsufficientOpportunity,
            rung_6.reason.clone(),
        );
    }

    (
        StaircaseVerdict::MissingEvidence,
        format!(
            "Causal proof staircase is incomplete (r1={:?}, r2={:?}, r3={:?}, r4={:?}, r5={:?}, r6={:?})",
            rung_1.status, rung_2.status, rung_3.status, rung_4.status, rung_5.status, rung_6.status
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rung_5_rejects_self_reviews_content_author_reviews_and_mismatched_member_sets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = store::Store::create(dir.path(), |tx| {
            store::write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &s.db;

        let blob_v1 = store::put(db, &json!({"content": "v1"})).expect("blob v1");
        let blob_v2 = store::put(db, &json!({"content": "v2"})).expect("blob v2");
        store::write(
            db,
            "asset",
            "a-1",
            0,
            &json!({
                "work": "w1",
                "path": "report.md",
                "blob": blob_v1,
                "last_content_author": "bob"
            }),
            Some("inv-bob-1"),
        )
        .expect("asset v1");
        store::write(
            db,
            "asset",
            "a-1",
            1,
            &json!({
                "work": "w1",
                "path": "report.md",
                "blob": blob_v2,
                "last_content_author": "bob"
            }),
            Some("inv-bob-2"),
        )
        .expect("asset v2");

        // 1. Self-review by delivery owner ("alice") with omitted author_kind (previously bypassed).
        store::write(
            db,
            "package_review",
            "rev-owner-self",
            0,
            &json!({
                "reference": "package_review:rev-owner-self@1",
                "work": "w1",
                "author": "alice",
                "subject": {
                    "delivery": "delivery:d-1@1",
                    "members": {
                        "report.md": {
                            "reference": "asset:a-1@2",
                            "content": format!("object:{blob_v2}"),
                            "content_author": "bob"
                        }
                    }
                },
                "verdict": "supported"
            }),
            Some("inv-alice-rev"),
        )
        .expect("owner self-review");

        // 2. Self-review by artifact content_author ("bob"), even without content_author in review JSON.
        store::write(
            db,
            "package_review",
            "rev-author-self",
            0,
            &json!({
                "reference": "package_review:rev-author-self@1",
                "work": "w1",
                "author": "bob",
                "author_kind": "persona",
                "subject": {
                    "delivery": "delivery:d-1@1",
                    "members": {
                        "report.md": {
                            "reference": "asset:a-1@2",
                            "content": format!("object:{blob_v2}")
                        }
                    }
                },
                "verdict": "supported"
            }),
            Some("inv-bob-rev"),
        )
        .expect("author self-review");

        // 3. Cited pre-issue review targeting stale asset:a-1@1 instead of delivered asset:a-1@2.
        store::write(
            db,
            "package_review",
            "rev-stale-cited",
            0,
            &json!({
                "reference": "package_review:rev-stale-cited@1",
                "work": "w1",
                "author": "carol",
                "author_kind": "persona",
                "reviewer_independent": true,
                "subject": {
                    "delivery": null,
                    "members": {
                        "report.md": {
                            "reference": "asset:a-1@1",
                            "content": format!("object:{blob_v1}"),
                            "content_author": "bob"
                        }
                    }
                },
                "verdict": "supported"
            }),
            Some("inv-carol-stale"),
        )
        .expect("stale cited review");

        let del_body = json!({
            "work": "w1",
            "owner": "alice",
            "artifacts": ["asset:a-1@2"],
            "reviews": ["package_review:rev-stale-cited@1"]
        });
        let mut epoch_deliveries = BTreeMap::new();
        epoch_deliveries.insert("delivery:d-1@1".to_owned(), ("w1".to_owned(), del_body.clone()));
        let mut cited = BTreeSet::new();
        record_cited_package_reviews(&del_body, "delivery:d-1@1", &mut cited);

        let counts = count_independent_reviews_for_deliveries(db, "alice", &epoch_deliveries, &cited)
            .expect("count reviews");
        assert_eq!(
            counts.supported, 0,
            "owner self-review, content-author self-review, and stale cited review must all be rejected"
        );

        // 4. Genuine independent cited pre-issue review matching exact delivered member set succeeds.
        store::write(
            db,
            "package_review",
            "rev-valid-cited",
            0,
            &json!({
                "reference": "package_review:rev-valid-cited@1",
                "work": "w1",
                "author": "carol",
                "author_kind": "persona",
                "reviewer_independent": true,
                "subject": {
                    "delivery": null,
                    "members": {
                        "report.md": {
                            "reference": "asset:a-1@2",
                            "content": format!("object:{blob_v2}"),
                            "content_author": "bob"
                        }
                    }
                },
                "verdict": "supported"
            }),
            Some("inv-carol-valid"),
        )
        .expect("valid cited review");

        let del_body_with_valid = json!({
            "work": "w1",
            "owner": "alice",
            "artifacts": ["asset:a-1@2"],
            "reviews": [
                "package_review:rev-stale-cited@1",
                "package_review:rev-valid-cited@1"
            ]
        });
        epoch_deliveries.insert(
            "delivery:d-1@1".to_owned(),
            ("w1".to_owned(), del_body_with_valid.clone()),
        );
        cited.clear();
        record_cited_package_reviews(&del_body_with_valid, "delivery:d-1@1", &mut cited);

        let counts = count_independent_reviews_for_deliveries(db, "alice", &epoch_deliveries, &cited)
            .expect("count reviews with valid");
        assert_eq!(counts.supported, 1);
    }

    #[test]
    fn contrary_evidence_excludes_pre_switch_non_experience_handles() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = store::Store::create(dir.path(), |tx| {
            store::write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &s.db;

        // Pre-switch asset written before persona epoch switch.
        store::write(db, "asset", "old-a", 0, &json!({"path": "old.md"}), None).expect("old asset");
        store::write(
            db,
            "persona",
            "alice",
            0,
            &json!({"id": "alice", "epoch": 2}),
            Some("inv-switch"),
        )
        .expect("persona switch");
        let sw_ver_rowid: i64 = db
            .query_row(
                "SELECT MAX(rowid) FROM versions WHERE kind='persona' AND id='alice'",
                [],
                |r| r.get(0),
            )
            .expect("sw ver rowid");
        // Post-switch asset written after persona epoch switch.
        store::write(db, "asset", "new-a", 0, &json!({"path": "new.md"}), None).expect("new asset");

        let empty_calls = BTreeSet::new();
        let window = EpochWindow {
            owner: "alice".to_owned(),
            epoch: Some(2),
            model_changed_seq: Some(5),
            next_epoch_switch_seq: Some(10),
            switch_version_rowid: Some(sw_ver_rowid),
            next_switch_version_rowid: None,
        };
        assert!(
            !is_post_switch_handle(db, "asset:old-a@1", &empty_calls, &window)
                .expect("pre-switch asset"),
            "pre-switch asset handle must not count as post-switch contrary evidence"
        );
        assert!(
            is_post_switch_handle(db, "asset:new-a@1", &empty_calls, &window)
                .expect("post-switch asset"),
            "post-switch asset handle must count as post-switch contrary evidence"
        );
        assert!(
            !is_post_switch_handle(db, "unresolvable:handle", &empty_calls, &window)
                .expect("unknown handle"),
            "unresolvable handle must not default to post-switch contrary evidence"
        );
        // Upper bound at next_epoch_switch_seq prevents Epoch 3 events from leaking back onto Epoch 2.
        assert!(
            is_post_switch_handle(db, "experience:event-8@1", &empty_calls, &window)
                .expect("in-epoch event"),
        );
        assert!(
            !is_post_switch_handle(db, "experience:event-11@1", &empty_calls, &window)
                .expect("next-epoch event"),
            "later epoch event must not leak back onto earlier epoch"
        );
        // Asset handle resolves its work ID for per-work contrary evidence tracking.
        store::write(
            db,
            "asset",
            "w1-asset",
            0,
            &json!({"work": "w1", "path": "x.md"}),
            None,
        )
        .expect("w1 asset");
        assert_eq!(
            handle_work_id(db, "alice", "asset:w1-asset@1").as_deref(),
            Some("w1")
        );
    }

    fn make_pkg(
        contract: &FeatureContract,
        persona: &str,
        predecessor: Option<String>,
        params: Vec<crate::persona_model::Parameter>,
    ) -> ModelPackage {
        ModelPackage {
            version: 1,
            persona: persona.to_owned(),
            contract: contract.digest().expect("contract digest"),
            predecessor,
            hidden_units: 0,
            parameters: params,
            intent: "test".to_owned(),
            evidence: Vec::new(),
        }
    }

    fn sample_target(owner: &str, transition: &str, epoch: Option<u64>) -> ResolvedTarget {
        ResolvedTarget {
            owner: owner.to_owned(),
            transition: transition.to_owned(),
            adopted: epoch.is_some(),
            initial_birth: transition == "initial_activation",
            reverts_to_epoch_1: false,
            epoch,
            before_digest: Some("before-pkg".to_owned()),
            after_digest: "after-pkg".to_owned(),
            adoption_reference: epoch.map(|e| format!("adoption:{owner}-e{e}@1")),
            adoption_record: None,
            model_changed_event: Some("experience:event-10@1".to_owned()),
            decision: Some("experience:call-switch@1".to_owned()),
            switch_invocation: Some("call-switch".to_owned()),
            switch_work: Some("w-origin".to_owned()),
            candidate: None,
            development: None,
        }
    }

    #[test]
    fn epsilon_patch_and_unshifted_rung_4_stochastic_noise_are_rejected() {
        use crate::persona_model::{FeatureValue, Parameter};

        let contract = FeatureContract::standard();
        let before = make_pkg(&contract, "alice", None, vec![]);
        let before_digest = before.digest().expect("before digest");

        // Sub-display-resolution +1e-7 bias tweak produces zero prompt change.
        let eps_after = make_pkg(
            &contract,
            "alice",
            Some(before_digest.clone()),
            vec![Parameter {
                tensor: Tensor::Bias,
                row: 0,
                column: 0,
                value: 1e-7,
            }],
        );
        let mut acc = NeedleAccumulator::new(&contract, &before, &eps_after);
        let shifted = acc
            .evaluate_appraisal("baseline_all_unknown", &Appraisal::default(), true)
            .expect("eval baseline");
        assert!(!shifted, "+1e-7 bias patch must not count as a visible needle shift");
        assert!(!acc.baseline_shifted);
        assert_eq!(acc.appraisals_with_shift, 0);
        assert!(acc.shifts.is_empty());
        assert!(
            !arms_received_distinct_compass(&contract, &before, &eps_after, &Appraisal::default())
                .expect("compass compare"),
            "+1e-7 patch must not register distinct blind-twin compasses"
        );

        // Conditional wire on input 0: unshifted on baseline (0.0/unknown), visibly shifted when known=1.0.
        let cond_after = make_pkg(
            &contract,
            "alice",
            Some(before_digest),
            vec![Parameter {
                tensor: Tensor::Direct,
                row: 0,
                column: 0, // value column for input 0
                value: 0.25,
            }],
        );
        assert!(
            !arms_received_distinct_compass(&contract, &before, &cond_after, &Appraisal::default())
                .expect("unshifted baseline compass"),
            "conditional wire must not mark baseline arm as shifted"
        );
        let input_axis = contract.inputs[0].id.clone();
        let mut ctx_features = BTreeMap::new();
        ctx_features.insert(
            input_axis,
            FeatureValue {
                value: Some(0.8),
                interpretation: "active cue".to_owned(),
                evidence: Vec::new(),
            },
        );
        let ctx_appraisal = Appraisal {
            features: ctx_features,
            reconsideration: None,
        };
        assert!(
            arms_received_distinct_compass(&contract, &before, &cond_after, &ctx_appraisal)
                .expect("shifted contextual compass"),
            "conditional wire with +0.20 visible shift must mark contextual arm as shifted"
        );
        let mut cond_acc = NeedleAccumulator::new(&contract, &before, &cond_after);
        assert!(!cond_acc
            .evaluate_appraisal("baseline", &Appraisal::default(), true)
            .expect("baseline"));
        assert!(cond_acc
            .evaluate_appraisal("ctx", &ctx_appraisal, false)
            .expect("ctx"));
        assert_eq!(cond_acc.appraisals_with_shift, 1);

        // Unshifted arm prose phrasing differences must be tracked separately from shifted divergent_cases.
        let arm_a = json!({"response": {"judgment": "Proceed carefully.", "proposed_action": "A", "communication": "C", "remaining_uncertainty": "U"}});
        let arm_b = json!({"response": {"judgment": "Proceed cautiously.", "proposed_action": "A", "communication": "C", "remaining_uncertainty": "U"}});
        let case_shifted =
            arms_received_distinct_compass(&contract, &before, &eps_after, &Appraisal::default())
                .expect("eps compass");
        let mut divergent_cases = 0usize;
        let mut unshifted_divergent_cases = 0usize;
        let mut fields = BTreeMap::new();
        if case_shifted {
            if compare_structured_arms(&arm_a, &arm_b, Some(&mut fields)) {
                divergent_cases += 1;
            }
        } else if compare_structured_arms(&arm_a, &arm_b, None) {
            unshifted_divergent_cases += 1;
        }
        assert_eq!(divergent_cases, 0);
        assert_eq!(unshifted_divergent_cases, 1);
        assert!(fields.is_empty());
    }

    #[test]
    fn unilateral_self_tool_result_follow_up_does_not_promote_and_provenance_failure_is_missing_evidence() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut self_tool_seq = 0i64;
        let mut external_ok_seq = 0i64;
        let mut external_reject_seq = 0i64;
        let s = store::Store::create(dir.path(), |tx| {
            self_tool_seq = store::event(
                tx,
                "w1",
                "alice",
                "alice",
                "tool_result",
                &json!({"tool": "workspace.list", "operation": "op1"}),
                Some("call-a2"),
            )?;
            external_ok_seq = store::event(
                tx,
                "w1",
                "operator",
                "alice",
                "user_message",
                &json!({"text": "Great revision, this solved the exact failure mode."}),
                None,
            )?;
            external_reject_seq = store::event(
                tx,
                "w1",
                "operator",
                "alice",
                "user_acceptance",
                &json!({"decision": {"accepted": false, "reason": "Still broken"}}),
                None,
            )?;
            Ok(())
        })
        .expect("store");
        let db = &s.db;

        let visible_comparison = json!({
            "changed_outputs": [{"axis": "caution", "before": 0.0, "after": 0.2, "delta": 0.2}],
            "outcome_kind": "tool_result"
        });
        let self_obs = json!({
            "decision_work": "w1",
            "outcome_work": "w1",
            "outcome_author": "alice",
            "outcome": format!("experience:event-{self_tool_seq}@1")
        });
        assert!(
            !follow_up_outcome_is_independent_positive(db, "alice", &self_obs, &visible_comparison),
            "self-emitted tool_result must not count as an independent positive follow-up"
        );

        let ext_obs = json!({
            "decision_work": "w1",
            "outcome_work": "w1",
            "outcome_author": "operator",
            "outcome": format!("experience:event-{external_ok_seq}@1")
        });
        let ext_comp_zero_shift = json!({
            "changed_outputs": [{"axis": "caution", "before": 0.0, "after": 1e-7, "delta": 1e-7}],
            "outcome_kind": "user_message"
        });
        assert!(
            !follow_up_outcome_is_independent_positive(db, "alice", &ext_obs, &ext_comp_zero_shift),
            "sub-display-resolution changed_outputs must not promote follow-up"
        );

        let ext_obs_cross_work = json!({
            "decision_work": "w2",
            "outcome_work": "w1",
            "outcome_author": "operator",
            "outcome": format!("experience:event-{external_ok_seq}@1")
        });
        let ext_comp_ok = json!({
            "changed_outputs": [{"axis": "caution", "before": 0.0, "after": 0.2, "delta": 0.2}],
            "outcome_kind": "user_message"
        });
        assert!(
            !follow_up_outcome_is_independent_positive(db, "alice", &ext_obs_cross_work, &ext_comp_ok),
            "cross-work outcome must not promote follow-up"
        );
        assert!(
            follow_up_outcome_is_independent_positive(db, "alice", &ext_obs, &ext_comp_ok),
            "external non-negative same-work event with visible shift must qualify"
        );

        let neg_obs = json!({
            "decision_work": "w1",
            "outcome_work": "w1",
            "outcome_author": "operator",
            "outcome": format!("experience:event-{external_reject_seq}@1")
        });
        let neg_comp = json!({
            "changed_outputs": [{"axis": "caution", "before": 0.0, "after": 0.2, "delta": 0.2}],
            "outcome_kind": "user_acceptance"
        });
        assert!(
            !follow_up_outcome_is_independent_positive(db, "alice", &neg_obs, &neg_comp),
            "rejected user_acceptance must not qualify as positive follow-up"
        );

        // Rung 5: self-reported follow-up alone yields MissingEvidence, NOT Verified.
        let target = sample_target("alice", "activation", Some(2));
        let (r5_self_status, _) = evaluate_rung_5_status(
            &target,
            &Rung5Inputs {
                confound_cell: ConfoundCell::E2PlusBaseline,
                provider_changed: false,
                rolled_back: false,
                verified_live_turns: 3,
                unverified_follow_ups: 0,
                follow_ups_supported: 1,
                independent_follow_ups_supported: 0,
                matched_independent_follow_ups_supported: 0,
                follow_ups_regressed: 0,
                unaddressed_contrary_evidence: 0,
                deliveries_total: 0,
                deliveries_accepted: 0,
                effective_deliveries_accepted: 0,
                effective_deliveries_rejected: 0,
                matched_effective_deliveries_accepted: 0,
                independent_reviews_supported: 0,
                effective_reviews_supported: 0,
                unresolved_reviews_concern: 0,
                matched_effective_reviews_supported: 0,
            },
        );
        assert_eq!(r5_self_status, RungStatus::MissingEvidence);

        // Single follow-up cannot mask multiple peer concerns.
        let (r5_concern_status, _) = evaluate_rung_5_status(
            &target,
            &Rung5Inputs {
                confound_cell: ConfoundCell::E2PlusBaseline,
                provider_changed: false,
                rolled_back: false,
                verified_live_turns: 3,
                unverified_follow_ups: 0,
                follow_ups_supported: 1,
                independent_follow_ups_supported: 1,
                matched_independent_follow_ups_supported: 1,
                follow_ups_regressed: 0,
                unaddressed_contrary_evidence: 0,
                deliveries_total: 1,
                deliveries_accepted: 0,
                effective_deliveries_accepted: 0,
                effective_deliveries_rejected: 0,
                matched_effective_deliveries_accepted: 0,
                independent_reviews_supported: 0,
                effective_reviews_supported: 0,
                unresolved_reviews_concern: 2,
                matched_effective_reviews_supported: 0,
            },
        );
        assert_eq!(r5_concern_status, RungStatus::Failed);

        // Provenance-only Rung 5 failure (unverified_follow_ups > 0, zero regressions) is MissingEvidence, NOT Regression.
        let (r5_prov_status, _) = evaluate_rung_5_status(
            &target,
            &Rung5Inputs {
                confound_cell: ConfoundCell::E2PlusBaseline,
                provider_changed: false,
                rolled_back: false,
                verified_live_turns: 3,
                unverified_follow_ups: 1,
                follow_ups_supported: 0,
                independent_follow_ups_supported: 0,
                matched_independent_follow_ups_supported: 0,
                follow_ups_regressed: 0,
                unaddressed_contrary_evidence: 0,
                deliveries_total: 0,
                deliveries_accepted: 0,
                effective_deliveries_accepted: 0,
                effective_deliveries_rejected: 0,
                matched_effective_deliveries_accepted: 0,
                independent_reviews_supported: 0,
                effective_reviews_supported: 0,
                unresolved_reviews_concern: 0,
                matched_effective_reviews_supported: 0,
            },
        );
        assert_eq!(r5_prov_status, RungStatus::MissingEvidence);

        // Even if compute_verdict receives a provenance-only Failed Rung 5, verdict must be MissingEvidence (never Regression).
        let rung_1 = Rung1WeightsMoved {
            status: RungStatus::Verified,
            owner_bound: true,
            initial_birth: false,
            wrapper_digest_before: Some("b".into()),
            wrapper_digest_after: "a".into(),
            weight_digest_before: Some("wb".into()),
            weight_digest_after: "wa".into(),
            wrapper_changed: Some(true),
            weight_digest_changed: Some(true),
            wrapper_only_change: false,
            hidden_units_before: Some(0),
            hidden_units_after: 0,
            parameter_diff_count: 1,
            reason: "ok".into(),
        };
        let rung_2 = Rung2NeedleShifted {
            status: RungStatus::Verified,
            appraisals_evaluated: 2,
            appraisals_with_shift: 1,
            baseline_shifted: true,
            baseline_max_abs_delta: 0.2,
            max_abs_delta: 0.2,
            shifted_axes: vec![],
            reason: "ok".into(),
        };
        let rung_3 = Rung3ReachedLiveDesk {
            status: RungStatus::Verified,
            adopted: true,
            epoch: Some(2),
            cache_flush_recorded: true,
            invalidated_contextual_evaluations: 0,
            accepted_turns_in_epoch: 2,
            verified_live_turns: 2,
            original_use_receipts: 2,
            verified_contextual_turns: 1,
            verified_baseline_turns: 1,
            live_turns_with_needle_shift: 2,
            unverified_turns: 0,
            sample_character_uses: vec![],
            reason: "ok".into(),
        };
        let rung_4 = Rung4DivergedBlind {
            status: RungStatus::Verified,
            verified_assessments: vec!["assessment:a1@1".into()],
            unverified_assessments: 0,
            total_cases: 1,
            divergent_cases: 1,
            unshifted_divergent_cases: 0,
            divergent_fields: BTreeMap::new(),
            replay_cases: 1,
            hypothetical_cases: 0,
            counterexample_present: true,
            bare_engine_control_present: false,
            bare_engine_divergent_cases: 0,
            reason: "ok".into(),
        };
        let rung_5_prov = Rung5CraftImproved {
            status: RungStatus::Failed,
            confound_cell: ConfoundCell::E2PlusBaseline,
            provider_changed: false,
            provider_models_before: vec![],
            provider_models_after: vec![],
            evolving_resources_used: false,
            rolled_back: false,
            rolled_back_by: None,
            verified_follow_ups: 0,
            unverified_follow_ups: 1,
            follow_ups_supported: 0,
            independent_follow_ups_supported: 0,
            follow_ups_regressed: 0,
            contrary_evidence_count: 0,
            deliveries_total: 0,
            deliveries_accepted: 0,
            deliveries_rejected: 0,
            independent_reviews_supported: 0,
            independent_reviews_concern: 0,
            independent_reviews_inconclusive: 0,
            reason: "1 follow-up failed provenance".into(),
        };
        let rung_6 = Rung6CarriedToNewFrontier {
            status: RungStatus::NotObserved,
            origin_work: Some("w-origin".into()),
            requested_frontier_work: None,
            transfer_outcome: None,
            frontier_works: vec![],
            total_frontier_live_uses: 0,
            total_frontier_contextual_uses: 0,
            total_frontier_shifts: 0,
            reason: "none".into(),
        };
        let (verdict, _) =
            compute_verdict(&target, &rung_1, &rung_2, &rung_3, &rung_4, &rung_5_prov, &rung_6);
        assert_eq!(verdict, StaircaseVerdict::MissingEvidence);
    }

    #[test]
    fn stale_at_1_multi_hop_rollback_detected_and_rollback_to_e1_never_matures() {
        use crate::neural::adoption::AdoptionTransition;
        use crate::persona_model::Parameter;

        let dir = tempfile::tempdir().expect("tempdir");
        let contract = FeatureContract::standard();
        let pkg1 = make_pkg(&contract, "alice", None, vec![]);
        let d1 = pkg1.digest().expect("d1");
        let n1 = pkg1.numerical_digest(&contract).expect("n1");
        let pkg2 = make_pkg(
            &contract,
            "alice",
            Some(d1.clone()),
            vec![Parameter {
                tensor: Tensor::Bias,
                row: 0,
                column: 0,
                value: 0.2,
            }],
        );
        let d2 = pkg2.digest().expect("d2");
        let n2 = pkg2.numerical_digest(&contract).expect("n2");
        let pkg3 = make_pkg(
            &contract,
            "alice",
            Some(d2.clone()),
            vec![Parameter {
                tensor: Tensor::Bias,
                row: 0,
                column: 0,
                value: 0.4,
            }],
        );
        let d3 = pkg3.digest().expect("d3");
        let n3 = pkg3.numerical_digest(&contract).expect("n3");

        let s = store::Store::create(dir.path(), |tx| {
            store::put(tx, &pkg1)?;
            store::put(tx, &pkg2)?;
            store::put(tx, &pkg3)?;
            // E2 -> E3 -> E4 rollback all the way back to E1 (`restored_from_epoch: Some(1)`).
            let e2_seq = store::event(
                tx,
                "w1",
                "alice",
                "alice",
                "model_changed",
                &json!({"epoch": 2, "model": d2, "previous_package": d1, "numerical": n2, "choice": {"kind": "activate"}}),
                Some("call-e2"),
            )?;
            let e3_seq = store::event(
                tx,
                "w1",
                "alice",
                "alice",
                "model_changed",
                &json!({"epoch": 3, "model": d3, "previous_package": d2, "numerical": n3, "choice": {"kind": "activate"}}),
                Some("call-e3"),
            )?;
            let e4_seq = store::event(
                tx,
                "w1",
                "alice",
                "alice",
                "model_changed",
                &json!({
                    "epoch": 4,
                    "model": d1,
                    "previous_package": d3,
                    "numerical": n1,
                    "choice": {
                        "kind": "rollback",
                        "model": d1,
                        "expected_model": d3,
                        "reason": "Reverting both E2 and E3 back to E1",
                        "evidence": []
                    }
                }),
                Some("call-e4"),
            )?;
            let e2_adoption = AdoptionRecord {
                owner: "alice".into(),
                epoch: 2,
                transition: AdoptionTransition::Activation,
                status: AdoptionStatus::ActiveUnderObservation,
                decision: "experience:call-e2@1".into(),
                model_changed_event: format!("experience:event-{e2_seq}@1"),
                work: "w1".into(),
                identity: "persona:alice@2".into(),
                wrapper_digest: d2.clone(),
                numerical_digest: n2.clone(),
                prior_wrapper_digest: Some(d1.clone()),
                prior_numerical_digest: Some(n1.clone()),
                numerical_change: Some(true),
                candidate: None,
                development: None,
                assessment: None,
                reason: "e2".into(),
                inspected_evidence: vec![],
                follow_up_plan: None,
                restored_from_epoch: None,
                invalidated_contextual_evaluations: vec![],
                status_updated_by: None,
                status_reason: None,
                status_evidence: vec![],
                superseded_by_adoption: None,
                created_unix: 1,
            };
            adoption::record_switch(tx, "call-e2", &e2_adoption)?;
            let _ = e3_seq;
            let e4_adoption = AdoptionRecord {
                owner: "alice".into(),
                epoch: 4,
                transition: AdoptionTransition::Rollback,
                status: AdoptionStatus::ActiveUnderObservation,
                decision: "experience:call-e4@1".into(),
                model_changed_event: format!("experience:event-{e4_seq}@1"),
                work: "w1".into(),
                identity: "persona:alice@4".into(),
                wrapper_digest: d1.clone(),
                numerical_digest: n1.clone(),
                prior_wrapper_digest: Some(d3.clone()),
                prior_numerical_digest: Some(n3.clone()),
                numerical_change: Some(true),
                candidate: None,
                development: None,
                assessment: None,
                reason: "rollback to E1".into(),
                inspected_evidence: vec![],
                follow_up_plan: None,
                restored_from_epoch: Some(1),
                invalidated_contextual_evaluations: vec![],
                status_updated_by: None,
                status_reason: None,
                status_evidence: vec![],
                superseded_by_adoption: None,
                created_unix: 4,
            };
            let e4_ref = adoption::record_switch(tx, "call-e4", &e4_adoption)?;
            adoption::mark_rolled_back(
                tx,
                "alice",
                2,
                "call-e4",
                &e4_ref.handle(),
                "multi-hop rollback",
                &[],
            )?;
            Ok(())
        })
        .expect("store");
        let db = &s.db;

        // Stale @1 adoption record for E2 still says ActiveUnderObservation, yet detect_rollback must catch E4!
        let stale_e2_rec = store::exact(db, "adoption:alice-e2@1").expect("stale e2@1");
        let stale_e2_adoption: AdoptionRecord =
            serde_json::from_value(stale_e2_rec.body).expect("parse e2@1");
        assert_eq!(stale_e2_adoption.status, AdoptionStatus::ActiveUnderObservation);

        let stale_target = ResolvedTarget {
            owner: "alice".into(),
            transition: "activation".into(),
            adopted: true,
            initial_birth: false,
            reverts_to_epoch_1: false,
            epoch: Some(2),
            before_digest: Some(d1.clone()),
            after_digest: d2.clone(),
            adoption_reference: Some("adoption:alice-e2@1".into()),
            adoption_record: Some(stale_e2_adoption),
            model_changed_event: None,
            decision: Some("experience:call-e2@1".into()),
            switch_invocation: Some("call-e2".into()),
            switch_work: Some("w1".into()),
            candidate: None,
            development: None,
        };
        let (rolled_back, rolled_back_by, _) = detect_rollback(db, &stale_target).expect("detect");
        assert!(rolled_back, "stale @1 handle must not evade multi-hop rollback");
        assert_eq!(rolled_back_by.as_deref(), Some("adoption:alice-e4@1"));

        // Even with NO adoption record update (e.g. Epoch 3 with only model_changed events),
        // scanning all later model_changed rollbacks still catches E4's rollback to E1.
        let e3_no_adoption_target = ResolvedTarget {
            owner: "alice".into(),
            transition: "activation".into(),
            adopted: true,
            initial_birth: false,
            reverts_to_epoch_1: false,
            epoch: Some(3),
            before_digest: Some(d2.clone()),
            after_digest: d3.clone(),
            adoption_reference: None,
            adoption_record: None,
            model_changed_event: None,
            decision: Some("experience:call-e3@1".into()),
            switch_invocation: Some("call-e3".into()),
            switch_work: Some("w1".into()),
            candidate: None,
            development: None,
        };
        let (e3_rb, _, _) = detect_rollback(db, &e3_no_adoption_target).expect("detect e3");
        assert!(e3_rb, "multi-hop rollback scan must catch E3 even without adoption record");

        // Rollback transition itself (and weight revert to E1) must never earn E2+ maturation or SupportedBenefit.
        let mut rollback_target = sample_target("alice", "rollback", Some(4));
        rollback_target.before_digest = Some(d3.clone());
        rollback_target.after_digest = d1.clone();
        rollback_target.reverts_to_epoch_1 = true;

        let r1 = evaluate_rung_1(&rollback_target, &contract, Some(&pkg3), &pkg1).expect("r1");
        assert_eq!(r1.status, RungStatus::NotObserved);
        let (r5_status, _) = evaluate_rung_5_status(
            &rollback_target,
            &Rung5Inputs {
                confound_cell: ConfoundCell::E1Baseline,
                provider_changed: false,
                rolled_back: false,
                verified_live_turns: 4,
                unverified_follow_ups: 0,
                follow_ups_supported: 1,
                independent_follow_ups_supported: 1,
                matched_independent_follow_ups_supported: 1,
                follow_ups_regressed: 0,
                unaddressed_contrary_evidence: 0,
                deliveries_total: 1,
                deliveries_accepted: 1,
                effective_deliveries_accepted: 1,
                effective_deliveries_rejected: 0,
                matched_effective_deliveries_accepted: 1,
                independent_reviews_supported: 1,
                effective_reviews_supported: 1,
                unresolved_reviews_concern: 0,
                matched_effective_reviews_supported: 1,
            },
        );
        assert_eq!(r5_status, RungStatus::NotObserved);
        let dummy_r2 = Rung2NeedleShifted {
            status: RungStatus::Verified,
            appraisals_evaluated: 2,
            appraisals_with_shift: 1,
            baseline_shifted: true,
            baseline_max_abs_delta: 0.4,
            max_abs_delta: 0.4,
            shifted_axes: vec![],
            reason: "ok".into(),
        };
        let dummy_r3 = Rung3ReachedLiveDesk {
            status: RungStatus::Verified,
            adopted: true,
            epoch: Some(4),
            cache_flush_recorded: true,
            invalidated_contextual_evaluations: 0,
            accepted_turns_in_epoch: 2,
            verified_live_turns: 2,
            original_use_receipts: 2,
            verified_contextual_turns: 1,
            verified_baseline_turns: 1,
            live_turns_with_needle_shift: 2,
            unverified_turns: 0,
            sample_character_uses: vec![],
            reason: "ok".into(),
        };
        let dummy_r4 = Rung4DivergedBlind {
            status: RungStatus::Verified,
            verified_assessments: vec![],
            unverified_assessments: 0,
            total_cases: 1,
            divergent_cases: 1,
            unshifted_divergent_cases: 0,
            divergent_fields: BTreeMap::new(),
            replay_cases: 1,
            hypothetical_cases: 0,
            counterexample_present: true,
            bare_engine_control_present: false,
            bare_engine_divergent_cases: 0,
            reason: "ok".into(),
        };
        let dummy_r5 = Rung5CraftImproved {
            status: r5_status,
            confound_cell: ConfoundCell::E1Baseline,
            provider_changed: false,
            provider_models_before: vec![],
            provider_models_after: vec![],
            evolving_resources_used: false,
            rolled_back: false,
            rolled_back_by: None,
            verified_follow_ups: 1,
            unverified_follow_ups: 0,
            follow_ups_supported: 1,
            independent_follow_ups_supported: 1,
            follow_ups_regressed: 0,
            contrary_evidence_count: 0,
            deliveries_total: 1,
            deliveries_accepted: 1,
            deliveries_rejected: 0,
            independent_reviews_supported: 1,
            independent_reviews_concern: 0,
            independent_reviews_inconclusive: 0,
            reason: "rollback".into(),
        };
        let dummy_r6 = Rung6CarriedToNewFrontier {
            status: RungStatus::NotObserved,
            origin_work: Some("w1".into()),
            requested_frontier_work: None,
            transfer_outcome: None,
            frontier_works: vec![],
            total_frontier_live_uses: 0,
            total_frontier_contextual_uses: 0,
            total_frontier_shifts: 0,
            reason: "rollback".into(),
        };
        let (rb_verdict, _) = compute_verdict(
            &rollback_target,
            &r1,
            &dummy_r2,
            &dummy_r3,
            &dummy_r4,
            &dummy_r5,
            &dummy_r6,
        );
        assert_eq!(rb_verdict, StaircaseVerdict::Unrun);

        // Even an activation patch whose weights revert to Epoch 1's numerical digest cannot earn SupportedBenefit.
        let mut revert_patch_target = sample_target("alice", "activation", Some(3));
        revert_patch_target.before_digest = Some(d2);
        revert_patch_target.after_digest = d1;
        revert_patch_target.reverts_to_epoch_1 = true;
        let r1_rev =
            evaluate_rung_1(&revert_patch_target, &contract, Some(&pkg2), &pkg1).expect("r1 rev");
        assert_eq!(r1_rev.status, RungStatus::NotObserved);
        let (rev_verdict, _) = compute_verdict(
            &revert_patch_target,
            &r1_rev,
            &dummy_r2,
            &dummy_r3,
            &dummy_r4,
            &dummy_r5,
            &dummy_r6,
        );
        assert_eq!(rev_verdict, StaircaseVerdict::NoEffect);
    }

    #[test]
    fn team_specialist_gets_delivery_credit_while_stale_e1_replay_and_dedup_are_enforced() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = store::Store::create(dir.path(), |tx| {
            store::write(tx, "work", "w1", 0, &json!({"id": "w1", "kind": "task"}), None)?;
            Ok(())
        })
        .expect("store");
        let db = &s.db;

        let blob_e1 = store::put(db, &json!({"content": "e1 draft"})).expect("blob e1");
        let blob_e2 = store::put(db, &json!({"content": "e2 specialist work"})).expect("blob e2");

        // Pre-switch E1 artifact + E1 pre-issue review written BEFORE Bob's E2 switch.
        store::write(
            db,
            "asset",
            "old-e1",
            0,
            &json!({"work": "w1", "path": "old.md", "blob": blob_e1, "last_content_author": "bob"}),
            Some("inv-bob-e1"),
        )
        .expect("e1 asset");
        store::write(
            db,
            "package_review",
            "rev-e1-stale",
            0,
            &json!({
                "reference": "package_review:rev-e1-stale@1",
                "work": "w1",
                "author": "carol",
                "author_kind": "persona",
                "reviewer_independent": true,
                "subject": {
                    "delivery": null,
                    "members": {
                        "old.md": {
                            "reference": "asset:old-e1@1",
                            "content": format!("object:{blob_e1}"),
                            "content_author": "bob"
                        }
                    }
                },
                "verdict": "supported"
            }),
            Some("inv-carol-e1"),
        )
        .expect("e1 stale review");

        // Bob switches to Epoch 2.
        store::write(
            db,
            "persona",
            "bob",
            0,
            &json!({"id": "bob", "epoch": 2}),
            Some("inv-bob-switch"),
        )
        .expect("bob switch");
        let sw_ver_rowid: i64 = db
            .query_row(
                "SELECT MAX(rowid) FROM versions WHERE kind='persona' AND id='bob'",
                [],
                |r| r.get(0),
            )
            .expect("sw ver rowid");

        // Post-switch E2: Bob attempts to replay stale E1 artifact in his own delivery (must be rejected!).
        store::write(
            db,
            "delivery",
            "d-stale-replay",
            0,
            &json!({
                "work": "w1",
                "owner": "bob",
                "artifacts": ["asset:old-e1@1"],
                "reviews": ["package_review:rev-e1-stale@1"]
            }),
            Some("inv-bob-e2"),
        )
        .expect("stale replay delivery");

        // Post-switch E2: Bob authors specialist asset in E2, and coordinator Alice delivers it!
        store::write(
            db,
            "asset",
            "spec-e2",
            0,
            &json!({"work": "w1", "path": "spec.md", "blob": blob_e2, "last_content_author": "bob"}),
            Some("inv-bob-e2"),
        )
        .expect("e2 specialist asset");
        store::write(
            db,
            "delivery",
            "d-team",
            0,
            &json!({
                "work": "w1",
                "owner": "alice",
                "artifacts": ["asset:spec-e2@1"],
                "reviews": []
            }),
            Some("inv-alice-coord"),
        )
        .expect("team delivery");

        // Carol submits two reviews on d-team: first "concern", then later updated to "supported" -> deduplicates to latest ("supported")!
        store::write(
            db,
            "package_review",
            "rev-carol-1",
            0,
            &json!({
                "reference": "package_review:rev-carol-1@1",
                "work": "w1",
                "author": "carol",
                "author_kind": "persona",
                "reviewer_independent": true,
                "subject": {
                    "delivery": "delivery:d-team@1",
                    "members": {
                        "spec.md": {
                            "reference": "asset:spec-e2@1",
                            "content": format!("object:{blob_e2}"),
                            "content_author": "bob"
                        }
                    }
                },
                "verdict": "concern"
            }),
            Some("inv-carol-e2-a"),
        )
        .expect("carol concern");
        store::write(
            db,
            "package_review",
            "rev-carol-2",
            0,
            &json!({
                "reference": "package_review:rev-carol-2@1",
                "work": "w1",
                "author": "carol",
                "author_kind": "persona",
                "reviewer_independent": true,
                "subject": {
                    "delivery": "delivery:d-team@1",
                    "members": {
                        "spec.md": {
                            "reference": "asset:spec-e2@1",
                            "content": format!("object:{blob_e2}"),
                            "content_author": "bob"
                        }
                    }
                },
                "verdict": "supported"
            }),
            Some("inv-carol-e2-b"),
        )
        .expect("carol supported");

        let target = sample_target("bob", "activation", Some(2));
        let mut bob_calls = BTreeSet::new();
        bob_calls.insert("inv-bob-e2".to_owned());
        let window = EpochWindow {
            owner: "bob".to_owned(),
            epoch: Some(2),
            model_changed_seq: Some(10),
            next_epoch_switch_seq: None,
            switch_version_rowid: Some(sw_ver_rowid),
            next_switch_version_rowid: None,
        };
        let call_providers = BTreeMap::new();
        let (credited, cited) = collect_credited_deliveries(
            db,
            &target,
            &bob_calls,
            &window,
            &call_providers,
            None,
        )
        .expect("collect credited");
        assert_eq!(credited.len(), 1, "only team delivery with post-switch specialist artifact should be credited (stale E1 replay rejected)");
        assert_eq!(credited[0].handle, "delivery:d-team@1");

        let mut epoch_deliveries = BTreeMap::new();
        for d in &credited {
            epoch_deliveries.insert(d.handle.clone(), (d.work.clone(), d.body.clone()));
        }
        // Also verify empty-artifact delivery review symmetry: an empty-artifact delivery must yield 0 reviews.
        epoch_deliveries.insert(
            "delivery:d-empty@1".to_owned(),
            ("w1".to_owned(), json!({"work": "w1", "owner": "bob", "artifacts": []})),
        );
        store::write(
            db,
            "package_review",
            "rev-empty",
            0,
            &json!({
                "reference": "package_review:rev-empty@1",
                "work": "w1",
                "author": "dave",
                "author_kind": "persona",
                "reviewer_independent": true,
                "subject": {"delivery": "delivery:d-empty@1", "members": {}},
                "verdict": "supported"
            }),
            Some("inv-dave-e2"),
        )
        .expect("empty delivery review");

        let summary = count_independent_reviews_summary(
            db,
            "bob",
            &epoch_deliveries,
            &cited,
            Some(&bob_calls),
            Some(&window),
        )
        .expect("summary");
        assert_eq!(summary.total.supported, 1, "Carol's latest verdict is supported (deduplicated per author)");
        assert_eq!(summary.total.concern, 0, "Carol's superseded earlier concern must not double-count");

        // Pre-switch cited pre-issue review must be rejected when epoch_window is supplied,
        // even if its member set matches a delivered artifact.
        let mut stale_del_map = BTreeMap::new();
        stale_del_map.insert(
            "delivery:d-stale-replay@1".to_owned(),
            (
                "w1".to_owned(),
                json!({
                    "work": "w1",
                    "owner": "bob",
                    "artifacts": ["asset:old-e1@1"],
                    "reviews": ["package_review:rev-e1-stale@1"]
                }),
            ),
        );
        let mut stale_cited = BTreeSet::new();
        stale_cited.insert((
            "delivery:d-stale-replay@1".to_owned(),
            "package_review:rev-e1-stale@1".to_owned(),
        ));
        let stale_summary = count_independent_reviews_summary(
            db,
            "bob",
            &stale_del_map,
            &stale_cited,
            Some(&bob_calls),
            Some(&window),
        )
        .expect("stale cited summary");
        assert_eq!(
            stale_summary.total.supported, 0,
            "pre-switch cited package_review must not grant post-switch craft credit"
        );
    }

    #[test]
    fn rung_6_peer_reviews_unreviewed_delivery_missing_evidence_multi_edition_and_exclusions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = store::Store::create(dir.path(), |tx| {
            store::write(tx, "work", "w-origin", 0, &json!({"id": "w-origin", "kind": "task"}), None)?;
            store::write(tx, "work", "w-tea", 0, &json!({"id": "w-tea", "kind": "social"}), None)?;
            store::write(tx, "work", "w-frontier", 0, &json!({"id": "w-frontier", "kind": "task"}), None)?;
            Ok(())
        })
        .expect("store");
        let db = &s.db;
        let target = sample_target("alice", "activation", Some(2));
        let empty_rb = BTreeSet::new();

        // 1. requested_frontier_work == origin_work must be rejected!
        let err = evaluate_rung_6(
            db,
            &Rung6Context {
                target: &target,
                rung_2_status: RungStatus::Verified,
                rolled_back: false,
                provider_changed: false,
                dev_origin_work: Some("w-origin".into()),
                requested_frontier_work: Some("w-origin".into()),
                work_stats: &BTreeMap::new(),
                rollback_evidence_works: &empty_rb,
            },
        );
        assert!(err.is_err(), "requested_frontier_work == origin_work must be rejected");

        // 2. Social rooms (kind == "social") are excluded from auto-discovered AND explicit task frontiers!
        let mut social_only_stats = BTreeMap::new();
        social_only_stats.insert(
            "w-tea".to_owned(),
            WorkStats {
                live_uses: 3,
                contextual_uses: 3,
                contextual_uses_with_shift: 3,
                any_uses_with_shift: 3,
                independent_follow_ups_supported: 1,
                ..WorkStats::default()
            },
        );
        let r6_auto_social = evaluate_rung_6(
            db,
            &Rung6Context {
                target: &target,
                rung_2_status: RungStatus::Verified,
                rolled_back: false,
                provider_changed: false,
                dev_origin_work: Some("w-origin".into()),
                requested_frontier_work: None,
                work_stats: &social_only_stats,
                rollback_evidence_works: &empty_rb,
            },
        )
        .expect("r6 auto social");
        assert!(r6_auto_social.frontier_works.is_empty());
        assert_eq!(r6_auto_social.status, RungStatus::NotObserved);

        let r6_explicit_social = evaluate_rung_6(
            db,
            &Rung6Context {
                target: &target,
                rung_2_status: RungStatus::Verified,
                rolled_back: false,
                provider_changed: false,
                dev_origin_work: Some("w-origin".into()),
                requested_frontier_work: Some("w-tea".into()),
                work_stats: &social_only_stats,
                rollback_evidence_works: &empty_rb,
            },
        )
        .expect("r6 explicit social");
        assert!(r6_explicit_social.frontier_works.is_empty());
        assert_eq!(r6_explicit_social.status, RungStatus::NotObserved);

        // 3. Unreviewed frontier delivery (deliveries_total == 1, accepted == 0, rejected == 0) returns MissingEvidence (NOT NotObserved/NoEffect)!
        let mut unreviewed_stats = BTreeMap::new();
        unreviewed_stats.insert(
            "w-frontier".to_owned(),
            WorkStats {
                live_uses: 2,
                contextual_uses: 2,
                contextual_uses_with_shift: 2,
                any_uses_with_shift: 2,
                deliveries_total: 1,
                ..WorkStats::default()
            },
        );
        let r6_unreviewed = evaluate_rung_6(
            db,
            &Rung6Context {
                target: &target,
                rung_2_status: RungStatus::Verified,
                rolled_back: false,
                provider_changed: false,
                dev_origin_work: Some("w-origin".into()),
                requested_frontier_work: Some("w-frontier".into()),
                work_stats: &unreviewed_stats,
                rollback_evidence_works: &empty_rb,
            },
        )
        .expect("r6 unreviewed");
        assert_eq!(r6_unreviewed.status, RungStatus::MissingEvidence);

        // 4. Independent peer "supported" review on frontier delivery promotes Rung 6 to Verified (HelpfulTransfer)!
        let mut peer_supported_stats = BTreeMap::new();
        peer_supported_stats.insert(
            "w-frontier".to_owned(),
            WorkStats {
                live_uses: 2,
                contextual_uses: 2,
                contextual_uses_with_shift: 2,
                any_uses_with_shift: 2,
                deliveries_total: 1,
                independent_reviews_supported: 1,
                effective_reviews_supported: 1,
                matched_effective_reviews_supported: 1,
                ..WorkStats::default()
            },
        );
        let r6_peer = evaluate_rung_6(
            db,
            &Rung6Context {
                target: &target,
                rung_2_status: RungStatus::Verified,
                rolled_back: false,
                provider_changed: false,
                dev_origin_work: Some("w-origin".into()),
                requested_frontier_work: Some("w-frontier".into()),
                work_stats: &peer_supported_stats,
                rollback_evidence_works: &empty_rb,
            },
        )
        .expect("r6 peer");
        assert_eq!(r6_peer.status, RungStatus::Verified);
        assert_eq!(r6_peer.transfer_outcome, Some(TransferOutcome::HelpfulTransfer));
        assert_eq!(r6_peer.frontier_works[0].independent_reviews_supported, 1);

        // 5. Unresolved peer concern on frontier delivery fails Rung 6 (Overcorrection)!
        let mut peer_concern_stats = BTreeMap::new();
        peer_concern_stats.insert(
            "w-frontier".to_owned(),
            WorkStats {
                live_uses: 2,
                contextual_uses: 2,
                contextual_uses_with_shift: 2,
                any_uses_with_shift: 2,
                deliveries_total: 1,
                independent_reviews_concern: 1,
                unresolved_reviews_concern: 1,
                ..WorkStats::default()
            },
        );
        let r6_concern = evaluate_rung_6(
            db,
            &Rung6Context {
                target: &target,
                rung_2_status: RungStatus::Verified,
                rolled_back: false,
                provider_changed: false,
                dev_origin_work: Some("w-origin".into()),
                requested_frontier_work: Some("w-frontier".into()),
                work_stats: &peer_concern_stats,
                rollback_evidence_works: &empty_rb,
            },
        )
        .expect("r6 concern");
        assert_eq!(r6_concern.status, RungStatus::Failed);
        assert_eq!(r6_concern.transfer_outcome, Some(TransferOutcome::Overcorrection));

        // 6. Multi-edition frontier work: earlier draft rejected (raw deliveries_rejected = 1) but later edition accepted (effective_rejected = 0, effective_accepted = 1) verifies!
        let mut multi_ed_stats = BTreeMap::new();
        multi_ed_stats.insert(
            "w-frontier".to_owned(),
            WorkStats {
                live_uses: 3,
                contextual_uses: 3,
                contextual_uses_with_shift: 3,
                any_uses_with_shift: 3,
                deliveries_total: 2,
                deliveries_accepted: 1,
                deliveries_rejected: 1,
                effective_deliveries_accepted: 1,
                effective_deliveries_rejected: 0,
                matched_effective_deliveries_accepted: 1,
                ..WorkStats::default()
            },
        );
        let r6_multi = evaluate_rung_6(
            db,
            &Rung6Context {
                target: &target,
                rung_2_status: RungStatus::Verified,
                rolled_back: false,
                provider_changed: false,
                dev_origin_work: Some("w-origin".into()),
                requested_frontier_work: Some("w-frontier".into()),
                work_stats: &multi_ed_stats,
                rollback_evidence_works: &empty_rb,
            },
        )
        .expect("r6 multi");
        assert_eq!(r6_multi.status, RungStatus::Verified);
        assert_eq!(r6_multi.transfer_outcome, Some(TransferOutcome::HelpfulTransfer));
    }

    #[test]
    fn provider_identity_normalizes_port_restart_and_evolving_tools_include_workcell() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = store::Store::create(dir.path(), |_| Ok(())).expect("store");
        let db = &s.db;

        let r1 = store::put(
            db,
            &json!({
                "reported_model": "Qwen3-32B",
                "reported_effort": "Medium",
                "audit": {"configuration_sha256": "port-8081-hash"}
            }),
        )
        .expect("r1");
        let r2 = store::put(
            db,
            &json!({
                "reported_model": "qwen3-32b",
                "reported_effort": "medium",
                "audit": {"configuration_sha256": "port-8082-hash"}
            }),
        )
        .expect("r2");
        let r3 = store::put(
            db,
            &json!({
                "reported_model": "gpt-5",
                "reported_effort": "high",
                "audit": {"configuration_sha256": "gpt5-hash"}
            }),
        )
        .expect("r3");
        let (id1, _) = receipt_provider_identity(db, &r1);
        let (id2, _) = receipt_provider_identity(db, &r2);
        let (id3, _) = receipt_provider_identity(db, &r3);
        assert_eq!(id1, id2, "port restart with same model/effort must keep same provider identity");
        assert_ne!(id1, id3, "model/effort change must produce distinct provider identity");

        for tool in [
            "workcell.dispatch",
            "command.run",
            "compute.run",
            "workspace.write",
            "workspace.edit",
            "asset.import",
        ] {
            let call = format!("call-{tool}");
            store::event(
                db,
                "w1",
                "alice",
                "alice",
                "tool_result",
                &json!({"tool": tool, "operation": "op1"}),
                Some(&call),
            )
            .expect("tool event");
            assert!(
                call_ran_evolving_tool(db, &call).expect("check tool"),
                "{tool} must be classified as an evolving tool"
            );
        }

        // Verify prior_provider_identities excludes switch_invocation so an operator upgrade
        // right before activation cannot mask provider drift.
        let snap_e1 = store::put(db, &json!({"model": "pkg-e1", "epoch": 1})).expect("snap e1");
        let resp_e1 = store::put(db, &json!({"ok": true})).expect("resp e1");
        db.execute(
            "INSERT INTO invocations(id,work,actor,state,snapshot,response,receipt,created,updated)
             VALUES('call-e1-craft','w1','alice','accepted',?1,?2,?3,1,1)",
            params![snap_e1, resp_e1, r1],
        )
        .expect("insert e1 craft");
        db.execute(
            "INSERT INTO invocations(id,work,actor,state,snapshot,response,receipt,created,updated)
             VALUES('call-switch','w1','alice','accepted',?1,?2,?3,2,2)",
            params![snap_e1, resp_e1, r3],
        )
        .expect("insert switch");
        let mut target = sample_target("alice", "activation", Some(2));
        target.before_digest = Some("pkg-e1".into());
        target.switch_invocation = Some("call-switch".into());
        let (prior_cfgs, prior_models) =
            prior_provider_identities(db, &target).expect("prior providers");
        assert_eq!(prior_cfgs.len(), 1);
        assert!(prior_cfgs.contains("qwen3-32b@medium"));
        assert!(!prior_cfgs.contains("gpt-5@high"));
        assert_eq!(prior_models.len(), 1);
    }
}
