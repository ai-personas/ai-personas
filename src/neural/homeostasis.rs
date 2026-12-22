//! Living Embodiment Homeostasis Monitor (`src/neural/homeostasis.rs`).

use crate::persona_model::{FeatureContract, ModelPackage};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub const FRICTION_EVENT_KIND: &str = "homeostasis.friction";
pub const FRICTION_EVENT_MEDIA: &str = "application/vnd.ai-personas.friction+json";
pub const PROPOSAL_EVENT_KIND: &str = "homeostasis.proposal";
pub const PROPOSAL_EVENT_MEDIA: &str = "application/vnd.ai-personas.evolution-proposal+json";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrictionKind {
    QuotaExhausted,
    TransportError,
    UnsupportedCapability,
}

impl FrictionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::QuotaExhausted => "quota_exhausted",
            Self::TransportError => "transport_error",
            Self::UnsupportedCapability => "unsupported_capability",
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HomeostasisThresholds {
    pub window_secs: i64,
    pub quota_exhausted_limit: usize,
    pub transport_error_limit: usize,
    pub unsupported_capability_limit: usize,
}

impl Default for HomeostasisThresholds {
    fn default() -> Self {
        Self {
            window_secs: 3_600,
            quota_exhausted_limit: 3,
            transport_error_limit: 5,
            unsupported_capability_limit: 2,
        }
    }
}

impl HomeostasisThresholds {
    pub fn limit_for(&self, kind: FrictionKind) -> usize {
        match kind {
            FrictionKind::QuotaExhausted => self.quota_exhausted_limit,
            FrictionKind::TransportError => self.transport_error_limit,
            FrictionKind::UnsupportedCapability => self.unsupported_capability_limit,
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
        let bytes = serde_json::to_vec(signal)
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
                signal.work,
                signal.actor,
                signal.target,
                FRICTION_EVENT_KIND,
                digest,
                signal.occurred_unix,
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
        let window_start = now_unix.saturating_sub(self.thresholds.window_secs);
        let mut stmt = conn
            .prepare(
                "SELECT e.seq, o.bytes
                 FROM events e
                 JOIN objects o ON o.digest = e.digest
                 WHERE e.actor = ?1
                   AND e.kind = ?2
                   AND e.created >= ?3
                   AND e.created <= ?4
                 ORDER BY e.seq ASC",
            )
            .map_err(|e| format!("failed to prepare friction query: {e}"))?;

        let rows = stmt
            .query_map(
                params![actor, FRICTION_EVENT_KIND, window_start, now_unix],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)),
            )
            .map_err(|e| format!("failed to query friction events: {e}"))?;

        struct Bucket {
            signal: FrictionSignal,
            seqs: Vec<i64>,
        }

