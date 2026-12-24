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
    /// Target workcell surface: `antigravity`, `gemini_cli`, `opencode`, `gemini_web_tasks`, `gemini_web_chat`, `gemini_web_notebook`, `gemini_web_agent`, `codex`, `claude`, `browser_envelope`, or a configured custom ACP agent id.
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
    /// Optional interaction mode: `"task"` (default), `"planning"`, `"chat"`, `"notebook"`, or `"agent"`.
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
/// Fails closed if the persisted invocation snapshot cannot be loaded or parsed.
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
    let val = load_json_object(db, &digest).ok_or_else(|| {
        failure(format!(
            "cannot verify blind-twin quarantine: snapshot '{digest}' for invocation '{invocation_id}' is unreadable"
        ))
    })?;
    Ok(matches!(
        val.get("purpose").and_then(Value::as_str),
        Some("isolated_character_assessment" | "blind_twin" | "blind_twin_rehearsal")
    ))
}

/// Confidential workspace guard: when `confidential_workspace == true`, strictly reject `ConsumerPlan`
/// and unrecognized/browser surfaces (checking web & ACP dispatch aliases BEFORE API slugs).
pub fn assert_confidential_surface_allowed(
    surface: &str,
    confidential_workspace: bool,
) -> Result<()> {
    if !confidential_workspace {
        return Ok(());
    }
    let lower = surface.trim().to_ascii_lowercase();
    if resolve_web_surface(&lower).is_some()
        || resolve_acp_surface_id(&lower).is_some()
        || lower == "browser_envelope"
    {
        return Err(failure(format!(
            "confidential workspace forbids ConsumerPlan/delegated web or ACP workcell surface '{surface}'"
        )));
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
    assert_not_blind_twin_assessment(is_blind_twin_assessment_invocation(tx, invocation)?)?;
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
    if matches!(
        status.as_str(),
        "completed" | "failed" | "cancelled" | "uncertain"
    ) {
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
    let row: Option<(String, i64)> = db
        .query_row(
            "SELECT t.lease_token_hash, t.lease_expires_at
             FROM delegated_consultations c
             JOIN delegated_tasks t ON t.task_id = c.task_id
             WHERE c.consultation_id=?1",
            params![consultation_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((expected, lease_expires_at)) = row else {
        return Err(failure(format!(
            "unknown delegated consultation '{consultation_id}'"
        )));
    };
    if now() > lease_expires_at {
        return Err(failure("workcell lease token has expired"));
    }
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace_files: Vec<String>,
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
    tx: &Connection,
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

/// Verify that `lease_token` matches `task_id`, has not expired, and the task is non-terminal.
pub fn verify_active_task_lease(
    db: &Connection,
    task_id: &str,
    lease_token: &str,
) -> Result<()> {
    let tid = task_id.trim();
    if tid.is_empty() {
        return Err(failure("missing delegated task_id"));
    }
    let row = verify_task_lease_row(db, Some(tid), lease_token, false, now())?;
    if matches!(
        row.status.as_str(),
        "completed" | "failed" | "cancelled" | "uncertain"
    ) {
        return Err(failure(format!(
            "delegated task '{}' is in terminal state '{}'",
            row.task_id, row.status
        )));
    }
    Ok(())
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
    if matches!(
        row.status.as_str(),
        "completed" | "failed" | "cancelled" | "uncertain"
    ) {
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
    let workspace_files = resolve_task_workdir_from_conn(tx)
        .and_then(|dir| std::fs::canonicalize(dir).ok())
        .map(|canon| list_workspace_files_bounded(&canon, &canon, 3, 40))
        .unwrap_or_default();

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
        workspace_files,
        lease_expires_at: row.lease_expires_at,
        revision,
    })
}

fn resolve_task_workdir_from_conn(db: &Connection) -> Option<std::path::PathBuf> {
    store::head(db, "config", "runtime")
        .ok()
        .flatten()
        .and_then(|c| c.body["working_directory"].as_str().map(std::path::PathBuf::from))
        .filter(|p| p.exists())
        .or_else(|| workspace_root_from_conn(db))
}

/// Verify an active workcell lease and return its confined project working directory.
pub fn resolve_authorized_task_workdir(
    db: &Connection,
    task_id: Option<&str>,
    lease_token: &str,
    gateway_verified: bool,
) -> Result<std::path::PathBuf> {
    let ts = now();
    let row = verify_task_lease_row(db, task_id, lease_token, gateway_verified, ts)?;
    if matches!(
        row.status.as_str(),
        "completed" | "failed" | "cancelled" | "uncertain"
    ) {
        return Err(failure(format!(
            "cannot access workspace for task '{}' in terminal state '{}'",
            row.task_id, row.status
        )));
    }
    resolve_task_workdir_from_conn(db)
        .ok_or_else(|| failure("workspace working directory unavailable"))
}

/// Deterministically list non-sensitive files/directories inside `scan_root` relative to
/// `canon_root`, skipping symlinks, dot-directories, and build artifacts.
pub fn list_workspace_files_bounded(
    canon_root: &std::path::Path,
    scan_root: &std::path::Path,
    max_depth: usize,
    max_entries: usize,
) -> Vec<String> {
    fn walk(
        canon_root: &std::path::Path,
        dir: &std::path::Path,
        depth: usize,
        max_depth: usize,
        max_entries: usize,
        out: &mut Vec<String>,
    ) {
        if depth > max_depth || out.len() >= max_entries {
            return;
        }
        let Ok(read_dir) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<std::fs::DirEntry> = read_dir.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            if out.len() >= max_entries {
                break;
            }
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.')
                || matches!(
                    name.as_str(),
                    "target" | "node_modules" | "__pycache__" | ".venv" | "venv"
                )
            {
                continue;
            }
            let Ok(rel) = path.strip_prefix(canon_root) else {
                continue;
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if rel_str.is_empty()
                || crate::secret_hygiene::is_sensitive_workspace_filename(&rel_str)
            {
                continue;
            }
            if meta.file_type().is_dir() {
                out.push(format!("{rel_str}/"));
                if depth < max_depth {
                    walk(canon_root, &path, depth + 1, max_depth, max_entries, out);
                }
            } else if meta.file_type().is_file() {
                out.push(rel_str);
            }
        }
    }

    let mut out = Vec::new();
    walk(canon_root, scan_root, 1, max_depth, max_entries, &mut out);
    out
}

/// Persist the resolved runtime model ID and optional human display name for a delegated task.
pub fn update_task_effective_model(
    db: &Connection,
    task_id: &str,
    model_id: &str,
    model_name: Option<&str>,
) {
    let trimmed = model_id.trim();
    if trimmed.is_empty() || !store::Store::delegated_tasks_has_model_columns(db) {
        return;
    }
    let clean_name = model_name
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let _ = db.execute(
        "UPDATE delegated_tasks
         SET effective_model=?2,
             effective_model_name=COALESCE(?3, effective_model_name),
             updated=?4
         WHERE task_id=?1",
        params![task_id, trimmed, clean_name, now()],
    );
}

/// Persist honest runtime execution provenance (`execution_surface`, `execution_transport`,
/// and optional `failover_reason`) when the `delegated_tasks` execution columns exist.
pub fn update_task_execution_provenance(
    db: &Connection,
    task_id: &str,
    execution_surface: Option<&str>,
    execution_transport: Option<&str>,
    failover_reason: Option<&str>,
) {
    if !store::Store::delegated_tasks_has_execution_columns(db) {
        return;
    }
    let clean_surface = execution_surface.map(str::trim).filter(|s| !s.is_empty());
    let clean_transport = execution_transport.map(str::trim).filter(|s| !s.is_empty());
    let clean_reason = failover_reason.map(str::trim).filter(|s| !s.is_empty());
    if clean_surface.is_none() && clean_transport.is_none() && clean_reason.is_none() {
        return;
    }
    let _ = db.execute(
        "UPDATE delegated_tasks
         SET execution_surface = COALESCE(?2, execution_surface),
             execution_transport = COALESCE(?3, execution_transport),
             failover_reason = COALESCE(?4, failover_reason),
             updated = ?5
         WHERE task_id = ?1",
        params![task_id, clean_surface, clean_transport, clean_reason, now()],
    );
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
    if matches!(
        row.status.as_str(),
        "completed" | "failed" | "cancelled" | "uncertain"
    ) {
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

fn active_workcell_cancels(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<std::sync::atomic::AtomicBool>>> {
    static CELL: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<std::sync::atomic::AtomicBool>>>,
    > = std::sync::OnceLock::new();
    CELL.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn register_workcell_cancel(task_id: &str) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    if let Ok(mut map) = active_workcell_cancels().lock() {
        map.insert(task_id.to_owned(), std::sync::Arc::clone(&flag));
    }
    flag
}

fn trigger_workcell_cancel(task_id: &str) {
    if let Ok(map) = active_workcell_cancels().lock() {
        if let Some(flag) = map.get(task_id) {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

fn unregister_workcell_cancel(task_id: &str) {
    if let Ok(mut map) = active_workcell_cancels().lock() {
        map.remove(task_id);
    }
}

fn enrich_and_ingest_workcell_artifacts(
    tx: &Transaction<'_>,
    work: &str,
    actor: &str,
    event_seq: i64,
    artifacts: &[Value],
) -> Vec<Value> {
    const MAX_INGEST_BYTES: u64 = 2 * 1024 * 1024;
    let working_dir = store::head(tx, "config", "runtime")
        .ok()
        .flatten()
        .and_then(|c| c.body["working_directory"].as_str().map(std::path::PathBuf::from));
    let state_root = workspace_root_from_conn(tx);
    let mut allowed_roots: Vec<std::path::PathBuf> = Vec::new();
    for candidate_root in [working_dir, state_root].into_iter().flatten() {
        if let Ok(canon) = std::fs::canonicalize(&candidate_root) {
            if !allowed_roots.contains(&canon) {
                allowed_roots.push(canon);
            }
        }
    }

    let mut out = Vec::with_capacity(artifacts.len());
    for item in artifacts {
        let mut cloned = match item {
            Value::String(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    continue;
                }
                json!({ "path": trimmed })
            }
            other => other.clone(),
        };
        if let Some(obj) = cloned.as_object_mut() {
            if obj.get("content_reference").is_none() {
                if let Some(path_str) = obj
                    .get("path")
                    .or_else(|| obj.get("file"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.contains('\0'))
                {
                    let raw_path = std::path::Path::new(path_str);
                    let mut ingested: Option<(String, usize)> = None;
                    for root in &allowed_roots {
                        let candidate = if raw_path.is_absolute() {
                            raw_path.to_path_buf()
                        } else {
                            root.join(raw_path)
                        };
                        let Ok(canon) = std::fs::canonicalize(&candidate) else {
                            continue;
                        };
                        let Ok(rel) = canon.strip_prefix(root) else {
                            continue;
                        };
                        let rel_str = rel.to_string_lossy().replace('\\', "/");
                        if rel_str.is_empty()
                            || crate::secret_hygiene::is_sensitive_workspace_filename(&rel_str)
                        {
                            continue;
                        }
                        if let Ok(meta) = std::fs::metadata(&canon) {
                            if meta.is_file() && meta.len() <= MAX_INGEST_BYTES {
                                if let Ok(bytes) = std::fs::read(&canon) {
                                    let mime = if rel_str.ends_with(".md") {
                                        "text/markdown"
                                    } else if rel_str.ends_with(".json") {
                                        "application/json"
                                    } else {
                                        "text/plain"
                                    };
                                    if let Ok(digest) = store::put_bytes(tx, mime, &bytes) {
                                        let _ = store::record_object_provenance(
                                            tx,
                                            &digest,
                                            work,
                                            actor,
                                            "tool_output",
                                            Some("workcell.dispatch"),
                                            "work",
                                            event_seq,
                                        );
                                        ingested = Some((format!("object:{digest}"), bytes.len()));
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    if let Some((content_ref, bytes_len)) = ingested {
                        obj.insert("content_reference".to_owned(), json!(content_ref));
                        obj.insert("bytes".to_owned(), json!(bytes_len));
                    }
                }
            }
        }
        out.push(cloned);
    }
    out
}

pub fn complete_task_via_mcp_with_auth(
    tx: &Transaction<'_>,
    task_id: &str,
    lease_token: &str,
    gateway_verified: bool,
    summary: &str,
    artifacts: &[Value],
) -> Result<TaskCompletionReceipt> {
    complete_task_inner(
        tx,
        task_id,
        lease_token,
        gateway_verified,
        false,
        "completed",
        summary,
        artifacts,
    )
}

pub fn fail_task_via_mcp_with_auth(
    tx: &Transaction<'_>,
    task_id: &str,
    lease_token: &str,
    gateway_verified: bool,
    error_summary: &str,
) -> Result<TaskCompletionReceipt> {
    complete_task_inner(
        tx,
        task_id,
        lease_token,
        gateway_verified,
        false,
        "failed",
        error_summary,
        &[],
    )
}

fn complete_task_internal(
    tx: &Transaction<'_>,
    task_id: &str,
    summary: &str,
    artifacts: &[Value],
) -> Result<TaskCompletionReceipt> {
    complete_task_inner(
        tx,
        task_id,
        "",
        true,
        true,
        "completed",
        summary,
        artifacts,
    )
}

fn fail_task_internal(
    tx: &Transaction<'_>,
    task_id: &str,
    error_summary: &str,
) -> Result<TaskCompletionReceipt> {
    complete_task_inner(
        tx,
        task_id,
        "",
        true,
        true,
        "failed",
        error_summary,
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
fn complete_task_inner(
    tx: &Transaction<'_>,
    task_id: &str,
    lease_token: &str,
    gateway_verified: bool,
    ignore_lease_expiry: bool,
    terminal_status: &str,
    summary: &str,
    artifacts: &[Value],
) -> Result<TaskCompletionReceipt> {
    let summary_trimmed = summary.trim();
    if summary_trimmed.is_empty() {
        return Err(failure("summary must not be empty"));
    }
    let ts = now();
    let row = if ignore_lease_expiry && gateway_verified {
        let found: Option<(String, String, String, String, String, String, i64, i64)> = tx
            .query_row(
                "SELECT task_id, work, actor, surface, status, brief_digest, lease_expires_at, revision
                 FROM delegated_tasks WHERE task_id=?1",
                params![task_id],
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
                    ))
                },
            )
            .optional()?;
        let Some((tid, work, actor, surface, status, brief_digest, lease_expires_at, revision)) =
            found
        else {
            return Err(failure(format!("unknown delegated task '{task_id}'")));
        };
        VerifiedTaskRow {
            task_id: tid,
            work,
            actor,
            surface,
            status,
            brief_digest,
            lease_expires_at,
            revision,
        }
    } else {
        verify_task_lease_row(tx, Some(task_id), lease_token, gateway_verified, ts)?
    };
    if matches!(
        row.status.as_str(),
        "completed" | "failed" | "cancelled" | "uncertain"
    ) {
        return Err(failure(format!(
            "cannot complete task '{}' in terminal state '{}'",
            row.task_id, row.status
        )));
    }
    let (eff_model, eff_model_name): (Option<String>, Option<String>) =
        if store::Store::delegated_tasks_has_model_columns(tx) {
            tx.query_row(
                "SELECT effective_model, effective_model_name FROM delegated_tasks WHERE task_id=?1",
                params![row.task_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()
            .flatten()
            .unwrap_or((None, None))
        } else {
            (None, None)
        };
    let (exec_surface, exec_transport, failover_reason): (
        Option<String>,
        Option<String>,
        Option<String>,
    ) = if store::Store::delegated_tasks_has_execution_columns(tx) {
        tx.query_row(
            "SELECT execution_surface, execution_transport, failover_reason FROM delegated_tasks WHERE task_id=?1",
            params![row.task_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .ok()
        .flatten()
        .unwrap_or((None, None, None))
    } else {
        (None, None, None)
    };
    // Reserve event_seq via temporary placeholder insert or ingest artifacts with next seq cleanly:
    // insert event after putting enriched payload, then record object_provenance for result_digest + artifacts.
    let provisional_seq: i64 = tx
        .query_row("SELECT COALESCE(MAX(seq), 0) + 1 FROM events", [], |r| r.get(0))
        .unwrap_or(1);
    let enriched_artifacts =
        enrich_and_ingest_workcell_artifacts(tx, &row.work, &row.actor, provisional_seq, artifacts);
    let result_payload = json!({
        "task_id": row.task_id,
        "surface": row.surface,
        "execution_surface": exec_surface,
        "execution_transport": exec_transport,
        "failover_reason": failover_reason,
        "status": terminal_status,
        "effective_model": eff_model,
        "effective_model_name": eff_model_name,
        "summary": summary_trimmed,
        "artifacts": enriched_artifacts,
        "completed_at": ts,
    });
    let result_digest =
        store::put_bytes(tx, "application/json", &serde_json::to_vec(&result_payload)?)?;
    tx.execute(
        "UPDATE delegated_tasks SET status=?4, result_digest=?2, revision=revision+1, updated=?3 WHERE task_id=?1",
        params![row.task_id, result_digest, ts, terminal_status],
    )?;
    // Expire any unanswered consultations belonging to this now-terminal workcell so the owning
    // persona never wastes a turn answering a dead consultation or sleeping on a finished task.
    tx.execute(
        "UPDATE delegated_consultations SET status='expired' WHERE task_id=?1 AND status='pending'",
        params![row.task_id],
    )?;
    tx.execute(
        "INSERT INTO events(work, actor, target, kind, digest, invocation, created) VALUES(?1, ?2, ?3, ?4, ?5, NULL, ?6)",
        params![row.work, format!("workcell:{}", row.task_id), row.actor, TASK_COMPLETED_EVENT_KIND, result_digest, ts],
    )?;
    let event_seq = tx.last_insert_rowid();
    // Grant work-scoped read visibility so all accepted peers in the same activity can read
    // and synthesize this completed workcell output via `asset.read(reference: result_reference)`.
    let _ = store::record_object_provenance(
        tx,
        &result_digest,
        &row.work,
        &row.actor,
        "tool_output",
        Some("workcell.dispatch"),
        "work",
        event_seq,
    );
    if is_gemini_browser_surface(&row.surface)
        && exec_transport.as_deref() != Some("cli_acp_failover")
    {
        if let Some(root) = workspace_root_from_conn(tx) {
            super::mcp_gateway::record_browser_task_activity(&root);
        }
    }
    Ok(TaskCompletionReceipt {
        task_id: row.task_id,
        status: terminal_status.to_owned(),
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
    let owner: Option<String> = db
        .query_row(
            "SELECT actor FROM delegated_tasks WHERE task_id=?1 AND work=?2 AND status NOT IN ('completed','failed','cancelled','uncertain')",
            params![input.task_id, work],
            |r| r.get(0),
        )
        .optional()?;
    let Some(task_owner) = owner else {
        return Err(failure(format!(
            "cannot cancel delegated task '{}' (not found or already terminal)",
            input.task_id
        )));
    };
    if task_owner != actor && actor != "user" && actor != "runtime" {
        return Err(failure(format!(
            "delegated task '{}' belongs to '{}' and cannot be cancelled by '{}'",
            input.task_id, task_owner, actor
        )));
    }
    let updated = db.execute(
        "UPDATE delegated_tasks
         SET status='cancelled', revision=revision+1, updated=?2
         WHERE task_id=?1 AND work=?3 AND status NOT IN ('completed','failed','cancelled','uncertain')",
        params![input.task_id, ts, work],
    )?;
    if updated == 0 {
        return Err(failure(format!(
            "cannot cancel delegated task '{}' (not found or already terminal)",
            input.task_id
        )));
    }
    let _ = db.execute(
        "UPDATE delegated_consultations SET status='expired' WHERE task_id=?1 AND status='pending'",
        params![input.task_id],
    );
    trigger_workcell_cancel(&input.task_id);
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
        super::mcp_gateway::record_browser_acp_event(
            &root,
            &input.task_id,
            "task_cancelled",
            Some(input.reason.clone()),
            None,
            None,
            Some("workcell.cancel".to_owned()),
            Some("cancelled".to_owned()),
            None,
        );
        super::mcp_gateway::notify_workspace_consultation(&root);
        super::runner::notify_workspace_wakeup(&root);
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

fn is_loopback_mcp_url_alive(mcp_url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(mcp_url.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https" | "ws" | "wss") {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let Some(port) = parsed.port_or_known_default() else {
        return false;
    };
    let clean_host = host.trim_matches(|c| c == '[' || c == ']');
    let timeout = std::time::Duration::from_millis(120);
    if clean_host.eq_ignore_ascii_case("localhost") {
        return std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            timeout,
        )
        .is_ok()
            || std::net::TcpStream::connect_timeout(
                &std::net::SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port)),
                timeout,
            )
            .is_ok();
    }
    let Ok(ip) = clean_host.parse::<std::net::IpAddr>() else {
        return false;
    };
    if !ip.is_loopback() {
        return true;
    }
    std::net::TcpStream::connect_timeout(&std::net::SocketAddr::new(ip, port), timeout).is_ok()
}

fn is_http_cdp_json_version_alive(cdp_http_url: &str) -> bool {
    use std::io::{Read, Write};
    let Ok(parsed) = reqwest::Url::parse(cdp_http_url.trim()) else {
        return false;
    };
    if parsed.scheme() != "http" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let Some(port) = parsed.port_or_known_default() else {
        return false;
    };
    let clean_host = host.trim_matches(|c| c == '[' || c == ']');
    let addrs: Vec<std::net::SocketAddr> = if clean_host.eq_ignore_ascii_case("localhost") {
        vec![
            std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            std::net::SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port)),
        ]
    } else if let Ok(ip) = clean_host.parse::<std::net::IpAddr>() {
        vec![std::net::SocketAddr::new(ip, port)]
    } else {
        return false;
    };
    let timeout = std::time::Duration::from_millis(200);
    for addr in addrs {
        let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, timeout) else {
            continue;
        };
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(300)));
        let _ = stream.set_write_timeout(Some(std::time::Duration::from_millis(200)));
        let host_hdr = if addr.is_ipv6() {
            format!("[::1]:{port}")
        } else {
            format!("127.0.0.1:{port}")
        };
        let req = format!(
            "GET /json/version HTTP/1.1\r\nHost: {host_hdr}\r\nConnection: close\r\n\r\n"
        );
        if stream.write_all(req.as_bytes()).is_err() {
            continue;
        }
        let mut buf = [0u8; 512];
        if let Ok(n) = stream.read(&mut buf) {
            if n > 0 {
                let head = String::from_utf8_lossy(&buf[..n]);
                let status_line = head.lines().next().unwrap_or("");
                if status_line.starts_with("HTTP/1.1 200")
                    || status_line.starts_with("HTTP/1.0 200")
                {
                    return true;
                }
            }
        }
    }
    false
}

fn discover_chrome_devtools_active_port() -> Option<String> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(raw) = std::env::var("AI_PERSONAS_CHROME_USER_DATA_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            candidates.push(std::path::PathBuf::from(trimmed).join("DevToolsActivePort"));
        }
    }
    if let Some(home) = crate::platform::home_dir() {
        candidates.push(
            home.join(".config")
                .join("google-chrome")
                .join("DevToolsActivePort"),
        );
        candidates.push(
            home.join(".config")
                .join("chromium")
                .join("DevToolsActivePort"),
        );
        candidates.push(
            home.join("Library")
                .join("Application Support")
                .join("Google")
                .join("Chrome")
                .join("DevToolsActivePort"),
        );
    }
    #[cfg(windows)]
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        candidates.push(
            std::path::PathBuf::from(local_app_data)
                .join("Google")
                .join("Chrome")
                .join("User Data")
                .join("DevToolsActivePort"),
        );
    }
    for path in candidates {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let mut lines = raw.lines().map(str::trim).filter(|l| !l.is_empty());
        let Some(port_str) = lines.next() else {
            continue;
        };
        let Some(ws_path) = lines.next() else {
            continue;
        };
        let Ok(port) = port_str.parse::<u16>() else {
            continue;
        };
        if port == 0 || !ws_path.starts_with('/') {
            continue;
        }
        if std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            std::time::Duration::from_millis(120),
        )
        .is_ok()
        {
            return Some(format!("ws://127.0.0.1:{port}{ws_path}"));
        }
    }
    None
}

fn resolve_active_mcp_url(workspace_root: &std::path::Path) -> Option<String> {
    if let Ok(env_url) = std::env::var("AI_PERSONAS_MCP_URL") {
        let trimmed = env_url.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    if let Some(ep) = crate::neural::mcp_gateway::discover_live_workspace_gateway(workspace_root) {
        return Some(ep.mcp_url);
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

/// Detect whether a Chrome DevTools Protocol (CDP) debugging endpoint is live locally:
/// 1. `AI_PERSONAS_CHROME_CDP_URL` (HTTP `/json/version` 200 or WS TCP),
/// 2. `http://127.0.0.1:9222` (HTTP `/json/version` 200),
/// 3. Chrome 144+ `DevToolsActivePort` auto-discovery (`ws://127.0.0.1:<port><ws_path>`).
pub fn detect_live_chrome_cdp_url() -> Option<String> {
    if let Ok(raw) = std::env::var("AI_PERSONAS_CHROME_CDP_URL") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let lower = trimmed.to_ascii_lowercase();
            if lower.starts_with("http://") {
                if is_http_cdp_json_version_alive(trimmed) {
                    return Some(trimmed.to_owned());
                }
            } else if (lower.starts_with("ws://")
                || lower.starts_with("wss://")
                || lower.starts_with("https://"))
                && is_loopback_mcp_url_alive(trimmed)
            {
                return Some(trimmed.to_owned());
            }
        }
    }
    let default_cdp = "http://127.0.0.1:9222";
    if is_http_cdp_json_version_alive(default_cdp) {
        return Some(default_cdp.to_owned());
    }
    discover_chrome_devtools_active_port()
}

pub fn resolve_browser_acp_bridge_script_public(
    workspace_root: &std::path::Path,
) -> Option<std::path::PathBuf> {
    resolve_browser_acp_bridge_script(workspace_root)
}

fn resolve_browser_acp_bridge_script(workspace_root: &std::path::Path) -> Option<std::path::PathBuf> {
    if let Ok(raw) = std::env::var("AI_PERSONAS_BROWSER_ACP_BRIDGE") {
        let p = std::path::PathBuf::from(raw.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let mut candidates = vec![workspace_root.join("scripts").join("browser_acp_bridge.py")];
    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors().take(5) {
            candidates.push(anc.join("scripts").join("browser_acp_bridge.py"));
        }
    }
    if let Some(manifest_dir) = option_env!("CARGO_MANIFEST_DIR") {
        candidates.push(
            std::path::PathBuf::from(manifest_dir)
                .join("scripts")
                .join("browser_acp_bridge.py"),
        );
    }
    candidates.into_iter().find(|p| p.is_file())
}

pub fn is_gemini_browser_surface(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "gemini_web_tasks"
            | "gemini_web_chat"
            | "gemini_web_notebook"
            | "gemini_web_agent"
            | "gemini_tasks"
            | "gemini_chat"
            | "gemini_notebook"
            | "gemini_agent"
            | "gemini"
            | "notebook"
            | "notebooklm"
    )
}

fn browser_inter_task_cooldown_secs() -> u64 {
    std::env::var("AI_PERSONAS_BROWSER_COOLDOWN_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(25)
}

fn resolve_web_surface(surface_lower: &str) -> Option<crate::neural::web_handoff::SurfaceTarget> {
    use crate::neural::web_handoff::SurfaceTarget;
    match surface_lower {
        "gemini_web_tasks" | "gemini_tasks" | "gemini" => Some(SurfaceTarget::GeminiTasks),
        "gemini_web_chat" | "gemini_chat" => Some(SurfaceTarget::GeminiChat),
        "gemini_web_notebook" | "gemini_notebook" | "notebook" | "notebooklm" => {
            Some(SurfaceTarget::GeminiNotebook)
        }
        "gemini_web_agent" | "gemini_agent" => Some(SurfaceTarget::GeminiAgent),
        "claude_web" => Some(SurfaceTarget::ClaudeWeb),
        "chatgpt_web" | "chatgpt" => Some(SurfaceTarget::ChatGptWeb),
        _ => None,
    }
}

fn resolve_acp_surface_id_in(
    surface_lower: &str,
    descriptors: &[crate::protocol::acp::AcpAgentDescriptor],
) -> Option<String> {
    if let Some(spec) = crate::protocol::acp::find_acp_surface(surface_lower) {
        return Some(spec.id.to_owned());
    }
    let needle = surface_lower.trim();
    if needle.is_empty() {
        return None;
    }
    descriptors
        .iter()
        .find(|d| {
            d.custom
                && d.transport == crate::protocol::acp::AcpTransport::StdioAcp
                && d.id.eq_ignore_ascii_case(needle)
        })
        .map(|d| d.id.clone())
}

fn resolve_acp_surface_id(surface_lower: &str) -> Option<String> {
    if let Some(spec) = crate::protocol::acp::find_acp_surface(surface_lower) {
        return Some(spec.id.to_owned());
    }
    let needle = surface_lower.trim();
    if needle.is_empty() {
        return None;
    }
    let scanned = crate::protocol::acp::scan_installed_acp_agents();
    resolve_acp_surface_id_in(needle, &scanned)
}

#[allow(clippy::too_many_arguments)]
fn format_acp_execution_prompt(
    task_id: &str,
    actor: &str,
    mode: &str,
    model: Option<&str>,
    working_directory: &std::path::Path,
    workspace_files: &[String],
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
    let file_listing = if workspace_files.is_empty() {
        String::new()
    } else {
        format!(
            "\nExisting workspace files (bounded snapshot): {}\n",
            workspace_files.join(", ")
        )
    };
    format!(
        "Delegated workcell task `{task_id}` owned by persona `{actor}` in `{mode}` mode{model_note}.\n\
         Project working directory: `{}` (write any created report/code files inside this directory, never in `.agents/`).{file_listing}\
         IMPORTANT SANDBOX RULE: Do NOT invoke shell/terminal/bash commands (like `ls`, `find`, `grep`, `cat`, `curl`) — shell execution is blocked and triggers session cancellation.\n\
         Use the `ai-personas` MCP tools (`personas_workspace_list`, `personas_workspace_search`, `personas_workspace_read`) or built-in file read/write/web search tools inside the working directory.\n\
         1. Call `personas_claim_delegated_task` with task_id=\"{task_id}\" to claim your lease.\n\
         2. Execute the brief below; call `personas_report_progress` on key milestones and `personas_consult_persona` (with target_persona=\"{actor}\", polling via `personas_poll_consultation` if pending) on any open question.\n\
         3. Call `personas_complete_task` with a grounded summary and artifacts (relative file paths written under the working directory) when done.\n\n\
         Brief:\n{brief}{expected}",
        working_directory.display()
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
    working_directory: Option<std::path::PathBuf>,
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
    acp_id: Option<String>,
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

pub fn flush_staged_workcell_effects(store: &mut store::Store, invocation: &str) {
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
        let (_, _, outcome) = execute_workcell_actuation_with_store(Some(store), None, &item);
        let state = outcome.get("state").and_then(Value::as_str).unwrap_or("");
        if matches!(
            state,
            "acp_not_installed"
                | "acp_waiting_mcp_gateway"
                | "acp_spawn_failed"
                | "web_surface_launch_failed"
        ) {
            let detail = outcome
                .get("error")
                .or_else(|| outcome.get("detail"))
                .and_then(Value::as_str)
                .unwrap_or(state);
            let msg = format!(
                "Delegated workcell '{}' could not launch ({state}): {detail}. Proceed directly or choose another enabled surface.",
                item.surface
            );
            let _ = store.transaction(|tx| complete_task_internal(tx, &item.task_id, &msg, &[]));
            super::runner::notify_workspace_wakeup(&item.workspace_root);
        }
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

fn pick_honest_cli_acp_fallback() -> Option<crate::protocol::acp::AcpAgentDescriptor> {
    let reg_opt = crate::fabric::FabricRegistry::open_default().ok();
    let installed = crate::protocol::acp::scan_installed_acp_agents();
    ["antigravity", "gemini_cli", "opencode"]
        .into_iter()
        .find_map(|id| {
            let disabled = reg_opt
                .as_ref()
                .is_some_and(|r| r.is_surface_explicitly_disabled(id));
            if disabled {
                return None;
            }
            installed
                .iter()
                .find(|d| {
                    d.id == id
                        && d.installed
                        && d.transport == crate::protocol::acp::AcpTransport::StdioAcp
                })
                .cloned()
        })
}

#[allow(clippy::too_many_arguments)]
fn run_honest_cli_acp_failover(
    root_fb: &std::path::Path,
    workdir_fb: &std::path::Path,
    task_id_fb: &str,
    work_fb: &str,
    actor_fb: &str,
    surface_fb: &str,
    mode_fb: &str,
    brief_fb: &str,
    expected_fb: Option<&str>,
    lease_fb: &str,
    mcp_url_fb: &str,
    desc: &crate::protocol::acp::AcpAgentDescriptor,
    reason: &str,
    require_queued: bool,
    cancel_fb: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let claimed = super::store::Store::open(root_fb)
        .ok()
        .and_then(|mut st| {
            st.transaction(|tx| {
                let ts_fb = now();
                let sql = if require_queued {
                    "UPDATE delegated_tasks SET status='running', revision=revision+1, updated=?2
                     WHERE task_id=?1 AND status='queued'"
                } else {
                    "UPDATE delegated_tasks SET status='running', revision=revision+1, updated=?2
                     WHERE task_id=?1 AND status IN ('queued','running')"
                };
                let changed = tx.execute(sql, params![task_id_fb, ts_fb])?;
                if changed > 0 {
                    update_task_execution_provenance(
                        tx,
                        task_id_fb,
                        Some(&desc.id),
                        Some("cli_acp_failover"),
                        Some(reason),
                    );
                    let failover_payload = json!({
                        "task_id": task_id_fb,
                        "milestone": reason,
                        "requested_surface": surface_fb,
                        "execution_surface": desc.id,
                        "execution_transport": "cli_acp_failover",
                        "failover_reason": reason,
                        "reported_at": ts_fb,
                    });
                    let digest = store::put_bytes(
                        tx,
                        "application/json",
                        &serde_json::to_vec(&failover_payload)?,
                    )?;
                    tx.execute(
                        "INSERT INTO events(work, actor, target, kind, digest, invocation, created) VALUES(?1, ?2, ?3, ?4, ?5, NULL, ?6)",
                        params![
                            work_fb,
                            format!("workcell:{task_id_fb}"),
                            actor_fb,
                            TASK_PROGRESS_EVENT_KIND,
                            digest,
                            ts_fb,
                        ],
                    )?;
                }
                Ok(changed > 0)
            })
            .ok()
        })
        .unwrap_or(false);
    if !claimed {
        unregister_workcell_cancel(task_id_fb);
        return;
    }
    super::live::write_workcell_progress_with_model(
        root_fb,
        task_id_fb,
        &desc.id,
        reason.len() as u64,
        Some(reason.to_owned()),
        None,
        Some(super::live::LivePreviewKind::Thinking),
        None,
        None,
    );
    super::live::write_workcell_execution_meta(
        root_fb,
        task_id_fb,
        &desc.id,
        Some(desc.id.clone()),
        Some("cli_acp_failover".to_owned()),
        Some(reason.to_owned()),
    );
    let workspace_files = std::fs::canonicalize(workdir_fb)
        .ok()
        .map(|canon| list_workspace_files_bounded(&canon, &canon, 3, 40))
        .unwrap_or_default();
    let agent_prompt = format_acp_execution_prompt(
        task_id_fb,
        actor_fb,
        mode_fb,
        None,
        workdir_fb,
        &workspace_files,
        brief_fb,
        expected_fb,
    );
    const MAX_CLEAN_OUTPUT_BYTES: usize = 64 * 1024;
    let mut reasoning_buf = String::new();
    let mut clean_reasoning_buf = String::new();
    let mut message_buf = String::new();
    let mut clean_output_buf = String::new();
    let mut acp_err: Option<String> = None;
    let total_bytes = std::sync::atomic::AtomicU64::new(0);
    let active_model = std::sync::Arc::new(std::sync::Mutex::new((
        None::<String>,
        None::<String>,
    )));
    let mut last_flush = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_secs(1))
        .unwrap_or_else(std::time::Instant::now);

    let am_chunk = std::sync::Arc::clone(&active_model);
    let mut emit_fb_chunk = |chunk: &crate::protocol::acp::AcpPreviewChunk, force: bool| {
        if cancel_fb.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        if !chunk.text.is_empty() {
            total_bytes.fetch_add(
                chunk.text.len() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
            if chunk.is_thought {
                append_preview_tail(&mut reasoning_buf, &chunk.text, 1800);
                push_bounded_utf8(&mut clean_reasoning_buf, &chunk.text, MAX_CLEAN_OUTPUT_BYTES);
            } else {
                append_preview_tail(&mut message_buf, &chunk.text, 1800);
                if !chunk.is_tool_status {
                    push_bounded_utf8(&mut clean_output_buf, &chunk.text, MAX_CLEAN_OUTPUT_BYTES);
                }
            }
        }
        if force || last_flush.elapsed() >= std::time::Duration::from_millis(150) {
            last_flush = std::time::Instant::now();
            let (m_id, m_name) = am_chunk
                .lock()
                .ok()
                .map(|g| g.clone())
                .unwrap_or((None, None));
            let preview = (!message_buf.trim().is_empty()).then(|| message_buf.clone());
            let reasoning = (!reasoning_buf.trim().is_empty()).then(|| reasoning_buf.clone());
            let kind = if preview.is_some() {
                Some(super::live::LivePreviewKind::Decision)
            } else {
                Some(super::live::LivePreviewKind::Thinking)
            };
            super::live::write_workcell_progress_with_model(
                root_fb,
                task_id_fb,
                &desc.id,
                total_bytes
                    .load(std::sync::atomic::Ordering::Relaxed)
                    .max(1),
                preview,
                reasoning,
                kind,
                m_id,
                m_name,
            );
            super::live::write_workcell_execution_meta(
                root_fb,
                task_id_fb,
                &desc.id,
                Some(desc.id.clone()),
                Some("cli_acp_failover".to_owned()),
                Some(reason.to_owned()),
            );
        }
    };

    if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        let mut cfg = crate::protocol::acp::StdioAcpSessionConfig::default();
        cfg.cancel_flag = Some(std::sync::Arc::clone(&cancel_fb));
        let am_cb = std::sync::Arc::clone(&active_model);
        let run_res = rt.block_on(
            crate::protocol::acp::StdioAcpSession::run_single_turn_with_callbacks(
                desc,
                workdir_fb,
                mcp_url_fb,
                Some(lease_fb),
                None,
                None,
                &agent_prompt,
                cfg,
                |notif| {
                    if let Some(chunk) = crate::protocol::acp::extract_acp_update_chunk(notif) {
                        emit_fb_chunk(&chunk, false);
                    }
                },
                |m_id, m_name, all_models| {
                    crate::protocol::acp::cache_acp_models(desc, all_models.clone());
                    if let Ok(mut g) = am_cb.lock() {
                        g.0 = Some(m_id.to_owned());
                        g.1 = m_name.map(ToOwned::to_owned);
                    }
                    if let Ok(st) = super::store::Store::open(root_fb) {
                        update_task_effective_model(&st.db, task_id_fb, m_id, m_name);
                    }
                },
            ),
        );
        if let Err(e) = run_res {
            acp_err = Some(e);
        }
    }
    emit_fb_chunk(
        &crate::protocol::acp::AcpPreviewChunk {
            is_thought: false,
            is_tool_status: false,
            text: String::new(),
        },
        true,
    );
    unregister_workcell_cancel(task_id_fb);
    if !cancel_fb.load(std::sync::atomic::Ordering::Relaxed) {
        let final_model = active_model
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or((None, None));
        for attempt in 0..3u64 {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(120 * attempt));
            }
            let Ok(mut st) = super::store::Store::open(root_fb) else {
                continue;
            };
            if let Some(ref m_id) = final_model.0 {
                update_task_effective_model(&st.db, task_id_fb, m_id, final_model.1.as_deref());
            }
            let still_open = st
                .db
                .query_row(
                    "SELECT status FROM delegated_tasks WHERE task_id=?1",
                    params![task_id_fb],
                    |r| r.get::<_, String>(0),
                )
                .ok()
                .is_some_and(|s| matches!(s.as_str(), "queued" | "running" | "waiting_consultation"));
            if !still_open {
                break;
            }
            let clean_out = clean_output_buf.trim();
            let clean_reason = clean_reasoning_buf.trim();
            let tx_res = if let Some(ref err) = acp_err {
                if clean_out.is_empty() {
                    let msg = if clean_reason.is_empty() {
                        format!("ACP failover ({}) error: {err}", desc.id)
                    } else {
                        format!(
                            "ACP failover ({}) error: {err}\n\nPartial reasoning:\n{clean_reason}",
                            desc.id
                        )
                    };
                    st.transaction(|tx| fail_task_internal(tx, task_id_fb, &msg))
                } else {
                    let summary_text = format!(
                        "{clean_out}\n\n[ACP failover ({}) interrupted with error: {err}]",
                        desc.id
                    );
                    st.transaction(|tx| complete_task_internal(tx, task_id_fb, &summary_text, &[]))
                }
            } else if !clean_out.is_empty() {
                st.transaction(|tx| complete_task_internal(tx, task_id_fb, clean_out, &[]))
            } else if !clean_reason.is_empty() {
                st.transaction(|tx| complete_task_internal(tx, task_id_fb, clean_reason, &[]))
            } else {
                let msg = "Self-sufficient ACP failover exited without output";
                st.transaction(|tx| fail_task_internal(tx, task_id_fb, msg))
            };
            if tx_res.is_ok() {
                super::runner::notify_workspace_wakeup(root_fb);
                break;
            }
        }
    }
    super::live::remove_workcell(root_fb, task_id_fb);
}

fn execute_workcell_actuation(
    db: &Connection,
    item: &StagedWorkcellActuation,
) -> (Option<String>, &'static str, Value) {
    execute_workcell_actuation_with_store(None, Some(db), item)
}

fn append_preview_tail(buf: &mut String, delta: &str, max_chars: usize) {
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

fn push_bounded_utf8(buf: &mut String, delta: &str, max_bytes: usize) {
    if buf.len() >= max_bytes {
        return;
    }
    let remaining = max_bytes.saturating_sub(buf.len());
    let take: String = delta
        .chars()
        .scan(0usize, |acc, c| {
            *acc += c.len_utf8();
            (*acc <= remaining).then_some(c)
        })
        .collect();
    buf.push_str(&take);
}

fn execute_workcell_actuation_with_store(
    mut store_opt: Option<&mut store::Store>,
    db_opt: Option<&Connection>,
    item: &StagedWorkcellActuation,
) -> (Option<String>, &'static str, Value) {
    let root = item.workspace_root.as_path();
    let effective_workdir = item
        .working_directory
        .as_deref()
        .filter(|p| p.exists())
        .unwrap_or(root);
    let mut status = "queued";
    let mut manifest_path_out: Option<String> = None;

    let shared_mcp_config_path = root.join(".agents").join("mcp_config.json");
    let mcp_config_path = if let Some(ref url) = item.mcp_url {
        if !shared_mcp_config_path.exists() {
            crate::protocol::acp::write_workspace_agents_mcp_config(root, url, "").ok()
        } else {
            Some(shared_mcp_config_path)
        }
    } else {
        None
    };

    let workspace_files_for_web = if item.web_target.is_some() {
        std::fs::canonicalize(effective_workdir)
            .ok()
            .map(|canon| list_workspace_files_bounded(&canon, &canon, 3, 30))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let acp_bootstrap_prompt = item.web_target.map(|_| {
        crate::neural::web_handoff::format_browser_acp_bootstrap_prompt(
            &item.task_id,
            &item.actor,
            &item.surface,
            &item.effective_mode,
            item.effective_model.as_deref(),
            &workspace_files_for_web,
            &item.brief,
            item.expected_output.as_deref(),
        )
    });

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
        "working_directory": effective_workdir.display().to_string(),
        "lease_token": item.lease_token,
        "mcp_url": item.mcp_url,
        "companion_url": item.companion_url,
        "atomic_ticket_prompt": item.atomic_prompt,
        "acp_bootstrap_prompt": acp_bootstrap_prompt,
        "envelope": item.envelope,
    });
    if let Ok(path) = write_private_manifest(root, &item.task_id, &manifest_payload) {
        manifest_path_out = Some(path.display().to_string());
    }

    let launch_outcome = if let Some(target) = item.web_target {
        if target.is_gemini() {
            super::mcp_gateway::record_browser_task_activity(root);
        }
        let cdp_url_opt = if target.is_gemini() {
            detect_live_chrome_cdp_url()
        } else {
            None
        };
        let bridge_script_opt = cdp_url_opt
            .as_ref()
            .and_then(|_| resolve_browser_acp_bridge_script(root));
        if let (Some(cdp_url), Some(script_path), Some(mcp_url)) =
            (cdp_url_opt, bridge_script_opt, item.mcp_url.clone())
        {
            let normalized_cdp_mode = match item.effective_mode.trim().to_ascii_lowercase().as_str()
            {
                "planning" | "chat" => "chat",
                "notebook" | "notebooklm" => "notebook",
                "agent" => "agent",
                _ => "task",
            };
            let desc = crate::protocol::acp::AcpAgentDescriptor {
                id: "browser_acp".to_owned(),
                display_name: format!("Gemini Browser ACP ({normalized_cdp_mode})"),
                bin: "python3".to_owned(),
                args: vec![
                    script_path.display().to_string(),
                    "--cdp-url".to_owned(),
                    cdp_url.clone(),
                    "--mode".to_owned(),
                    normalized_cdp_mode.to_owned(),
                ],
                transport: crate::protocol::acp::AcpTransport::StdioAcp,
                installed: true,
                resolved_path: Some(std::path::PathBuf::from("python3")),
                custom: false,
                env_passthrough: Vec::new(),
            };
            let agent_prompt = acp_bootstrap_prompt.clone().unwrap_or_else(|| {
                crate::neural::web_handoff::format_browser_acp_bootstrap_prompt(
                    &item.task_id,
                    &item.actor,
                    &item.surface,
                    normalized_cdp_mode,
                    item.effective_model.as_deref(),
                    &workspace_files_for_web,
                    &item.brief,
                    item.expected_output.as_deref(),
                )
            });
            let root_owned = root.to_path_buf();
            let workdir_owned = effective_workdir.to_path_buf();
            let lease_owned = item.lease_token.clone();
            let task_id_owned = item.task_id.clone();
            let work_owned = item.work.clone();
            let actor_owned = item.actor.clone();
            let surface_owned = item.surface.clone();
            let mode_owned = normalized_cdp_mode.to_owned();
            let brief_owned = item.brief.clone();
            let expected_owned = item.expected_output.clone();
            let mcp_url_owned = mcp_url.clone();
            let cancel_flag = register_workcell_cancel(&item.task_id);
            let init_msg = format!(
                "ACP · Gemini Browser ({normalized_cdp_mode}) connecting via CDP ({cdp_url})…"
            );
            super::live::write_workcell_progress_with_model(
                root,
                &item.task_id,
                &item.surface,
                init_msg.len() as u64,
                Some(init_msg),
                None,
                Some(super::live::LivePreviewKind::Thinking),
                Some(format!("gemini-web-{normalized_cdp_mode}")),
                None,
            );
            super::live::write_workcell_execution_meta(
                root,
                &item.task_id,
                &item.surface,
                Some(item.surface.clone()),
                Some("chrome_cdp".to_owned()),
                None,
            );
            if let Some(st) = store_opt.as_deref_mut() {
                let _ = st.transaction(|tx| {
                    tx.execute(
                        "UPDATE delegated_tasks SET status='running', revision=revision+1, updated=?2
                         WHERE task_id=?1 AND status='queued'",
                        params![item.task_id, now()],
                    )?;
                    update_task_execution_provenance(
                        tx,
                        &item.task_id,
                        Some(&item.surface),
                        Some("chrome_cdp"),
                        None,
                    );
                    Ok(())
                });
            } else if let Some(db) = db_opt {
                let _ = db.execute(
                    "UPDATE delegated_tasks SET status='running', revision=revision+1, updated=?2
                     WHERE task_id=?1 AND status='queued'",
                    params![item.task_id, now()],
                );
                update_task_execution_provenance(
                    db,
                    &item.task_id,
                    Some(&item.surface),
                    Some("chrome_cdp"),
                    None,
                );
            }
            let thread_name = format!("browser-acp-{}", item.task_id);
            let spawn_res = std::thread::Builder::new().name(thread_name).spawn(move || {
                const MAX_CLEAN_OUTPUT_BYTES: usize = 64 * 1024;
                let mut reasoning_buf = String::new();
                let mut clean_reasoning_buf = String::new();
                let mut message_buf = String::new();
                let mut clean_output_buf = String::new();
                let mut acp_err: Option<String> = None;
                let total_bytes = std::sync::atomic::AtomicU64::new(0);
                let mut last_flush = std::time::Instant::now()
                    .checked_sub(std::time::Duration::from_secs(1))
                    .unwrap_or_else(std::time::Instant::now);

                let mut emit_cdp_chunk =
                    |chunk: &crate::protocol::acp::AcpPreviewChunk, force: bool| {
                        if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                            return;
                        }
                        if !chunk.text.is_empty() {
                            total_bytes.fetch_add(
                                chunk.text.len() as u64,
                                std::sync::atomic::Ordering::Relaxed,
                            );
                            if chunk.is_thought {
                                append_preview_tail(&mut reasoning_buf, &chunk.text, 1800);
                                push_bounded_utf8(
                                    &mut clean_reasoning_buf,
                                    &chunk.text,
                                    MAX_CLEAN_OUTPUT_BYTES,
                                );
                            } else {
                                append_preview_tail(&mut message_buf, &chunk.text, 1800);
                                if !chunk.is_tool_status {
                                    push_bounded_utf8(
                                        &mut clean_output_buf,
                                        &chunk.text,
                                        MAX_CLEAN_OUTPUT_BYTES,
                                    );
                                }
                            }
                        }
                        if force || last_flush.elapsed() >= std::time::Duration::from_millis(150) {
                            last_flush = std::time::Instant::now();
                            let prev_live = super::live::read_workcell(&root_owned, &task_id_owned);
                            let preserved_model = prev_live
                                .as_ref()
                                .and_then(|p| p.workcell_model.clone())
                                .or_else(|| Some(format!("gemini-web-{mode_owned}")));
                            let preserved_model_name = prev_live
                                .as_ref()
                                .and_then(|p| p.workcell_model_name.clone());
                            let preview =
                                (!message_buf.trim().is_empty()).then(|| message_buf.clone());
                            let reasoning =
                                (!reasoning_buf.trim().is_empty()).then(|| reasoning_buf.clone());
                            let kind = if preview.is_some() {
                                Some(super::live::LivePreviewKind::Decision)
                            } else {
                                Some(super::live::LivePreviewKind::Thinking)
                            };
                            super::live::write_workcell_progress_with_model(
                                &root_owned,
                                &task_id_owned,
                                &surface_owned,
                                total_bytes
                                    .load(std::sync::atomic::Ordering::Relaxed)
                                    .max(1),
                                preview,
                                reasoning,
                                kind,
                                preserved_model,
                                preserved_model_name,
                            );
                            super::live::write_workcell_execution_meta(
                                &root_owned,
                                &task_id_owned,
                                &surface_owned,
                                Some(surface_owned.clone()),
                                Some("chrome_cdp".to_owned()),
                                None,
                            );
                        }
                    };

                if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    let mut cfg = crate::protocol::acp::StdioAcpSessionConfig::default();
                    cfg.first_progress_timeout = std::time::Duration::from_secs(90);
                    cfg.cancel_flag = Some(std::sync::Arc::clone(&cancel_flag));
                    let run_res = rt.block_on(
                        crate::protocol::acp::StdioAcpSession::run_single_turn_with_callbacks(
                            &desc,
                            &workdir_owned,
                            &mcp_url,
                            Some(&lease_owned),
                            Some(&format!("gemini-web-{mode_owned}")),
                            None,
                            &agent_prompt,
                            cfg,
                            |notif| {
                                if let Some(chunk) =
                                    crate::protocol::acp::extract_acp_update_chunk(notif)
                                {
                                    emit_cdp_chunk(&chunk, false);
                                }
                            },
                            |m_id, m_name, _| {
                                if let Ok(st) = super::store::Store::open(&root_owned) {
                                    update_task_effective_model(
                                        &st.db,
                                        &task_id_owned,
                                        m_id,
                                        m_name,
                                    );
                                }
                            },
                        ),
                    );
                    if let Err(e) = run_res {
                        acp_err = Some(e);
                    }
                }
                emit_cdp_chunk(
                    &crate::protocol::acp::AcpPreviewChunk {
                        is_thought: false,
                        is_tool_status: false,
                        text: String::new(),
                    },
                    true,
                );
                let cdp_needs_signin = acp_err.as_deref().is_some_and(|e| {
                    let low = e.to_ascii_lowercase();
                    low.contains("sign-in required")
                        || low.contains("signin")
                        || low.contains("accounts.google.com")
                });
                let cdp_unusual_traffic = acp_err
                    .as_deref()
                    .is_some_and(super::mcp_gateway::is_browser_unusual_traffic_error);
                if cdp_unusual_traffic {
                    if let Some(ref err) = acp_err {
                        super::mcp_gateway::trigger_browser_circuit_breaker(&root_owned, 900, err);
                    }
                }
                let allow_cdp_failover = std::env::var("AI_PERSONAS_BROWSER_CLAIM_GRACE_SECS")
                    .ok()
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(60)
                    > 0;
                if (cdp_needs_signin || cdp_unusual_traffic)
                    && allow_cdp_failover
                    && clean_output_buf.trim().is_empty()
                    && !cancel_flag.load(std::sync::atomic::Ordering::Relaxed)
                {
                    if let Some(desc) = pick_honest_cli_acp_fallback() {
                        let reason = if cdp_unusual_traffic {
                            format!(
                                "ACP Chrome ({surface_owned}) triggered Google unusual-traffic/rate-limit check (circuit breaker active 900s) — failed over to {} ({})",
                                desc.display_name, desc.id
                            )
                        } else {
                            format!(
                                "ACP Chrome ({surface_owned}) redirected to Google sign-in — sign in once in the ACP Chrome window or install the extension in your signed-in Chrome; failed over to {} ({})",
                                desc.display_name, desc.id
                            )
                        };
                        run_honest_cli_acp_failover(
                            &root_owned,
                            &workdir_owned,
                            &task_id_owned,
                            &work_owned,
                            &actor_owned,
                            &surface_owned,
                            &mode_owned,
                            &brief_owned,
                            expected_owned.as_deref(),
                            &lease_owned,
                            &mcp_url_owned,
                            &desc,
                            &reason,
                            false,
                            cancel_flag,
                        );
                        return;
                    }
                }
                unregister_workcell_cancel(&task_id_owned);
                if !cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                    for attempt in 0..3u64 {
                        if attempt > 0 {
                            std::thread::sleep(std::time::Duration::from_millis(120 * attempt));
                        }
                        let Ok(mut st) = super::store::Store::open(&root_owned) else {
                            continue;
                        };
                        let still_open = st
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
                        if !still_open {
                            break;
                        }
                        let clean_out = clean_output_buf.trim();
                        let clean_reason = clean_reasoning_buf.trim();
                        let tx_res = if let Some(ref err) = acp_err {
                            if clean_out.is_empty() {
                                let msg = if clean_reason.is_empty() {
                                    format!("Browser ACP (CDP) error: {err}")
                                } else {
                                    format!("Browser ACP (CDP) error: {err}\n\nPartial reasoning:\n{clean_reason}")
                                };
                                st.transaction(|tx| fail_task_internal(tx, &task_id_owned, &msg))
                            } else {
                                let summary_text = format!(
                                    "{clean_out}\n\n[Browser ACP (CDP) interrupted with error: {err}]"
                                );
                                st.transaction(|tx| {
                                    complete_task_internal(tx, &task_id_owned, &summary_text, &[])
                                })
                            }
                        } else if !clean_out.is_empty() {
                            st.transaction(|tx| {
                                complete_task_internal(tx, &task_id_owned, clean_out, &[])
                            })
                        } else if !clean_reason.is_empty() {
                            st.transaction(|tx| {
                                complete_task_internal(tx, &task_id_owned, clean_reason, &[])
                            })
                        } else {
                            let msg = "Browser ACP bridge exited without output";
                            st.transaction(|tx| fail_task_internal(tx, &task_id_owned, msg))
                        };
                        if tx_res.is_ok() {
                            super::runner::notify_workspace_wakeup(&root_owned);
                            break;
                        }
                    }
                }
                super::live::remove_workcell(&root_owned, &task_id_owned);
            });
            match spawn_res {
                Ok(_) => {
                    status = "running";
                    json!({
                        "state": "browser_acp_cdp_spawned",
                        "target": target.surface_key(),
                        "mode": normalized_cdp_mode,
                        "cdp_url": cdp_url,
                        "execution_surface": item.surface,
                        "execution_transport": "chrome_cdp",
                    })
                }
                Err(e) => {
                    unregister_workcell_cancel(&item.task_id);
                    super::live::remove_workcell(root, &item.task_id);
                    json!({
                        "state": "web_surface_launch_failed",
                        "target": target.surface_key(),
                        "error": e.to_string(),
                    })
                }
            }
        } else {
            let gateway_port = item
                .mcp_url
                .as_deref()
                .and_then(|u| reqwest::Url::parse(u).ok())
                .and_then(|u| u.port());
            let bridge_live = target.is_gemini()
                && super::mcp_gateway::check_browser_bridge_connected(
                    root,
                    item.mcp_url.as_deref(),
                );
            let grace_secs: u64 = std::env::var("AI_PERSONAS_BROWSER_CLAIM_GRACE_SECS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(60);
            let spawn_browser_watchdog = |bridge_started_live: bool| {
                if grace_secs == 0 {
                    return;
                }
                let Some(mcp_url_fb) = item.mcp_url.clone() else {
                    return;
                };
                let root_fb = root.to_path_buf();
                let workdir_fb = effective_workdir.to_path_buf();
                let task_id_fb = item.task_id.clone();
                let work_fb = item.work.clone();
                let actor_fb = item.actor.clone();
                let surface_fb = item.surface.clone();
                let mode_fb = item.effective_mode.clone();
                let brief_fb = item.brief.clone();
                let expected_fb = item.expected_output.clone();
                let lease_fb = item.lease_token.clone();
                let cancel_fb = register_workcell_cancel(&item.task_id);
                let _ = std::thread::Builder::new()
                    .name(format!("browser-watchdog-{}", item.task_id))
                    .spawn(move || {
                        let clamped_grace = grace_secs.clamp(3, 300);
                        let started = std::time::Instant::now();
                        let mut deadline =
                            started + std::time::Duration::from_secs(clamped_grace);
                        let max_extended_deadline = started
                            + std::time::Duration::from_secs(
                                (clamped_grace * 3).max(180).min(600),
                            );
                        let mut bridge_seen_live = bridge_started_live;
                        let mut cb_tripped_reason: Option<String> = None;
                        while std::time::Instant::now() < deadline {
                            if cancel_fb.load(std::sync::atomic::Ordering::Relaxed) {
                                unregister_workcell_cancel(&task_id_fb);
                                return;
                            }
                            let still_queued = super::store::Store::open(&root_fb)
                                .ok()
                                .and_then(|st| {
                                    st.db
                                        .query_row(
                                            "SELECT status FROM delegated_tasks WHERE task_id=?1",
                                            params![task_id_fb],
                                            |r| r.get::<_, String>(0),
                                        )
                                        .ok()
                                })
                                .is_some_and(|s| s == "queued");
                            if !still_queued {
                                unregister_workcell_cancel(&task_id_fb);
                                return;
                            }
                            if let Some((_, reason)) =
                                super::mcp_gateway::browser_circuit_breaker_state(&root_fb)
                            {
                                cb_tripped_reason = Some(reason);
                                break;
                            }
                            if super::mcp_gateway::check_browser_bridge_connected(
                                &root_fb,
                                Some(mcp_url_fb.as_str()),
                            ) {
                                if !bridge_seen_live {
                                    bridge_seen_live = true;
                                    let live_msg = format!(
                                        "ACP · Chrome extension connected for {surface_fb} ({mode_fb}) — waiting for browser claim…"
                                    );
                                    super::live::write_workcell_progress_with_model(
                                        &root_fb,
                                        &task_id_fb,
                                        &surface_fb,
                                        live_msg.len() as u64,
                                        Some(live_msg),
                                        None,
                                        Some(super::live::LivePreviewKind::Thinking),
                                        None,
                                        None,
                                    );
                                }
                                let extended = (std::time::Instant::now()
                                    + std::time::Duration::from_secs(30))
                                .min(max_extended_deadline);
                                if extended > deadline {
                                    deadline = extended;
                                }
                            }
                            std::thread::sleep(std::time::Duration::from_millis(500));
                        }
                        if cancel_fb.load(std::sync::atomic::Ordering::Relaxed) {
                            unregister_workcell_cancel(&task_id_fb);
                            return;
                        }
                        let Some(desc) = pick_honest_cli_acp_fallback() else {
                            if let Some(cb_reason) = cb_tripped_reason {
                                if let Ok(mut st) = super::store::Store::open(&root_fb) {
                                    let msg = format!(
                                        "Gemini Browser ACP paused by circuit breaker before claim: {cb_reason}"
                                    );
                                    if st
                                        .transaction(|tx| {
                                            fail_task_internal(tx, &task_id_fb, &msg)
                                        })
                                        .is_ok()
                                    {
                                        super::runner::notify_workspace_wakeup(&root_fb);
                                    }
                                }
                                super::live::remove_workcell(&root_fb, &task_id_fb);
                            }
                            unregister_workcell_cancel(&task_id_fb);
                            return;
                        };
                        let reason = if let Some(cb_reason) = cb_tripped_reason {
                            format!(
                                "Chrome browser ({surface_fb}) paused by circuit breaker ({cb_reason}) — failed over to {} ({})",
                                desc.display_name, desc.id
                            )
                        } else {
                            format!(
                                "Chrome browser ({surface_fb}) unclaimed after {grace_secs}s — failed over to {} ({})",
                                desc.display_name, desc.id
                            )
                        };
                        run_honest_cli_acp_failover(
                            &root_fb,
                            &workdir_fb,
                            &task_id_fb,
                            &work_fb,
                            &actor_fb,
                            &surface_fb,
                            &mode_fb,
                            &brief_fb,
                            expected_fb.as_deref(),
                            &lease_fb,
                            &mcp_url_fb,
                            &desc,
                            &reason,
                            true,
                            cancel_fb,
                        );
                    });
            };

            if bridge_live {
                // CRITICAL SINGLE-TAB FIX: The Chrome extension is already connected to the
                // gateway — skip spawning a new OS browser tab (`xdg-open` / `google-chrome`)
                // so `background.js` picks up this queued task on its next heartbeat/poll and
                // reuses its dedicated Gemini ACP tab in-place.
                let preview = format!(
                    "ACP · Gemini Browser ({}) queued for connected Chrome extension (reusing tab)…",
                    item.effective_mode
                );
                super::live::write_workcell_progress_with_model(
                    root,
                    &item.task_id,
                    &item.surface,
                    preview.len() as u64,
                    Some(preview),
                    None,
                    Some(super::live::LivePreviewKind::Thinking),
                    item.effective_model.clone(),
                    None,
                );
                spawn_browser_watchdog(true);
                json!({
                    "state": "browser_acp_queued_for_extension",
                    "target": target.surface_key(),
                    "mode": item.effective_mode,
                    "model": item.effective_model,
                    "bridge_connected": true,
                    "reusing_extension_tab": true,
                    "self_sufficient_failover_secs": grace_secs,
                    "companion_url": item.companion_url,
                })
            } else {
                let launch_url = target.build_acp_launch_url(
                    Some(&item.task_id),
                    Some(&item.effective_mode),
                    gateway_port,
                    item.effective_model.as_deref(),
                );
                match crate::neural::web_handoff::warm_or_launch_surface_for_task(
                    target,
                    &item.task_id,
                    &item.effective_mode,
                    gateway_port,
                    item.effective_model.as_deref(),
                    item.companion_url.as_deref(),
                ) {
                    Ok(browser) => {
                        let target_hint = item
                            .companion_url
                            .as_deref()
                            .unwrap_or(launch_url.as_str());
                        let preview = format!(
                            "Gemini Browser ({}) opened — connect Chrome ACP Extension or use companion ({})",
                            item.effective_mode, target_hint
                        );
                        super::live::write_workcell_progress_with_model(
                            root,
                            &item.task_id,
                            &item.surface,
                            preview.len() as u64,
                            Some(preview),
                            None,
                            Some(super::live::LivePreviewKind::Thinking),
                            item.effective_model.clone(),
                            None,
                        );
                        spawn_browser_watchdog(false);
                        json!({
                            "state": "web_surface_launched",
                            "target": target.surface_key(),
                            "mode": item.effective_mode,
                            "model": item.effective_model,
                            "launch_url": launch_url,
                            "bridge_connected": false,
                            "reusing_extension_tab": false,
                            "self_sufficient_failover_secs": grace_secs,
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
            }
        }
    } else if let Some(agent_id) = item.acp_id.as_deref() {
        let installed_desc = crate::protocol::acp::scan_installed_acp_agents()
            .into_iter()
            .find(|d| {
                d.id.eq_ignore_ascii_case(agent_id)
                    && d.installed
                    && (!d.custom || d.transport == crate::protocol::acp::AcpTransport::StdioAcp)
            });
        match (installed_desc, item.mcp_url.clone(), mcp_config_path) {
            (Some(desc), Some(url), Some(cfg_path)) => {
                let workspace_files = std::fs::canonicalize(effective_workdir)
                    .ok()
                    .map(|canon| list_workspace_files_bounded(&canon, &canon, 3, 40))
                    .unwrap_or_default();
                let agent_prompt = format_acp_execution_prompt(
                    &item.task_id,
                    &item.actor,
                    &item.effective_mode,
                    item.effective_model.as_deref(),
                    effective_workdir,
                    &workspace_files,
                    &item.brief,
                    item.expected_output.as_deref(),
                );
                let root_owned = root.to_path_buf();
                let workdir_owned = effective_workdir.to_path_buf();
                let lease_owned = item.lease_token.clone();
                let model_owned = item.effective_model.clone();
                let task_id_owned = item.task_id.clone();
                let surface_owned = item.surface.clone();
                let cancel_flag = register_workcell_cancel(&item.task_id);
                let direct_transport = if desc.transport
                    == crate::protocol::acp::AcpTransport::ClaudeHeadless
                {
                    "claude_headless"
                } else {
                    "stdio_acp"
                };
                let init_msg = format!("ACP ({agent_id}) starting delegated session…");
                super::live::write_workcell_progress_with_model(
                    root,
                    &item.task_id,
                    &item.surface,
                    init_msg.len() as u64,
                    Some(init_msg),
                    None,
                    Some(super::live::LivePreviewKind::Thinking),
                    item.effective_model.clone(),
                    None,
                );
                super::live::write_workcell_execution_meta(
                    root,
                    &item.task_id,
                    &item.surface,
                    Some(agent_id.to_owned()),
                    Some(direct_transport.to_owned()),
                    None,
                );
                // Mark running BEFORE spawning the thread so fast MCP completions cannot be overwritten.
                if let Some(st) = store_opt.as_deref_mut() {
                    let _ = st.transaction(|tx| {
                        tx.execute(
                            "UPDATE delegated_tasks SET status='running', revision=revision+1, updated=?2
                             WHERE task_id=?1 AND status='queued'",
                            params![item.task_id, now()],
                        )?;
                        update_task_execution_provenance(
                            tx,
                            &item.task_id,
                            Some(agent_id),
                            Some(direct_transport),
                            None,
                        );
                        Ok(())
                    });
                } else if let Some(db) = db_opt {
                    let _ = db.execute(
                        "UPDATE delegated_tasks SET status='running', revision=revision+1, updated=?2
                         WHERE task_id=?1 AND status='queued'",
                        params![item.task_id, now()],
                    );
                    update_task_execution_provenance(
                        db,
                        &item.task_id,
                        Some(agent_id),
                        Some(direct_transport),
                        None,
                    );
                }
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

                        const MAX_CLEAN_OUTPUT_BYTES: usize = 64 * 1024;
                        let total_bytes = std::sync::atomic::AtomicU64::new(0);
                        let mut reasoning_buf = String::new();
                        let mut clean_reasoning_buf = String::new();
                        let mut message_buf = String::new();
                        let mut clean_output_buf = String::new();
                        let active_model_state = std::sync::Arc::new(std::sync::Mutex::new((
                            model_owned.clone(),
                            None::<String>,
                        )));
                        let mut last_flush = std::time::Instant::now()
                            .checked_sub(std::time::Duration::from_secs(1))
                            .unwrap_or_else(std::time::Instant::now);

                        let model_state_for_chunk = std::sync::Arc::clone(&active_model_state);
                        let mut emit_chunk =
                            |chunk: &crate::protocol::acp::AcpPreviewChunk, force: bool| {
                                if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                                    return;
                                }
                                if !chunk.text.is_empty() {
                                    total_bytes.fetch_add(
                                        chunk.text.len() as u64,
                                        std::sync::atomic::Ordering::Relaxed,
                                    );
                                    if chunk.is_thought {
                                        append_tail(&mut reasoning_buf, &chunk.text, 1800);
                                        if clean_reasoning_buf.len() < MAX_CLEAN_OUTPUT_BYTES {
                                            let remaining = MAX_CLEAN_OUTPUT_BYTES
                                                .saturating_sub(clean_reasoning_buf.len());
                                            let take: String = chunk
                                                .text
                                                .chars()
                                                .scan(0usize, |acc, c| {
                                                    *acc += c.len_utf8();
                                                    (*acc <= remaining).then_some(c)
                                                })
                                                .collect();
                                            clean_reasoning_buf.push_str(&take);
                                        }
                                    } else {
                                        append_tail(&mut message_buf, &chunk.text, 1800);
                                        if !chunk.is_tool_status
                                            && clean_output_buf.len() < MAX_CLEAN_OUTPUT_BYTES
                                        {
                                            let remaining = MAX_CLEAN_OUTPUT_BYTES
                                                .saturating_sub(clean_output_buf.len());
                                            let take: String = chunk
                                                .text
                                                .chars()
                                                .scan(0usize, |acc, c| {
                                                    *acc += c.len_utf8();
                                                    (*acc <= remaining).then_some(c)
                                                })
                                                .collect();
                                            clean_output_buf.push_str(&take);
                                        }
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
                                    let (m_id, m_name) = model_state_for_chunk
                                        .lock()
                                        .ok()
                                        .map(|g| g.clone())
                                        .unwrap_or((None, None));
                                    super::live::write_workcell_progress_with_model(
                                        &root_owned,
                                        &task_id_owned,
                                        &surface_owned,
                                        total_bytes.load(std::sync::atomic::Ordering::Relaxed).max(1),
                                        preview,
                                        reasoning,
                                        kind,
                                        m_id,
                                        m_name,
                                    );
                                }
                            };

                        let record_active_model = |model_id: &str, model_name: Option<&str>| {
                            let clean_id = model_id.trim();
                            if clean_id.is_empty() {
                                return;
                            }
                            let clean_name = model_name
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(ToOwned::to_owned);
                            let changed = if let Ok(mut guard) = active_model_state.lock() {
                                let diff = guard.0.as_deref() != Some(clean_id)
                                    || (clean_name.is_some() && guard.1 != clean_name);
                                guard.0 = Some(clean_id.to_owned());
                                if clean_name.is_some() {
                                    guard.1 = clean_name.clone();
                                }
                                diff
                            } else {
                                true
                            };
                            if changed {
                                if let Ok(st) = super::store::Store::open(&root_owned) {
                                    update_task_effective_model(
                                        &st.db,
                                        &task_id_owned,
                                        clean_id,
                                        clean_name.as_deref(),
                                    );
                                }
                                let (m_id, m_name) = active_model_state
                                    .lock()
                                    .ok()
                                    .map(|g| g.clone())
                                    .unwrap_or((Some(clean_id.to_owned()), clean_name));
                                super::live::write_workcell_progress_with_model(
                                    &root_owned,
                                    &task_id_owned,
                                    &surface_owned,
                                    total_bytes.load(std::sync::atomic::Ordering::Relaxed).max(1),
                                    None,
                                    None,
                                    Some(super::live::LivePreviewKind::Thinking),
                                    m_id,
                                    m_name,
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
                                &workdir_owned,
                                &effective_cfg_path,
                                &agent_prompt,
                            );
                            if let Some(ref m) = model_owned {
                                cmd.args(["--model", m]);
                            }
                            match cmd.spawn() {
                                Ok(mut child) => {
                                    let stderr_tail =
                                        std::sync::Arc::new(std::sync::Mutex::new(String::new()));
                                    let stderr_handle = child.stderr.take().map(|stderr| {
                                        let tail = std::sync::Arc::clone(&stderr_tail);
                                        std::thread::spawn(move || {
                                            use std::io::Read;
                                            let mut buf = Vec::new();
                                            let _ = stderr.take(8192).read_to_end(&mut buf);
                                            if let Ok(mut g) = tail.lock() {
                                                *g = String::from_utf8_lossy(&buf)
                                                    .trim()
                                                    .to_owned();
                                            }
                                        })
                                    });
                                    let mut raw_ndjson = String::new();
                                    if let Some(stdout) = child.stdout.take() {
                                        use std::io::BufRead;
                                        let reader = std::io::BufReader::new(stdout);
                                        for line in
                                            reader.lines().map_while(std::result::Result::ok)
                                        {
                                            if cancel_flag
                                                .load(std::sync::atomic::Ordering::Relaxed)
                                            {
                                                crate::platform::kill_process_tree(&mut child);
                                                acp_err = Some(
                                                    "Claude workcell cancelled".to_owned(),
                                                );
                                                break;
                                            }
                                            if raw_ndjson.len() < 128 * 1024 {
                                                raw_ndjson.push_str(&line);
                                                raw_ndjson.push('\n');
                                            }
                                            if let Ok(val) = serde_json::from_str::<Value>(&line) {
                                                if let Some(m) =
                                                    crate::protocol::acp::extract_claude_stream_model(
                                                        &val,
                                                    )
                                                {
                                                    record_active_model(&m, None);
                                                }
                                                if let Some(chunk) =
                                                    crate::protocol::acp::extract_claude_stream_chunk(
                                                        &val,
                                                    )
                                                {
                                                    emit_chunk(&chunk, false);
                                                }
                                            }
                                        }
                                    }
                                    let exit_status = child.wait().ok();
                                    if let Some(h) = stderr_handle {
                                        let _ = h.join();
                                    }
                                    let report =
                                        crate::protocol::acp::parse_claude_stream_json(&raw_ndjson);
                                    if let Some(ref rm) = report.resolved_model {
                                        record_active_model(rm, None);
                                    }
                                    if report.is_error || !report.mcp_server_errors.is_empty() {
                                        let err_detail = if !report.mcp_server_errors.is_empty() {
                                            report.mcp_server_errors.join("; ")
                                        } else {
                                            report
                                                .final_result
                                                .unwrap_or_else(|| "Claude returned is_error=true".to_owned())
                                        };
                                        acp_err = Some(err_detail);
                                    } else if let Some(st) = exit_status {
                                        if !st.success() && acp_err.is_none() {
                                            let serr = stderr_tail
                                                .lock()
                                                .ok()
                                                .map(|s| s.clone())
                                                .unwrap_or_default();
                                            acp_err = Some(if serr.is_empty() {
                                                format!("claude exited with status {st}")
                                            } else {
                                                format!("claude exited with status {st}: {serr}")
                                            });
                                        }
                                    }
                                }
                                Err(e) => acp_err = Some(e.to_string()),
                            }
                        } else if desc.transport
                            == crate::protocol::acp::AcpTransport::CodexAppServer
                        {
                            acp_err = Some(
                                "codex-acp is not installed (installed `codex app-server` uses Codex JSON-RPC rather than ACP); install `codex-acp` or dispatch `antigravity` / `gemini_cli` / `claude` / `opencode` / `gemini_web_tasks`."
                                    .to_owned(),
                            );
                        } else {
                            match tokio::runtime::Builder::new_current_thread()
                                .enable_all()
                                .build()
                            {
                                Ok(rt) => {
                                    let mut cfg =
                                        crate::protocol::acp::StdioAcpSessionConfig::default();
                                    cfg.cancel_flag = Some(std::sync::Arc::clone(&cancel_flag));
                                    let run_res = rt.block_on(
                                        crate::protocol::acp::StdioAcpSession::run_single_turn_with_callbacks(
                                            &desc,
                                            &workdir_owned,
                                            &url,
                                            Some(&lease_owned),
                                            model_owned.as_deref(),
                                            None,
                                            &agent_prompt,
                                            cfg,
                                            |notif| {
                                                if let Some(chunk) =
                                                    crate::protocol::acp::extract_acp_update_chunk(
                                                        notif,
                                                    )
                                                {
                                                    emit_chunk(&chunk, false);
                                                }
                                            },
                                            |model_id, model_name, all_models| {
                                                crate::protocol::acp::cache_acp_models(
                                                    &desc,
                                                    all_models.clone(),
                                                );
                                                record_active_model(model_id, model_name);
                                            },
                                        ),
                                    );
                                    if let Err(e) = run_res {
                                        acp_err = Some(e);
                                    }
                                }
                                Err(e) => {
                                    acp_err = Some(format!(
                                        "failed to create tokio runtime for ACP workcell: {e}"
                                    ));
                                }
                            }
                        }

                        emit_chunk(
                            &crate::protocol::acp::AcpPreviewChunk {
                                is_thought: false,
                                is_tool_status: false,
                                text: String::new(),
                            },
                            true,
                        );
                        unregister_workcell_cancel(&task_id_owned);

                        if !cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                            let final_model = active_model_state
                                .lock()
                                .ok()
                                .map(|g| g.clone())
                                .unwrap_or((None, None));
                            for attempt in 0..3u64 {
                                if attempt > 0 {
                                    std::thread::sleep(std::time::Duration::from_millis(
                                        120 * attempt,
                                    ));
                                }
                                let Ok(mut st) = super::store::Store::open(&root_owned) else {
                                    continue;
                                };
                                if let Some(ref m_id) = final_model.0 {
                                    update_task_effective_model(
                                        &st.db,
                                        &task_id_owned,
                                        m_id,
                                        final_model.1.as_deref(),
                                    );
                                }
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
                                if !still_open {
                                    break;
                                }
                                let clean_out = clean_output_buf.trim();
                                let clean_reason = clean_reasoning_buf.trim();
                                let tx_res = if let Some(ref err) = acp_err {
                                    if clean_out.is_empty() {
                                        let msg = if clean_reason.is_empty() {
                                            format!("ACP workcell error: {err}")
                                        } else {
                                            format!("ACP workcell error: {err}\n\nPartial reasoning:\n{clean_reason}")
                                        };
                                        st.transaction(|tx| {
                                            fail_task_internal(tx, &task_id_owned, &msg)
                                        })
                                    } else {
                                        let summary_text = format!(
                                            "{clean_out}\n\n[ACP workcell interrupted with error: {err}]"
                                        );
                                        st.transaction(|tx| {
                                            complete_task_internal(
                                                tx,
                                                &task_id_owned,
                                                &summary_text,
                                                &[],
                                            )
                                        })
                                    }
                                } else if !clean_out.is_empty() {
                                    st.transaction(|tx| {
                                        complete_task_internal(
                                            tx,
                                            &task_id_owned,
                                            clean_out,
                                            &[],
                                        )
                                    })
                                } else if !clean_reason.is_empty() {
                                    st.transaction(|tx| {
                                        complete_task_internal(
                                            tx,
                                            &task_id_owned,
                                            clean_reason,
                                            &[],
                                        )
                                    })
                                } else {
                                    let msg = "ACP workcell exited without returning output or calling personas_complete_task.";
                                    st.transaction(|tx| {
                                        fail_task_internal(tx, &task_id_owned, msg)
                                    })
                                };
                                if tx_res.is_ok() {
                                    super::runner::notify_workspace_wakeup(&root_owned);
                                    break;
                                }
                            }
                        }
                        super::live::remove_workcell(&root_owned, &task_id_owned);
                    });
                match spawn_res {
                    Ok(_) => {
                        status = "running";
                        json!({
                            "state": "acp_spawned",
                            "agent": agent_id,
                            "mode": item.effective_mode,
                            "model": item.effective_model,
                            "working_directory": effective_workdir.display().to_string(),
                        })
                    }
                    Err(e) => {
                        unregister_workcell_cancel(&item.task_id);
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
    let working_dir = store::head(db, "config", "runtime")
        .ok()
        .flatten()
        .and_then(|c| c.body["working_directory"].as_str().map(std::path::PathBuf::from));
    dispatch_task_conn_with_root_and_workdir_deferred(
        db,
        work,
        actor,
        invocation,
        input,
        workspace_root,
        working_dir.as_deref(),
        defer_until_commit,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn dispatch_task_conn_with_root_and_workdir_deferred(
    db: &Connection,
    work: &str,
    actor: &str,
    invocation: &str,
    input: &WorkcellDispatchInput,
    workspace_root: Option<&std::path::Path>,
    working_directory: Option<&std::path::Path>,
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
        .or(acp_id.as_deref())
        .unwrap_or(surface_lower.as_str());
    if let Ok(reg) = crate::fabric::FabricRegistry::open_default() {
        let disabled = reg.is_surface_explicitly_disabled(canonical_surface)
            || (matches!(
                canonical_surface,
                "gemini_web_chat" | "gemini_web_notebook" | "gemini_web_agent"
            ) && reg.is_surface_explicitly_disabled("gemini_web_tasks"));
        if disabled {
            return Err(failure(format!(
                "delegated workcell surface '{}' is currently unselected in Studio Connection settings; proceed directly or use an enabled surface",
                input.surface
            )));
        }
    }
    // Commit-time circuit-breaker, bounded global browser concurrency, and inter-task cooldown
    // guards for Gemini Browser ACP surfaces so personas maximize parallel throughput across ALL
    // healthy lanes without tripping Google unusual-traffic / rate-limit gates.
    if is_gemini_browser_surface(canonical_surface) || is_gemini_browser_surface(&input.surface) {
        let guard_root = workspace_root
            .map(std::path::Path::to_path_buf)
            .or_else(|| workspace_root_from_conn(db));

        // 1. Circuit Breaker Check
        if let Some(ref root_dir) = guard_root {
            if let Some((until, reason)) =
                super::mcp_gateway::browser_circuit_breaker_state(root_dir)
            {
                let remaining = until.saturating_sub(ts).max(1);
                return Err(failure(format!(
                    "Gemini Browser ACP is paused in cooldown ({remaining}s left) due to: {reason}. Do not retry browser surfaces yet — use direct workspace tools, Local LLM/Colab, or installed CLI ACP (antigravity, gemini_cli, opencode)."
                )));
            }
        }

        // 2. Global Bounded Browser Concurrency (AI_PERSONAS_BROWSER_MAX_CONCURRENCY, default 1, clamped 1..=3)
        let has_exec_cols = store::Store::delegated_tasks_has_execution_columns(db);
        let active_sql = if has_exec_cols {
            "SELECT task_id, work, actor, surface FROM delegated_tasks
             WHERE status IN ('queued','running','waiting_consultation')
               AND lease_expires_at >= ?1
               AND COALESCE(execution_transport, '') != 'cli_acp_failover'
             ORDER BY created ASC"
        } else {
            "SELECT task_id, work, actor, surface FROM delegated_tasks
             WHERE status IN ('queued','running','waiting_consultation')
               AND lease_expires_at >= ?1
             ORDER BY created ASC"
        };
        let mut occ_stmt = db.prepare(active_sql)?;
        let active_rows: Vec<(String, String, String, String)> = occ_stmt
            .query_map(params![ts], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let active_gemini_rows: Vec<(String, String, String, String)> = active_rows
            .into_iter()
            .filter(|(_, _, _, surf)| is_gemini_browser_surface(surf))
            .collect();

        let max_conc = super::mcp_gateway::browser_max_concurrency();
        if active_gemini_rows.len() >= max_conc {
            let holders = active_gemini_rows
                .iter()
                .map(|(tid, _, _, surf)| format!("{tid} on {surf}"))
                .collect::<Vec<_>>()
                .join(", ");
            let slot_label = if max_conc == 1 {
                "single reusable tab"
            } else {
                "bounded reusable tab pool"
            };
            return Err(failure(format!(
                "Gemini Browser ACP runs at most {max_conc} browser session at a time ({slot_label}; currently active: {holders}) to prevent unusual-traffic triggers. Maximize parallel throughput with direct workspace tools or an installed CLI ACP surface (antigravity, gemini_cli, opencode) instead."
            )));
        }

        for (active_tid, active_work, active_actor, active_raw_surface) in &active_gemini_rows {
            if active_work.as_str() == work {
                let active_canon =
                    resolve_web_surface(&active_raw_surface.trim().to_ascii_lowercase())
                        .map(|t| t.surface_key())
                        .unwrap_or(active_raw_surface.as_str());
                if active_canon == canonical_surface {
                    return Err(failure(format!(
                        "browser workcell surface '{}' is already occupied in this activity by active task '{}' (actor: '{}', surface: '{}'); wait for it to finish, check workcell.status, or maximize parallel throughput with a different browser mode or CLI ACP workcell",
                        canonical_surface, active_tid, active_actor, active_raw_surface
                    )));
                }
            }
        }

        // 3. Inter-Task Cooldown & Concurrent Slot Launch Spacing
        if let Some(ref root_dir) = guard_root {
            let cooldown_secs = browser_inter_task_cooldown_secs();
            if active_gemini_rows.is_empty() {
                let rem =
                    super::mcp_gateway::browser_cooldown_remaining_secs(root_dir, cooldown_secs);
                if rem > 0 {
                    return Err(failure(format!(
                        "Gemini Browser ACP inter-task cooldown active ({rem}s remaining) to avoid unusual-traffic triggers. Use direct workspace tools or an installed CLI ACP surface (antigravity, gemini_cli, opencode), or retry after cooldown."
                    )));
                }
            } else if max_conc > 1 && cooldown_secs > 0 {
                let min_launch_spacing_secs = cooldown_secs.min(8);
                let rem = super::mcp_gateway::browser_cooldown_remaining_secs(
                    root_dir,
                    min_launch_spacing_secs,
                );
                if rem > 0 {
                    return Err(failure(format!(
                        "Gemini Browser ACP launch spacing active ({rem}s remaining between concurrent tabs) to avoid unusual-traffic triggers. Use direct workspace tools or an installed CLI ACP surface, or retry in a few seconds."
                    )));
                }
            }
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
        .map(ToOwned::to_owned)
        .or_else(|| {
            crate::fabric::FabricRegistry::open_default()
                .ok()
                .and_then(|reg| reg.preferred_surface_model(canonical_surface))
        });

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
            let trimmed_base = u.trim_end_matches('/').trim_end_matches("/mcp");
            companion_url_out = Some(format!("{trimmed_base}/workcell/{task_id}"));
        }
        let staged = StagedWorkcellActuation {
            invocation: invocation.to_owned(),
            workspace_root: root.to_path_buf(),
            working_directory: working_directory.map(std::path::Path::to_path_buf),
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
    answer_consultation_conn_inner(db, None, None, consultation_id, answer_invocation, reply)
}

pub fn answer_consultation_conn_scoped(
    db: &Connection,
    work: &str,
    actor: &str,
    consultation_id: &str,
    answer_invocation: &str,
    reply: &str,
) -> Result<Value> {
    answer_consultation_conn_inner(
        db,
        Some(work),
        Some(actor),
        consultation_id,
        answer_invocation,
        reply,
    )
}

fn answer_consultation_conn_inner(
    db: &Connection,
    expected_work: Option<&str>,
    expected_actor: Option<&str>,
    consultation_id: &str,
    answer_invocation: &str,
    reply: &str,
) -> Result<Value> {
    let ts = now();
    let row: Option<(String, String, String, String, i64)> = db
        .query_row(
            "SELECT task_id, work, target_actor, status, expires_at
             FROM delegated_consultations WHERE consultation_id=?1",
            params![consultation_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((task_id, cons_work, target_actor, status, expires_at)) = row else {
        return Err(failure(format!("unknown delegated consultation '{consultation_id}'")));
    };
    if let Some(w) = expected_work {
        if cons_work != w {
            return Err(failure(format!(
                "consultation '{consultation_id}' does not belong to this activity"
            )));
        }
    }
    if let Some(a) = expected_actor {
        if target_actor != a {
            return Err(failure(format!(
                "consultation '{consultation_id}' is addressed to '{target_actor}', not '{a}'"
            )));
        }
    }
    if status != "pending" {
        return Err(failure(format!("consultation '{consultation_id}' is already '{status}'")));
    }
    if ts > expires_at {
        return Err(failure(format!(
            "consultation '{consultation_id}' has expired"
        )));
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

    let has_model_cols = store::Store::delegated_tasks_has_model_columns(db);
    let has_exec_cols = store::Store::delegated_tasks_has_execution_columns(db);
    let mut tasks = Vec::new();
    let model_cols = if has_model_cols {
        "effective_model, effective_model_name"
    } else {
        "NULL, NULL"
    };
    let exec_cols = if has_exec_cols {
        "execution_surface, execution_transport, failover_reason"
    } else {
        "NULL, NULL, NULL"
    };
    let sql_tasks = if work_filter.is_some() {
        format!(
            "SELECT task_id, work, actor, invocation, surface, status, brief_digest, result_digest, lease_expires_at, revision, created, updated, {model_cols}, {exec_cols} FROM delegated_tasks WHERE work=?1 ORDER BY updated DESC, task_id ASC"
        )
    } else {
        format!(
            "SELECT task_id, work, actor, invocation, surface, status, brief_digest, result_digest, lease_expires_at, revision, created, updated, {model_cols}, {exec_cols} FROM delegated_tasks ORDER BY updated DESC, task_id ASC"
        )
    };
    let mut stmt = db.prepare(&sql_tasks)?;
    type TaskRow = (
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        i64,
        i64,
        i64,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let map_task = |r: &rusqlite::Row<'_>| -> rusqlite::Result<TaskRow> {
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
            r.get(9)?,
            r.get(10)?,
            r.get(11)?,
            r.get(12)?,
            r.get(13)?,
            r.get(14)?,
            r.get(15)?,
            r.get(16)?,
        ))
    };
    let rows: Vec<_> = if let Some(w) = work_filter {
        stmt.query_map(params![w], map_task)?.collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        stmt.query_map([], map_task)?.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (
        tid,
        w,
        actor,
        inv,
        surf,
        st,
        bd,
        rd,
        exp,
        rev,
        cr,
        up,
        eff_model,
        eff_model_name,
        exec_surface,
        exec_transport,
        failover_reason,
    ) in rows
    {
        let brief_obj = load_json_object(db, &bd);
        let res_obj = rd.as_deref().and_then(|d| load_json_object(db, d));
        let requested_model = brief_obj
            .as_ref()
            .and_then(|v| v.get("model").and_then(Value::as_str))
            .map(str::to_owned);
        let resolved_model = eff_model
            .clone()
            .or_else(|| {
                res_obj
                    .as_ref()
                    .and_then(|v| v.get("effective_model").and_then(Value::as_str))
                    .map(str::to_owned)
            })
            .or_else(|| requested_model.clone());
        let resolved_model_name = eff_model_name.clone().or_else(|| {
            res_obj
                .as_ref()
                .and_then(|v| v.get("effective_model_name").and_then(Value::as_str))
                .map(str::to_owned)
        });
        let resolved_exec_surface = exec_surface.clone().or_else(|| {
            res_obj
                .as_ref()
                .and_then(|v| v.get("execution_surface").and_then(Value::as_str))
                .map(str::to_owned)
        });
        let resolved_exec_transport = exec_transport.clone().or_else(|| {
            res_obj
                .as_ref()
                .and_then(|v| v.get("execution_transport").and_then(Value::as_str))
                .map(str::to_owned)
        });
        let resolved_failover_reason = failover_reason.clone().or_else(|| {
            res_obj
                .as_ref()
                .and_then(|v| v.get("failover_reason").and_then(Value::as_str))
                .map(str::to_owned)
        });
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
            "execution_surface": resolved_exec_surface,
            "execution_transport": resolved_exec_transport,
            "failover_reason": resolved_failover_reason,
            "mode": brief_obj.as_ref().and_then(|v| v.get("mode")).cloned(),
            "requested_model": requested_model,
            "effective_model": resolved_model,
            "effective_model_name": resolved_model_name,
            "model": resolved_model,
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

#[cfg(test)]
mod custom_acp_surface_tests {
    use super::*;

    #[test]
    fn resolves_builtin_and_custom_stdio_acp_surfaces() {
        let mut custom_stdio = crate::protocol::acp::AcpAgentDescriptor::custom(
            "goose_acp",
            "Goose ACP",
            "goose",
            vec!["acp".to_owned()],
            crate::protocol::acp::AcpTransport::StdioAcp,
        );
        custom_stdio.installed = true;
        let mut custom_non_stdio = crate::protocol::acp::AcpAgentDescriptor::custom(
            "custom_codex_app",
            "Custom Codex App",
            "codex",
            vec!["app-server".to_owned()],
            crate::protocol::acp::AcpTransport::CodexAppServer,
        );
        custom_non_stdio.installed = true;

        let descriptors = vec![custom_stdio, custom_non_stdio];
        assert_eq!(
            resolve_acp_surface_id_in("claude_code", &descriptors).as_deref(),
            Some("claude")
        );
        assert_eq!(
            resolve_acp_surface_id_in("goose_acp", &descriptors).as_deref(),
            Some("goose_acp")
        );
        assert_eq!(
            resolve_acp_surface_id_in("GOOSE_ACP", &descriptors).as_deref(),
            Some("goose_acp")
        );
        assert_eq!(
            resolve_acp_surface_id_in("custom_codex_app", &descriptors),
            None
        );
        assert_eq!(resolve_acp_surface_id_in("unknown_surface", &descriptors), None);
    }

    struct ScopedEnvVar {
        key: &'static str,
        prev: Option<String>,
    }

    impl ScopedEnvVar {
        fn set(key: &'static str, val: &str) -> Self {
            let prev = std::env::var(key).ok();
            std::env::set_var(key, val);
            Self { key, prev }
        }
    }

    impl Drop for ScopedEnvVar {
        fn drop(&mut self) {
            if let Some(ref p) = self.prev {
                std::env::set_var(self.key, p);
            } else {
                std::env::remove_var(self.key);
            }
        }
    }

    #[test]
    fn gemini_browser_global_single_lane_concurrency_cooldown_and_circuit_breaker() {
        static ENV_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        let _env_guard = ENV_LOCK
            .get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _cooldown_zero = ScopedEnvVar::set("AI_PERSONAS_BROWSER_COOLDOWN_SECS", "0");

        assert!(is_gemini_browser_surface("gemini_web_tasks"));
        assert!(is_gemini_browser_surface("gemini_web_chat"));
        assert!(is_gemini_browser_surface("gemini_web_notebook"));
        assert!(is_gemini_browser_surface("gemini_web_agent"));
        assert!(is_gemini_browser_surface("notebooklm"));
        assert!(is_gemini_browser_surface("GEMINI"));
        assert!(!is_gemini_browser_surface("antigravity"));
        assert!(!is_gemini_browser_surface("gemini_cli"));
        assert!(!is_gemini_browser_surface("claude_web"));

        let tmp = tempfile::tempdir().expect("tempdir");
        let state_dir = tmp.path().join("state");
        let workdir = tmp.path().join("workspace");
        std::fs::create_dir_all(&state_dir).expect("state_dir");
        std::fs::create_dir_all(&workdir).expect("workdir");

        let mut store = store::Store::create(&state_dir, |tx| {
            let workdir_str = workdir.to_string_lossy().into_owned();
            store::write(
                tx,
                "config",
                "runtime",
                0,
                &json!({ "working_directory": workdir_str }),
                None,
            )?;
            let snap_digest = store::put(tx, &json!({ "purpose": "work", "work": "w_conc" }))?;
            let ts = now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_c1', 'w_conc', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                params![snap_digest, ts],
            )?;
            Ok(())
        })
        .expect("create store");

        let make_input = |surface: &str, mode: &str| WorkcellDispatchInput {
            surface: surface.to_owned(),
            title: Some(format!("Test {surface}")),
            brief: format!("Run brief on {surface}"),
            expected_output: None,
            lease_ttl_secs: Some(600),
            confidential_workspace: false,
            mode: Some(mode.to_owned()),
            model: None,
            parent_task_id: None,
        };

        // 1. Dispatch gemini_web_tasks (succeeds and occupies the single reusable Gemini tab)
        let first = dispatch_task_conn_with_root_and_workdir_deferred(
            &store.db,
            "w_conc",
            "maya",
            "inv_c1",
            &make_input("gemini_web_tasks", "task"),
            Some(&state_dir),
            Some(&workdir),
            true,
        )
        .expect("first gemini_web_tasks dispatch should succeed");
        let tid1 = first["task_id"].as_str().expect("tid1").to_owned();

        // 2. Dispatch gemini_web_agent while gemini_web_tasks is active -> blocked by global single-lane guard
        let blocked = dispatch_task_conn_with_root_and_workdir_deferred(
            &store.db,
            "w_conc",
            "alex",
            "inv_c1",
            &make_input("gemini_web_agent", "agent"),
            Some(&state_dir),
            Some(&workdir),
            true,
        );
        let err_msg = blocked
            .expect_err("gemini_web_agent must be blocked while gemini_web_tasks is active")
            .to_string();
        assert!(
            err_msg.contains(&tid1) && err_msg.contains("gemini_web_tasks"),
            "error should identify holding task & surface, got: {err_msg}"
        );

        // 3. Complete tid1 -> releases slot and allows gemini_web_agent (with cooldown=0)
        store
            .transaction(|tx| complete_task_internal(tx, &tid1, "Finished first browser slice", &[]))
            .expect("complete tid1");

        // Verify complete_task_inner recorded browser task activity
        assert!(
            crate::neural::mcp_gateway::browser_bridge_status(&state_dir).last_browser_task_unix > 0,
            "completing Gemini browser task must record last_browser_task_unix"
        );

        let second = dispatch_task_conn_with_root_and_workdir_deferred(
            &store.db,
            "w_conc",
            "alex",
            "inv_c1",
            &make_input("gemini_web_agent", "agent"),
            Some(&state_dir),
            Some(&workdir),
            true,
        )
        .expect("gemini_web_agent should succeed once gemini_web_tasks completes with cooldown=0");
        let tid2 = second["task_id"].as_str().expect("tid2").to_owned();

        // 3b. A task running under cli_acp_failover must NOT consume the Gemini browser tab slot
        update_task_execution_provenance(
            &store.db,
            &tid2,
            Some("gemini_cli"),
            Some("cli_acp_failover"),
            Some("browser unclaimed"),
        );
        let third = dispatch_task_conn_with_root_and_workdir_deferred(
            &store.db,
            "w_conc",
            "maya",
            "inv_c1",
            &make_input("gemini_web_tasks", "task"),
            Some(&state_dir),
            Some(&workdir),
            true,
        )
        .expect("cli_acp_failover task must not occupy the Gemini browser slot");
        let tid3 = third["task_id"].as_str().expect("tid3").to_owned();
        store
            .transaction(|tx| complete_task_internal(tx, &tid2, "Finished failover slice", &[]))
            .expect("complete tid2");
        store
            .transaction(|tx| complete_task_internal(tx, &tid3, "Finished third browser slice", &[]))
            .expect("complete tid3");

        // 4. Verify non-zero cooldown blocks immediate next dispatch
        {
            let _cooldown_25 = ScopedEnvVar::set("AI_PERSONAS_BROWSER_COOLDOWN_SECS", "25");
            let cd_err = dispatch_task_conn_with_root_and_workdir_deferred(
                &store.db,
                "w_conc",
                "maya",
                "inv_c1",
                &make_input("gemini_web_chat", "chat"),
                Some(&state_dir),
                Some(&workdir),
                true,
            )
            .expect_err("inter-task cooldown should reject immediate re-dispatch")
            .to_string();
            assert!(
                cd_err.contains("inter-task cooldown"),
                "expected cooldown error, got: {cd_err}"
            );
        }

        // 5. Verify circuit breaker rejects dispatch cleanly and clears properly
        crate::neural::mcp_gateway::trigger_browser_circuit_breaker(
            &state_dir,
            600,
            "Unusual traffic detected",
        );
        let cb_err = dispatch_task_conn_with_root_and_workdir_deferred(
            &store.db,
            "w_conc",
            "maya",
            "inv_c1",
            &make_input("gemini_web_notebook", "notebook"),
            Some(&state_dir),
            Some(&workdir),
            true,
        )
        .expect_err("circuit breaker should block dispatch")
        .to_string();
        assert!(
            cb_err.contains("paused in cooldown") && cb_err.contains("Unusual traffic detected"),
            "expected circuit breaker error, got: {cb_err}"
        );
        crate::neural::mcp_gateway::clear_browser_circuit_breaker(&state_dir);

        discard_staged_workcell_effects("inv_c1");
    }
}
