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
    /// Target workcell surface: `antigravity`, `gemini_web_tasks`, `gemini_web_chat`, `codex`, `claude`, or `browser_envelope`.
    pub surface: String,
    /// Optional short title summarizing the delegated task or plan.
    #[serde(default)]
    pub title: Option<String>,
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
    /// Optional interaction mode: `"task"` (default), `"planning"`, or `"chat"`.
    #[serde(default)]
    pub mode: Option<String>,
    /// Optional model selection across enrolled subscription models (e.g. `"gemini-2.5-pro"`, `"claude-sonnet-4-5"`, `"gpt-5.4"`).
    #[serde(default)]
    pub model: Option<String>,
    /// Optional prior delegated `task_id` (`wc_<hex>`) when dispatching a follow-up need or continuation onto an earlier Gemini/workcell run.
    #[serde(default)]
    pub parent_task_id: Option<String>,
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
    if let Some(root) = workspace_root_from_conn(db) {
        super::live::remove_workcell(&root, &input.task_id);
    }
    Ok(json!({
        "task_id": input.task_id,
        "status": "cancelled",
        "reason": reason,
        "updated": ts,
    }))
}

pub fn workspace_root_from_conn(db: &Connection) -> Option<std::path::PathBuf> {
    let raw = db.path()?.trim();
    if raw.is_empty() || raw == ":memory:" {
        return None;
    }
    let clean = raw.strip_prefix("file://").unwrap_or(raw);
    let path = std::path::Path::new(clean);
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(std::path::Path::to_path_buf)
}

fn resolve_active_mcp_url(workspace_root: &std::path::Path) -> Option<String> {
    if let Ok(env_url) = std::env::var("AI_PERSONAS_MCP_URL") {
        let trimmed = env_url.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    if let Some(in_proc) = crate::neural::mcp_gateway::active_workspace_mcp_url(workspace_root) {
        return Some(in_proc);
    }
    let cfg_path = workspace_root.join(".agents").join("mcp_config.json");
    if let Ok(raw) = std::fs::read_to_string(&cfg_path) {
        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
            if let Some(url) = val
                .get("mcpServers")
                .and_then(|m| m.get("ai-personas"))
                .and_then(|s| s.get("url").or_else(|| s.get("serverUrl")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(url.to_owned());
            }
        }
    }
    crate::neural::mcp_gateway::ensure_workspace_mcp_gateway(workspace_root)
        .ok()
        .map(|ep| ep.mcp_url)
}

fn write_private_manifest(
    workspace_root: &std::path::Path,
    task_id: &str,
    payload: &Value,
) -> std::result::Result<std::path::PathBuf, String> {
    let workcells_dir = workspace_root.join(".agents").join("workcells");
    std::fs::create_dir_all(&workcells_dir)
        .map_err(|e| format!("failed to create `{}`: {e}", workcells_dir.display()))?;
    let manifest_path = workcells_dir.join(format!("{task_id}.json"));
    let serialized = serde_json::to_string_pretty(payload)
        .map_err(|e| format!("failed to serialize workcell manifest: {e}"))?;
    let contents = format!("{serialized}\n");
    let mut persisted = false;
    if let Ok(mut tmp) = tempfile::NamedTempFile::new_in(&workcells_dir) {
        use std::io::Write;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600));
        }
        if tmp.write_all(contents.as_bytes()).is_ok()
            && tmp.flush().is_ok()
            && tmp.persist(&manifest_path).is_ok()
        {
            persisted = true;
        }
    }
    if !persisted {
        std::fs::write(&manifest_path, contents.as_bytes())
            .map_err(|e| format!("failed to write `{}`: {e}", manifest_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(&manifest_path, std::fs::Permissions::from_mode(0o600));
        }
    }
    Ok(manifest_path)
}