        let mut buckets: BTreeMap<String, Bucket> = BTreeMap::new();
        for row in rows {
            let (seq, bytes) = row.map_err(|e| format!("failed to read friction row: {e}"))?;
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
            let threshold = self.thresholds.limit_for(bucket.signal.kind);
            if bucket.seqs.len() >= threshold {
                breaches.push(FrictionBreach {
                    fingerprint,
                    actor: bucket.signal.actor,
                    kind: bucket.signal.kind,
                    organ: bucket.signal.organ,
                    code: bucket.signal.code,
                    count: bucket.seqs.len(),
                    threshold,
                    window_start_unix: window_start,
                    window_end_unix: now_unix,
                    evidence_event_seqs: bucket.seqs,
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
        };

        let rfc_id = format!("rfc-{}-{}", &breach.fingerprint[..12], now_unix);
        let rationale = format!(
            "Detected {}/{} {} events on organ '{}' (code '{}') for actor '{}' within {}s window. Numerical 18->12 FeatureContract ({}) and ModelPackage ({}) remain invariant.",
            breach.count,
            breach.threshold,
            breach.kind.as_str(),
            breach.organ,
            breach.code,
            breach.actor,
            self.thresholds.window_secs,
            &contract_digest[..12],
            &model_numerical_digest[..12],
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
    let bytes = serde_json::to_vec(proposal)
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
            proposal.actor,
            "evolution_forge",
            PROPOSAL_EVENT_KIND,
            digest,
            proposal.created_unix,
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
                 WHERE e.kind = ?1 AND e.work = ?2 ORDER BY e.seq ASC",
            )
            .map_err(|e| format!("prepare list_proposals failed: {e}"))?;
        let rows = stmt
            .query_map(params![PROPOSAL_EVENT_KIND, work_id], |r| r.get::<_, Vec<u8>>(0))
            .map_err(|e| format!("query list_proposals failed: {e}"))?;
        for row in rows {
            let bytes = row.map_err(|e| e.to_string())?;
            proposals.push(serde_json::from_slice(&bytes).map_err(|e| e.to_string())?);
        }
    } else {
        let mut stmt = conn
            .prepare(
                "SELECT o.bytes FROM events e JOIN objects o ON o.digest = e.digest
                 WHERE e.kind = ?1 ORDER BY e.seq ASC",
            )
            .map_err(|e| format!("prepare list_proposals failed: {e}"))?;
        let rows = stmt
            .query_map(params![PROPOSAL_EVENT_KIND], |r| r.get::<_, Vec<u8>>(0))
            .map_err(|e| format!("query list_proposals failed: {e}"))?;
        for row in rows {
            let bytes = row.map_err(|e| e.to_string())?;
            proposals.push(serde_json::from_slice(&bytes).map_err(|e| e.to_string())?);
        }
    }
    Ok(proposals)
}

/// Hydrate a `ForgeCircuitBreaker` from persisted `"homeostasis.proposal"` events
/// so the 3 PRs/24h cap and 1 retry/fingerprint/24h cooldown survive restarts.
pub fn hydrate_circuit_breaker(
    conn: &Connection,
    work: Option<&str>,
    failed_fingerprints: &[(&str, u64)],
) -> Result<crate::neural::evolution::ForgeCircuitBreaker, String> {
    let proposals = list_proposals(conn, work)?;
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
    Ok(breaker)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persona_model::{Parameter, Tensor};

    #[test]
    fn friction_threshold_triggers_and_preserves_18_to_12_identity() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE objects(digest TEXT PRIMARY KEY, media TEXT NOT NULL, bytes BLOB NOT NULL);
             CREATE TABLE events(seq INTEGER PRIMARY KEY AUTOINCREMENT, work TEXT NOT NULL, actor TEXT NOT NULL, target TEXT NOT NULL, kind TEXT NOT NULL, digest TEXT NOT NULL, invocation TEXT, created INTEGER NOT NULL);",
        ).unwrap();
        let monitor = HomeostasisMonitor::new(HomeostasisThresholds {
            window_secs: 600,
            quota_exhausted_limit: 2,
            transport_error_limit: 2,
            unsupported_capability_limit: 2,
        });
        let now = 1_700_000_000_i64;
        for ts in [now - 50, now - 10] {
            monitor.record_signal(&conn, &FrictionSignal {
                work: "w1".into(),
                actor: "ada".into(),
                target: "runtime".into(),
                kind: FrictionKind::QuotaExhausted,
                organ: "google:agy:acp".into(),
                code: "http_429".into(),
                detail: "5-hr quota hit".into(),
                occurred_unix: ts,
            }).unwrap();
        }
        let breaches = monitor.evaluate_friction(&conn, "ada", now).unwrap();
        assert_eq!(breaches.len(), 1);
        let contract = FeatureContract::standard();
        let model = ModelPackage {
            version: 1,
            persona: "ada".into(),
            contract: contract.digest().unwrap(),
            predecessor: None,
            hidden_units: 2,
            parameters: vec![Parameter { tensor: Tensor::Bias, row: 0, column: 0, value: 0.25 }],
            intent: "test".into(),
            evidence: vec![],
        };
        let rfc = monitor.synthesize_proposal(&contract, &model, &breaches[0], now).unwrap();
        assert_eq!(rfc.input_axes, 18);
        assert_eq!(rfc.output_axes, 12);
        assert!(rfc.organ_switch_invariant);
    }

    #[test]
    fn hydrated_circuit_breaker_enforces_daily_cap_and_fingerprint_cooldown() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE objects(digest TEXT PRIMARY KEY, media TEXT NOT NULL, bytes BLOB NOT NULL);
             CREATE TABLE events(seq INTEGER PRIMARY KEY AUTOINCREMENT, work TEXT NOT NULL, actor TEXT NOT NULL, target TEXT NOT NULL, kind TEXT NOT NULL, digest TEXT NOT NULL, invocation TEXT, created INTEGER NOT NULL);",
        ).unwrap();
        let contract = FeatureContract::standard();
        let now = 1_700_000_000_i64;
        for i in 0..3_i64 {
            let p = EvolutionProposal {
                rfc_id: format!("rfc-{i}"),
                fingerprint: format!("fp-{i}"),
                actor: "ada".into(),
                trigger_kind: FrictionKind::TransportError,
                source_organ: "local".into(),
                proposed_action: "reprobe".into(),
                evidence_event_seqs: vec![i + 1],
                feature_contract_digest: contract.digest().unwrap(),
                input_axes: 18,
                output_axes: 12,
                model_digest: "m".into(),
                model_numerical_digest: "mn".into(),
                organ_switch_invariant: true,
                created_unix: now - 100 + i,
                rationale: "test".into(),
            };
            persist_proposal(&conn, "w1", &p).unwrap();
        }
        let breaker = hydrate_circuit_breaker(&conn, Some("w1"), &[("fp-cool", (now - 60) as u64)]).unwrap();
        assert!(breaker.can_attempt("fp-new", now as u64).is_err());
        assert!(breaker.can_attempt("fp-cool", (now + 86_401) as u64).is_ok());
    }
}
