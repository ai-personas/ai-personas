//! Delegated Specialist Workcell coordination (`delegated_tasks`, `delegated_consultations`),
//! CSPRNG per-task lease tokens, crash-safe reconciliation, and blind-twin assessment quarantine.
//!
//! Constitutional invariant (`ai-personas-design`):
//! External agentic surfaces (`agy acp`, Tasks in Gemini, `codex-acp`, `claude -p`) run strictly
//! as Delegated Workcells. They NEVER replace a persona's Direct-Wire `DecisionV5` mind; instead,
//! they execute delegated tickets and consult owning personas back via bounded MCP / `ap-envelope/v1`.

use super::{failure, now, store, Result};
use base64::Engine as _;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const CONSULTATION_EVENT_KIND: &str = "delegated_consultation";
pub const DEFAULT_LEASE_TTL_SECS: i64 = 1800;
pub const DEFAULT_CONSULTATION_TTL_SECS: i64 = 600;
pub const MCP_CONSULT_POLL_AFTER_MS: u64 = 2500;

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkcellDispatchInput {
    /// Target workcell surface: `antigravity`, `gemini_web_tasks`, `codex`, `claude`, or `browser_envelope`.
    pub surface: String,
    /// Concise, self-contained task brief for the external specialist harness.
    pub brief: String,
    /// Optional expected artifact or deliverable description.
    #[serde(default)]
    pub expected_output: Option<String>,
    /// Optional lease TTL in seconds (clamped to 60..=7200).
    #[serde(default)]
    pub lease_ttl_secs: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkcellCancelInput {
    pub task_id: String,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkcellAnswerConsultationInput {
    pub consultation_id: String,
    /// Persona's grounded decision/answer in its own voice.
    pub reply: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkcellStatusReadInput {
    #[serde(default)]
    pub task_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DispatchedTaskReceipt {
    pub task_id: String,
    /// Returned to the host workcell driver ONLY (never persisted raw in SQLite).
    pub lease_token: String,
    pub lease_expires_at: i64,
    pub brief_digest: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConsultationPollView {
    pub status: String,
    pub consultation_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poll_after_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_tool: Option<&'static str>,
}

/// Generate a cryptographically random `ap_lease_<32B-base64url>` token and its SHA-256 hex hash.
pub fn mint_lease_token() -> Result<(String, String)> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|e| failure(format!("CSPRNG lease generation failed: {e}")))?;
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
    let token = format!("ap_lease_{encoded}");
    let hash = hash_lease_token(&token);
    Ok((token, hash))
}

pub fn hash_lease_token(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hex::encode(hasher.finalize())
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Blind-twin quarantine: `workcell.*` operations are strictly forbidden during `persona.assess` arms.
pub fn assert_not_blind_twin_assessment(is_assessment_arm: bool) -> Result<()> {
    if is_assessment_arm {
        return Err(failure(
            "workcell delegation is quarantined during persona.assess blind-twin trials",
        ));
    }
    Ok(())
}

/// Persist a new delegated task in `delegated_tasks` with its immutable brief in CAS `objects`.
pub fn dispatch_task(
    tx: &Transaction<'_>,
    work: &str,
    actor: &str,
    invocation: &str,
    outbox_id: Option<&str>,
    input: &WorkcellDispatchInput,
) -> Result<DispatchedTaskReceipt> {
    let ts = now();
    let ttl = input
        .lease_ttl_secs
        .unwrap_or(DEFAULT_LEASE_TTL_SECS)
        .clamp(60, 7200);
    let lease_expires_at = ts + ttl;
    let (lease_token, lease_token_hash) = mint_lease_token()?;

    let brief_payload = json!({
        "surface": input.surface,
        "brief": input.brief,
        "expected_output": input.expected_output,
        "actor": actor,
        "work": work,
        "created": ts,
    });
    let brief_bytes = serde_json::to_vec(&brief_payload)?;
    let brief_digest = store::put_bytes(tx, "application/json", &brief_bytes)?;

    let mut id_bytes = [0u8; 8];
    getrandom::fill(&mut id_bytes).map_err(|e| failure(format!("task_id entropy failed: {e}")))?;
    let task_id = format!("wc_{}", hex::encode(id_bytes));

    tx.execute(
        "INSERT INTO delegated_tasks(
            task_id, work, actor, invocation, outbox_id, surface, status,
            brief_digest, result_digest, lease_token_hash, lease_expires_at,
            pid, proc_start_ticks, revision, created, updated
         ) VALUES(?1,?2,?3,?4,?5,?6,'running',?7,NULL,?8,?9,NULL,NULL,1,?10,?10)",
        params![
            task_id,
            work,
            actor,
            invocation,
            outbox_id,
            input.surface,
            brief_digest,
            lease_token_hash,
            lease_expires_at,
            ts,
        ],
    )?;

    Ok(DispatchedTaskReceipt {
        task_id,
        lease_token,
        lease_expires_at,
        brief_digest,
    })
}

/// Validate a workcell lease token and open a mid-task persona consultation,
/// inserting a high-priority `delegated_consultation` inbox event (`invocation = NULL`).
pub fn open_consultation(
    tx: &Transaction<'_>,
    task_id: &str,
    lease_token: &str,
    target_actor: &str,
    question: &str,
    options: &[String],
) -> Result<(String, i64)> {
    let ts = now();
    let row: Option<(String, String, String, i64)> = tx
        .query_row(
            "SELECT work, status, lease_token_hash, lease_expires_at FROM delegated_tasks WHERE task_id=?1",
            params![task_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((work, status, stored_hash, expires_at)) = row else {
        return Err(failure(format!("unknown delegated task '{task_id}'")));
    };
    let provided_hash = hash_lease_token(lease_token);
    if !ct_eq(provided_hash.as_bytes(), stored_hash.as_bytes()) {
        return Err(failure("invalid workcell lease token"));
    }
    if ts > expires_at {
        return Err(failure("workcell lease token has expired"));
    }
    if matches!(status.as_str(), "completed" | "cancelled" | "uncertain") {
        return Err(failure(format!(
            "cannot consult on task '{task_id}' in terminal state '{status}'"
        )));
    }

    let mut cid_bytes = [0u8; 8];
    getrandom::fill(&mut cid_bytes)
        .map_err(|e| failure(format!("consultation_id entropy failed: {e}")))?;
    let consultation_id = format!("cons_{}", hex::encode(cid_bytes));

    let q_payload = json!({
        "consultation_id": consultation_id,
        "task_id": task_id,
        "target_actor": target_actor,
        "question": question,
        "options": options,
        "created": ts,
    });
    let q_bytes = serde_json::to_vec(&q_payload)?;
    let q_digest = store::put_bytes(tx, "application/json", &q_bytes)?;

    tx.execute(
        "INSERT INTO events(work, actor, target, kind, digest, invocation, created)
         VALUES(?1, ?2, ?3, ?4, ?5, NULL, ?6)",
        params![
            work,
            format!("workcell:{task_id}"),
            target_actor,
            CONSULTATION_EVENT_KIND,
            q_digest,
            ts,
        ],
    )?;
    let event_seq = tx.last_insert_rowid();

    tx.execute(
        "INSERT INTO delegated_consultations(
            consultation_id, task_id, work, target_actor, question_digest,
            question_event_seq, answer_digest, answer_invocation, status,
            created, answered_at, expires_at
         ) VALUES(?1,?2,?3,?4,?5,?6,NULL,NULL,'pending',?7,NULL,?8)",
        params![
            consultation_id,
            task_id,
            work,
            target_actor,
            q_digest,
            event_seq,
            ts,
            ts + DEFAULT_CONSULTATION_TTL_SECS,
        ],
    )?;

    tx.execute(
        "UPDATE delegated_tasks SET status='waiting_consultation', revision=revision+1, updated=?2 WHERE task_id=?1",
        params![task_id, ts],
    )?;

    Ok((consultation_id, event_seq))
}

/// Atomically commit a persona's `DecisionV5` answer to a pending workcell consultation.
pub fn answer_consultation(
    tx: &Transaction<'_>,
    consultation_id: &str,
    answer_invocation: &str,
    reply: &str,
) -> Result<String> {
    let ts = now();
    let row: Option<(String, String)> = tx
        .query_row(
            "SELECT task_id, status FROM delegated_consultations WHERE consultation_id=?1",
            params![consultation_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((task_id, status)) = row else {
        return Err(failure(format!(
            "unknown delegated consultation '{consultation_id}'"
        )));
    };
    if status != "pending" {
        return Err(failure(format!(
            "consultation '{consultation_id}' is already '{status}'"
        )));
    }

    let ans_payload = json!({
        "consultation_id": consultation_id,
        "task_id": task_id,
        "reply": reply,
        "invocation": answer_invocation,
        "answered_at": ts,
    });
    let ans_bytes = serde_json::to_vec(&ans_payload)?;
    let ans_digest = store::put_bytes(tx, "application/json", &ans_bytes)?;

    tx.execute(
        "UPDATE delegated_consultations
         SET answer_digest=?2, answer_invocation=?3, status='answered', answered_at=?4
         WHERE consultation_id=?1",
        params![consultation_id, ans_digest, answer_invocation, ts],
    )?;
    tx.execute(
        "UPDATE delegated_tasks SET status='running', revision=revision+1, updated=?2 WHERE task_id=?1 AND status='waiting_consultation'",
        params![task_id, ts],
    )?;

    Ok(task_id)
}

/// Poll consultation state for the bounded 20s MCP handler (`personas_poll_consultation`).
pub fn poll_consultation(db: &Connection, consultation_id: &str) -> Result<ConsultationPollView> {
    let row: Option<(String, Option<String>, i64)> = db
        .query_row(
            "SELECT c.status, c.answer_digest, t.revision
             FROM delegated_consultations c
             JOIN delegated_tasks t ON t.task_id = c.task_id
             WHERE c.consultation_id=?1",
            params![consultation_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((status, answer_digest, revision)) = row else {
        return Err(failure(format!(
            "unknown delegated consultation '{consultation_id}'"
        )));
    };
    if status == "answered" {
        let reply = if let Some(digest) = answer_digest {
            let bytes: Vec<u8> = db.query_row(
                "SELECT bytes FROM objects WHERE digest=?1",
                params![digest],
                |r| r.get(0),
            )?;
            let val: Value = serde_json::from_slice(&bytes)?;
            val.get("reply")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        } else {
            String::new()
        };
        Ok(ConsultationPollView {
            status: "completed".to_owned(),
            consultation_id: consultation_id.to_owned(),
            reply: Some(reply),
            revision: Some(revision),
            poll_after_ms: None,
            next_tool: None,
        })
    } else {
        Ok(ConsultationPollView {
            status,
            consultation_id: consultation_id.to_owned(),
            reply: None,
            revision: Some(revision),
            poll_after_ms: Some(MCP_CONSULT_POLL_AFTER_MS),
            next_tool: Some("personas_poll_consultation"),
        })
    }
}

/// Crash/restart reconciliation: transition expired active leases to `uncertain` without
/// ever double-charging or re-running an external task; unexpired leases survive seamlessly.
pub fn reconcile_delegated_tasks(tx: &Transaction<'_>) -> Result<usize> {
    let ts = now();
    let expired_tasks = tx.execute(
        "UPDATE delegated_tasks
         SET status='uncertain', revision=revision+1, updated=?1
         WHERE status IN ('queued','running','waiting_consultation') AND lease_expires_at < ?1",
        params![ts],
    )?;
    let _ = tx.execute(
        "UPDATE delegated_consultations
         SET status='expired'
         WHERE status='pending' AND expires_at < ?1",
        params![ts],
    )?;
    Ok(expired_tasks)
}