fn resolve_web_surface(surface_lower: &str) -> Option<crate::neural::web_handoff::SurfaceTarget> {
    use crate::neural::web_handoff::SurfaceTarget;
    match surface_lower {
        "gemini_web_tasks" | "gemini_tasks" | "gemini" => Some(SurfaceTarget::GeminiTasks),
        "gemini_web_chat" | "gemini_chat" => Some(SurfaceTarget::GeminiChat),
        "claude_web" => Some(SurfaceTarget::ClaudeWeb),
        "chatgpt_web" | "chatgpt" => Some(SurfaceTarget::ChatGptWeb),
        _ => None,
    }
}

fn resolve_acp_surface_id(surface_lower: &str) -> Option<&'static str> {
    match surface_lower {
        "antigravity" => Some("antigravity"),
        "codex" => Some("codex"),
        "claude" => Some("claude"),
        "opencode" => Some("opencode"),
        _ => None,
    }
}

fn format_acp_execution_prompt(
    task_id: &str,
    mode: &str,
    model: Option<&str>,
    brief: &str,
    expected_output: Option<&str>,
) -> String {
    let model_note = model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|m| format!(" (preferred model: {m})"))
        .unwrap_or_default();
    let expected = expected_output
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|e| format!("\nExpected output: {e}"))
        .unwrap_or_default();
    format!(
        "Delegated workcell task `{task_id}` in `{mode}` mode{model_note}.\n\
         1. Call `personas_claim_delegated_task` with task_id=\"{task_id}\" to claim your lease.\n\
         2. Execute the brief below; call `personas_consult_persona` on any open question or design decision.\n\
         3. Call `personas_complete_task` with a grounded summary and artifacts when done.\n\n\
         Brief:\n{brief}{expected}"
    )
}

pub fn dispatch_task_conn(
    db: &Connection,
    work: &str,
    actor: &str,
    invocation: &str,
    input: &WorkcellDispatchInput,
) -> Result<Value> {
    dispatch_task_conn_with_root(
        db,
        work,
        actor,
        invocation,
        input,
        workspace_root_from_conn(db).as_deref(),
    )
}

struct StagedWorkcellActuation {
    invocation: String,
    workspace_root: std::path::PathBuf,
    task_id: String,
    work: String,
    actor: String,
    surface: String,
    effective_mode: String,
    effective_model: Option<String>,
    title: Option<String>,
    brief: String,
    expected_output: Option<String>,
    lease_token: String,
    mcp_url: Option<String>,
    companion_url: Option<String>,
    atomic_prompt: String,
    envelope: crate::protocol::mcp::ApEnvelopeV1,
    web_target: Option<crate::neural::web_handoff::SurfaceTarget>,
    acp_id: Option<&'static str>,
}

fn staged_actuations() -> &'static std::sync::Mutex<Vec<StagedWorkcellActuation>> {
    static CELL: std::sync::OnceLock<std::sync::Mutex<Vec<StagedWorkcellActuation>>> =
        std::sync::OnceLock::new();
    CELL.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

fn staged_consultation_notifies() -> &'static std::sync::Mutex<Vec<(String, std::path::PathBuf)>> {
    static CELL: std::sync::OnceLock<std::sync::Mutex<Vec<(String, std::path::PathBuf)>>> =
        std::sync::OnceLock::new();
    CELL.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

pub fn stage_consultation_notification(invocation: &str, workspace_root: std::path::PathBuf) {
    if let Ok(mut guard) = staged_consultation_notifies().lock() {
        guard.push((invocation.to_owned(), workspace_root));
    }
}

pub fn discard_staged_workcell_effects(invocation: &str) {
    if let Ok(mut guard) = staged_actuations().lock() {
        guard.retain(|item| item.invocation != invocation);
    }
    if let Ok(mut guard) = staged_consultation_notifies().lock() {
        guard.retain(|(inv, _)| inv != invocation);
    }
}

