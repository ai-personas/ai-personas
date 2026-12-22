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
pub const TASK_CLAIMED_EVENT_KIND: &str = "delegated_task_claimed";
pub const TASK_PROGRESS_EVENT_KIND: &str = "delegated_task_progress";
pub const TASK_COMPLETED_EVENT_KIND: &str = "delegated_task_completed";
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
    /// When `true`, strictly rejects `PrivacyTier::ConsumerPlan` and unrecognized/browser surfaces.
    #[serde(default)]
    pub confidential_workspace: bool,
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

/// Constant-time byte slice equality for lease token hash verification.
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

/// Detect whether `invocation_id` is an isolated blind-twin assessment arm (`"purpose": "isolated_character_assessment"`).
pub fn is_blind_twin_assessment_invocation(db: &Connection, invocation_id: &str) -> Result<bool> {
    let snapshot_digest: Option<String> = db
        .query_row(
            "SELECT snapshot FROM invocations WHERE id=?1",
            params![invocation_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(digest) = snapshot_digest else {
        return Ok(false);
    };
    Ok(load_json_object(db, &digest)
        .and_then(|v| {
            v.get("purpose")
                .and_then(Value::as_str)
                .map(|s| s == "isolated_character_assessment")
        })
        .unwrap_or(false))
}

/// Confidential workspace guard: when `confidential_workspace == true`, strictly reject `ConsumerPlan` and unknown surfaces.
pub fn assert_confidential_surface_allowed(
    surface: &str,
    confidential_workspace: bool,
) -> Result<()> {
    if !confidential_workspace {
        return Ok(());
    }
    let tier = crate::fabric::PoolSurfaceKind::from_slug(surface)
        .map(crate::fabric::PoolSurfaceKind::privacy_tier);
    match tier {
        Some(crate::fabric::PrivacyTier::PaidApiZeroRetention)
        | Some(crate::fabric::PrivacyTier::SelfHostedPrivate) => Ok(()),
        Some(crate::fabric::PrivacyTier::ConsumerPlan) => Err(failure(format!(
            "confidential workspace forbids ConsumerPlan workcell surface '{surface}'"
        ))),
        None => Err(failure(format!(
            "confidential workspace forbids unrecognized/non-confidential workcell surface '{surface}'"
        ))),
    }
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
    assert_confidential_surface_allowed(&input.surface, input.confidential_workspace)?;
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
    open_consultation_with_auth(tx, task_id, lease_token, false, target_actor, question, options)
}

pub fn open_consultation_with_auth(
    tx: &Transaction<'_>,
    task_id: &str,
    lease_token: &str,
    gateway_verified: bool,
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
    if !gateway_verified {
        let provided_hash = hash_lease_token(lease_token);
        if !ct_eq(provided_hash.as_bytes(), stored_hash.as_bytes()) {
            return Err(failure("invalid workcell lease token"));
        }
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
        "UPDATE delegated_tasks
         SET status='running', revision=revision+1, updated=?2
         WHERE task_id=?1 AND status='waiting_consultation'
           AND NOT EXISTS (
               SELECT 1 FROM delegated_consultations
               WHERE task_id=?1 AND status='pending'
           )",
        params![task_id, ts],
    )?;

    Ok(task_id)
}

/// Verify the caller's `ap_lease_*` Bearer token against the owning task of `consultation_id`.
pub fn verify_consultation_lease(
    db: &Connection,
    consultation_id: &str,
    presented_lease_token: &str,
) -> Result<()> {
    verify_consultation_auth(db, consultation_id, presented_lease_token, false)
}

pub fn verify_consultation_auth(
    db: &Connection,
    consultation_id: &str,
    presented_lease_token: &str,
    gateway_verified: bool,
) -> Result<()> {
    let expected_hash: Option<String> = db
        .query_row(
            "SELECT t.lease_token_hash
             FROM delegated_consultations c
             JOIN delegated_tasks t ON t.task_id = c.task_id
             WHERE c.consultation_id=?1",
            params![consultation_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(expected) = expected_hash else {
        return Err(failure(format!(
            "unknown delegated consultation '{consultation_id}'"
        )));
    };
    if !gateway_verified {
        let trimmed = presented_lease_token.trim();
        if trimmed.is_empty() {
            return Err(failure("missing workcell lease token"));
        }
        let actual = hash_lease_token(trimmed);
        if !ct_eq(actual.as_bytes(), expected.as_bytes()) {
            return Err(failure("invalid workcell lease token"));
        }
    }
    Ok(())
}

/// Poll consultation state for the bounded 20s MCP handler (`personas_poll_consultation`).
pub fn poll_consultation(db: &Connection, consultation_id: &str) -> Result<ConsultationPollView> {
    let row: Option<(String, Option<String>, i64, i64)> = db
        .query_row(
            "SELECT c.status, c.answer_digest, t.revision, c.expires_at
             FROM delegated_consultations c
             JOIN delegated_tasks t ON t.task_id = c.task_id
             WHERE c.consultation_id=?1",
            params![consultation_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((status, answer_digest, revision, expires_at)) = row else {
        return Err(failure(format!(
            "unknown delegated consultation '{consultation_id}'"
        )));
    };
    if status == "pending" && now() > expires_at {
        return Ok(ConsultationPollView {
            status: "expired".to_owned(),
            consultation_id: consultation_id.to_owned(),
            reply: None,
            revision: Some(revision),
            poll_after_ms: None,
            next_tool: None,
        });
    }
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

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClaimedTaskView {
    pub task_id: String,
    pub work: String,
    pub actor: String,
    pub surface: String,
    pub status: String,
    pub brief: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_output: Option<String>,
    pub brief_digest: String,
    pub workspace_context_summary: String,
    pub lease_expires_at: i64,
    pub revision: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskProgressReceipt {
    pub task_id: String,
    pub status: String,
    pub milestone: String,
    pub event_seq: i64,
    pub revision: i64,
    pub updated: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskCompletionReceipt {
    pub task_id: String,
    pub status: String,
    pub result_digest: String,
    pub event_seq: i64,
    pub revision: i64,
    pub completed_at: i64,
}

struct VerifiedTaskRow {
    task_id: String,
    work: String,
    actor: String,
    surface: String,
    status: String,
    brief_digest: String,
    lease_expires_at: i64,
    revision: i64,
}

fn verify_task_lease_row(
    tx: &Transaction<'_>,
    task_id: Option<&str>,
    lease_token: &str,
    gateway_verified: bool,
    ts: i64,
) -> Result<VerifiedTaskRow> {
    let trimmed = lease_token.trim();
    if !gateway_verified && trimmed.is_empty() {
        return Err(failure("missing workcell lease token"));
    }
    let provided_hash = hash_lease_token(trimmed);

    let row: Option<(String, String, String, String, String, String, String, i64, i64)> =
        if let Some(tid) = task_id.map(str::trim).filter(|s| !s.is_empty()) {
            tx.query_row(
                "SELECT task_id, work, actor, surface, status, brief_digest, lease_token_hash, lease_expires_at, revision
                 FROM delegated_tasks WHERE task_id=?1",
                params![tid],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                    ))
                },
            )
            .optional()?
        } else {
            let mut stmt = tx.prepare(
                "SELECT task_id, work, actor, surface, status, brief_digest, lease_token_hash, lease_expires_at, revision
                 FROM delegated_tasks
                 WHERE status IN ('queued','running','waiting_consultation')
                 ORDER BY CASE status WHEN 'queued' THEN 0 WHEN 'running' THEN 1 ELSE 2 END, created ASC",
            )?;
            let mut matched = None;
            let iter = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, i64>(8)?,
                ))
            })?;
            for entry in iter {
                let candidate = entry?;
                if (gateway_verified || ct_eq(provided_hash.as_bytes(), candidate.6.as_bytes()))
                    && matched.is_none()
                {
                    matched = Some(candidate);
                }
            }
            matched
        };

    let Some((tid, work, actor, surface, status, brief_digest, stored_hash, expires_at, revision)) =
        row
    else {
        return Err(match task_id {
            Some(tid) => failure(format!("unknown delegated task '{tid}'")),
            None => failure("no active delegated task matches the presented lease token"),
        });
    };

    if !gateway_verified && !ct_eq(provided_hash.as_bytes(), stored_hash.as_bytes()) {
        return Err(failure("invalid workcell lease token"));
    }
    if ts > expires_at {
        return Err(failure("workcell lease token has expired"));
    }

    Ok(VerifiedTaskRow {
        task_id: tid,
        work,
        actor,
        surface,
        status,
        brief_digest,
        lease_expires_at: expires_at,
        revision,
    })
}

pub fn claim_task(
    tx: &Transaction<'_>,
    task_id: Option<&str>,
    lease_token: &str,
) -> Result<ClaimedTaskView> {
    claim_task_with_auth(tx, task_id, lease_token, false)
}

pub fn claim_task_with_auth(
    tx: &Transaction<'_>,
    task_id: Option<&str>,
    lease_token: &str,
    gateway_verified: bool,
) -> Result<ClaimedTaskView> {
    let ts = now();
    let row = verify_task_lease_row(tx, task_id, lease_token, gateway_verified, ts)?;
    if matches!(row.status.as_str(), "completed" | "cancelled" | "uncertain") {
        return Err(failure(format!(
            "cannot claim task '{}' in terminal state '{}'",
            row.task_id, row.status
        )));
    }
    let (status, revision) = if row.status == "queued" {
        tx.execute(
            "UPDATE delegated_tasks SET status='running', revision=revision+1, updated=?2 WHERE task_id=?1 AND status='queued'",
            params![row.task_id, ts],
        )?;
        ("running".to_owned(), row.revision + 1)
    } else {
        (row.status.clone(), row.revision)
    };

    let brief_bytes: Vec<u8> = tx.query_row(
        "SELECT bytes FROM objects WHERE digest=?1",
        params![row.brief_digest],
        |r| r.get(0),
    )?;
    let brief_val: Value = serde_json::from_slice(&brief_bytes)?;
    let brief = brief_val
        .get("brief")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let expected_output = brief_val
        .get("expected_output")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let event_count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM events WHERE work=?1",
        params![row.work],
        |r| r.get(0),
    )?;
    let workspace_context_summary = format!(
        "work={} actor={} surface={} events={}",
        row.work, row.actor, row.surface, event_count
    );

    let claim_payload = json!({
        "task_id": row.task_id,
        "status": status,
        "surface": row.surface,
        "claimed_at": ts,
    });
    let claim_digest = store::put_bytes(tx, "application/json", &serde_json::to_vec(&claim_payload)?)?;
    tx.execute(
        "INSERT INTO events(work, actor, target, kind, digest, invocation, created) VALUES(?1, ?2, ?3, ?4, ?5, NULL, ?6)",
        params![row.work, format!("workcell:{}", row.task_id), row.actor, TASK_CLAIMED_EVENT_KIND, claim_digest, ts],
    )?;

    Ok(ClaimedTaskView {
        task_id: row.task_id,
        work: row.work,
        actor: row.actor,
        surface: row.surface,
        status,
        brief,
        expected_output,
        brief_digest: row.brief_digest,
        workspace_context_summary,
        lease_expires_at: row.lease_expires_at,
        revision,
    })
}

pub fn report_task_progress(
    tx: &Transaction<'_>,
    task_id: &str,
    lease_token: &str,
    milestone: &str,
) -> Result<TaskProgressReceipt> {
    report_task_progress_with_auth(tx, task_id, lease_token, false, milestone)
}

pub fn report_task_progress_with_auth(
    tx: &Transaction<'_>,
    task_id: &str,
    lease_token: &str,
    gateway_verified: bool,
    milestone: &str,
) -> Result<TaskProgressReceipt> {
    let milestone_trimmed = milestone.trim();
    if milestone_trimmed.is_empty() {
        return Err(failure("milestone must not be empty"));
    }
    let ts = now();
    let row = verify_task_lease_row(tx, Some(task_id), lease_token, gateway_verified, ts)?;
    if matches!(row.status.as_str(), "completed" | "cancelled" | "uncertain") {
        return Err(failure(format!(
            "cannot report progress on task '{}' in terminal state '{}'",
            row.task_id, row.status
        )));
    }
    let payload = json!({
        "task_id": row.task_id,
        "milestone": milestone_trimmed,
        "reported_at": ts,
    });
    let digest = store::put_bytes(tx, "application/json", &serde_json::to_vec(&payload)?)?;
    tx.execute(
        "INSERT INTO events(work, actor, target, kind, digest, invocation, created) VALUES(?1, ?2, ?3, ?4, ?5, NULL, ?6)",
        params![row.work, format!("workcell:{}", row.task_id), row.actor, TASK_PROGRESS_EVENT_KIND, digest, ts],
    )?;
    let event_seq = tx.last_insert_rowid();
    tx.execute(
        "UPDATE delegated_tasks SET revision=revision+1, updated=?2 WHERE task_id=?1",
        params![row.task_id, ts],
    )?;
    Ok(TaskProgressReceipt {
        task_id: row.task_id,
        status: row.status,
        milestone: milestone_trimmed.to_owned(),
        event_seq,
        revision: row.revision + 1,
        updated: ts,
    })
}

pub fn complete_task_via_mcp(
    tx: &Transaction<'_>,
    task_id: &str,
    lease_token: &str,
    summary: &str,
    artifacts: &[Value],
) -> Result<TaskCompletionReceipt> {
    complete_task_via_mcp_with_auth(tx, task_id, lease_token, false, summary, artifacts)
}

pub fn complete_task_via_mcp_with_auth(
    tx: &Transaction<'_>,
    task_id: &str,
    lease_token: &str,
    gateway_verified: bool,
    summary: &str,
    artifacts: &[Value],
) -> Result<TaskCompletionReceipt> {
    let summary_trimmed = summary.trim();
    if summary_trimmed.is_empty() {
        return Err(failure("summary must not be empty"));
    }
    let ts = now();
    let row = verify_task_lease_row(tx, Some(task_id), lease_token, gateway_verified, ts)?;
    if matches!(row.status.as_str(), "completed" | "cancelled" | "uncertain") {
        return Err(failure(format!(
            "cannot complete task '{}' in terminal state '{}'",
            row.task_id, row.status
        )));
    }
    let result_payload = json!({
        "task_id": row.task_id,
        "summary": summary_trimmed,
        "artifacts": artifacts,
        "completed_at": ts,
    });
    let result_digest = store::put_bytes(tx, "application/json", &serde_json::to_vec(&result_payload)?)?;
    tx.execute(
        "UPDATE delegated_tasks SET status='completed', result_digest=?2, revision=revision+1, updated=?3 WHERE task_id=?1",
        params![row.task_id, result_digest, ts],
    )?;
    tx.execute(
        "INSERT INTO events(work, actor, target, kind, digest, invocation, created) VALUES(?1, ?2, ?3, ?4, ?5, NULL, ?6)",
        params![row.work, format!("workcell:{}", row.task_id), row.actor, TASK_COMPLETED_EVENT_KIND, result_digest, ts],
    )?;
    let event_seq = tx.last_insert_rowid();
    Ok(TaskCompletionReceipt {
        task_id: row.task_id,
        status: "completed".to_owned(),
        result_digest,
        event_seq,
        revision: row.revision + 1,
        completed_at: ts,
    })
}

pub fn cancel_task_conn(
    db: &Connection,
    work: &str,
    actor: &str,
    input: &WorkcellCancelInput,
) -> Result<Value> {
    let ts = now();
    let reason = input.reason.trim();
    if reason.is_empty() {
        return Err(failure("cancel reason must not be empty"));
    }
    let updated = db.execute(
        "UPDATE delegated_tasks
         SET status='cancelled', revision=revision+1, updated=?2
         WHERE task_id=?1 AND work=?3 AND status NOT IN ('completed','cancelled')",
        params![input.task_id, ts, work],
    )?;
    if updated == 0 {
        return Err(failure(format!(
            "cannot cancel delegated task '{}' (not found or already terminal)",
            input.task_id
        )));
    }
    let payload = json!({
        "task_id": input.task_id,
        "cancelled_by": actor,
        "reason": reason,
        "cancelled_at": ts,
    });
    let digest = store::put_bytes(db, "application/json", &serde_json::to_vec(&payload)?)?;
    db.execute(
        "INSERT INTO events(work, actor, target, kind, digest, invocation, created)
         VALUES(?1, ?2, ?3, 'delegated_task_cancelled', ?4, NULL, ?5)",
        params![work, actor, format!("workcell:{}", input.task_id), digest, ts],
    )?;
    Ok(json!({
        "task_id": input.task_id,
        "status": "cancelled",
        "reason": reason,
        "updated": ts,
    }))
}

pub fn dispatch_task_conn(
    db: &Connection,
    work: &str,
    actor: &str,
    invocation: &str,
    input: &WorkcellDispatchInput,
) -> Result<Value> {
    assert_not_blind_twin_assessment(is_blind_twin_assessment_invocation(db, invocation)?)?;
    assert_confidential_surface_allowed(&input.surface, input.confidential_workspace)?;
    let ts = now();
    let ttl = input
        .lease_ttl_secs
        .unwrap_or(DEFAULT_LEASE_TTL_SECS)
        .clamp(60, 7200);
    let lease_expires_at = ts + ttl;
    let (_lease_token, lease_token_hash) = mint_lease_token()?;
    let brief_payload = json!({
        "surface": input.surface,
        "brief": input.brief,
        "expected_output": input.expected_output,
        "actor": actor,
        "work": work,
        "created": ts,
    });
    let brief_digest = store::put_bytes(db, "application/json", &serde_json::to_vec(&brief_payload)?)?;
    let mut id_bytes = [0u8; 8];
    getrandom::fill(&mut id_bytes).map_err(|e| failure(format!("task_id entropy failed: {e}")))?;
    let task_id = format!("wc_{}", hex::encode(id_bytes));
    db.execute(
        "INSERT INTO delegated_tasks(
            task_id, work, actor, invocation, outbox_id, surface, status,
            brief_digest, result_digest, lease_token_hash, lease_expires_at,
            pid, proc_start_ticks, revision, created, updated
         ) VALUES(?1,?2,?3,?4,NULL,?5,'queued',?6,NULL,?7,?8,NULL,NULL,1,?9,?9)",
        params![
            task_id,
            work,
            actor,
            invocation,
            input.surface,
            brief_digest,
            lease_token_hash,
            lease_expires_at,
            ts,
        ],
    )?;
    let atomic_prompt = crate::neural::web_handoff::format_atomic_prompt(&task_id);
    Ok(json!({
        "task_id": task_id,
        "surface": input.surface,
        "status": "queued",
        "lease_expires_at": lease_expires_at,
        "brief_digest": brief_digest,
        "atomic_ticket_prompt": atomic_prompt,
    }))
}

