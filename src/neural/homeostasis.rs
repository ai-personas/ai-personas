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
const MAX_DIAGNOSTIC_RFCS_PER_24H: usize = 64;
const MAX_LIST_PROPOSALS_ROWS: i64 = 1_024;
const MAX_FRICTION_DETAIL_CHARS: usize = 1_024;
const MAX_FRICTION_CODE_CHARS: usize = 64;
const MAX_WINDOW_SECS: i64 = 30 * 86_400;
const BASELINE_ANCHOR_INTENT: &str = "runtime homeostasis baseline contract anchor";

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

    /// Infrastructure failures (`QuotaExhausted`, `TransportError`, `UnsupportedCapability`,
    /// `WorkcellFailure`) affect a shared organ across all personas; `DecisionRejectionStreak`
    /// reflects a single actor's decision-contract loop and stays actor-scoped.
    pub fn is_actor_scoped(self) -> bool {
        matches!(self, Self::DecisionRejectionStreak)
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
        if self.kind.is_actor_scoped() {
            hasher.update(self.actor.as_bytes());
        } else {
            hasher.update(b"infra");
        }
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
    2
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

fn is_dummy_baseline_anchor(model: &ModelPackage) -> bool {
    model.hidden_units == 0
        && model.parameters.is_empty()
        && model.predecessor.is_none()
        && model.intent == BASELINE_ANCHOR_INTENT
}

fn is_token_boundary(bytes: &[u8], idx: usize) -> bool {
    idx == 0
        || bytes
            .get(idx.saturating_sub(1))
            .is_none_or(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
}

fn normalize_code_token(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | ':'));
    if trimmed.len() < 2 {
        return None;
    }
    let lowered = trimmed.to_ascii_lowercase();
    let token: String = lowered
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .take(MAX_FRICTION_CODE_CHARS)
        .collect();
    if token.len() < 2
        || matches!(
            token.as_str(),
            "redacted" | "none" | "null" | "true" | "false" | "unknown"
        )
    {
        return None;
    }
    if token.bytes().all(|b| b.is_ascii_digit()) {
        return (token.len() == 3)
            .then(|| token.parse::<u16>().ok())
            .flatten()
            .filter(|status| (400..=599).contains(status))
            .map(|status| format!("http_{status}"));
    }
    Some(token)
}

fn extract_explicit_code_token(lower: &str) -> Option<String> {
    let bytes = lower.as_bytes();
    for key in ["error_code", "code"] {
        let mut search_from = 0usize;
        while let Some(rel) = lower.get(search_from..).and_then(|s| s.find(key)) {
            let start = search_from + rel;
            let after_key = start + key.len();
            search_from = after_key;
            if !is_token_boundary(bytes, start) {
                continue;
            }
            let Some(rest) = lower.get(after_key..) else {
                break;
            };
            let rest = rest.strip_prefix('"').unwrap_or(rest).trim_start();
            let Some(after_delim) = rest.strip_prefix('=').or_else(|| rest.strip_prefix(':')) else {
                continue;
            };
            let candidate = after_delim
                .trim_start()
                .trim_start_matches(['"', '\'', '`'])
                .split(|c: char| {
                    c.is_whitespace()
                        || matches!(c, ',' | ';' | ')' | ']' | '}' | '"' | '\'' | '`')
                })
                .next()
                .unwrap_or("");
            if let Some(tok) = normalize_code_token(candidate) {
                return Some(tok);
            }
        }
    }
    None
}

fn extract_http_error_status(lower: &str) -> Option<u16> {
    let bytes = lower.as_bytes();
    const MARKERS: &[&str] = &[
        "http_status",
        "status_code",
        "http/1.0",
        "http/1.1",
        "http/2",
        "http_",
        "http",
        "status",
    ];
    for marker in MARKERS {
        let mut search_from = 0usize;
        while let Some(rel) = lower.get(search_from..).and_then(|s| s.find(marker)) {
            let start = search_from + rel;
            let after = start + marker.len();
            search_from = after;
            if !is_token_boundary(bytes, start) {
                continue;
            }
            let Some(rest) = lower.get(after..) else {
                break;
            };
            // Require a delimiter after word markers (`http`/`status`) so URLs like `https://`
            // or words like `statusful` never match.
            let after_sep = if *marker == "http_" {
                rest
            } else {
                let Some(first) = rest.as_bytes().first().copied() else {
                    break;
                };
                if !matches!(first, b' ' | b'\t' | b'=' | b':' | b'/') {
                    continue;
                }
                rest.trim_start_matches([' ', '\t', '=', ':', '/'])
            };
            let digits: String = after_sep
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            if digits.len() == 3 {
                if let Some(code) = digits
                    .parse::<u16>()
                    .ok()
                    .filter(|code| (400..=599).contains(code))
                {
                    return Some(code);
                }
            }
        }
    }
    None
}