pub fn flush_staged_workcell_effects(db: &Connection, invocation: &str) {
    let items: Vec<StagedWorkcellActuation> = if let Ok(mut guard) = staged_actuations().lock() {
        let mut taken = Vec::new();
        let mut i = 0;
        while i < guard.len() {
            if guard[i].invocation == invocation {
                taken.push(guard.remove(i));
            } else {
                i += 1;
            }
        }
        taken
    } else {
        Vec::new()
    };

    for item in items {
        let _ = execute_workcell_actuation(db, &item);
    }

    let roots: Vec<std::path::PathBuf> =
        if let Ok(mut guard) = staged_consultation_notifies().lock() {
            let mut taken = Vec::new();
            let mut i = 0;
            while i < guard.len() {
                if guard[i].0 == invocation {
                    taken.push(guard.remove(i).1);
                } else {
                    i += 1;
                }
            }
            taken
        } else {
            Vec::new()
        };

    for root in roots {
        super::mcp_gateway::notify_workspace_consultation(&root);
    }
}

pub fn flush_staged_consultation_notifications(invocation: &str) {
    let roots: Vec<std::path::PathBuf> =
        if let Ok(mut guard) = staged_consultation_notifies().lock() {
            let mut taken = Vec::new();
            let mut i = 0;
            while i < guard.len() {
                if guard[i].0 == invocation {
                    taken.push(guard.remove(i).1);
                } else {
                    i += 1;
                }
            }
            taken
        } else {
            Vec::new()
        };
    for root in roots {
        super::mcp_gateway::notify_workspace_consultation(&root);
    }
}

