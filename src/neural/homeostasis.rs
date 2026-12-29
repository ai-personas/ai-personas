//! Living Embodiment Homeostasis Monitor (`src/neural/homeostasis.rs`).

use crate::persona_model::{FeatureContract, ModelPackage};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

pub const FRICTION_EVENT_KIND: &str = "homeostasis.friction";
pub const FRICTION_EVENT_MEDIA: &str = "application/vnd.ai-personas.friction+json";
pub const PROPOSAL_EVENT_KIND: &str = "homeostasis.proposal";
pub const PROPOSAL_EVENT_MEDIA: &str = "application/vnd.ai-personas.evolution-proposal+json";

const MAX_FRICTION_EVENTS_PER_WINDOW: i64 = 1_024;
const MAX_PROPOSAL_EVIDENCE_SEQS: usize = 64;
const MAX_RECENT_PROPOSALS_QUERY: i64 = 256;
const MAX_LIST_PROPOSALS_ROWS: i64 = 1_024;
const MAX_FRICTION_DETAIL_CHARS: usize = 1_024;
const MAX_WINDOW_SECS: i64 = 30 * 86_400;

fn clip_chars(text: &str, max_chars: usize) -> String {
    let mut iter = text.chars();
    let clipped: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{clipped}…")
    } else {
        clipped
    }
}

fn sanitize_persisted_text(text: &str, live: &crate::secret_hygiene::LiveSecretSet) -> String {
    crate::secret_hygiene::redact_text(text, live).text
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrictionKind {
    QuotaExhausted,
    TransportError,
    UnsupportedCapability,
    DecisionRejectionStreak,
    WorkcellFailure,
}

impl FrictionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::QuotaExhausted => "quota_exhausted",
            Self::TransportError => "transport_error",
            Self::UnsupportedCapability => "unsupported_capability",
            Self::DecisionRejectionStreak => "decision_rejection_streak",
            Self::WorkcellFailure => "workcell_failure",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrictionSignal {
    pub work: String,
    pub actor: String,
    pub target: String,
    pub kind: FrictionKind,
    pub organ: String,
    pub code: String,
    pub detail: String,
    pub occurred_unix: i64,
}

impl FrictionSignal {
    pub fn fingerprint(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.actor.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.kind.as_str().as_bytes());
        hasher.update(b"\0");
        hasher.update(self.organ.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.code.as_bytes());
        hex::encode(hasher.finalize())
    }
}

fn default_decision_rejection_streak_limit() -> usize {
    3
}