pub fn answer_consultation_conn(
    db: &Connection,
    consultation_id: &str,
    answer_invocation: &str,
    reply: &str,
) -> Result<Value> {
    let ts = now();
    let row: Option<(String, String)> = db
        .query_row(
            "SELECT task_id, status FROM delegated_consultations WHERE consultation_id=?1",
            params![consultation_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((task_id, status)) = row else {
        return Err(failure(format!("unknown delegated consultation '{consultation_id}'")));
    };
    if status != "pending" {
        return Err(failure(format!("consultation '{consultation_id}' is already '{status}'")));
    }
    let ans_payload = json!({
        "consultation_id": consultation_id,
        "task_id": task_id,
        "reply": reply,
        "invocation": answer_invocation,
        "answered_at": ts,
    });
    let ans_digest = store::put_bytes(db, "application/json", &serde_json::to_vec(&ans_payload)?)?;
    db.execute(
        "UPDATE delegated_consultations
         SET answer_digest=?2, answer_invocation=?3, status='answered', answered_at=?4
         WHERE consultation_id=?1",
        params![consultation_id, ans_digest, answer_invocation, ts],
    )?;
    db.execute(
        "UPDATE delegated_tasks
         SET status='running', revision=revision+1, updated=?2
         WHERE task_id=?1 AND status='waiting_consultation'
           AND NOT EXISTS (
               SELECT 1 FROM delegated_consultations WHERE task_id=?1 AND status='pending'
           )",
        params![task_id, ts],
    )?;
    Ok(json!({
        "consultation_id": consultation_id,
        "task_id": task_id,
        "status": "answered",
        "answered_at": ts,
    }))
}

fn load_json_object(db: &Connection, digest: &str) -> Option<Value> {
    let bytes: Vec<u8> = db
        .query_row("SELECT bytes FROM objects WHERE digest=?1", params![digest], |r| r.get(0))
        .optional()
        .ok()??;
    serde_json::from_slice(&bytes).ok()
}

pub fn list_tasks_and_consultations(db: &Connection, work: Option<&str>) -> Result<Value> {
    let ts = now();
    let work_filter = work.map(str::trim).filter(|s| !s.is_empty());

    let mut tasks = Vec::new();
    let sql_tasks = if work_filter.is_some() {
        "SELECT task_id, work, actor, invocation, surface, status, brief_digest, result_digest, lease_expires_at, revision, created, updated FROM delegated_tasks WHERE work=?1 ORDER BY updated DESC, task_id ASC"
    } else {
        "SELECT task_id, work, actor, invocation, surface, status, brief_digest, result_digest, lease_expires_at, revision, created, updated FROM delegated_tasks ORDER BY updated DESC, task_id ASC"
    };
    let mut stmt = db.prepare(sql_tasks)?;
    let map_task = |r: &rusqlite::Row<'_>| -> rusqlite::Result<(String, String, String, String, String, String, String, Option<String>, i64, i64, i64, i64)> {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?))
    };
    let rows: Vec<_> = if let Some(w) = work_filter {
        stmt.query_map(params![w], map_task)?.collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        stmt.query_map([], map_task)?.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (tid, w, actor, inv, surf, st, bd, rd, exp, rev, cr, up) in rows {
        let brief_obj = load_json_object(db, &bd);
        let res_obj = rd.as_deref().and_then(|d| load_json_object(db, d));
        tasks.push(json!({
            "task_id": tid,
            "work": w,
            "actor": actor,
            "invocation": inv,
            "surface": surf,
            "status": st,
            "lease_expires_at": exp,
            "revision": rev,
            "brief": brief_obj.as_ref().and_then(|v| v.get("brief")).cloned(),
            "expected_output": brief_obj.as_ref().and_then(|v| v.get("expected_output")).cloned(),
            "result_summary": res_obj.as_ref().and_then(|v| v.get("summary")).cloned(),
            "result_artifacts": res_obj.as_ref().and_then(|v| v.get("artifacts")).cloned(),
            "created": cr,
            "updated": up,
        }));
    }

    let mut consultations = Vec::new();
    let sql_cons = if work_filter.is_some() {
        "SELECT consultation_id, task_id, work, target_actor, question_digest, answer_digest, status, created, answered_at, expires_at FROM delegated_consultations WHERE work=?1 ORDER BY created DESC, consultation_id ASC"
    } else {
        "SELECT consultation_id, task_id, work, target_actor, question_digest, answer_digest, status, created, answered_at, expires_at FROM delegated_consultations ORDER BY created DESC, consultation_id ASC"
    };
    let mut cstmt = db.prepare(sql_cons)?;
    let map_cons = |r: &rusqlite::Row<'_>| -> rusqlite::Result<(String, String, String, String, String, Option<String>, String, i64, Option<i64>, i64)> {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?))
    };
    let crows: Vec<_> = if let Some(w) = work_filter {
        cstmt.query_map(params![w], map_cons)?.collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        cstmt.query_map([], map_cons)?.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (cid, tid, w, target, qd, ad, st, cr, ans_at, exp) in crows {
        let effective = if st == "pending" && ts > exp { "expired" } else { st.as_str() };
        let q_obj = load_json_object(db, &qd);
        let a_obj = ad.as_deref().and_then(|d| load_json_object(db, d));
        consultations.push(json!({
            "consultation_id": cid,
            "task_id": tid,
            "work": w,
            "target_actor": target,
            "status": st,
            "effective_status": effective,
            "question": q_obj.as_ref().and_then(|v| v.get("question")).cloned(),
            "reply": a_obj.as_ref().and_then(|v| v.get("reply")).cloned(),
            "created": cr,
            "answered_at": ans_at,
            "expires_at": exp,
        }));
    }

    Ok(json!({
        "work": work_filter,
        "observed_at": ts,
        "total_tasks": tasks.len(),
        "total_consultations": consultations.len(),
        "tasks": tasks,
        "consultations": consultations,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blind_twin_assessment_invocation_is_quarantined() {
        let dir = tempfile::tempdir().unwrap();
        let store = super::super::store::Store::create(dir.path(), |_| Ok(())).unwrap();
        let db = &store.db;
        let assess_bytes = br#"{"purpose":"isolated_character_assessment","prompt":"test"}"#;
        let assess_digest = super::super::store::put_bytes(db, "application/json", assess_bytes).unwrap();
        db.execute(
            "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated) VALUES('inv_assess', 'w1', 'a1', 'running', ?1, NULL, NULL, 1, 1)",
            params![assess_digest],
        )
        .unwrap();
        assert!(is_blind_twin_assessment_invocation(db, "inv_assess").unwrap());
        let input = WorkcellDispatchInput {
            surface: "local".to_owned(),
            brief: "Blocked in blind-twin arm".to_owned(),
            expected_output: None,
            lease_ttl_secs: Some(600),
            confidential_workspace: true,
        };
        let err = dispatch_task_conn(db, "w1", "a1", "inv_assess", &input).unwrap_err();
        assert!(err.to_string().contains("quarantined"));
    }

    #[test]
    fn confidential_workspace_rejects_consumer_plan_and_unknown_workcell_surfaces() {
        for forbidden in ["antigravity", "gemini_web_tasks", "codex", "claude", "browser_envelope"] {
            assert!(assert_confidential_surface_allowed(forbidden, true).is_err());
            assert!(assert_confidential_surface_allowed(forbidden, false).is_ok());
        }
        for allowed in ["local", "remote", "colab_cu", "anthropic_api_key", "gemini_api_credits"] {
            assert!(assert_confidential_surface_allowed(allowed, true).is_ok());
        }
    }
}