fn execute_workcell_actuation(
    db: &Connection,
    item: &StagedWorkcellActuation,
) -> (Option<String>, &'static str, Value) {
    let root = item.workspace_root.as_path();
    let mut status = "queued";
    let mut manifest_path_out: Option<String> = None;

    let shared_mcp_config_path = root.join(".agents").join("mcp_config.json");
    let mcp_config_path = if let Some(ref url) = item.mcp_url {
        if !shared_mcp_config_path.exists() {
            crate::protocol::acp::write_workspace_agents_mcp_config(root, url, &item.lease_token)
                .ok()
        } else {
            Some(shared_mcp_config_path)
        }
    } else {
        None
    };

    let manifest_payload = json!({
        "task_id": item.task_id,
        "work": item.work,
        "actor": item.actor,
        "surface": item.surface,
        "mode": item.effective_mode,
        "model": item.effective_model,
        "title": item.title,
        "brief": item.brief,
        "expected_output": item.expected_output,
        "lease_token": item.lease_token,
        "mcp_url": item.mcp_url,
        "companion_url": item.companion_url,
        "atomic_ticket_prompt": item.atomic_prompt,
        "envelope": item.envelope,
    });
    if let Ok(path) = write_private_manifest(root, &item.task_id, &manifest_payload) {
        manifest_path_out = Some(path.display().to_string());
    }

    let launch_outcome = if let Some(target) = item.web_target {
        match crate::neural::web_handoff::warm_or_launch_surface_with_companion(
            target,
            item.companion_url.as_deref(),
        ) {
            Ok(browser) => {
                let target_hint = item
                    .companion_url
                    .as_deref()
                    .unwrap_or_else(|| target.url());
                let preview = format!(
                    "Gemini Browser ({}) opened — awaiting claim/progress via MCP ({})",
                    item.effective_mode, target_hint
                );
                super::live::write_workcell_progress(
                    root,
                    &item.task_id,
                    &item.surface,
                    preview.len() as u64,
                    Some(preview),
                    None,
                    Some(super::live::LivePreviewKind::Decision),
                );
                json!({
                    "state": "web_surface_launched",
                    "target": target.surface_key(),
                    "mode": item.effective_mode,
                    "model": item.effective_model,
                    "companion_url": item.companion_url,
                    "browser": browser,
                })
            }
            Err(err) => json!({
                "state": "web_surface_launch_failed",
                "target": target.surface_key(),
                "error": err,
            }),
        }
    } else if let Some(agent_id) = item.acp_id {
        let installed_desc = crate::protocol::acp::scan_installed_acp_agents()
            .into_iter()
            .find(|d| d.id == agent_id && d.installed);
        match (installed_desc, item.mcp_url.clone(), mcp_config_path) {
            (Some(desc), Some(url), Some(cfg_path)) => {
                let agent_prompt = format_acp_execution_prompt(
                    &item.task_id,
                    &item.effective_mode,
                    item.effective_model.as_deref(),
                    &item.brief,
                    item.expected_output.as_deref(),
                );
                let root_owned = root.to_path_buf();
                let lease_owned = item.lease_token.clone();
                let model_owned = item.effective_model.clone();
                let task_id_owned = item.task_id.clone();
                let surface_owned = item.surface.clone();
                let init_msg = format!("ACP ({agent_id}) starting delegated session…");
                super::live::write_workcell_progress(
                    root,
                    &item.task_id,
                    &item.surface,
                    init_msg.len() as u64,
                    Some(init_msg),
                    None,
                    Some(super::live::LivePreviewKind::Thinking),
                );
                let thread_name = format!("workcell-{}", item.task_id);
                let spawn_res =
                    std::thread::Builder::new().name(thread_name).spawn(move || {
                        fn append_tail(buf: &mut String, delta: &str, max_chars: usize) {
                            buf.push_str(delta);
                            if buf.chars().count() > max_chars {
                                let keep_from = buf
                                    .char_indices()
                                    .rev()
                                    .nth(max_chars.saturating_sub(1))
                                    .map(|(i, _)| i)
                                    .unwrap_or(0);
                                buf.drain(..keep_from);
                            }
                        }

                        let mut total_bytes: u64 = 0;
                        let mut reasoning_buf = String::new();
                        let mut message_buf = String::new();
                        let mut last_flush = std::time::Instant::now()
                            .checked_sub(std::time::Duration::from_secs(1))
                            .unwrap_or_else(std::time::Instant::now);

                        let mut emit_chunk = |is_thought: bool, delta: &str, force: bool| {
                            if !delta.is_empty() {
                                total_bytes = total_bytes.saturating_add(delta.len() as u64);
                                if is_thought {
                                    append_tail(&mut reasoning_buf, delta, 1800);
                                } else {
                                    append_tail(&mut message_buf, delta, 1800);
                                }
                            }
                            if force
                                || last_flush.elapsed() >= std::time::Duration::from_millis(150)
                            {
                                last_flush = std::time::Instant::now();
                                let preview = (!message_buf.trim().is_empty())
                                    .then(|| message_buf.clone());
                                let reasoning = (!reasoning_buf.trim().is_empty())
                                    .then(|| reasoning_buf.clone());
                                let kind = if preview.is_some() {
                                    Some(super::live::LivePreviewKind::Decision)
                                } else {
                                    Some(super::live::LivePreviewKind::Thinking)
                                };
                                super::live::write_workcell_progress(
                                    &root_owned,
                                    &task_id_owned,
                                    &surface_owned,
                                    total_bytes.max(1),
                                    preview,
                                    reasoning,
                                    kind,
                                );
                            }
                        };

                        let mut acp_err: Option<String> = None;
                        if desc.transport == crate::protocol::acp::AcpTransport::ClaudeHeadless {
                            let task_mcp_cfg = json!({
                                "mcpServers": {
                                    "ai-personas": {
                                        "type": "http",
                                        "serverUrl": url,
                                        "url": url,
                                        "headers": {
                                            "Authorization": format!("Bearer {lease_owned}")
                                        }
                                    }
                                }
                            });
                            let effective_cfg_path = write_private_manifest(
                                &root_owned,
                                &format!("{task_id_owned}.mcp_config"),
                                &task_mcp_cfg,
                            )
                            .unwrap_or(cfg_path);
                            let mut cmd = crate::protocol::acp::build_claude_workcell_command(
                                &root_owned,
                                &effective_cfg_path,
                                &agent_prompt,
                            );
                            if let Some(ref m) = model_owned {
                                cmd.args(["--model", m]);
                            }
                            match cmd.spawn() {
                                Ok(mut child) => {
                                    if let Some(stdout) = child.stdout.take() {
                                        use std::io::BufRead;
                                        let reader = std::io::BufReader::new(stdout);
                                        for line in reader.lines().map_while(std::result::Result::ok) {
                                            if let Ok(val) = serde_json::from_str::<Value>(&line) {
                                                if let Some(txt) = val
                                                    .get("result")
                                                    .or_else(|| val.get("delta"))
                                                    .and_then(Value::as_str)
                                                {
                                                    emit_chunk(false, txt, false);
                                                } else if let Some((is_th, txt)) =
                                                    crate::protocol::acp::extract_acp_update_preview(&val)
                                                {
                                                    emit_chunk(is_th, &txt, false);
                                                }
                                            }
                                        }
                                    }
                                    let _ = child.wait();
                                }
                                Err(e) => acp_err = Some(e.to_string()),
                            }
                        } else if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        {
                            let run_res = rt.block_on(
                                crate::protocol::acp::StdioAcpSession::run_single_turn_with_updates(
                                    &desc,
                                    &root_owned,
                                    &url,
                                    Some(&lease_owned),
                                    model_owned.as_deref(),
                                    None,
                                    &agent_prompt,
                                    crate::protocol::acp::StdioAcpSessionConfig::default(),
                                    |notif| {
                                        if let Some((is_th, txt)) =
                                            crate::protocol::acp::extract_acp_update_preview(notif)
                                        {
                                            emit_chunk(is_th, &txt, false);
                                        }
                                    },
                                ),
                            );
                            if let Err(e) = run_res {
                                acp_err = Some(e);
                            }
                        }

                        emit_chunk(false, "", true);
                        // If the ACP turn returned directly without calling `personas_complete_task`
                        // over MCP, commit its streamed output (or error note) so the persona wakes.
                        if let Ok(mut st) = super::store::Store::open(&root_owned) {
                            let still_open: bool = st
                                .db
                                .query_row(
                                    "SELECT status FROM delegated_tasks WHERE task_id=?1",
                                    params![task_id_owned],
                                    |r| r.get::<_, String>(0),
                                )
                                .ok()
                                .is_some_and(|s| {
                                    matches!(
                                        s.as_str(),
                                        "queued" | "running" | "waiting_consultation"
                                    )
                                });
                            if still_open {
                                let final_summary = if !message_buf.trim().is_empty() {
                                    Some(message_buf.trim().to_owned())
                                } else if !reasoning_buf.trim().is_empty() {
                                    Some(reasoning_buf.trim().to_owned())
                                } else {
                                    acp_err.as_ref().map(|e| format!("ACP workcell error: {e}"))
                                };
                                if let Some(summary_text) = final_summary {
                                    let _ = st.transaction(|tx| {
                                        complete_task_via_mcp_with_auth(
                                            tx,
                                            &task_id_owned,
                                            &lease_owned,
                                            true,
                                            &summary_text,
                                            &[],
                                        )
                                    });
                                    super::runner::notify_workspace_wakeup(&root_owned);
                                }
                            }
                        }
                        super::live::remove_workcell(&root_owned, &task_id_owned);
                    });
                match spawn_res {
                    Ok(_) => {
                        let _ = db.execute(
                            "UPDATE delegated_tasks SET status='running', revision=revision+1, updated=?2 WHERE task_id=?1",
                            params![item.task_id, now()],
                        );
                        status = "running";
                        json!({
                            "state": "acp_spawned",
                            "agent": agent_id,
                            "mode": item.effective_mode,
                            "model": item.effective_model,
                        })
                    }
                    Err(e) => {
                        super::live::remove_workcell(root, &item.task_id);
                        json!({
                            "state": "acp_spawn_failed",
                            "agent": agent_id,
                            "error": e.to_string(),
                        })
                    }
                }
            }
            (None, _, _) => json!({
                "state": "acp_not_installed",
                "agent": agent_id,
                "detail": "manifest written; binary not found in PATH",
            }),
            (_, None, _) | (_, _, None) => json!({
                "state": "acp_waiting_mcp_gateway",
                "agent": agent_id,
                "detail": "manifest written; active MCP URL unavailable",
            }),
        }
    } else {
        json!({
            "state": "staged_manifest_only",
            "surface": item.surface,
        })
    };

    (manifest_path_out, status, launch_outcome)
}