fn extract_friction_code(kind: FrictionKind, redacted_detail: &str) -> String {
    let lower = redacted_detail.to_ascii_lowercase();
    if let Some(explicit) = extract_explicit_code_token(&lower) {
        return explicit;
    }

    const KNOWN_CODES: &[(&str, &str)] = &[
        ("insufficient_quota", "insufficient_quota"),
        ("billing_hard_limit_reached", "billing_hard_limit_reached"),
        ("quota_exceeded", "quota_exceeded"),
        ("resource_exhausted", "resource_exhausted"),
        ("rate_limit_exceeded", "rate_limit_exceeded"),
        ("unsupported_parameter", "unsupported_parameter"),
        ("unknown_parameter", "unknown_parameter"),
        ("model_not_found", "model_not_found"),
        ("context_length_exceeded", "context_length_exceeded"),
        ("invalid_request_error", "invalid_request_error"),
        ("not_found_error", "not_found_error"),
        ("invalid_value", "invalid_value"),
        ("lease_expired", "lease_expired"),
        ("lease expired", "lease_expired"),
    ];
    for &(needle, canonical) in KNOWN_CODES {
        if lower.contains(needle) {
            return canonical.to_owned();
        }
    }

    if let Some(status) = extract_http_error_status(&lower) {
        return format!("http_{status}");
    }

    if kind != FrictionKind::DecisionRejectionStreak {
        if lower.contains("timed out") || lower.contains("timeout") {
            return "timeout".to_owned();
        }
        if lower.contains("connection refused") {
            return "connection_refused".to_owned();
        }
        if lower.contains("connection reset") {
            return "connection_reset".to_owned();
        }
        if lower.contains("broken pipe") {
            return "broken_pipe".to_owned();
        }
        if lower.contains("exited without final output") {
            return "empty_final_output".to_owned();
        }
    }

    kind.as_str().to_owned()
}

impl HomeostasisMonitor {
    pub fn new(thresholds: HomeostasisThresholds) -> Self {
        Self { thresholds }
    }

    pub fn record_signal(&self, conn: &Connection, signal: &FrictionSignal) -> Result<i64, String> {
        let live = crate::secret_hygiene::collect_live_secrets_for_db(conn, &[]);
        self.record_signal_with_secrets(conn, signal, &live)
    }

