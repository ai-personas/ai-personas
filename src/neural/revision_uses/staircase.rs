//! Deterministic Six-Rung Proof Staircase evaluator over immutable SQLite records.
//! Zero LLM calls and zero scalar maturity scores: every rung is verified
//! independently from retained receipts, forward arithmetic, matched assessments,
//! follow-ups, deliveries, and cross-frontier activity.
use super::{judgment, subject};
use crate::neural::adoption::{self, AdoptionRecord, AdoptionStatus, AdoptionTransition};
use crate::neural::{
    assessment, character, character_paths, context, experience, failure, store, Result,
};
use crate::persona_model::{Appraisal, Evaluation, FeatureContract, ModelPackage, Tensor};
use clap::Args;
use rusqlite::{params, Connection, OptionalExtension};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const SHIFT_EPSILON: f64 = 1e-12;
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
    follow_ups_regressed: usize,
    contrary_evidence_count: usize,
    deliveries_total: usize,
    deliveries_accepted: usize,
    deliveries_rejected: usize,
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
            if abs_delta > SHIFT_EPSILON {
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
        let rec = store::exact(db, reference)?;
        if rec.reference.kind != "adoption" || rec.reference.handle() != reference {
            return Err(failure("Choose an exact adoption:<id>@<rev> handle"));
        }
        let adoption: AdoptionRecord = serde_json::from_value(rec.body)?;
        if who.is_some_and(|p| p != adoption.owner) {
            return Err(failure("Choose an adoption record owned by the observer"));
        }
        let subject = subject::resolve(db, Some(&adoption.owner), &adoption.model_changed_event)?;
        let is_imported_compass = subject.detail["imported_compass"].as_bool() == Some(true);
        if is_imported_compass
            && (adoption.epoch != 1
                || adoption.transition != AdoptionTransition::InitialActivation
                || adoption.prior_wrapper_digest.is_some()
                || adoption.prior_numerical_digest.is_some()
                || Some(adoption.identity.as_str()) != subject.detail["identity"].as_str())
        {
            return Err(failure(
                "Imported compass adoption must be an Epoch 1 initial activation matching its origin persona",
            ));
        }
        let expected_decision = subject.detail["decision"].as_str().unwrap_or("");
        let contract = FeatureContract::standard();
        let verified_after_pkg = character_paths::package(db, &subject.supplied, &adoption.owner)?;
        let expected_numerical = verified_after_pkg
            .numerical_digest(&contract)
            .map_err(failure)?;
        if subject.owner != adoption.owner
            || subject.epoch != Some(adoption.epoch)
            || subject.supplied != adoption.wrapper_digest
            || expected_numerical != adoption.numerical_digest
            || subject.alternate != adoption.prior_wrapper_digest
            || decision_invocation(&adoption.decision) != decision_invocation(expected_decision)
        {
            return Err(failure(
                "Adoption record differs from its verified model_changed switch",
            ));
        }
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
    let reported_model = attempt["reported_model"].as_str().map(str::to_owned);
    let config_sha = attempt["audit"]["configuration_sha256"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| reported_model.clone());
    (config_sha, reported_model)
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
                    | "workspace.open"
                    | "command.local"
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
    if let Some(call) = target.switch_invocation.as_deref() {
        let receipt: Option<String> = db
            .query_row(
                "SELECT receipt FROM invocations WHERE id=?1 AND actor=?2 AND receipt IS NOT NULL",
                params![call, target.owner],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        if let Some(digest) = receipt {
            let (cfg, model) = receipt_provider_identity(db, &digest);
            if let Some(c) = cfg {
                configs.insert(c);
            }
            if let Some(m) = model {
                models.insert(m);
            }
        }
    }
    if let (Some(epoch), Some(before_digest)) = (target.epoch, target.before_digest.as_deref()) {
        if epoch > 1 {
            let prior_epoch = i64::try_from(epoch - 1)
                .map_err(|_| failure("Prior character epoch is out of range"))?;
            let mut stmt = db.prepare_cached(
                "SELECT i.receipt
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
                let digest: String = row.get(0)?;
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
                if let Ok(meta) = experience::metadata(db, Some(&target.owner), ev) {
                    if let Some(w) = meta["work"].as_str() {
                        rollback_evidence_works.insert(w.to_owned());
                    }
                }
            }
        }
    }

    if let Some(epoch) = target.epoch {
        if let Some(next_epoch) = epoch.checked_add(1).and_then(|e| i64::try_from(e).ok()) {
            let next_switch: Option<(i64, String)> = {
                let mut stmt = db.prepare_cached(
                    "SELECT e.seq, e.digest
                     FROM events e
                     JOIN objects o ON o.digest = e.digest
                     WHERE e.actor = ?1 AND e.target = ?1 AND e.kind = 'model_changed'
                       AND json_valid(CAST(o.bytes AS TEXT))
                       AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT), '$.epoch') END = ?2
                     ORDER BY e.seq ASC LIMIT 1",
                )?;
                stmt.query_row(params![target.owner, next_epoch], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .optional()?
            };
            if let Some((seq, digest)) = next_switch {
                let body: Value = store::object(db, &digest)?;
                let expected_model = body["choice"]["expected_model"]
                    .as_str()
                    .map(|s| s.strip_prefix("object:").unwrap_or(s));
                if body["choice"]["kind"].as_str() == Some("rollback")
                    && expected_model == Some(target.after_digest.as_str())
                {
                    rolled_back = true;
                    if rolled_back_by.is_none() {
                        rolled_back_by = Some(format!("experience:event-{seq}@1"));
                    }
                    for ev in body["choice"]["evidence"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                    {
                        if let Ok(meta) = experience::metadata(db, Some(&target.owner), ev) {
                            if let Some(w) = meta["work"].as_str() {
                                rollback_evidence_works.insert(w.to_owned());
                            }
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

type MemberSet = BTreeSet<(String, String)>;

fn is_independent_rung_5_review(
    db: &Connection,
    review_body: &Value,
    delivery_owner: &str,
    delivery_body: &Value,
) -> bool {
    if !store::is_independent_package_review(review_body, Some(delivery_owner)) {
        return false;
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

fn count_independent_reviews_for_deliveries(
    db: &Connection,
    owner: &str,
    epoch_deliveries: &BTreeMap<String, (String, Value)>,
    cited_package_reviews: &BTreeSet<(String, String)>,
) -> Result<IndependentReviewCounts> {
    let mut counts = IndependentReviewCounts::default();
    if epoch_deliveries.is_empty() {
        return Ok(counts);
    }
    let mut seen_reviews = BTreeSet::new();
    let mut cached_delivery_members: BTreeMap<String, Option<MemberSet>> = BTreeMap::new();
    let mut record_verdict = |review_handle: String, body: &Value| {
        if !seen_reviews.insert(review_handle) {
            return;
        }
        match body["verdict"].as_str() {
            Some("supported") => counts.supported += 1,
            Some("concern") => counts.concern += 1,
            Some("inconclusive") => counts.inconclusive += 1,
            _ => {}
        }
    };

    for review in store::list(db, "package_review")? {
        let Some(delivery_ref) = review.body["subject"]["delivery"].as_str() else {
            continue;
        };
        let Some((del_work, del_body)) = epoch_deliveries.get(delivery_ref) else {
            continue;
        };
        if !del_work.is_empty()
            && review.body["work"]
                .as_str()
                .is_some_and(|w| w != del_work.as_str())
        {
            continue;
        }
        let expected_members = cached_delivery_members
            .entry(delivery_ref.to_owned())
            .or_insert_with(|| store::delivery_member_set(db, del_body));
        if let Some(expected) = expected_members.as_ref() {
            if store::review_member_set(&review.body).as_ref() != Some(expected) {
                continue;
            }
        }
        if !is_independent_rung_5_review(db, &review.body, owner, del_body) {
            continue;
        }
        record_verdict(review.reference.handle(), &review.body);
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
        if !del_work.is_empty()
            && review.body["work"]
                .as_str()
                .is_some_and(|w| w != del_work.as_str())
        {
            continue;
        }
        let expected_members = cached_delivery_members
            .entry(del_handle.clone())
            .or_insert_with(|| store::delivery_member_set(db, del_body));
        let Some(expected) = expected_members.as_ref() else {
            continue;
        };
        if store::review_member_set(&review.body).as_ref() != Some(expected) {
            continue;
        }
        if !is_independent_rung_5_review(db, &review.body, owner, del_body) {
            continue;
        }
        record_verdict(review.reference.handle(), &review.body);
    }

    Ok(counts)
}

fn is_post_switch_handle(
    db: &Connection,
    item: &str,
    verified_epoch_calls: &BTreeSet<String>,
    model_changed_seq: Option<i64>,
    switch_call_rowid: Option<i64>,
    switch_version_rowid: Option<i64>,
) -> Result<bool> {
    if let Some(seq) = event_seq(item) {
        return Ok(model_changed_seq.is_some_and(|sw| seq > sw));
    }
    if let Some(call) = item
        .strip_prefix("experience:")
        .and_then(|s| s.strip_suffix("@1"))
    {
        if verified_epoch_calls.contains(call) {
            return Ok(true);
        }
        if let Some(sw_row) = switch_call_rowid {
            let mut stmt = db.prepare_cached("SELECT rowid FROM invocations WHERE id=?1")?;
            return Ok(stmt
                .query_row([call], |r| r.get::<_, i64>(0))
                .optional()?
                .is_some_and(|r| r > sw_row));
        }
        return Ok(false);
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
    if ver_inv
        .as_deref()
        .is_some_and(|c| verified_epoch_calls.contains(c))
    {
        return Ok(true);
    }
    if let Some(sw_ver_row) = switch_version_rowid {
        return Ok(ver_rowid > sw_ver_row);
    }
    if let (Some(sw_row), Some(call)) = (switch_call_rowid, ver_inv.as_deref()) {
        let mut inv_stmt = db.prepare_cached("SELECT rowid FROM invocations WHERE id=?1")?;
        return Ok(inv_stmt
            .query_row([call], |r| r.get::<_, i64>(0))
            .optional()?
            .is_some_and(|r| r > sw_row));
    }
    Ok(false)
}

pub fn evaluate(db: &Connection, who: Option<&str>, query: &Query) -> Result<StaircaseReport> {
    let target = resolve_target(db, who, &query.reference)?;
    let contract = FeatureContract::standard();
    let after_pkg = character_paths::package(db, &target.after_digest, &target.owner)?;
    let before_pkg = target
        .before_digest
        .as_deref()
        .map(|d| character_paths::package(db, d, &target.owner))
        .transpose()?;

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
    let mut work_stats: BTreeMap<String, WorkStats> = BTreeMap::new();
    let mut after_provider_configs = BTreeSet::new();
    let mut after_provider_models = BTreeSet::new();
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
            if let Some(c) = cfg {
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

            let case_shifted = if let (Some(acc), Some(appraisal)) =
                (needle.as_mut(), maybe_appraisal.as_ref())
            {
                acc.evaluate_appraisal(&format!("assessment:{handle}#case-{case_idx}"), appraisal, false)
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
                if compare_structured_arms(active, cand, Some(&mut divergent_fields)) {
                    divergent_cases += 1;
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
        (
            RungStatus::NotObserved,
            format!(
                "Verified blind comparison ran across {total_cases} case(s), but structured responses did not diverge between active and candidate arms"
            ),
        )
    } else {
        (
            RungStatus::Verified,
            format!(
                "Structured responses diverged in {divergent_cases}/{total_cases} verified blind comparison case(s) (counterexample_present={counterexample_present}, bare_engine_control_present={bare_engine_control_present})"
            ),
        )
    };

    let rung_4 = Rung4DivergedBlind {
        status: rung_4_status,
        verified_assessments,
        unverified_assessments,
        total_cases,
        divergent_cases,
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
                    "Weights moved, but zero output needles shifted across all {} evaluated appraisal(s) (possible unknown wire, inactive ReLU, or saturated rail)",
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
    let (rolled_back, rolled_back_by, rollback_evidence_works) = detect_rollback(db, &target)?;

    let mut verified_follow_ups = 0usize;
    let mut unverified_follow_ups = 0usize;
    let mut follow_ups_supported = 0usize;
    let mut follow_ups_regressed = 0usize;
    let mut contrary_evidence_handles = BTreeSet::new();
    let mut dev_origin_work: Option<String> = None;

    let target_dev_id = target.development.as_deref().and_then(development_id);
    let switch_call_rowid: Option<i64> = if let Some(call) = target.switch_invocation.as_deref() {
        let mut stmt = db.prepare_cached("SELECT rowid FROM invocations WHERE id=?1")?;
        stmt.query_row([call], |r| r.get(0)).optional()?
    } else {
        None
    };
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
                                if let Some(w) = fu_work {
                                    work_stats.entry(w).or_default().follow_ups_supported += 1;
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
                if is_post_switch_handle(
                    db,
                    item,
                    &verified_epoch_calls,
                    model_changed_seq,
                    switch_call_rowid,
                    switch_version_rowid,
                )? {
                    contrary_evidence_handles.insert(item.to_owned());
                }
            }
        }
    }

    let contrary_evidence_count = contrary_evidence_handles.len();
    for handle in &contrary_evidence_handles {
        if let Ok(meta) = experience::metadata(db, Some(&target.owner), handle) {
            if let Some(w) = meta["work"].as_str() {
                work_stats.entry(w.to_owned()).or_default().contrary_evidence_count += 1;
            }
        }
    }

    // Post-adoption deliveries, operator acceptances, and independent package reviews
    let mut epoch_deliveries: BTreeMap<String, (String, Value)> = BTreeMap::new();
    let mut cited_package_reviews: BTreeSet<(String, String)> = BTreeSet::new();
    if target.adopted && !verified_epoch_calls.is_empty() {
        let mut stmt = db.prepare_cached(
            "SELECT id, revision, digest, invocation
             FROM versions
             WHERE kind = 'delivery' AND invocation IS NOT NULL
             ORDER BY rowid ASC",
        )?;
        let rows: Vec<(String, i64, String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (del_id, del_rev, del_digest, invocation) in rows {
            if !verified_epoch_calls.contains(&invocation) {
                continue;
            }
            let Ok(del_body) = store::object::<Value>(db, &del_digest) else {
                continue;
            };
            if del_body["owner"].as_str() != Some(target.owner.as_str()) {
                continue;
            }
            let del_handle = format!("delivery:{del_id}@{del_rev}");
            let del_work = del_body["work"].as_str().unwrap_or("").to_owned();
            record_cited_package_reviews(&del_body, &del_handle, &mut cited_package_reviews);
            if !del_work.is_empty() {
                work_stats.entry(del_work.clone()).or_default().deliveries_total += 1;
            }
            epoch_deliveries.insert(del_handle, (del_work, del_body));
        }
    }

    let deliveries_total = epoch_deliveries.len();
    let mut deliveries_accepted = 0usize;
    let mut deliveries_rejected = 0usize;
    if !epoch_deliveries.is_empty() {
        let operator_reviews = store::delivery_reviews(db)?;
        for (del_handle, (del_work, _)) in &epoch_deliveries {
            if let Some(review) = operator_reviews.get(del_handle) {
                if review["accepted"] == true {
                    deliveries_accepted += 1;
                    if !del_work.is_empty() {
                        work_stats.entry(del_work.clone()).or_default().deliveries_accepted += 1;
                    }
                } else if review["accepted"] == false {
                    deliveries_rejected += 1;
                    if !del_work.is_empty() {
                        work_stats.entry(del_work.clone()).or_default().deliveries_rejected += 1;
                    }
                }
            }
        }
    }

    let IndependentReviewCounts {
        supported: independent_reviews_supported,
        concern: independent_reviews_concern,
        inconclusive: independent_reviews_inconclusive,
    } = count_independent_reviews_for_deliveries(
        db,
        &target.owner,
        &epoch_deliveries,
        &cited_package_reviews,
    )?;

    let confound_cell = if !target.initial_birth && rung_1.weight_digest_changed == Some(true) {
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

    let positive_craft = follow_ups_supported > 0
        || deliveries_accepted > 0
        || independent_reviews_supported > 0;
    let (rung_5_status, rung_5_reason) = if !target.adopted {
        (
            RungStatus::Unrun,
            "Candidate has not been activated onto live work yet".to_owned(),
        )
    } else if target.initial_birth {
        (
            RungStatus::NotObserved,
            "Initial character birth (E1) establishes a starting baseline rather than a craft improvement over a prior character".to_owned(),
        )
    } else if rolled_back {
        (
            RungStatus::Failed,
            "Adopted revision was subsequently rolled back".to_owned(),
        )
    } else if follow_ups_regressed > 0 {
        (
            RungStatus::Failed,
            format!("{follow_ups_regressed} verified follow-up(s) recorded regression under this adopted model"),
        )
    } else if deliveries_rejected > deliveries_accepted && deliveries_rejected > 0 {
        (
            RungStatus::Failed,
            format!(
                "Post-adoption deliveries had more operator rejections ({deliveries_rejected}) than acceptances ({deliveries_accepted})"
            ),
        )
    } else if independent_reviews_concern > 0 && !positive_craft {
        (
            RungStatus::Failed,
            format!(
                "{independent_reviews_concern} independent package review(s) raised concern with no supporting craft outcome"
            ),
        )
    } else if unverified_follow_ups > 0 && !positive_craft {
        (
            RungStatus::Failed,
            format!("{unverified_follow_ups} follow-up record(s) failed provenance verification"),
        )
    } else if provider_changed {
        (
            RungStatus::MissingEvidence,
            "Base reasoning provider configuration changed across or within the epoch; matched-provider craft evidence is required to isolate compass benefit".to_owned(),
        )
    } else if verified_live_turns == 0 {
        (
            RungStatus::Unrun,
            "No verified post-adoption live turns have occurred yet".to_owned(),
        )
    } else if positive_craft {
        (
            RungStatus::Verified,
            format!(
                "Verified craft support recorded (follow_ups_supported={follow_ups_supported}, deliveries_accepted={deliveries_accepted}/{deliveries_total}, independent_reviews_supported={independent_reviews_supported}, confound_cell={confound_cell:?})"
            ),
        )
    } else {
        (
            RungStatus::MissingEvidence,
            format!(
                "{verified_live_turns} live turn(s) observed, but no verified follow-up judgment, operator delivery acceptance, or independent package review is recorded yet"
            ),
        )
    };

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
    let origin_work = dev_origin_work.or_else(|| target.switch_work.clone());
    let requested_frontier_work = query
        .frontier_work
        .as_deref()
        .map(normalize_work_id)
        .filter(|s| !s.is_empty());

    let frontier_work_ids: Vec<String> = if let Some(req) = &requested_frontier_work {
        vec![req.clone()]
    } else {
        work_stats
            .keys()
            .filter(|w| Some(w.as_str()) != origin_work.as_deref())
            .cloned()
            .collect()
    };

    let mut frontier_works = Vec::with_capacity(frontier_work_ids.len());
    let mut total_frontier_live_uses = 0usize;
    let mut total_frontier_contextual_uses = 0usize;
    let mut total_frontier_shifts = 0usize;
    let mut frontier_any_shifts = 0usize;
    let mut frontier_follow_ups_supported = 0usize;
    let mut frontier_follow_ups_regressed = 0usize;
    let mut frontier_contrary_evidence = 0usize;
    let mut frontier_deliveries_total = 0usize;
    let mut frontier_deliveries_accepted = 0usize;
    let mut frontier_deliveries_rejected = 0usize;
    let mut frontier_triggered_rollback = false;

    for w in frontier_work_ids {
        let kind = work_kind_label(db, &w)?;
        let stats = work_stats.get(&w);
        let live_uses = stats.map_or(0, |s| s.live_uses);
        let contextual_uses = stats.map_or(0, |s| s.contextual_uses);
        let contextual_uses_with_shift = stats.map_or(0, |s| s.contextual_uses_with_shift);
        let any_uses_with_shift = stats.map_or(0, |s| s.any_uses_with_shift);
        let fu_sup = stats.map_or(0, |s| s.follow_ups_supported);
        let fu_reg = stats.map_or(0, |s| s.follow_ups_regressed);
        let contrary = stats.map_or(0, |s| s.contrary_evidence_count);
        let del_tot = stats.map_or(0, |s| s.deliveries_total);
        let del_acc = stats.map_or(0, |s| s.deliveries_accepted);
        let del_rej = stats.map_or(0, |s| s.deliveries_rejected);

        if rollback_evidence_works.contains(&w) {
            frontier_triggered_rollback = true;
        }
        total_frontier_live_uses += live_uses;
        total_frontier_contextual_uses += contextual_uses;
        total_frontier_shifts += contextual_uses_with_shift;
        frontier_any_shifts += any_uses_with_shift;
        frontier_follow_ups_supported += fu_sup;
        frontier_follow_ups_regressed += fu_reg;
        frontier_contrary_evidence += contrary;
        frontier_deliveries_total += del_tot;
        frontier_deliveries_accepted += del_acc;
        frontier_deliveries_rejected += del_rej;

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
        });
    }

    let (rung_6_status, transfer_outcome, rung_6_reason) = if !target.adopted {
        (
            RungStatus::Unrun,
            None,
            "Candidate has not been activated onto any live activity yet".to_owned(),
        )
    } else if target.initial_birth {
        (
            RungStatus::NotObserved,
            None,
            "Initial character birth (E1) has no prior patch to evaluate cross-frontier transfer".to_owned(),
        )
    } else if total_frontier_live_uses == 0 {
        (
            RungStatus::NotObserved,
            None,
            "No live uses have occurred yet in a distinct frontier activity".to_owned(),
        )
    } else if frontier_follow_ups_regressed > 0
        || frontier_deliveries_rejected > 0
        || (rolled_back && (frontier_triggered_rollback || frontier_contrary_evidence > 0))
    {
        (
            RungStatus::Failed,
            Some(TransferOutcome::Overcorrection),
            format!(
                "Frontier activity recorded regression or rejection (follow_ups_regressed={frontier_follow_ups_regressed}, deliveries_rejected={frontier_deliveries_rejected}, contrary_evidence={frontier_contrary_evidence})"
            ),
        )
    } else if frontier_any_shifts > 0
        && (frontier_follow_ups_supported > 0 || frontier_deliveries_accepted > 0)
    {
        if provider_changed {
            (
                RungStatus::MissingEvidence,
                Some(TransferOutcome::HelpfulTransfer),
                "Frontier transfer showed positive outcomes with shifted inclinations, but provider configuration changed".to_owned(),
            )
        } else {
            (
                RungStatus::Verified,
                Some(TransferOutcome::HelpfulTransfer),
                format!(
                    "Compass shift carried to {} frontier activity(ies) with supporting craft outcomes (live_uses={total_frontier_live_uses}, contextual_shifts={total_frontier_shifts}, follow_ups_supported={frontier_follow_ups_supported}, deliveries_accepted={frontier_deliveries_accepted})",
                    frontier_works.len()
                ),
            )
        }
    } else if frontier_any_shifts == 0 && rung_2.status == RungStatus::Verified {
        (
            RungStatus::NotObserved,
            Some(TransferOutcome::MissedCue),
            format!(
                "Persona worked across {total_frontier_live_uses} turn(s) in a frontier activity, but the revised weights never activated on frontier weather (contextual_uses={total_frontier_contextual_uses}, contextual_shifts=0)"
            ),
        )
    } else if frontier_follow_ups_supported == 0
        && frontier_deliveries_accepted == 0
        && frontier_deliveries_total == 0
    {
        (
            RungStatus::MissingEvidence,
            Some(TransferOutcome::NoObservableShift),
            format!(
                "Frontier activity had {total_frontier_live_uses} live turn(s) (shifted={frontier_any_shifts}), but no follow-up or delivery review has been recorded yet"
            ),
        )
    } else {
        (
            RungStatus::NotObserved,
            Some(TransferOutcome::NoObservableShift),
            format!(
                "Frontier activity ran {total_frontier_live_uses} live turn(s) without observable craft improvement or regression"
            ),
        )
    };

    let rung_6 = Rung6CarriedToNewFrontier {
        status: rung_6_status,
        origin_work,
        requested_frontier_work,
        transfer_outcome,
        frontier_works,
        total_frontier_live_uses,
        total_frontier_contextual_uses,
        total_frontier_shifts,
        reason: rung_6_reason,
    };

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

    if rung_5.rolled_back
        || rung_5.follow_ups_regressed > 0
        || rung_5.status == RungStatus::Failed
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

    if rung_3.status == RungStatus::Failed || rung_4.status == RungStatus::Failed {
        return (
            StaircaseVerdict::MissingEvidence,
            "One or more live supply receipts or blind comparison records failed provenance verification".to_owned(),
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
        assert!(
            !is_post_switch_handle(db, "asset:old-a@1", &empty_calls, Some(5), None, Some(sw_ver_rowid))
                .expect("pre-switch asset"),
            "pre-switch asset handle must not count as post-switch contrary evidence"
        );
        assert!(
            is_post_switch_handle(db, "asset:new-a@1", &empty_calls, Some(5), None, Some(sw_ver_rowid))
                .expect("post-switch asset"),
            "post-switch asset handle must count as post-switch contrary evidence"
        );
        assert!(
            !is_post_switch_handle(db, "unresolvable:handle", &empty_calls, Some(5), None, Some(sw_ver_rowid))
                .expect("unknown handle"),
            "unresolvable handle must not default to post-switch contrary evidence"
        );
    }
}