pub fn dispatch_task_conn_with_root(
    db: &Connection,
    work: &str,
    actor: &str,
    invocation: &str,
    input: &WorkcellDispatchInput,
    workspace_root: Option<&std::path::Path>,
) -> Result<Value> {
    dispatch_task_conn_with_root_deferred(db, work, actor, invocation, input, workspace_root, false)
}

pub fn dispatch_task_conn_with_root_deferred(
    db: &Connection,
    work: &str,
    actor: &str,
    invocation: &str,
    input: &WorkcellDispatchInput,
    workspace_root: Option<&std::path::Path>,
    defer_until_commit: bool,
) -> Result<Value> {
    assert_not_blind_twin_assessment(is_blind_twin_assessment_invocation(db, invocation)?)?;
    assert_confidential_surface_allowed(&input.surface, input.confidential_workspace)?;
    let ts = now();
    let ttl = input
        .lease_ttl_secs
        .unwrap_or(DEFAULT_LEASE_TTL_SECS)
        .clamp(60, 7200);
    let lease_expires_at = ts + ttl;
    let (lease_token, lease_token_hash) = mint_lease_token()?;

    let surface_lower = input.surface.trim().to_ascii_lowercase();
    let web_target = resolve_web_surface(&surface_lower);
    let acp_id = resolve_acp_surface_id(&surface_lower);
    let canonical_surface = web_target
        .map(|t| t.surface_key())
        .or(acp_id)
        .unwrap_or(surface_lower.as_str());
    if let Ok(reg) = crate::fabric::FabricRegistry::open_default() {
        let disabled = reg.is_surface_explicitly_disabled(canonical_surface)
            || (canonical_surface == "gemini_web_chat"
                && reg.is_surface_explicitly_disabled("gemini_web_tasks"));
        if disabled {
            return Err(failure(format!(
                "delegated workcell surface '{}' is currently unselected in Studio Connection settings; proceed directly or use an enabled surface",
                input.surface
            )));
        }
    }
    let effective_mode = input
        .mode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| match web_target {
            Some(t) => t.default_mode().to_owned(),
            None => "task".to_owned(),
        });
    let effective_model = input
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let brief_payload = json!({
        "surface": input.surface,
        "mode": effective_mode,
        "model": effective_model,
        "title": input.title,
        "parent_task_id": input.parent_task_id,
        "brief": input.brief,
        "expected_output": input.expected_output,
        "actor": actor,
        "work": work,
        "created": ts,
    });
    let brief_digest =
        store::put_bytes(db, "application/json", &serde_json::to_vec(&brief_payload)?)?;
    let mut id_bytes = [0u8; 8];
    getrandom::fill(&mut id_bytes)
        .map_err(|e| failure(format!("task_id entropy failed: {e}")))?;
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

    let atomic_prompt = crate::neural::web_handoff::format_atomic_prompt_with_mode(
        &task_id,
        &effective_mode,
        effective_model.as_deref(),
    );
    let envelope_body = if input.brief.trim().is_empty() {
        atomic_prompt.clone()
    } else {
        format!("{atomic_prompt}\n\nBrief:\n{}", input.brief.trim())
    };
    let envelope = crate::protocol::mcp::ApEnvelopeV1::issue(
        &task_id,
        actor,
        crate::neural::web_handoff::ENVELOPE_DIRECTION_OUTBOUND,
        &envelope_body,
    );

    let mut status = "queued";
    let mut manifest_path_out: Option<String> = None;
    let mut mcp_url_out: Option<String> = None;
    let mut companion_url_out: Option<String> = None;
    let mut launch_outcome = json!({ "state": "staged_no_workspace_root" });

    if let Some(root) = workspace_root {
        let mcp_url = resolve_active_mcp_url(root);
        mcp_url_out = mcp_url.clone();
        if let Some(ref u) = mcp_url {
            companion_url_out = Some(format!(
                "{}/workcell/{task_id}",
                u.trim_end_matches("/mcp")
            ));
        }
        let staged = StagedWorkcellActuation {
            invocation: invocation.to_owned(),
            workspace_root: root.to_path_buf(),
            task_id: task_id.clone(),
            work: work.to_owned(),
            actor: actor.to_owned(),
            surface: input.surface.clone(),
            effective_mode: effective_mode.clone(),
            effective_model: effective_model.clone(),
            title: input.title.clone(),
            brief: input.brief.clone(),
            expected_output: input.expected_output.clone(),
            lease_token: lease_token.clone(),
            mcp_url: mcp_url.clone(),
            companion_url: companion_url_out.clone(),
            atomic_prompt: atomic_prompt.clone(),
            envelope,
            web_target,
            acp_id,
        };
        if defer_until_commit {
            manifest_path_out = Some(
                root.join(".agents")
                    .join("workcells")
                    .join(format!("{task_id}.json"))
                    .display()
                    .to_string(),
            );
            launch_outcome = json!({
                "state": "staged_pending_commit",
                "surface": input.surface,
                "mode": effective_mode,
                "model": effective_model,
                "companion_url": companion_url_out,
            });
            if let Ok(mut guard) = staged_actuations().lock() {
                guard.push(staged);
            }
        } else {
            let (mpath, st, out) = execute_workcell_actuation(db, &staged);
            manifest_path_out = mpath;
            status = st;
            launch_outcome = out;
        }
    }

    Ok(json!({
        "task_id": task_id,
        "surface": input.surface,
        "mode": effective_mode,
        "model": effective_model,
        "status": status,
        "lease_expires_at": lease_expires_at,
        "brief_digest": brief_digest,
        "atomic_ticket_prompt": atomic_prompt,
        "manifest_path": manifest_path_out,
        "mcp_url": mcp_url_out,
        "companion_url": companion_url_out,
        "launch": launch_outcome,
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
        let mut progress_milestones = Vec::new();
        if let Ok(mut pstmt) = db.prepare(
            "SELECT seq, digest, created FROM events WHERE work=?1 AND actor=?2 AND kind=?3 ORDER BY seq ASC",
        ) {
            let wc_actor = format!("workcell:{tid}");
            if let Ok(prows) = pstmt.query_map(
                params![w, wc_actor, TASK_PROGRESS_EVENT_KIND],
                |pr| Ok((pr.get::<_, i64>(0)?, pr.get::<_, String>(1)?, pr.get::<_, i64>(2)?)),
            ) {
                for (pseq, pdig, pcr) in prows.flatten() {
                    let pobj = load_json_object(db, &pdig);
                    progress_milestones.push(json!({
                        "event_seq": pseq,
                        "milestone": pobj.as_ref().and_then(|v| v.get("milestone")).cloned(),
                        "reference": format!("object:{pdig}"),
                        "created": pcr,
                    }));
                }
            }
        }
        tasks.push(json!({
            "task_id": tid,
            "work": w,
            "actor": actor,
            "invocation": inv,
            "surface": surf,
            "mode": brief_obj.as_ref().and_then(|v| v.get("mode")).cloned(),
            "model": brief_obj.as_ref().and_then(|v| v.get("model")).cloned(),
            "title": brief_obj.as_ref().and_then(|v| v.get("title")).cloned(),
            "parent_task_id": brief_obj.as_ref().and_then(|v| v.get("parent_task_id")).cloned(),
            "status": st,
            "lease_expires_at": exp,
            "revision": rev,
            "brief_reference": format!("object:{bd}"),
            "brief": brief_obj.as_ref().and_then(|v| v.get("brief")).cloned(),
            "expected_output": brief_obj.as_ref().and_then(|v| v.get("expected_output")).cloned(),
            "progress_milestones": progress_milestones,
            "result_reference": rd.as_ref().map(|d| format!("object:{d}")),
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
            "question_reference": format!("object:{qd}"),
            "question": q_obj.as_ref().and_then(|v| v.get("question")).cloned(),
            "options": q_obj.as_ref().and_then(|v| v.get("options")).cloned(),
            "answer_reference": ad.as_ref().map(|d| format!("object:{d}")),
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