    fn record_signal_with_secrets(
        &self,
        conn: &Connection,
        signal: &FrictionSignal,
        live: &crate::secret_hygiene::LiveSecretSet,
    ) -> Result<i64, String> {
        let sanitized = FrictionSignal {
            work: signal.work.clone(),
            actor: signal.actor.clone(),
            target: signal.target.clone(),
            kind: signal.kind,
            organ: sanitize_persisted_text(&signal.organ, live),
            code: clip_chars(
                &sanitize_persisted_text(&signal.code, live),
                MAX_FRICTION_CODE_CHARS,
            ),
            detail: clip_chars(
                &sanitize_persisted_text(&signal.detail, live),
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
                 WHERE e.kind = ?1
                   AND e.created >= ?2
                   AND e.created <= ?3
                 ORDER BY e.seq DESC
                 LIMIT ?4",
            )
            .map_err(|e| format!("failed to prepare friction query: {e}"))?;

        let mut fetched: Vec<(i64, Vec<u8>)> = stmt
            .query_map(
                params![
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
            // Skip individual corrupt/unrecognized rows (matching `list_proposals`) so
            // one bad event never blinds homeostasis evaluation for the entire window.
            let Ok(signal) = serde_json::from_slice::<FrictionSignal>(&bytes) else {
                continue;
            };
            if signal.kind.is_actor_scoped() && signal.actor != actor {
                continue;
            }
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
        let verified_invariant = !is_dummy_baseline_anchor(model)
            && Self::verify_organ_switch_invariance(model, model, contract).is_ok();
        self.synthesize_proposal_inner(contract, model, breach, now_unix, verified_invariant)
    }

    fn synthesize_proposal_inner(
        &self,
        contract: &FeatureContract,
        model: &ModelPackage,
        breach: &FrictionBreach,
        now_unix: i64,
        verified_invariant: bool,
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
        let organ_switch_invariant = verified_invariant
            && !is_dummy_baseline_anchor(model)
            && Self::verify_organ_switch_invariance(model, model, contract)
                .is_ok_and(|verified| verified == model_numerical_digest);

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
        let invariance_note = if organ_switch_invariant {
            format!(
                "Verified 18->12 FeatureContract ({contract_prefix}) and active ModelPackage ({model_prefix}) numerical invariance."
            )
        } else {
            format!(
                "18->12 FeatureContract ({contract_prefix}) recorded with unverified baseline anchor ({model_prefix}); organ-switch numerical invariance not verified."
            )
        };
        let rationale = format!(
            "Detected {}/{} {} events on organ '{}' (code '{}') for actor '{}' within {}s window. {invariance_note}",
            breach.count,
            breach.threshold,
            breach.kind.as_str(),
            breach.organ,
            breach.code,
            breach.actor,
            self.thresholds.window_secs,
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
            organ_switch_invariant,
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
    persist_proposal_with_secrets(conn, work, proposal, &live)
}

fn persist_proposal_with_secrets(
    conn: &Connection,
    work: &str,
    proposal: &EvolutionProposal,
    live: &crate::secret_hygiene::LiveSecretSet,
) -> Result<i64, String> {
    let mut sanitized = proposal.clone();
    sanitized.source_organ = sanitize_persisted_text(&sanitized.source_organ, live);
    sanitized.proposed_action = sanitize_persisted_text(&sanitized.proposed_action, live);
    sanitized.rationale = clip_chars(
        &sanitize_persisted_text(&sanitized.rationale, live),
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

/// Load an active persona's validated `ModelPackage` from `heads`/`objects`, returning
/// `(package, true)` when an actual stored persona model is loaded (and matches its
/// `AdoptionRecord` when present for `epoch > 0`), or `(baseline_anchor, false)` otherwise.
fn load_model_for_homeostasis(
    db: &Connection,
    actor: &str,
    contract: &FeatureContract,
) -> Result<(ModelPackage, bool), String> {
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
                                let mut verified_real = true;
                                if let Some(epoch) = body
                                    .get("epoch")
                                    .and_then(serde_json::Value::as_u64)
                                    .filter(|&e| e > 0)
                                {
                                    let adoption_id = super::adoption::id_for(actor, epoch);
                                    if let Ok(Some(ab)) = db
                                        .query_row(
                                            "SELECT o.bytes FROM heads h JOIN objects o ON o.digest = h.digest
                                             WHERE h.kind = 'adoption' AND h.id = ?1",
                                            params![adoption_id],
                                            |r| r.get::<_, Vec<u8>>(0),
                                        )
                                        .optional()
                                    {
                                        verified_real = serde_json::from_slice::<
                                            super::adoption::AdoptionRecord,
                                        >(&ab)
                                        .ok()
                                        .is_some_and(|adoption| {
                                            pkg.numerical_digest(contract).is_ok_and(|num| {
                                                adoption.wrapper_digest == digest
                                                    && adoption.numerical_digest == num
                                            })
                                        });
                                    }
                                }
                                return Ok((pkg, verified_real));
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
    Ok((
        ModelPackage {
            version: 1,
            persona: owner,
            contract: contract.digest()?,
            predecessor: None,
            hidden_units: 0,
            parameters: Vec::new(),
            intent: BASELINE_ANCHOR_INTENT.to_owned(),
            evidence: Vec::new(),
        },
        false,
    ))
}

/// Thread-safe, panic-free live friction recording entrypoint for `runner.rs` and `workcell.rs`.
/// Records the `FrictionSignal` (extracting structured error codes from `summary`), evaluates
/// thresholds via `HomeostasisMonitor`, deduplicates diagnostic RFCs over a 24h window
/// (decoupled from `ForgeCircuitBreaker` PR/retry budgets), and persists an `EvolutionProposal`
/// on threshold breach while scanning live DB secrets at most once per call.
pub fn record_runtime_friction(
    db: &Connection,
    kind: FrictionKind,
    pool_or_surface: &str,
    actor: Option<&str>,
    work: Option<&str>,
    summary: &str,
) {
    record_runtime_friction_with_code(db, kind, pool_or_surface, None, actor, work, summary);
}

/// Variant of [`record_runtime_friction`] accepting an explicit structured error `code`
/// (falling back to structured code extraction from redacted `summary` when `None` or blank).
pub fn record_runtime_friction_with_code(
    db: &Connection,
    kind: FrictionKind,
    pool_or_surface: &str,
    code: Option<&str>,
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
    // Collect live secrets once for the entire friction + proposal persistence path.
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
    let explicit_code = code
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| clip_chars(&sanitize_persisted_text(raw, &live), MAX_FRICTION_CODE_CHARS))
        .filter(|s| !s.trim().is_empty());
    let resolved_code = explicit_code.unwrap_or_else(|| extract_friction_code(kind, &detail));

    let signal = FrictionSignal {
        work: work_id.to_owned(),
        actor: actor_id.to_owned(),
        target: "homeostasis_monitor".to_owned(),
        kind,
        organ: organ_id,
        code: resolved_code,
        detail,
        occurred_unix: now_unix,
    };
    if monitor
        .record_signal_with_secrets(db, &signal, &live)
        .is_err()
    {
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
    let Ok((model, is_real_model)) = load_model_for_homeostasis(db, actor_id, &contract) else {
        return;
    };
    let verified_invariant = is_real_model
        && HomeostasisMonitor::verify_organ_switch_invariance(&model, &model, &contract).is_ok();
    let cutoff_24h = now_unix.saturating_sub(86_400);
    let Ok(mut existing_proposals) =
        list_recent_proposals_since(db, cutoff_24h, MAX_RECENT_PROPOSALS_QUERY)
    else {
        return;
    };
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
        if existing_proposals.len() >= MAX_DIAGNOSTIC_RFCS_PER_24H {
            break;
        }
        if let Ok(proposal) = monitor.synthesize_proposal_inner(
            &contract,
            &model,
            &breach,
            now_unix,
            verified_invariant,
        ) {
            if persist_proposal_with_secrets(db, work_id, &proposal, &live).is_ok() {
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
    use crate::persona_model::{Parameter, Tensor};

    fn setup_minimal_friction_db() -> Connection {
        let db = Connection::open_in_memory().expect("open in-memory sqlite");
        db.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE objects(digest TEXT PRIMARY KEY, media TEXT NOT NULL, bytes BLOB NOT NULL);
             CREATE TABLE heads(
                 kind TEXT NOT NULL,
                 id TEXT NOT NULL,
                 revision INTEGER NOT NULL,
                 digest TEXT NOT NULL REFERENCES objects(digest),
                 PRIMARY KEY(kind, id)
             );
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
        assert_eq!(parsed.decision_rejection_streak_limit, 2);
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
        // No persona ModelPackage was loaded in this minimal DB, so invariance must be false.
        assert!(!after_three[0].organ_switch_invariant);
        assert!(
            after_three[0]
                .proposed_action
                .ends_with(":empty_final_output"),
            "expected structured extracted code in proposed_action: {}",
            after_three[0].proposed_action
        );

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

        // A distinct friction kind (DecisionRejectionStreak) breaches at threshold=2.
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
    fn infra_friction_aggregates_and_deduplicates_across_actors_and_extracts_error_codes() {
        let db = setup_minimal_friction_db();

        // Three distinct actors hit HTTP 503 on the same organ -> must aggregate to threshold=3
        // (no cross-actor blind spot) and persist exactly 1 shared proposal.
        record_runtime_friction(
            &db,
            FrictionKind::TransportError,
            "openai",
            Some("maya"),
            Some("w_shared"),
            "HTTP 503 Service Unavailable",
        );
        record_runtime_friction(
            &db,
            FrictionKind::TransportError,
            "openai",
            Some("alex"),
            Some("w_shared"),
            "HTTP 503 Service Unavailable",
        );
        assert!(list_proposals(&db, Some("w_shared"))
            .expect("list_proposals")
            .is_empty());

        record_runtime_friction(
            &db,
            FrictionKind::TransportError,
            "openai",
            Some("sam"),
            Some("w_shared"),
            "HTTP 503 Service Unavailable",
        );
        let proposals = list_proposals(&db, Some("w_shared")).expect("list_proposals");
        assert_eq!(proposals.len(), 1);
        assert!(
            proposals[0].proposed_action.ends_with(":http_503"),
            "expected extracted http_503 code, got: {}",
            proposals[0].proposed_action
        );

        // Additional actors hitting the same outage must deduplicate onto the same infra
        // fingerprint instead of emitting duplicate proposals.
        for actor in ["maya", "alex", "jordan", "riley"] {
            record_runtime_friction(
                &db,
                FrictionKind::TransportError,
                "openai",
                Some(actor),
                Some("w_shared"),
                "HTTP 503 Service Unavailable",
            );
        }
        let after_more = list_proposals(&db, Some("w_shared")).expect("list_proposals");
        assert_eq!(
            after_more.len(),
            1,
            "shared infra outage must deduplicate across actors"
        );

        // Diagnostic RFCs are decoupled from the 3/day Forge PR cap: 4 distinct incidents
        // in 24h must all persist cleanly.
        for organ in ["anthropic", "gemini", "openrouter"] {
            for _ in 0..3 {
                record_runtime_friction(
                    &db,
                    FrictionKind::TransportError,
                    organ,
                    Some("maya"),
                    Some("w_shared"),
                    "HTTP 502 Bad Gateway",
                );
            }
        }
        let all = list_proposals(&db, Some("w_shared")).expect("list_proposals");
        assert_eq!(
            all.len(),
            4,
            "diagnostic RFC synthesis must not be capped at MAX_FORGE_PRS_PER_DAY=3"
        );
    }

    #[test]
    fn decision_rejection_streak_is_actor_scoped_and_triggers_at_threshold_two() {
        let db = setup_minimal_friction_db();

        // Single rejection streak signal for maya and alex each stays below threshold=2
        // (must NOT aggregate across actors).
        record_runtime_friction(
            &db,
            FrictionKind::DecisionRejectionStreak,
            "direct_wire",
            Some("maya"),
            Some("w_rej"),
            "decision_rejected (streak=3, consecutive=3, auto_paused=false): missing field",
        );
        record_runtime_friction(
            &db,
            FrictionKind::DecisionRejectionStreak,
            "direct_wire",
            Some("alex"),
            Some("w_rej"),
            "decision_rejected (streak=3, consecutive=3, auto_paused=false): missing field",
        );
        assert!(
            list_proposals(&db, Some("w_rej"))
                .expect("list_proposals")
                .is_empty(),
            "DecisionRejectionStreak must remain actor-scoped"
        );

        // 2nd signal for maya (streak=4 auto_paused=true) hits limit=2 and persists 1 proposal.
        record_runtime_friction(
            &db,
            FrictionKind::DecisionRejectionStreak,
            "direct_wire",
            Some("maya"),
            Some("w_rej"),
            "decision_rejected (streak=4, consecutive=4, auto_paused=true): missing field",
        );
        let proposals = list_proposals(&db, Some("w_rej")).expect("list_proposals");
        assert_eq!(proposals.len(), 1);
        assert_eq!(proposals[0].actor, "maya");
        assert_eq!(
            proposals[0].trigger_kind,
            FrictionKind::DecisionRejectionStreak
        );
    }

    #[test]
    fn evaluate_friction_skips_corrupt_signal_rows_instead_of_aborting_window() {
        let db = setup_minimal_friction_db();
        let now_unix = crate::neural::now().max(1);

        // Insert a corrupt FrictionSignal object + event in the active window.
        db.execute(
            "INSERT INTO objects(digest, media, bytes) VALUES('corrupt_sig', ?1, ?2)",
            params![FRICTION_EVENT_MEDIA, b"{not-valid-json".as_slice()],
        )
        .expect("insert corrupt object");
        db.execute(
            "INSERT INTO events(work, actor, target, kind, digest, invocation, created)
             VALUES('w_corrupt', 'maya', 'homeostasis_monitor', ?1, 'corrupt_sig', NULL, ?2)",
            params![FRICTION_EVENT_KIND, now_unix],
        )
        .expect("insert corrupt event");

        // Record 3 valid transport errors -> must still breach and persist proposal.
        for _ in 0..3 {
            record_runtime_friction(
                &db,
                FrictionKind::TransportError,
                "openai",
                Some("maya"),
                Some("w_corrupt"),
                "HTTP 503 upstream failure",
            );
        }
        let proposals = list_proposals(&db, Some("w_corrupt")).expect("list_proposals");
        assert_eq!(proposals.len(), 1);
    }

    #[test]
    fn organ_switch_invariant_is_true_only_for_verified_real_model_not_dummy_anchor() {
        let db = setup_minimal_friction_db();
        let contract = FeatureContract::standard();
        let contract_digest = contract.digest().expect("contract digest");

        // Actor without a stored ModelPackage uses dummy baseline anchor -> invariant=false.
        for _ in 0..3 {
            record_runtime_friction(
                &db,
                FrictionKind::QuotaExhausted,
                "openai",
                Some("unmodeled_actor"),
                Some("w_inv_dummy"),
                "error_code=insufficient_quota",
            );
        }
        let dummy_props = list_proposals(&db, Some("w_inv_dummy")).expect("list dummy proposals");
        assert_eq!(dummy_props.len(), 1);
        assert!(
            !dummy_props[0].organ_switch_invariant,
            "dummy 0-param anchor must not claim organ_switch_invariant=true"
        );

        // Store a real validated ModelPackage for persona "maya".
        let pkg = ModelPackage {
            version: 1,
            persona: "maya".to_owned(),
            contract: contract_digest,
            predecessor: None,
            hidden_units: 1,
            parameters: vec![Parameter {
                tensor: Tensor::Direct,
                row: 0,
                column: 0,
                value: 0.35,
            }],
            intent: "real active persona character model".to_owned(),
            evidence: Vec::new(),
        };
        let pkg_digest = pkg.digest().expect("pkg digest");
        let pkg_num_digest = pkg.numerical_digest(&contract).expect("pkg num digest");
        let pkg_bytes = serde_json::to_vec(&pkg).expect("serialize pkg");
        db.execute(
            "INSERT INTO objects(digest, media, bytes) VALUES(?1, 'application/json', ?2)",
            params![pkg_digest, pkg_bytes],
        )
        .expect("insert pkg object");
        let persona_json = serde_json::json!({
            "id": "maya",
            "model": pkg_digest,
            "epoch": 0,
            "lifecycle": "active"
        });
        let persona_bytes = serde_json::to_vec(&persona_json).expect("serialize persona");
        db.execute(
            "INSERT INTO objects(digest, media, bytes) VALUES('persona_maya_obj', 'application/json', ?1)",
            params![persona_bytes],
        )
        .expect("insert persona object");
        db.execute(
            "INSERT INTO heads(kind, id, revision, digest) VALUES('persona', 'maya', 1, 'persona_maya_obj')",
            [],
        )
        .expect("insert persona head");

        for _ in 0..3 {
            record_runtime_friction(
                &db,
                FrictionKind::QuotaExhausted,
                "anthropic",
                Some("maya"),
                Some("w_inv_real"),
                "error_code=insufficient_quota",
            );
        }
        let real_props = list_proposals(&db, Some("w_inv_real")).expect("list real proposals");
        assert_eq!(real_props.len(), 1);
        assert!(
            real_props[0].organ_switch_invariant,
            "verified real ModelPackage must report organ_switch_invariant=true"
        );
        assert_eq!(real_props[0].model_numerical_digest, pkg_num_digest);

        // Verify direct `verify_organ_switch_invariance` rejects mutated parameters.
        let mut mutated = pkg.clone();
        mutated.parameters[0].value = 0.75;
        assert!(HomeostasisMonitor::verify_organ_switch_invariance(&pkg, &pkg, &contract).is_ok());
        assert!(
            HomeostasisMonitor::verify_organ_switch_invariance(&pkg, &mutated, &contract).is_err()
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