fn default_workcell_failure_limit() -> usize {
    3
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HomeostasisThresholds {
    pub window_secs: i64,
    pub quota_exhausted_limit: usize,
    pub transport_error_limit: usize,
    pub unsupported_capability_limit: usize,
    #[serde(default = "default_decision_rejection_streak_limit")]
    pub decision_rejection_streak_limit: usize,
    #[serde(default = "default_workcell_failure_limit")]
    pub workcell_failure_limit: usize,
}

impl Default for HomeostasisThresholds {
    fn default() -> Self {
        Self {
            window_secs: 3_600,
            quota_exhausted_limit: 3,
            transport_error_limit: 3,
            unsupported_capability_limit: 2,
            decision_rejection_streak_limit: default_decision_rejection_streak_limit(),
            workcell_failure_limit: default_workcell_failure_limit(),
        }
    }
}

impl HomeostasisThresholds {
    pub fn limit_for(&self, kind: FrictionKind) -> usize {
        match kind {
            FrictionKind::QuotaExhausted => self.quota_exhausted_limit,
            FrictionKind::TransportError => self.transport_error_limit,
            FrictionKind::UnsupportedCapability => self.unsupported_capability_limit,
            FrictionKind::DecisionRejectionStreak => self.decision_rejection_streak_limit,
            FrictionKind::WorkcellFailure => self.workcell_failure_limit,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrictionBreach {
    pub fingerprint: String,
    pub actor: String,
    pub kind: FrictionKind,
    pub organ: String,
    pub code: String,
    pub count: usize,
    pub threshold: usize,
    pub window_start_unix: i64,
    pub window_end_unix: i64,
    pub evidence_event_seqs: Vec<i64>,
    pub sample_detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvolutionProposal {
    pub rfc_id: String,
    pub fingerprint: String,
    pub actor: String,
    pub trigger_kind: FrictionKind,
    pub source_organ: String,
    pub proposed_action: String,
    pub evidence_event_seqs: Vec<i64>,
    pub feature_contract_digest: String,
    pub input_axes: usize,
    pub output_axes: usize,
    pub model_digest: String,
    pub model_numerical_digest: String,
    pub organ_switch_invariant: bool,
    pub created_unix: i64,
    pub rationale: String,
}

#[derive(Clone, Debug, Default)]
pub struct HomeostasisMonitor {
    pub thresholds: HomeostasisThresholds,
}

impl HomeostasisMonitor {
    pub fn new(thresholds: HomeostasisThresholds) -> Self {
        Self { thresholds }
    }

    pub fn record_signal(&self, conn: &Connection, signal: &FrictionSignal) -> Result<i64, String> {
        let live = crate::secret_hygiene::collect_live_secrets_for_db(conn, &[]);
        let sanitized = FrictionSignal {
            work: signal.work.clone(),
            actor: signal.actor.clone(),
            target: signal.target.clone(),
            kind: signal.kind,
            organ: sanitize_persisted_text(&signal.organ, &live),
            code: sanitize_persisted_text(&signal.code, &live),
            detail: clip_chars(
                &sanitize_persisted_text(&signal.detail, &live),
                MAX_FRICTION_DETAIL_CHARS,
            ),
            occurred_unix: signal.occurred_unix,
        };
        let bytes = serde_json::to_vec(&sanitized)
            .map_err(|e| format!("failed to serialize FrictionSignal: {e}"))?;
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        let digest = hex::encode(hasher.finalize());

        conn.execute(
            "INSERT OR IGNORE INTO objects(digest, media, bytes) VALUES(?1, ?2, ?3)",
            params![digest, FRICTION_EVENT_MEDIA, bytes],
        )
        .map_err(|e| format!("failed to insert friction object: {e}"))?;

        conn.execute(
            "INSERT INTO events(work, actor, target, kind, digest, invocation, created)
             VALUES(?1, ?2, ?3, ?4, ?5, NULL, ?6)",
            params![
                sanitized.work,
                sanitized.actor,
                sanitized.target,
                FRICTION_EVENT_KIND,
                digest,
                sanitized.occurred_unix,
            ],
        )
        .map_err(|e| format!("failed to insert friction event: {e}"))?;

        Ok(conn.last_insert_rowid())
    }

    pub fn evaluate_friction(
        &self,
        conn: &Connection,
        actor: &str,
        now_unix: i64,
    ) -> Result<Vec<FrictionBreach>, String> {
        let window_secs = self.thresholds.window_secs.clamp(1, MAX_WINDOW_SECS);
        let window_start = now_unix.saturating_sub(window_secs);
        let mut stmt = conn
            .prepare(
                "SELECT e.seq, o.bytes
                 FROM events e
                 JOIN objects o ON o.digest = e.digest
                 WHERE e.actor = ?1
                   AND e.kind = ?2
                   AND e.created >= ?3
                   AND e.created <= ?4
                 ORDER BY e.seq DESC
                 LIMIT ?5",
            )
            .map_err(|e| format!("failed to prepare friction query: {e}"))?;

        let mut fetched: Vec<(i64, Vec<u8>)> = stmt
            .query_map(
                params![
                    actor,
                    FRICTION_EVENT_KIND,
                    window_start,
                    now_unix,
                    MAX_FRICTION_EVENTS_PER_WINDOW
                ],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)),
            )
            .map_err(|e| format!("failed to query friction events: {e}"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| format!("failed to read friction row: {e}"))?;
        fetched.reverse();

        struct Bucket {
            signal: FrictionSignal,
            seqs: Vec<i64>,
        }

        let mut buckets: BTreeMap<String, Bucket> = BTreeMap::new();
        for (seq, bytes) in fetched {
            let signal: FrictionSignal = serde_json::from_slice(&bytes)
                .map_err(|e| format!("corrupt FrictionSignal at event seq {seq}: {e}"))?;
            let fp = signal.fingerprint();
            buckets
                .entry(fp)
                .and_modify(|b| {
                    b.seqs.push(seq);
                    b.signal = signal.clone();
                })
                .or_insert_with(|| Bucket {
                    signal,
                    seqs: vec![seq],
                });
        }

        let mut breaches = Vec::new();
        for (fingerprint, bucket) in buckets {
            let threshold = self.thresholds.limit_for(bucket.signal.kind).max(1);
            let count = bucket.seqs.len();
            if count >= threshold {
                let evidence_event_seqs = if bucket.seqs.len() > MAX_PROPOSAL_EVIDENCE_SEQS {
                    bucket.seqs[bucket.seqs.len() - MAX_PROPOSAL_EVIDENCE_SEQS..].to_vec()
                } else {
                    bucket.seqs
                };
                breaches.push(FrictionBreach {
                    fingerprint,
                    actor: bucket.signal.actor,
                    kind: bucket.signal.kind,
                    organ: bucket.signal.organ,
                    code: bucket.signal.code,
                    count,
                    threshold,
                    window_start_unix: window_start,
                    window_end_unix: now_unix,
                    evidence_event_seqs,
                    sample_detail: bucket.signal.detail,
                });
            }
        }
        Ok(breaches)
    }

    pub fn synthesize_proposal(
        &self,
        contract: &FeatureContract,
        model: &ModelPackage,
        breach: &FrictionBreach,
        now_unix: i64,
    ) -> Result<EvolutionProposal, String> {
        contract.validate()?;
        if contract.inputs.len() != 18 || contract.outputs.len() != 12 {
            return Err(format!(
                "FeatureContract invariance violated: expected 18->12, got {}->{}",
                contract.inputs.len(),
                contract.outputs.len()
            ));
        }
        model.validate(contract)?;

        let contract_digest = contract.digest()?;
        let model_digest = model.digest()?;
        let model_numerical_digest = model.numerical_digest(contract)?;

        let proposed_action = match breach.kind {
            FrictionKind::QuotaExhausted => format!(
                "failover_organ_from:{}:keep_model_numerical_digest",
                breach.organ
            ),
            FrictionKind::TransportError => format!(
                "circuit_break_and_reprobe:{}:{}",
                breach.organ, breach.code
            ),
            FrictionKind::UnsupportedCapability => format!(
                "propose_capability_adapter_rfc:{}:{}",
                breach.organ, breach.code
            ),
            FrictionKind::DecisionRejectionStreak => format!(
                "audit_decision_schema_and_prompt_contract:{}:{}",
                breach.organ, breach.code
            ),
            FrictionKind::WorkcellFailure => format!(
                "failover_and_harden_workcell_surface:{}:{}",
                breach.organ, breach.code
            ),
        };

        let fp_prefix = breach.fingerprint.get(..12).unwrap_or(&breach.fingerprint);
        let contract_prefix = contract_digest.get(..12).unwrap_or(&contract_digest);
        let model_prefix = model_numerical_digest
            .get(..12)
            .unwrap_or(&model_numerical_digest);
        let rfc_id = format!("rfc-{fp_prefix}-{now_unix}");
        let rationale = format!(
            "Detected {}/{} {} events on organ '{}' (code '{}') for actor '{}' within {}s window. Numerical 18->12 FeatureContract ({}) and ModelPackage ({}) remain invariant.",
            breach.count,
            breach.threshold,
            breach.kind.as_str(),
            breach.organ,
            breach.code,
            breach.actor,
            self.thresholds.window_secs,
            contract_prefix,
            model_prefix,
        );

        Ok(EvolutionProposal {
            rfc_id,
            fingerprint: breach.fingerprint.clone(),
            actor: breach.actor.clone(),
            trigger_kind: breach.kind,
            source_organ: breach.organ.clone(),
            proposed_action,
            evidence_event_seqs: breach.evidence_event_seqs.clone(),
            feature_contract_digest: contract_digest,
            input_axes: contract.inputs.len(),
            output_axes: contract.outputs.len(),
            model_digest,
            model_numerical_digest,
            organ_switch_invariant: true,
            created_unix: now_unix,
            rationale,
        })
    }

    pub fn verify_organ_switch_invariance(
        before: &ModelPackage,
        after: &ModelPackage,
        contract: &FeatureContract,
    ) -> Result<String, String> {
        let before_num = before.numerical_digest(contract)?;
        let after_num = after.numerical_digest(contract)?;
        if before_num != after_num {
            return Err(format!(
                "organ switch broke numerical persona identity: before={before_num}, after={after_num}"
            ));
        }
        Ok(after_num)
    }
}

pub fn persist_proposal(
    conn: &Connection,
    work: &str,
    proposal: &EvolutionProposal,
) -> Result<i64, String> {
    let live = crate::secret_hygiene::collect_live_secrets_for_db(conn, &[]);
    let mut sanitized = proposal.clone();
    sanitized.source_organ = sanitize_persisted_text(&sanitized.source_organ, &live);
    sanitized.proposed_action = sanitize_persisted_text(&sanitized.proposed_action, &live);
    sanitized.rationale = clip_chars(
        &sanitize_persisted_text(&sanitized.rationale, &live),
        MAX_FRICTION_DETAIL_CHARS * 2,
    );
    if sanitized.evidence_event_seqs.len() > MAX_PROPOSAL_EVIDENCE_SEQS {
        let start = sanitized.evidence_event_seqs.len() - MAX_PROPOSAL_EVIDENCE_SEQS;
        sanitized.evidence_event_seqs = sanitized.evidence_event_seqs[start..].to_vec();
    }
    let bytes = serde_json::to_vec(&sanitized)
        .map_err(|e| format!("failed to serialize EvolutionProposal: {e}"))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let digest = hex::encode(hasher.finalize());

    conn.execute(
        "INSERT OR IGNORE INTO objects(digest, media, bytes) VALUES(?1, ?2, ?3)",
        params![digest, PROPOSAL_EVENT_MEDIA, bytes],
    )
    .map_err(|e| format!("failed to insert proposal object: {e}"))?;

    conn.execute(
        "INSERT INTO events(work, actor, target, kind, digest, invocation, created)
         VALUES(?1, ?2, ?3, ?4, ?5, NULL, ?6)",
        params![
            work,
            sanitized.actor,
            "evolution_forge",
            PROPOSAL_EVENT_KIND,
            digest,
            sanitized.created_unix,
        ],
    )
    .map_err(|e| format!("failed to insert proposal event: {e}"))?;

    Ok(conn.last_insert_rowid())
}

pub fn list_proposals(
    conn: &Connection,
    work: Option<&str>,
) -> Result<Vec<EvolutionProposal>, String> {
    let mut proposals = Vec::new();
    if let Some(work_id) = work {
        let mut stmt = conn
            .prepare(
                "SELECT o.bytes FROM events e JOIN objects o ON o.digest = e.digest
                 WHERE e.kind = ?1 AND e.work = ?2 ORDER BY e.seq DESC LIMIT ?3",
            )
            .map_err(|e| format!("prepare list_proposals failed: {e}"))?;
        let rows = stmt
            .query_map(
                params![PROPOSAL_EVENT_KIND, work_id, MAX_LIST_PROPOSALS_ROWS],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .map_err(|e| format!("query list_proposals failed: {e}"))?;
        for row in rows {
            let bytes = row.map_err(|e| e.to_string())?;
            let Ok(proposal) = serde_json::from_slice::<EvolutionProposal>(&bytes) else {
                continue;
            };
            proposals.push(proposal);
        }
    } else {
        let mut stmt = conn
            .prepare(
                "SELECT o.bytes FROM events e JOIN objects o ON o.digest = e.digest
                 WHERE e.kind = ?1 ORDER BY e.seq DESC LIMIT ?2",
            )
            .map_err(|e| format!("prepare list_proposals failed: {e}"))?;
        let rows = stmt
            .query_map(
                params![PROPOSAL_EVENT_KIND, MAX_LIST_PROPOSALS_ROWS],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .map_err(|e| format!("query list_proposals failed: {e}"))?;
        for row in rows {
            let bytes = row.map_err(|e| e.to_string())?;
            let Ok(proposal) = serde_json::from_slice::<EvolutionProposal>(&bytes) else {
                continue;
            };
            proposals.push(proposal);
        }
    }
    proposals.reverse();
    Ok(proposals)
}

fn list_recent_proposals_since(
    conn: &Connection,
    cutoff_unix: i64,
    limit: i64,
) -> Result<Vec<EvolutionProposal>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT o.bytes FROM events e JOIN objects o ON o.digest = e.digest
             WHERE e.kind = ?1 AND e.created >= ?2
             ORDER BY e.seq DESC
             LIMIT ?3",
        )
        .map_err(|e| format!("prepare list_recent_proposals_since failed: {e}"))?;
    let rows = stmt
        .query_map(params![PROPOSAL_EVENT_KIND, cutoff_unix, limit], |r| {
            r.get::<_, Vec<u8>>(0)
        })
        .map_err(|e| format!("query list_recent_proposals_since failed: {e}"))?;
    let mut proposals = Vec::new();
    for row in rows {
        let bytes = row.map_err(|e| e.to_string())?;
        let Ok(proposal) = serde_json::from_slice::<EvolutionProposal>(&bytes) else {
            continue;
        };
        proposals.push(proposal);
    }
    proposals.reverse();
    Ok(proposals)
}

fn build_circuit_breaker_from_proposals(
    proposals: &[EvolutionProposal],
    failed_fingerprints: &[(&str, u64)],
) -> crate::neural::evolution::ForgeCircuitBreaker {
    let mut breaker = crate::neural::evolution::ForgeCircuitBreaker::default();
    for p in proposals {
        if let Ok(ts) = u64::try_from(p.created_unix) {
            breaker.pr_timestamps_unix.push(ts);
        }
    }
    for &(fp, failed_unix) in failed_fingerprints {
        breaker
            .failed_attempts_by_fingerprint
            .entry(fp.to_owned())
            .or_default()
            .push(failed_unix);
    }
    breaker
}

/// Hydrate a `ForgeCircuitBreaker` from persisted `"homeostasis.proposal"` events
/// so the 3 PRs/24h cap and 1 retry/fingerprint/24h cooldown survive restarts.
pub fn hydrate_circuit_breaker(
    conn: &Connection,
    work: Option<&str>,
    failed_fingerprints: &[(&str, u64)],
) -> Result<crate::neural::evolution::ForgeCircuitBreaker, String> {
    let proposals = list_proposals(conn, work)?;
    Ok(build_circuit_breaker_from_proposals(
        &proposals,
        failed_fingerprints,
    ))
}

static HOMEOSTASIS_PERSIST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn load_model_for_homeostasis(
    db: &Connection,
    actor: &str,
    contract: &FeatureContract,
) -> Result<ModelPackage, String> {
    if !actor.trim().is_empty() && actor != "runtime" {
        if let Ok(Some(persona_bytes)) = db
            .query_row(
                "SELECT o.bytes FROM heads h JOIN objects o ON o.digest = h.digest
                 WHERE h.kind = 'persona' AND h.id = ?1",
                params![actor],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()
        {
            if let Ok(body) = serde_json::from_slice::<serde_json::Value>(&persona_bytes) {
                if let Some(raw_model) = body
                    .get("model")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let digest = raw_model.strip_prefix("object:").unwrap_or(raw_model);
                    if let Ok(Some(pkg_bytes)) = db
                        .query_row(
                            "SELECT bytes FROM objects WHERE digest = ?1",
                            params![digest],
                            |r| r.get::<_, Vec<u8>>(0),
                        )
                        .optional()
                    {
                        if let Ok(pkg) = serde_json::from_slice::<ModelPackage>(&pkg_bytes) {
                            if pkg.validate(contract).is_ok() {
                                return Ok(pkg);
                            }
                        }
                    }
                }
            }
        }
    }

    let owner = if actor.trim().is_empty() {
        "runtime".to_owned()
    } else {
        actor.trim().to_owned()
    };
    Ok(ModelPackage {
        version: 1,
        persona: owner,
        contract: contract.digest()?,
        predecessor: None,
        hidden_units: 0,
        parameters: Vec::new(),
        intent: "runtime homeostasis baseline contract anchor".to_owned(),
        evidence: Vec::new(),
    })
}

/// Thread-safe, panic-free live friction recording entrypoint for `runner.rs` and `workcell.rs`.
/// Records the `FrictionSignal`, evaluates thresholds via the process-wide `HomeostasisMonitor`,
/// deduplicates against 24h persisted proposals & `ForgeCircuitBreaker`, and persists an
/// `EvolutionProposal` cleanly on threshold breach.
pub fn record_runtime_friction(
    db: &Connection,
    kind: FrictionKind,
    pool_or_surface: &str,
    actor: Option<&str>,
    work: Option<&str>,
    summary: &str,
) {
    let monitor = HomeostasisMonitor::default();
    let now_unix = crate::neural::now().max(1);
    let actor_id = actor
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("runtime");
    let work_id = work
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("runtime");
    let live = crate::secret_hygiene::collect_live_secrets_for_db(db, &[]);
    let organ_clean = sanitize_persisted_text(pool_or_surface.trim(), &live);
    let organ_id = if organ_clean.is_empty() {
        "unknown".to_owned()
    } else {
        organ_clean
    };
    let raw_summary = summary.trim();
    let detail = if raw_summary.is_empty() {
        kind.as_str().to_owned()
    } else {
        let redacted = sanitize_persisted_text(raw_summary, &live);
        clip_chars(&redacted, MAX_FRICTION_DETAIL_CHARS)
    };

    let signal = FrictionSignal {
        work: work_id.to_owned(),
        actor: actor_id.to_owned(),
        target: "homeostasis_monitor".to_owned(),
        kind,
        organ: organ_id,
        code: kind.as_str().to_owned(),
        detail,
        occurred_unix: now_unix,
    };
    if monitor.record_signal(db, &signal).is_err() {
        return;
    }

    // Only take the in-process serialization mutex in autocommit mode so callers
    // already holding an active SQLite write transaction never suffer AB-BA lock inversion.
    let _persist_guard = if db.is_autocommit() {
        Some(
            HOMEOSTASIS_PERSIST_LOCK
                .get_or_init(|| Mutex::new(()))
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    } else {
        None
    };

    let Ok(breaches) = monitor.evaluate_friction(db, actor_id, now_unix) else {
        return;
    };
    if breaches.is_empty() {
        return;
    }

    let contract = FeatureContract::standard();
    let Ok(model) = load_model_for_homeostasis(db, actor_id, &contract) else {
        return;
    };
    let cutoff_24h = now_unix.saturating_sub(86_400);
    let Ok(mut existing_proposals) =
        list_recent_proposals_since(db, cutoff_24h, MAX_RECENT_PROPOSALS_QUERY)
    else {
        return;
    };
    let mut breaker = build_circuit_breaker_from_proposals(&existing_proposals, &[]);
    let now_u64 = u64::try_from(now_unix).unwrap_or(0);
    let signal_fp = signal.fingerprint();

    for breach in breaches {
        if breach.fingerprint != signal_fp {
            continue;
        }
        let already_proposed_24h = existing_proposals.iter().any(|p| {
            p.fingerprint == breach.fingerprint
                && now_unix.saturating_sub(p.created_unix) < 86_400
        });
        if already_proposed_24h {
            continue;
        }
        if breaker.can_attempt(&breach.fingerprint, now_u64).is_err() {
            continue;
        }
        if let Ok(proposal) = monitor.synthesize_proposal(&contract, &model, &breach, now_unix) {
            if persist_proposal(db, work_id, &proposal).is_ok() {
                breaker.pr_timestamps_unix.push(now_u64);
                existing_proposals.push(proposal);
            }
        }
    }
}

/// Convenience entrypoint for `workcell.rs` when a delegated workcell reaches terminal `failed` status.
pub fn record_workcell_friction(
    db: &Connection,
    surface: &str,
    actor: &str,
    work: &str,
    summary: &str,
) {
    record_runtime_friction(
        db,
        FrictionKind::WorkcellFailure,
        surface,
        Some(actor),
        Some(work),
        summary,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_minimal_friction_db() -> Connection {
        let db = Connection::open_in_memory().expect("open in-memory sqlite");
        db.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE objects(digest TEXT PRIMARY KEY, media TEXT NOT NULL, bytes BLOB NOT NULL);
             CREATE TABLE events(
                 seq INTEGER PRIMARY KEY AUTOINCREMENT,
                 work TEXT NOT NULL,
                 actor TEXT NOT NULL,
                 target TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 digest TEXT NOT NULL REFERENCES objects(digest),
                 invocation TEXT,
                 created INTEGER NOT NULL
             );",
        )
        .expect("create tables");
        db
    }

    #[test]
    fn friction_kind_serde_is_backwards_compatible_and_supports_new_variants() {
        let cases = [
            (FrictionKind::QuotaExhausted, "\"quota_exhausted\""),
            (FrictionKind::TransportError, "\"transport_error\""),
            (FrictionKind::UnsupportedCapability, "\"unsupported_capability\""),
            (
                FrictionKind::DecisionRejectionStreak,
                "\"decision_rejection_streak\"",
            ),
            (FrictionKind::WorkcellFailure, "\"workcell_failure\""),
        ];
        for (kind, expected_json) in cases {
            let ser = serde_json::to_string(&kind).expect("serialize FrictionKind");
            assert_eq!(ser, expected_json);
            let de: FrictionKind =
                serde_json::from_str(expected_json).expect("deserialize FrictionKind");
            assert_eq!(de, kind);
        }

        // Old HomeostasisThresholds JSON without new fields must still deserialize cleanly.
        let legacy_json = r#"{"window_secs":3600,"quota_exhausted_limit":3,"transport_error_limit":5,"unsupported_capability_limit":2}"#;
        let parsed: HomeostasisThresholds =
            serde_json::from_str(legacy_json).expect("deserialize legacy HomeostasisThresholds");
        assert_eq!(parsed.decision_rejection_streak_limit, 3);
        assert_eq!(parsed.workcell_failure_limit, 3);
    }

    #[test]
    fn record_runtime_friction_persists_proposal_on_threshold_and_deduplicates() {
        let db = setup_minimal_friction_db();

        // First 2 failures stay below threshold (3).
        record_runtime_friction(
            &db,
            FrictionKind::WorkcellFailure,
            "antigravity",
            Some("maya"),
            Some("w_homeo"),
            "ACP workcell exited without final output (attempt 1)",
        );
        record_runtime_friction(
            &db,
            FrictionKind::WorkcellFailure,
            "antigravity",
            Some("maya"),
            Some("w_homeo"),
            "ACP workcell exited without final output (attempt 2)",
        );
        assert!(
            list_proposals(&db, Some("w_homeo"))
                .expect("list_proposals")
                .is_empty(),
            "below threshold must not persist proposal"
        );

        // 3rd failure breaches threshold -> persists exactly 1 proposal.
        record_runtime_friction(
            &db,
            FrictionKind::WorkcellFailure,
            "antigravity",
            Some("maya"),
            Some("w_homeo"),
            "ACP workcell exited without final output (attempt 3)",
        );
        let after_three = list_proposals(&db, Some("w_homeo")).expect("list_proposals");
        assert_eq!(after_three.len(), 1);
        assert_eq!(after_three[0].trigger_kind, FrictionKind::WorkcellFailure);
        assert_eq!(after_three[0].source_organ, "antigravity");
        assert_eq!(after_three[0].actor, "maya");
        assert_eq!(after_three[0].input_axes, 18);
        assert_eq!(after_three[0].output_axes, 12);
        assert!(after_three[0].organ_switch_invariant);

        // 4th and 5th repeat signals for same fingerprint must be deduplicated within 24h.
        record_runtime_friction(
            &db,
            FrictionKind::WorkcellFailure,
            "antigravity",
            Some("maya"),
            Some("w_homeo"),
            "ACP workcell exited without final output (attempt 4)",
        );
        record_runtime_friction(
            &db,
            FrictionKind::WorkcellFailure,
            "antigravity",
            Some("maya"),
            Some("w_homeo"),
            "ACP workcell exited without final output (attempt 5)",
        );
        let after_five = list_proposals(&db, Some("w_homeo")).expect("list_proposals");
        assert_eq!(
            after_five.len(),
            1,
            "repeat friction signals within 24h must not spam duplicate proposals"
        );

        // A distinct friction kind (DecisionRejectionStreak) breaches independently.
        for i in 1..=3 {
            record_runtime_friction(
                &db,
                FrictionKind::DecisionRejectionStreak,
                "openai:chatgpt:abc",
                Some("maya"),
                Some("w_homeo"),
                &format!("decision rejected #{i}"),
            );
        }
        let all_proposals = list_proposals(&db, Some("w_homeo")).expect("list_proposals");
        assert_eq!(all_proposals.len(), 2);
        assert_eq!(
            all_proposals[1].trigger_kind,
            FrictionKind::DecisionRejectionStreak
        );
    }

    #[test]
    fn record_runtime_friction_redacts_secrets_in_persisted_objects() {
        let db = setup_minimal_friction_db();
        let leaked_key = "sk-proj-Ab9Cd8Ef7Gh6Ij5Kl4Mn3Op2Qr1St0UvWx";
        for _ in 0..3 {
            record_runtime_friction(
                &db,
                FrictionKind::TransportError,
                "openai",
                Some("maya"),
                Some("w_redact"),
                &format!("upstream transport error with Authorization: Bearer {leaked_key}"),
            );
        }

        let mut stmt = db
            .prepare("SELECT CAST(bytes AS TEXT) FROM objects")
            .expect("prepare objects scan");
        let rows: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .expect("query objects")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("collect objects");
        assert!(!rows.is_empty());
        for raw in &rows {
            assert!(
                !raw.contains(leaked_key),
                "persisted homeostasis object leaked raw secret: {raw}"
            );
        }
    }
}
