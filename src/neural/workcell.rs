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
    /// Target workcell surface: `auto` (or `best`, resolving to the healthiest idle enrolled CLI ACP or live Gemini Browser workcell via portfolio spread), `antigravity`, `gemini_cli`, `opencode`, `gemini_web_tasks`, `gemini_web_chat`, `gemini_web_notebook`, `gemini_web_agent`, `codex`, `claude`, `browser_envelope`, or a configured custom ACP agent id.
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
    #[schemars(extend("enum" = ["task", "planning", "chat", "notebook", "agent", null]))]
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
        "mode": input.mode,
        "model": input.model,
        "title": input.title,
        "parent_task_id": input.parent_task_id,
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

/// Scoped crash/restart reconciliation for delegated workcells.
/// Skips workcells actively executing inside the current process (`ACTIVE_WORKCELLS`),
/// immediately transitions dead/orphaned in-process transports (`stdio_acp`, `claude_headless`,
/// `chrome_cdp`, `cli_acp_failover`, `codex_app_server`), dead-PID rows, and expired leases to
/// `'uncertain'`, kills any still-alive orphan process group, expires pending consultations, and
/// emits `delegated_task_completed` wake events while letting unexpired external
/// `chrome_extension` tasks survive restart.
pub fn reconcile_delegated_tasks_scoped(
    tx: &Transaction<'_>,
    work: Option<&str>,
    actor: Option<&str>,
) -> Result<Vec<String>> {
    let ts = now();
    let has_exec_cols = store::Store::delegated_tasks_has_execution_columns(tx);
    let sql = if has_exec_cols {
        "SELECT task_id, work, actor, surface, status, lease_expires_at, pid, proc_start_ticks, execution_transport
         FROM delegated_tasks
         WHERE status IN ('queued','running','waiting_consultation')
           AND (?1 IS NULL OR work=?1)
           AND (?2 IS NULL OR actor=?2)"
    } else {
        "SELECT task_id, work, actor, surface, status, lease_expires_at, pid, proc_start_ticks, NULL
         FROM delegated_tasks
         WHERE status IN ('queued','running','waiting_consultation')
           AND (?1 IS NULL OR work=?1)
           AND (?2 IS NULL OR actor=?2)"
    };
    type OpenRow = (
        String,
        String,
        String,
        String,
        String,
        i64,
        Option<i64>,
        Option<i64>,
        Option<String>,
    );
    let open_rows: Vec<OpenRow> = {
        let mut stmt = tx.prepare(sql)?;
        let rows = stmt
            .query_map(params![work, actor], |r| {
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
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };

    let ws_root = workspace_root_from_conn(tx);
    let mut reconciled_ids = Vec::new();
    for (tid, row_work, row_actor, surface, _status, lease_expires_at, pid_opt, ticks_opt, exec_transport) in
        open_rows
    {
        if is_active_in_process_workcell(&tid) {
            continue;
        }
        let lease_expired = lease_expires_at < ts;
        let transport = exec_transport.as_deref().map(str::trim).unwrap_or("");
        let is_in_process_transport = matches!(
            transport,
            "stdio_acp" | "claude_headless" | "chrome_cdp" | "cli_acp_failover" | "codex_app_server"
        );
        let pid_u32 = pid_opt.and_then(|p| u32::try_from(p).ok()).filter(|&p| p > 1);
        let pid_alive = pid_u32.is_some_and(|p| crate::platform::is_same_process_alive(p, ticks_opt));
        let has_dead_pid = pid_u32.is_some() && !pid_alive;

        if !lease_expired && !is_in_process_transport && !has_dead_pid {
            continue;
        }

        if let Some(pid) = pid_u32 {
            if pid_alive {
                crate::platform::kill_process_group_by_pid(pid);
            }
        }

        let reason = if lease_expired {
            format!(
                "Delegated workcell '{tid}' ({surface}) lease expired before completion; marked uncertain during reconciliation."
            )
        } else if has_dead_pid {
            format!(
                "Delegated workcell '{tid}' ({surface}) subprocess exited unexpectedly (dead PID); marked uncertain during reconciliation."
            )
        } else {
            format!(
                "Delegated in-process workcell '{tid}' ({surface}, transport={transport}) was orphaned across restart; marked uncertain during reconciliation."
            )
        };

        let payload = json!({
            "task_id": tid,
            "surface": surface,
            "execution_transport": exec_transport,
            "status": "uncertain",
            "summary": reason,
            "artifacts": [],
            "reconciled_at": ts,
        });
        let result_digest =
            store::put_bytes(tx, "application/json", &serde_json::to_vec(&payload)?)?;
        let changed = tx.execute(
            "UPDATE delegated_tasks
             SET status='uncertain',
                 result_digest=COALESCE(result_digest, ?2),
                 pid=NULL,
                 proc_start_ticks=NULL,
                 revision=revision+1,
                 updated=?3
             WHERE task_id=?1 AND status IN ('queued','running','waiting_consultation')",
            params![tid, result_digest, ts],
        )?;
        if changed > 0 {
            let _ = tx.execute(
                "UPDATE delegated_consultations SET status='expired' WHERE task_id=?1 AND status='pending'",
                params![tid],
            );
            tx.execute(
                "INSERT INTO events(work, actor, target, kind, digest, invocation, created)
                 VALUES(?1, ?2, ?3, ?4, ?5, NULL, ?6)",
                params![
                    row_work,
                    format!("workcell:{tid}"),
                    row_actor,
                    TASK_COMPLETED_EVENT_KIND,
                    result_digest,
                    ts,
                ],
            )?;
            let event_seq = tx.last_insert_rowid();
            let _ = store::record_object_provenance(
                tx,
                &result_digest,
                &row_work,
                &row_actor,
                "tool_output",
                Some("workcell.dispatch"),
                "work",
                event_seq,
            );
            if let Some(ref root) = ws_root {
                super::live::remove_workcell(root, &tid);
            }
            reconciled_ids.push(tid);
        }
    }

    let _ = tx.execute(
        "UPDATE delegated_consultations
         SET status='expired'
         WHERE status='pending' AND expires_at < ?1
           AND (?2 IS NULL OR work=?2)
           AND (?3 IS NULL OR target_actor=?3)",
        params![ts, work, actor],
    )?;
    Ok(reconciled_ids)
}

/// Crash/restart reconciliation: transition orphaned in-process transports, dead-PID rows,
/// and expired active leases to `uncertain` without ever double-charging or re-running an
/// external task; unexpired external `chrome_extension` leases survive seamlessly.
pub fn reconcile_delegated_tasks(tx: &Transaction<'_>) -> Result<usize> {
    Ok(reconcile_delegated_tasks_scoped(tx, None, None)?.len())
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

struct RawVerifiedTaskRow {
    task_id: String,
    work: String,
    actor: String,
    surface: String,
    status: String,
    brief_digest: String,
    stored_hash: String,
    expires_at: i64,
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

    let row: Option<RawVerifiedTaskRow> =
        if let Some(tid) = task_id.map(str::trim).filter(|s| !s.is_empty()) {
            tx.query_row(
                "SELECT task_id, work, actor, surface, status, brief_digest, lease_token_hash, lease_expires_at, revision
                 FROM delegated_tasks WHERE task_id=?1",
                params![tid],
                |r| {
                    Ok(RawVerifiedTaskRow {
                        task_id: r.get(0)?,
                        work: r.get(1)?,
                        actor: r.get(2)?,
                        surface: r.get(3)?,
                        status: r.get(4)?,
                        brief_digest: r.get(5)?,
                        stored_hash: r.get(6)?,
                        expires_at: r.get(7)?,
                        revision: r.get(8)?,
                    })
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
                Ok(RawVerifiedTaskRow {
                    task_id: r.get(0)?,
                    work: r.get(1)?,
                    actor: r.get(2)?,
                    surface: r.get(3)?,
                    status: r.get(4)?,
                    brief_digest: r.get(5)?,
                    stored_hash: r.get(6)?,
                    expires_at: r.get(7)?,
                    revision: r.get(8)?,
                })
            })?;
            for entry in iter {
                let candidate = entry?;
                if (gateway_verified
                    || ct_eq(provided_hash.as_bytes(), candidate.stored_hash.as_bytes()))
                    && matched.is_none()
                {
                    matched = Some(candidate);
                }
            }
            matched
        };

    let Some(RawVerifiedTaskRow {
        task_id: tid,
        work,
        actor,
        surface,
        status,
        brief_digest,
        stored_hash,
        expires_at,
        revision,
    }) = row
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

/// Sliding lease renewal for an active (non-terminal, non-expired) workcell task.
/// Extends `lease_expires_at` up to `created + max_total_lifetime_secs` while throttling
/// writes unless either 30s has elapsed since `updated` or `lease_expires_at` increases.
pub fn renew_active_task_lease(
    db: &Connection,
    task_id: &str,
    min_remaining_secs: i64,
    max_total_lifetime_secs: i64,
) {
    let tid = task_id.trim();
    if tid.is_empty() {
        return;
    }
    let ts = now();
    let min_rem = min_remaining_secs.max(0);
    let max_life = max_total_lifetime_secs.max(0);
    let _ = db.execute(
        "UPDATE delegated_tasks
         SET lease_expires_at = MIN(created + ?4, MAX(lease_expires_at, ?2 + ?3)),
             updated = ?2
         WHERE task_id = ?1
           AND status IN ('queued', 'running', 'waiting_consultation')
           AND lease_expires_at >= ?2
           AND (
             (?2 - updated) >= 30
             OR MIN(created + ?4, MAX(lease_expires_at, ?2 + ?3)) > lease_expires_at
           )",
        params![tid, ts, min_rem, max_life],
    );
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
        let changed = tx.execute(
            "UPDATE delegated_tasks SET status='running', revision=revision+1, updated=?2 WHERE task_id=?1 AND status='queued'",
            params![row.task_id, ts],
        )?;
        if changed == 0 {
            return Err(failure(format!(
                "delegated task '{}' was claimed or transitioned concurrently",
                row.task_id
            )));
        }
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
         WHERE task_id=?1
           AND status IN ('queued', 'running', 'waiting_consultation')",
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
         WHERE task_id = ?1
           AND status IN ('queued', 'running', 'waiting_consultation')",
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
        "UPDATE delegated_tasks
         SET revision=revision+1,
             updated=?2,
             lease_expires_at=MIN(created + 7200, MAX(lease_expires_at, ?2 + 600))
         WHERE task_id=?1",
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

struct ActiveWorkcellEntry {
    workspace_root: std::path::PathBuf,
    task_id: String,
    #[allow(dead_code)]
    work: String,
    #[allow(dead_code)]
    actor: String,
    cancel_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    completed_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    child_pid: std::sync::Arc<std::sync::atomic::AtomicU32>,
    finished: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    join_handle: Option<std::thread::JoinHandle<()>>,
    is_in_process_execution: bool,
}

static ACTIVE_WORKCELLS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, ActiveWorkcellEntry>>,
> = std::sync::OnceLock::new();

fn active_workcells(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, ActiveWorkcellEntry>> {
    ACTIVE_WORKCELLS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn canonical_workcell_root(root: &std::path::Path) -> std::path::PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

struct WorkcellActiveGuard {
    task_id: String,
    finished: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl Drop for WorkcellActiveGuard {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.finished;
            if let Ok(mut done) = lock.lock() {
                *done = true;
            }
            cvar.notify_all();
        }
        if let Ok(mut map) = active_workcells().lock() {
            let should_remove = map
                .get(&self.task_id)
                .is_some_and(|entry| std::sync::Arc::ptr_eq(&entry.finished, &self.finished));
            if should_remove {
                map.remove(&self.task_id);
            }
        }
    }
}

struct RegisteredWorkcell {
    cancel_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    completed_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    child_pid: std::sync::Arc<std::sync::atomic::AtomicU32>,
    finished: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    guard: WorkcellActiveGuard,
}

fn register_active_workcell(
    workspace_root: &std::path::Path,
    task_id: &str,
    work: &str,
    actor: &str,
    is_in_process_execution: bool,
) -> RegisteredWorkcell {
    let cancel_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let completed_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let child_pid = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let finished = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let entry = ActiveWorkcellEntry {
        workspace_root: canonical_workcell_root(workspace_root),
        task_id: task_id.to_owned(),
        work: work.to_owned(),
        actor: actor.to_owned(),
        cancel_flag: std::sync::Arc::clone(&cancel_flag),
        completed_flag: std::sync::Arc::clone(&completed_flag),
        child_pid: std::sync::Arc::clone(&child_pid),
        finished: std::sync::Arc::clone(&finished),
        join_handle: None,
        is_in_process_execution,
    };
    if let Ok(mut map) = active_workcells().lock() {
        if let Some(prev) = map.insert(task_id.to_owned(), entry) {
            prev.cancel_flag
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }
    RegisteredWorkcell {
        cancel_flag,
        completed_flag,
        child_pid,
        finished: std::sync::Arc::clone(&finished),
        guard: WorkcellActiveGuard {
            task_id: task_id.to_owned(),
            finished,
        },
    }
}

fn attach_workcell_join_handle(
    task_id: &str,
    finished: &std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    handle: std::thread::JoinHandle<()>,
) {
    if let Ok(mut map) = active_workcells().lock() {
        if let Some(entry) = map.get_mut(task_id) {
            if std::sync::Arc::ptr_eq(&entry.finished, finished) {
                entry.join_handle = Some(handle);
            }
        }
    }
}

fn mark_active_workcell_in_process(
    task_id: &str,
    finished: &std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
) {
    if let Ok(mut map) = active_workcells().lock() {
        if let Some(entry) = map.get_mut(task_id) {
            if std::sync::Arc::ptr_eq(&entry.finished, finished) {
                entry.is_in_process_execution = true;
            }
        }
    }
}

fn trigger_workcell_cancel(task_id: &str) {
    if let Ok(map) = active_workcells().lock() {
        if let Some(entry) = map.get(task_id) {
            entry
                .cancel_flag
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }
}

/// Signal an active in-process workcell thread that `personas_complete_task` has already
/// committed terminal completion so it can wrap up cleanly within 5s and stop emitting
/// live stream chunks that would re-create `.stream-wc-*`.
pub(crate) fn signal_workcell_completed(task_id: &str) {
    if let Ok(map) = active_workcells().lock() {
        if let Some(entry) = map.get(task_id) {
            entry
                .completed_flag
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }
}

fn is_active_in_process_workcell(task_id: &str) -> bool {
    active_workcells()
        .lock()
        .ok()
        .and_then(|map| {
            map.get(task_id).map(|e| {
                e.is_in_process_execution
                    && !e
                        .finished
                        .0
                        .lock()
                        .map(|done| *done)
                        .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

fn persist_workcell_child_pid(root: &std::path::Path, task_id: &str, pid: u32) {
    if pid <= 1 {
        return;
    }
    let ticks = crate::platform::process_start_ticks(pid);
    if let Ok(st) = super::store::Store::open_lightweight(root) {
        let _ = st.db.execute(
            "UPDATE delegated_tasks SET pid=?2, proc_start_ticks=?3, updated=?4 WHERE task_id=?1",
            params![task_id, i64::from(pid), ticks, now()],
        );
    }
}

fn sync_persisted_child_pid(
    root: &std::path::Path,
    task_id: &str,
    child_pid: &std::sync::atomic::AtomicU32,
    last_persisted: &std::sync::atomic::AtomicU32,
) {
    let pid = child_pid.load(std::sync::atomic::Ordering::Acquire);
    if pid > 1 && last_persisted.swap(pid, std::sync::atomic::Ordering::AcqRel) != pid {
        persist_workcell_child_pid(root, task_id, pid);
    }
}

/// Returns `true` when at least one in-process delegated workcell for `root` is still running
/// in the current process.
pub fn has_active_in_process_workcells(root: &std::path::Path) -> bool {
    let canon = canonical_workcell_root(root);
    active_workcells()
        .lock()
        .ok()
        .is_some_and(|map| {
            map.values().any(|e| {
                e.workspace_root == canon
                    && e.is_in_process_execution
                    && !e
                        .finished
                        .0
                        .lock()
                        .map(|done| *done)
                        .unwrap_or(false)
            })
        })
}

/// Gracefully cancel and tear down all active in-process workcells for `root`, waiting up to
/// 3 seconds on each thread's `finished` condvar before force-killing any remaining process
/// groups, settling open in-process rows to `'cancelled'` with `delegated_task_completed` wake
/// events and zero homeostasis friction, and removing `.stream-wc-*` files.
pub fn shutdown_active_workcells(
    store: Option<&mut store::Store>,
    root: &std::path::Path,
    reason: &str,
) -> usize {
    let _critical = crate::process_control::enter_critical_cleanup();
    let canon = canonical_workcell_root(root);
    let clean_reason = {
        let trimmed = reason.trim();
        if trimmed.is_empty() {
            "Runtime shutdown cancelled active workcell"
        } else {
            trimmed
        }
    };

    let mut entries: Vec<ActiveWorkcellEntry> = if let Ok(mut map) = active_workcells().lock() {
        let keys: Vec<String> = map
            .iter()
            .filter(|(_, e)| e.workspace_root == canon)
            .map(|(k, _)| k.clone())
            .collect();
        let mut taken = Vec::with_capacity(keys.len());
        for k in keys {
            if let Some(entry) = map.remove(&k) {
                entry
                    .cancel_flag
                    .store(true, std::sync::atomic::Ordering::Release);
                taken.push(entry);
            }
        }
        taken
    } else {
        Vec::new()
    };

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    for entry in &mut entries {
        let (lock, cvar) = &*entry.finished;
        let is_done = if let Ok(mut done) = lock.lock() {
            while !*done {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                match cvar.wait_timeout(done, remaining) {
                    Ok((g, _)) => done = g,
                    Err(e) => {
                        done = e.into_inner().0;
                        break;
                    }
                }
            }
            *done
        } else {
            false
        };
        let pid = entry.child_pid.load(std::sync::atomic::Ordering::Acquire);
        if !is_done || pid > 1 {
            if pid > 1 {
                crate::platform::kill_process_group_by_pid(pid);
            }
            let kill_wait = std::time::Instant::now() + std::time::Duration::from_millis(250);
            if let Ok(mut done) = lock.lock() {
                while !*done {
                    let rem = kill_wait.saturating_duration_since(std::time::Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    match cvar.wait_timeout(done, rem) {
                        Ok((g, _)) => done = g,
                        Err(_) => break,
                    }
                }
            }
        }
        let finished_now = lock.lock().map(|d| *d).unwrap_or(false);
        if finished_now {
            if let Some(handle) = entry.join_handle.take() {
                let _ = handle.join();
            }
        }
    }

    let in_process_ids: Vec<String> = entries
        .iter()
        .filter(|e| e.is_in_process_execution)
        .map(|e| e.task_id.clone())
        .collect();

    let settle_on_store = |st: &mut store::Store| -> Vec<String> {
        let ts = now();
        let has_exec_cols = store::Store::delegated_tasks_has_execution_columns(&st.db);
        st.transaction(|tx| {
            let sql = if has_exec_cols {
                "SELECT task_id, work, actor, surface, pid, execution_transport
                 FROM delegated_tasks
                 WHERE status IN ('queued','running','waiting_consultation')"
            } else {
                "SELECT task_id, work, actor, surface, pid, NULL
                 FROM delegated_tasks
                 WHERE status IN ('queued','running','waiting_consultation')"
            };
            struct ShutdownTaskRow {
                task_id: String,
                work: String,
                actor: String,
                surface: String,
                pid: Option<i64>,
                execution_transport: Option<String>,
            }
            let rows: Vec<ShutdownTaskRow> = {
                let mut stmt = tx.prepare(sql)?;
                let collected = stmt
                    .query_map([], |r| {
                        Ok(ShutdownTaskRow {
                            task_id: r.get(0)?,
                            work: r.get(1)?,
                            actor: r.get(2)?,
                            surface: r.get(3)?,
                            pid: r.get(4)?,
                            execution_transport: r.get(5)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                collected
            };

            let mut settled = Vec::new();
            for ShutdownTaskRow {
                task_id: tid,
                work: row_work,
                actor: row_actor,
                surface,
                pid: pid_opt,
                execution_transport: exec_transport,
            } in rows
            {
                let transport = exec_transport.as_deref().map(str::trim).unwrap_or("");
                let is_in_process_row = in_process_ids.iter().any(|id| id == &tid)
                    || matches!(
                        transport,
                        "stdio_acp"
                            | "claude_headless"
                            | "chrome_cdp"
                            | "cli_acp_failover"
                            | "codex_app_server"
                    );
                if !is_in_process_row {
                    continue;
                }
                if let Some(pid) = pid_opt.and_then(|p| u32::try_from(p).ok()).filter(|&p| p > 1) {
                    crate::platform::kill_process_group_by_pid(pid);
                }
                let payload = json!({
                    "task_id": tid,
                    "surface": surface,
                    "execution_transport": exec_transport,
                    "status": "cancelled",
                    "cancelled_by": "runtime",
                    "reason": clean_reason,
                    "summary": clean_reason,
                    "artifacts": [],
                    "cancelled_at": ts,
                });
                let result_digest =
                    store::put_bytes(tx, "application/json", &serde_json::to_vec(&payload)?)?;
                let changed = tx.execute(
                    "UPDATE delegated_tasks
                     SET status='cancelled',
                         result_digest=COALESCE(result_digest, ?2),
                         pid=NULL,
                         proc_start_ticks=NULL,
                         revision=revision+1,
                         updated=?3
                     WHERE task_id=?1 AND status IN ('queued','running','waiting_consultation')",
                    params![tid, result_digest, ts],
                )?;
                if changed > 0 {
                    let _ = tx.execute(
                        "UPDATE delegated_consultations SET status='expired' WHERE task_id=?1 AND status='pending'",
                        params![tid],
                    );
                    tx.execute(
                        "INSERT INTO events(work, actor, target, kind, digest, invocation, created)
                         VALUES(?1, ?2, ?3, ?4, ?5, NULL, ?6)",
                        params![
                            row_work,
                            format!("workcell:{tid}"),
                            row_actor,
                            TASK_COMPLETED_EVENT_KIND,
                            result_digest,
                            ts,
                        ],
                    )?;
                    let event_seq = tx.last_insert_rowid();
                    let _ = store::record_object_provenance(
                        tx,
                        &result_digest,
                        &row_work,
                        &row_actor,
                        "tool_output",
                        Some("workcell.dispatch"),
                        "work",
                        event_seq,
                    );
                    settled.push(tid);
                }
            }
            Ok(settled)
        })
        .unwrap_or_default()
    };

    let settled_ids = if let Some(st) = store {
        settle_on_store(st)
    } else if let Ok(mut st) = super::store::Store::open_lightweight(root) {
        settle_on_store(&mut st)
    } else {
        Vec::new()
    };

    let mut cleaned: std::collections::HashSet<String> = std::collections::HashSet::new();
    for tid in settled_ids.iter().chain(in_process_ids.iter()) {
        if cleaned.insert(tid.clone()) {
            super::live::remove_workcell(root, tid);
            super::mcp_gateway::record_browser_acp_event(
                root,
                tid,
                "task_cancelled",
                Some(clean_reason.to_owned()),
                None,
                None,
                Some("runtime.shutdown".to_owned()),
                Some("cancelled".to_owned()),
                None,
            );
        }
    }
    if !cleaned.is_empty() {
        super::mcp_gateway::notify_workspace_consultation(root);
        super::runner::notify_workspace_wakeup(root);
    }

    settled_ids.len().max(in_process_ids.len())
}

fn enrich_and_ingest_workcell_artifacts(
    tx: &Transaction<'_>,
    work: &str,
    actor: &str,
    event_seq: i64,
    artifacts: &[Value],
) -> Vec<Value> {
    const MAX_INGEST_BYTES: u64 = 2 * 1024 * 1024;
    let confined_root = resolve_task_workdir_from_conn(tx)
        .and_then(|dir| std::fs::canonicalize(dir).ok());
    let live_secrets = if artifacts.is_empty() {
        crate::secret_hygiene::LiveSecretSet::default()
    } else {
        crate::secret_hygiene::collect_live_secrets_for_db(tx, &[])
    };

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
                if let (Some(root), Some(path_str)) = (
                    confined_root.as_ref(),
                    obj.get("path")
                        .or_else(|| obj.get("file"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !s.contains('\0')),
                ) {
                    let raw_path = std::path::Path::new(path_str);
                    if !raw_path
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                    {
                        let candidate = if raw_path.is_absolute() {
                            raw_path.to_path_buf()
                        } else {
                            root.join(raw_path)
                        };
                        if let Ok(canon) = std::fs::canonicalize(&candidate) {
                            if let Ok(rel) = canon.strip_prefix(root) {
                                let rel_str = rel.to_string_lossy().replace('\\', "/");
                                let has_hidden = rel.components().any(|c| {
                                    matches!(
                                        c,
                                        std::path::Component::Normal(s)
                                            if s.to_string_lossy().starts_with('.')
                                    )
                                });
                                if !rel_str.is_empty()
                                    && !has_hidden
                                    && !crate::secret_hygiene::is_sensitive_workspace_filename(
                                        &rel_str,
                                    )
                                {
                                    use std::io::Read;
                                    let mut opts = std::fs::OpenOptions::new();
                                    opts.read(true);
                                    #[cfg(unix)]
                                    {
                                        use std::os::unix::fs::OpenOptionsExt;
                                        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
                                    }
                                    if let Ok(file) = opts.open(&canon) {
                                        if let Ok(meta) = file.metadata() {
                                            if meta.is_file() && meta.len() <= MAX_INGEST_BYTES {
                                                let mut bytes = Vec::new();
                                                if file
                                                    .take(MAX_INGEST_BYTES + 1)
                                                    .read_to_end(&mut bytes)
                                                    .is_ok()
                                                    && (bytes.len() as u64) <= MAX_INGEST_BYTES
                                                    && !bytes.iter().take(1024).any(|&b| b == 0)
                                                {
                                                    if let Ok(text) = std::str::from_utf8(&bytes) {
                                                        let redacted =
                                                            crate::secret_hygiene::redact_text(
                                                                text,
                                                                &live_secrets,
                                                            )
                                                            .text;
                                                        let mime = if rel_str.ends_with(".md") {
                                                            "text/markdown"
                                                        } else if rel_str.ends_with(".json") {
                                                            "application/json"
                                                        } else {
                                                            "text/plain"
                                                        };
                                                        if let Ok(digest) = store::put_bytes(
                                                            tx,
                                                            mime,
                                                            redacted.as_bytes(),
                                                        ) {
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
                                                            obj.insert(
                                                                "content_reference".to_owned(),
                                                                json!(format!("object:{digest}")),
                                                            );
                                                            obj.insert(
                                                                "bytes".to_owned(),
                                                                json!(redacted.len()),
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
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
        None,
        false,
    )
}

pub fn fail_task_via_mcp_with_auth(
    tx: &Transaction<'_>,
    task_id: &str,
    lease_token: &str,
    gateway_verified: bool,
    error_summary: &str,
) -> Result<TaskCompletionReceipt> {
    fail_task_with_partial_via_mcp_with_auth(
        tx,
        task_id,
        lease_token,
        gateway_verified,
        error_summary,
        None,
    )
}

pub fn fail_task_with_partial_via_mcp_with_auth(
    tx: &Transaction<'_>,
    task_id: &str,
    lease_token: &str,
    gateway_verified: bool,
    error_summary: &str,
    partial_output: Option<&str>,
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
        partial_output,
        false,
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
        None,
        true,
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
        None,
        true,
    )
}

fn is_harness_or_transport_workcell_failure(is_internal_harness: bool, summary: &str) -> bool {
    if is_internal_harness {
        return true;
    }
    let low = summary.to_ascii_lowercase();
    [
        "acp workcell error:",
        "acp rpc error",
        "cli acp failover spawn failed",
        "browser bridge",
        "browser_acp",
        "cdp ",
        "chrome extension",
        "transport error",
        "transport failure",
        "surface safety gate denied",
        "circuit breaker",
        "connection refused",
        "connection reset",
        "timed out",
        "timeout",
        "http 429",
        "http 500",
        "http 502",
        "http 503",
        "http 504",
        "rate limit",
        "quota exhausted",
        "spawn failed",
        "failed to spawn",
        "process exited",
        "broken pipe",
    ]
    .iter()
    .any(|needle| low.contains(needle))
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
    partial_output: Option<&str>,
    is_internal_harness: bool,
) -> Result<TaskCompletionReceipt> {
    let summary_trimmed = summary.trim();
    if summary_trimmed.is_empty() {
        return Err(failure("summary must not be empty"));
    }
    let ts = now();
    let row = if ignore_lease_expiry && gateway_verified {
        let found: Option<VerifiedTaskRow> = tx
            .query_row(
                "SELECT task_id, work, actor, surface, status, brief_digest, lease_expires_at, revision
                 FROM delegated_tasks WHERE task_id=?1",
                params![task_id],
                |r| {
                    Ok(VerifiedTaskRow {
                        task_id: r.get(0)?,
                        work: r.get(1)?,
                        actor: r.get(2)?,
                        surface: r.get(3)?,
                        status: r.get(4)?,
                        brief_digest: r.get(5)?,
                        lease_expires_at: r.get(6)?,
                        revision: r.get(7)?,
                    })
                },
            )
            .optional()?;
        found.ok_or_else(|| failure(format!("unknown delegated task '{task_id}'")))?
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
    let mut result_payload = json!({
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
    if let Some(partial) = partial_output.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(obj) = result_payload.as_object_mut() {
            obj.insert("partial_output".to_owned(), json!(partial));
        }
    }
    let result_digest =
        store::put_bytes(tx, "application/json", &serde_json::to_vec(&result_payload)?)?;
    let changed = tx.execute(
        "UPDATE delegated_tasks
         SET status=?4, result_digest=?2, revision=revision+1, updated=?3
         WHERE task_id=?1 AND status IN ('queued','running','waiting_consultation')",
        params![row.task_id, result_digest, ts, terminal_status],
    )?;
    if changed == 0 {
        return Err(failure(format!(
            "cannot complete task '{}' (already transitioned concurrently)",
            row.task_id
        )));
    }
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
    if row_occupies_gemini_browser_tab(
        &row.surface,
        exec_surface.as_deref(),
        exec_transport.as_deref(),
    ) {
        if let Some(root) = workspace_root_from_conn(tx) {
            super::mcp_gateway::record_browser_task_activity(&root);
        }
        if let Ok(reg) = crate::fabric::FabricRegistry::open_default() {
            let _ = reg.record_browser_pacing(
                browser_inter_task_cooldown_with_jitter_secs_in(Some(&reg)),
                crate::fabric::now_unix_secs(),
            );
        }
    }
    if terminal_status == "failed"
        && is_harness_or_transport_workcell_failure(is_internal_harness, summary_trimmed)
    {
        let friction_surface = exec_surface.as_deref().unwrap_or(&row.surface);
        super::homeostasis::record_workcell_friction(
            tx,
            friction_surface,
            &row.actor,
            &row.work,
            summary_trimmed,
        );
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
        params![work, actor, task_owner, digest, ts],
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
        return false;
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
    if !parsed.username().is_empty() || parsed.password().is_some() {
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
        if !ip.is_loopback() {
            return false;
        }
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
    let mut push_unique = |p: std::path::PathBuf| {
        if !candidates.contains(&p) {
            candidates.push(p);
        }
    };
    if let Ok(raw) = std::env::var("AI_PERSONAS_CHROME_USER_DATA_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let expanded = if trimmed == "~" {
                crate::platform::home_dir().unwrap_or_else(|| std::path::PathBuf::from(trimmed))
            } else if let Some(rest) = trimmed
                .strip_prefix("~/")
                .or_else(|| trimmed.strip_prefix("~\\"))
            {
                crate::platform::home_dir()
                    .map(|h| h.join(rest))
                    .unwrap_or_else(|| std::path::PathBuf::from(trimmed))
            } else {
                std::path::PathBuf::from(trimmed)
            };
            push_unique(expanded.join("DevToolsActivePort"));
        }
    }
    push_unique(
        super::web_handoff::default_acp_chrome_profile_dir().join("DevToolsActivePort"),
    );
    if let Some(xdg_cfg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        let base = std::path::PathBuf::from(xdg_cfg);
        if base.is_absolute() {
            push_unique(base.join("google-chrome").join("DevToolsActivePort"));
            push_unique(base.join("chromium").join("DevToolsActivePort"));
        }
    }
    if let Some(home) = crate::platform::home_dir() {
        push_unique(
            home.join(".config")
                .join("google-chrome")
                .join("DevToolsActivePort"),
        );
        push_unique(
            home.join(".config")
                .join("chromium")
                .join("DevToolsActivePort"),
        );
        push_unique(
            home.join("Library")
                .join("Application Support")
                .join("Google")
                .join("Chrome")
                .join("DevToolsActivePort"),
        );
    }
    #[cfg(windows)]
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        push_unique(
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

/// Returns true when the delegated task requires a live interactive browser agent
/// (`gemini_web_agent` or a Gemini browser surface dispatched in `mode == "agent"`)
/// and therefore MUST NOT silently fail over to a browser-less, shell-less CLI ACP.
pub(crate) fn forbids_cli_acp_failover(surface: &str, mode: Option<&str>) -> bool {
    let surf = surface.trim().to_ascii_lowercase();
    if matches!(surf.as_str(), "gemini_web_agent" | "gemini_agent") {
        return true;
    }
    if is_gemini_browser_surface(&surf) {
        if let Some(m) = mode.map(str::trim) {
            if m.eq_ignore_ascii_case("agent") {
                return true;
            }
        }
    }
    false
}

fn gemini_web_agent_no_failover_error(surface: &str, cause: &str) -> String {
    let clean_cause = cause.trim();
    let cause_clause = if clean_cause.is_empty() {
        String::new()
    } else {
        format!(" ({clean_cause})")
    };
    format!(
        "Delegated workcell '{surface}' failed{cause_clause}. `gemini_web_agent` requires a live interactive browser agent and cannot silently downgrade to a text-only, shell-less CLI ACP. Retry once the Chrome ACP extension/bridge is ready, use `web.browse` (with interactive `actions`) or `command.local` directly, or escalate via `human.request`."
    )
}

fn row_occupies_gemini_browser_tab(
    surface: &str,
    exec_surface: Option<&str>,
    exec_transport: Option<&str>,
) -> bool {
    let transport = exec_transport.map(str::trim).unwrap_or("");
    if transport == "cli_acp_failover" {
        return false;
    }
    is_gemini_browser_surface(surface)
        || exec_surface.is_some_and(is_gemini_browser_surface)
        || matches!(transport, "chrome_extension" | "chrome_cdp")
}

const MIN_BROWSER_COOLDOWN_FLOOR_SECS: u64 = 45;

pub(crate) fn browser_inter_task_cooldown_secs_in(
    reg: Option<&crate::fabric::FabricRegistry>,
) -> u64 {
    let raw = std::env::var("AI_PERSONAS_BROWSER_COOLDOWN_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok());
    #[cfg(test)]
    if raw == Some(0) {
        return 0;
    }
    let tier_base = reg
        .and_then(|r| r.effective_browser_budget_preset().ok())
        .map(|preset| preset.limits(None).2.div_ceil(1000))
        .unwrap_or(60);
    let env_base = reg
        .map(|r| {
            r.resolve_surface_safety_envelope(
                crate::fabric::PoolSurfaceKind::GeminiWebTasks,
                None,
            )
            .min_launch_spacing_ms
            .div_ceil(1000)
        })
        .unwrap_or_else(|| {
            crate::fabric::SurfaceSafetyEnvelope::resolve(
                crate::fabric::PoolSurfaceKind::GeminiWebTasks,
                None,
            )
            .min_launch_spacing_ms
            .div_ceil(1000)
        });
    let resolved_base = env_base.max(tier_base).max(MIN_BROWSER_COOLDOWN_FLOOR_SECS);
    match raw {
        Some(v) => v.max(resolved_base).max(MIN_BROWSER_COOLDOWN_FLOOR_SECS),
        None => resolved_base,
    }
}

pub(crate) fn browser_inter_task_cooldown_with_jitter_secs_in(
    reg: Option<&crate::fabric::FabricRegistry>,
) -> u64 {
    let base = browser_inter_task_cooldown_secs_in(reg);
    if base == 0 {
        return 0;
    }
    let mut byte = [0u8; 1];
    let jitter = if getrandom::fill(&mut byte).is_ok() {
        u64::from(byte[0] % 31)
    } else {
        15
    };
    base.saturating_add(jitter)
}

fn is_auto_workcell_surface(surface: &str) -> bool {
    matches!(surface.trim().to_ascii_lowercase().as_str(), "auto" | "best")
}

fn gemini_browser_surface_for_mode(requested_mode: Option<&str>) -> &'static str {
    match requested_mode
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("chat" | "planning") => "gemini_web_chat",
        Some("notebook" | "notebooklm") => "gemini_web_notebook",
        Some("agent") => "gemini_web_agent",
        _ => "gemini_web_tasks",
    }
}

fn installed_cli_acp_id_for_kind(
    kind: crate::fabric::PoolSurfaceKind,
    installed: &[crate::protocol::acp::AcpAgentDescriptor],
) -> Option<String> {
    let target_canon = kind.surface_slug();
    installed
        .iter()
        .find(|d| {
            d.installed
                && (!d.custom
                    || matches!(
                        d.transport,
                        crate::protocol::acp::AcpTransport::StdioAcp
                            | crate::protocol::acp::AcpTransport::CodexAppServer
                    ))
                && canonical_acp_surface_key(&d.id) == target_canon
        })
        .map(|d| d.id.clone())
}

#[allow(clippy::too_many_arguments)]
fn resolve_auto_workcell_surface_in(
    db: &Connection,
    work: &str,
    ts: i64,
    confidential_workspace: bool,
    requested_mode: Option<&str>,
    guard_root: Option<&std::path::Path>,
    installed_acp: &[crate::protocol::acp::AcpAgentDescriptor],
    fabric_reg: Option<&crate::fabric::FabricRegistry>,
) -> Result<String> {
    let has_exec_cols = store::Store::delegated_tasks_has_execution_columns(db);
    let open_sql = if has_exec_cols {
        "SELECT work, surface, execution_surface, execution_transport
         FROM delegated_tasks
         WHERE status IN ('queued','running','waiting_consultation')
           AND lease_expires_at >= ?1"
    } else {
        "SELECT work, surface, NULL, NULL
         FROM delegated_tasks
         WHERE status IN ('queued','running','waiting_consultation')
           AND lease_expires_at >= ?1"
    };
    let open_rows: Vec<(String, String, Option<String>, Option<String>)> = {
        let mut stmt = db.prepare(open_sql)?;
        let rows = stmt
            .query_map(params![ts], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };

    let mut browser_db_active: usize = 0;
    let mut work_occupied_surfaces: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    for (row_work, row_surface, exec_surface, exec_transport) in &open_rows {
        if row_occupies_gemini_browser_tab(
            row_surface,
            exec_surface.as_deref(),
            exec_transport.as_deref(),
        ) {
            browser_db_active += 1;
        }
        if row_work == work {
            let effective_raw = exec_surface
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(row_surface.as_str());
            let canon = canonical_acp_surface_key(effective_raw);
            if !canon.is_empty() {
                work_occupied_surfaces.insert(canon);
            }
            let low = effective_raw.trim().to_ascii_lowercase();
            if !low.is_empty() {
                work_occupied_surfaces.insert(low);
            }
        }
    }

    let now_u = ts.max(0) as u64;
    let cooldown_secs = browser_inter_task_cooldown_secs_in(fabric_reg);
    let browser_fabric_ready = fabric_reg.is_none_or(|reg| {
        if reg.is_surface_explicitly_disabled("gemini_web_tasks") {
            return false;
        }
        if reg
            .active_surface_circuit_breaker("gemini_web_tasks", now_u)
            .ok()
            .flatten()
            .is_some()
        {
            return false;
        }
        if let Ok(budget) = reg.browser_budget_snapshot(now_u) {
            if budget.breaker_until_unix.is_some()
                || budget.hourly_used >= budget.hourly_cap
                || budget.daily_used >= budget.daily_cap
                || budget.next_allowed_unix.is_some_and(|u| u > now_u)
            {
                return false;
            }
        }
        true
    });

    let browser_ext_live_and_idle = if !confidential_workspace
        && browser_db_active == 0
        && browser_fabric_ready
    {
        if let Some(root_dir) = guard_root {
            let bridge = super::mcp_gateway::browser_bridge_status_live(root_dir);
            let breaker = super::mcp_gateway::browser_circuit_breaker_state(root_dir);
            let cooldown_remaining =
                super::mcp_gateway::browser_cooldown_remaining_secs(root_dir, cooldown_secs);
            bridge.connected
                && bridge.active_sessions.is_empty()
                && breaker.is_none()
                && cooldown_remaining == 0
        } else {
            false
        }
    } else {
        false
    };

    if let Some(reg) = fabric_reg {
        let portfolio_req = crate::fabric::WorkcellPortfolioRequest {
            include_direct_wire: false,
            ..crate::fabric::WorkcellPortfolioRequest::for_workload(
                crate::fabric::WorkloadKind::DeepWorkcell,
                confidential_workspace,
                browser_ext_live_and_idle,
            )
        };
        if let Ok(candidates) = reg.plan_workcell_portfolio(&portfolio_req) {
            let mut best_idle_unoccupied: Option<String> = None;
            let mut best_unoccupied: Option<String> = None;
            let mut best_idle: Option<String> = None;
            let mut best_any: Option<String> = None;

            for cand in &candidates {
                let mapped_surface = if cand.surface
                    == crate::fabric::PoolSurfaceKind::GeminiWebTasks
                {
                    if !browser_ext_live_and_idle {
                        continue;
                    }
                    let browser_surf = gemini_browser_surface_for_mode(requested_mode);
                    if reg.is_surface_explicitly_disabled(browser_surf)
                        || reg.is_surface_explicitly_disabled("gemini_web_tasks")
                    {
                        continue;
                    }
                    browser_surf.to_owned()
                } else {
                    if confidential_workspace {
                        continue;
                    }
                    let Some(acp_id) =
                        installed_cli_acp_id_for_kind(cand.surface, installed_acp)
                    else {
                        continue;
                    };
                    if reg.is_surface_explicitly_disabled(&acp_id)
                        || reg.is_surface_explicitly_disabled(cand.surface.surface_slug())
                    {
                        continue;
                    }
                    acp_id
                };

                let occupied = work_occupied_surfaces.contains(&cand.surface_slug)
                    || work_occupied_surfaces.contains(cand.surface.surface_slug())
                    || work_occupied_surfaces.contains(&mapped_surface.to_ascii_lowercase());
                if best_any.is_none() {
                    best_any = Some(mapped_surface.clone());
                }
                if cand.is_idle && best_idle.is_none() {
                    best_idle = Some(mapped_surface.clone());
                }
                if !occupied && best_unoccupied.is_none() {
                    best_unoccupied = Some(mapped_surface.clone());
                }
                if cand.is_idle && !occupied && best_idle_unoccupied.is_none() {
                    best_idle_unoccupied = Some(mapped_surface);
                    break;
                }
            }

            if let Some(chosen) = best_idle_unoccupied
                .or(best_unoccupied)
                .or(best_idle)
                .or(best_any)
            {
                return Ok(chosen);
            }
        }
    }

    if confidential_workspace {
        return Err(failure(
            "confidential workspace forbids auto-selecting ConsumerPlan CLI ACP or browser workcell surfaces; execute directly with private/paid zero-retention workspace tools",
        ));
    }

    let occupied_refs: Vec<&str> = work_occupied_surfaces.iter().map(String::as_str).collect();
    if let Some(desc) =
        select_fallback_acp_surface_in(installed_acp, fabric_reg, &occupied_refs, now_u)
    {
        return Ok(desc.id);
    }
    let browser_occupied_in_work = work_occupied_surfaces.contains("gemini_web_tasks");
    if browser_ext_live_and_idle && !browser_occupied_in_work {
        return Ok(gemini_browser_surface_for_mode(requested_mode).to_owned());
    }
    if let Some(desc) = select_fallback_acp_surface_in(installed_acp, fabric_reg, &[], now_u) {
        return Ok(desc.id);
    }
    if browser_ext_live_and_idle {
        return Ok(gemini_browser_surface_for_mode(requested_mode).to_owned());
    }
    if let Some(claude_desc) = installed_acp.iter().find(|d| {
        d.installed
            && !d.custom
            && d.id.eq_ignore_ascii_case("claude")
            && !fabric_reg.is_some_and(|r| {
                r.is_surface_explicitly_disabled("claude")
                    || r.is_surface_explicitly_disabled("claude_subscription")
                    || r.active_surface_circuit_breaker("claude_subscription", now_u)
                        .ok()
                        .flatten()
                        .is_some()
            })
    }) {
        let claude_routable = fabric_reg.is_none_or(|r| {
            r.surface_safety_snapshot(
                crate::fabric::PoolSurfaceKind::ClaudeSubscription,
                None,
                now_u.saturating_mul(1000),
            )
            .map_or(true, |snap| {
                !snap.explicitly_disabled
                    && snap.circuit_breaker.is_none()
                    && snap.health.is_routable_at(now_u)
                    && snap.active_inflight < snap.envelope.max_concurrent_inflight
            })
        });
        if claude_routable {
            return Ok(claude_desc.id.clone());
        }
    }

    Err(failure(
        "no healthy idle CLI ACP workcell or live Gemini Browser extension is currently available for surface='auto'; proceed directly with workspace tools or specify an explicit surface",
    ))
}

fn resolve_auto_workcell_surface(
    db: &Connection,
    work: &str,
    ts: i64,
    confidential_workspace: bool,
    requested_mode: Option<&str>,
    guard_root: Option<&std::path::Path>,
) -> Result<String> {
    let installed_acp = crate::protocol::acp::scan_installed_acp_agents();
    let fabric_reg = crate::fabric::FabricRegistry::open_default().ok();
    resolve_auto_workcell_surface_in(
        db,
        work,
        ts,
        confidential_workspace,
        requested_mode,
        guard_root,
        &installed_acp,
        fabric_reg.as_ref(),
    )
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
                && matches!(
                    d.transport,
                    crate::protocol::acp::AcpTransport::StdioAcp
                        | crate::protocol::acp::AcpTransport::CodexAppServer
                )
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

fn acp_workcell_prompt_timeout() -> std::time::Duration {
    let secs = std::env::var("AI_PERSONAS_ACP_WORKCELL_PROMPT_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(360)
        .clamp(60, 900);
    std::time::Duration::from_secs(secs)
}

fn format_owner_persona_stance_snippet(
    label: &str,
    epoch: u64,
    steering_profile: &Value,
) -> String {
    let fmt_poles = |key: &str| -> Option<String> {
        let items = steering_profile.get(key)?.as_array()?;
        let parts: Vec<String> = items
            .iter()
            .take(3)
            .filter_map(|item| {
                let axis = item.get("axis")?.as_str()?;
                let val = item.get("value")?.as_f64()?;
                Some(format!("{axis} ({val:+.2})"))
            })
            .collect();
        (!parts.is_empty()).then(|| parts.join(", "))
    };
    let fmt_shifts = || -> Option<String> {
        let items = steering_profile.get("situational_shifts")?.as_array()?;
        let parts: Vec<String> = items
            .iter()
            .take(3)
            .filter_map(|item| {
                let axis = item.get("axis")?.as_str()?;
                let val = item.get("value")?.as_f64()?;
                let delta = item.get("delta")?.as_f64()?;
                Some(format!("{axis} ({delta:+.2} -> {val:+.2})"))
            })
            .collect();
        (!parts.is_empty()).then(|| parts.join(", "))
    };
    let mut segments = vec![format!(
        "{label} (epoch {epoch}) — preserve this voice and priorities without mentioning internal metrics"
    )];
    if let Some(dom) = fmt_poles("dominant_poles") {
        segments.push(format!("dominant_poles: {dom}"));
    }
    if let Some(res) = fmt_poles("restrained_poles") {
        segments.push(format!("restrained_poles: {res}"));
    }
    if let Some(shifts) = fmt_shifts() {
        segments.push(format!("situational_shifts: {shifts}"));
    }
    segments.join("; ")
}

fn load_owner_persona_stance_snippet(
    db: &Connection,
    work: &str,
    actor: &str,
) -> Option<String> {
    let persona_rec = store::head(db, "persona", actor).ok().flatten()?;
    let label = persona_rec.body["label"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(actor);
    let epoch = persona_rec.body["epoch"].as_u64().unwrap_or(0);
    let Some(model_digest) = persona_rec.body["model"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Some(format!("{label} (epoch {epoch})"));
    };
    let Ok(package) = store::object::<crate::persona_model::ModelPackage>(db, model_digest) else {
        return Some(format!("{label} (epoch {epoch})"));
    };
    let contract = crate::persona_model::FeatureContract::standard_ref();
    let Ok(baseline) = package.evaluate(contract, &crate::persona_model::Appraisal::default())
    else {
        return Some(format!("{label} (epoch {epoch})"));
    };
    let contextual = store::head(db, "participation", &format!("{work}/{actor}"))
        .ok()
        .flatten()
        .and_then(|part| {
            part.body["last_evaluation"]
                .as_str()
                .and_then(|r| r.strip_prefix("object:"))
                .map(str::to_owned)
        })
        .and_then(|eval_digest| {
            store::object::<crate::persona_model::Evaluation>(db, &eval_digest).ok()
        })
        .filter(|eval| eval.model == model_digest && eval.contract == package.contract);
    let active_eval = contextual.as_ref().unwrap_or(&baseline);
    let profile = crate::persona_model::projection::steering_profile(
        contract,
        &baseline,
        active_eval,
        contextual.is_some(),
    );
    Some(format_owner_persona_stance_snippet(label, epoch, &profile))
}

#[allow(clippy::too_many_arguments)]
#[allow(dead_code)]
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
    format_acp_execution_prompt_with_stance(
        task_id,
        actor,
        mode,
        model,
        working_directory,
        workspace_files,
        brief,
        expected_output,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn format_acp_execution_prompt_with_stance(
    task_id: &str,
    actor: &str,
    mode: &str,
    model: Option<&str>,
    working_directory: &std::path::Path,
    workspace_files: &[String],
    brief: &str,
    expected_output: Option<&str>,
    owner_persona_stance: Option<&str>,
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
    let stance_note = owner_persona_stance
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("\nOwner Persona Stance (read-only):\n{s}\n"))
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
         EFFICIENCY & COMPLETION RULES:\n\
         - Keep research and file reads tightly scoped and bounded (avoid exhaustive loops or redundant re-reads); finish within a few focused tool steps so you never hit turn/time limits.\n\
         - Call `personas_claim_delegated_task` with task_id=\"{task_id}\" to claim your lease.\n\
         - Execute the brief below; call `personas_report_progress` on key milestones and `personas_consult_persona` (with target_persona=\"{actor}\", polling via `personas_poll_consultation` if pending) only on genuine open questions.\n\
         - Call `personas_complete_task` EARLY once you have grounded findings (include your summary and any relative artifact paths written under the working directory), AND ALSO always emit your concise final summary directly as plain assistant text (never end with hidden reasoning alone).{stance_note}\n\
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
    confidential_workspace: bool,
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
    owner_persona_stance: Option<String>,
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
            let no_cli_failover =
                forbids_cli_acp_failover(&item.surface, Some(&item.effective_mode));
            if state == "web_surface_launch_failed" && !no_cli_failover {
                if let (Some(mcp_url), Some(desc)) = (
                    item.mcp_url.clone(),
                    select_fallback_acp_surface(
                        &[item.surface.as_str()],
                        crate::fabric::now_unix_secs(),
                    ),
                ) {
                    let effective_workdir = item
                        .working_directory
                        .clone()
                        .filter(|p| p.exists())
                        .unwrap_or_else(|| item.workspace_root.clone());
                    let reason = format!(
                        "Chrome browser ({}) launch failed ({}) — failed over to {} ({})",
                        item.surface,
                        summarize_failover_cause(detail),
                        desc.display_name,
                        desc.id,
                    );
                    let spec = BrowserFailoverSpec {
                        workspace_root: item.workspace_root.clone(),
                        working_directory: effective_workdir,
                        task_id: item.task_id.clone(),
                        work: item.work.clone(),
                        actor: item.actor.clone(),
                        requested_surface: item.surface.clone(),
                        mode: item.effective_mode.clone(),
                        brief: item.brief.clone(),
                        expected_output: item.expected_output.clone(),
                        lease_token: item.lease_token.clone(),
                        mcp_url,
                        fallback_desc: desc,
                        reason,
                        already_claimed_in_db: false,
                    };
                    if spawn_browser_cli_acp_failover(spec).is_ok() {
                        continue;
                    }
                }
            }
            let msg = if state == "web_surface_launch_failed" && no_cli_failover {
                if detail.contains("cannot silently downgrade") {
                    detail.to_owned()
                } else {
                    gemini_web_agent_no_failover_error(&item.surface, detail)
                }
            } else {
                format!(
                    "Delegated workcell '{}' could not launch ({state}): {detail}. Proceed directly or choose another enabled surface.",
                    item.surface
                )
            };
            let _ = store.transaction(|tx| fail_task_internal(tx, &item.task_id, &msg));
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

const MAX_ACP_FAILOVER_HOPS: usize = 2;

fn canonical_acp_surface_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(spec) = crate::protocol::acp::find_acp_surface(trimmed) {
        return crate::fabric::PoolSurfaceKind::canonical_preference_slug(spec.fabric_surface);
    }
    crate::fabric::PoolSurfaceKind::canonical_preference_slug(trimmed)
}

fn acp_failover_tiebreak_rank(id: &str) -> u8 {
    match id.trim().to_ascii_lowercase().as_str() {
        "antigravity" => 0,
        "opencode" => 1,
        "gemini_cli" => 2,
        "codex" => 3,
        "claude" => 4,
        _ => 5,
    }
}

fn select_fallback_acp_surface_in(
    installed: &[crate::protocol::acp::AcpAgentDescriptor],
    reg_opt: Option<&crate::fabric::FabricRegistry>,
    exclude: &[&str],
    now_unix: u64,
) -> Option<crate::protocol::acp::AcpAgentDescriptor> {
    let mut excluded = std::collections::HashSet::new();
    for raw in exclude {
        let low = raw.trim().to_ascii_lowercase();
        if !low.is_empty() {
            excluded.insert(low);
        }
        let canon = canonical_acp_surface_key(raw);
        if !canon.is_empty() {
            excluded.insert(canon);
        }
    }

    let pools = reg_opt
        .and_then(|r| r.list_pools().ok())
        .unwrap_or_default();
    let windows = reg_opt
        .and_then(|r| r.list_quota_windows().ok())
        .unwrap_or_default();
    let pool_info_by_id: std::collections::HashMap<String, (String, bool)> = pools
        .iter()
        .map(|p| {
            (
                p.pool_id.as_str().to_owned(),
                (canonical_acp_surface_key(&p.surface), p.enabled),
            )
        })
        .collect();

    struct Candidate {
        desc: crate::protocol::acp::AcpAgentDescriptor,
        explicitly_healthy: bool,
        headroom: f64,
    }

    let mut candidates = Vec::new();
    for desc in installed {
        if !desc.installed
            || !matches!(
                desc.transport,
                crate::protocol::acp::AcpTransport::StdioAcp
                    | crate::protocol::acp::AcpTransport::CodexAppServer
            )
        {
            continue;
        }
        let id_low = desc.id.trim().to_ascii_lowercase();
        let canon = canonical_acp_surface_key(&desc.id);
        if excluded.contains(&id_low) || excluded.contains(&canon) {
            continue;
        }
        if reg_opt.is_some_and(|r| {
            r.is_surface_explicitly_disabled(&desc.id) || r.is_surface_explicitly_disabled(&canon)
        }) {
            continue;
        }
        if let Some(r) = reg_opt {
            if r.active_surface_circuit_breaker(&canon, now_unix)
                .ok()
                .flatten()
                .is_some()
            {
                continue;
            }
            if let Some(kind) = crate::fabric::parse_surface_kind(&canon) {
                if let Ok(snap) =
                    r.surface_safety_snapshot(kind, None, now_unix.saturating_mul(1000))
                {
                    let velocity_exhausted = snap
                        .envelope
                        .max_requests_per_minute
                        .is_some_and(|lim| lim > 0 && snap.used_last_minute >= lim)
                        || snap
                            .envelope
                            .max_requests_per_hour
                            .is_some_and(|lim| lim > 0 && snap.used_last_hour >= lim)
                        || snap
                            .envelope
                            .max_requests_per_day
                            .is_some_and(|lim| lim > 0 && snap.used_last_day >= lim);
                    if snap.explicitly_disabled
                        || snap.circuit_breaker.is_some()
                        || snap.active_inflight >= snap.envelope.max_concurrent_inflight
                        || velocity_exhausted
                    {
                        continue;
                    }
                }
            }
        }

        let mut matched_any_window = false;
        let mut any_routable = false;
        let mut any_explicitly_healthy = false;
        let mut best_headroom = 0.0f64;

        for win in &windows {
            let (win_canon, pool_enabled) = match pool_info_by_id.get(win.pool_id.as_str()) {
                Some((surf, enabled)) => (surf.clone(), *enabled),
                None => (canonical_acp_surface_key(win.pool_id.surface()), true),
            };
            if win_canon != canon || !pool_enabled {
                continue;
            }
            matched_any_window = true;
            if win.health.is_routable_at(now_unix) {
                any_routable = true;
                if matches!(win.health, crate::fabric::PoolHealthState::Healthy) {
                    any_explicitly_healthy = true;
                }
                let hr = if win.headroom.is_finite() {
                    win.headroom.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                if hr > best_headroom {
                    best_headroom = hr;
                }
            }
        }

        if matched_any_window && !any_routable {
            continue;
        }

        let (explicitly_healthy, headroom) = if matched_any_window {
            (any_explicitly_healthy, best_headroom)
        } else {
            (true, 1.0)
        };

        candidates.push(Candidate {
            desc: desc.clone(),
            explicitly_healthy,
            headroom,
        });
    }

    candidates.sort_by(|a, b| {
        b.explicitly_healthy
            .cmp(&a.explicitly_healthy)
            .then_with(|| b.headroom.total_cmp(&a.headroom))
            .then_with(|| {
                acp_failover_tiebreak_rank(&a.desc.id)
                    .cmp(&acp_failover_tiebreak_rank(&b.desc.id))
            })
            .then_with(|| a.desc.id.cmp(&b.desc.id))
    });

    candidates.into_iter().next().map(|c| c.desc)
}

/// Select the best healthy, enabled, installed `StdioAcp` fallback surface not listed in
/// `exclude`, skipping surfaces that are explicitly disabled or non-routable in `fabric.sqlite`
/// at `now_unix`, ranked by health and headroom descending.
pub fn select_fallback_acp_surface(
    exclude: &[&str],
    now_unix: u64,
) -> Option<crate::protocol::acp::AcpAgentDescriptor> {
    if exclude.iter().any(|s| forbids_cli_acp_failover(s, None)) {
        return None;
    }
    let reg_opt = crate::fabric::FabricRegistry::open_default().ok();
    let installed = crate::protocol::acp::scan_installed_acp_agents();
    select_fallback_acp_surface_in(&installed, reg_opt.as_ref(), exclude, now_unix)
}

fn record_acp_surface_outcome_in(
    reg: &crate::fabric::FabricRegistry,
    surface_id: &str,
    err: Option<&str>,
    _now_unix: u64,
) -> Option<crate::fabric::SurfaceOutcomeAction> {
    let canon = canonical_acp_surface_key(surface_id);
    if canon.is_empty() || canon == "browser_acp" {
        return None;
    }
    reg.record_surface_outcome(
        &canon,
        None,
        crate::fabric::SurfaceLaneKind::WorkcellAcp,
        err,
        None,
        None,
    )
    .ok()
}

/// Persist ACP workcell surface health outcome into machine-wide `fabric.sqlite` `quota_windows`.
pub fn record_acp_surface_outcome(
    surface_id: &str,
    err: Option<&str>,
) -> Option<crate::fabric::SurfaceOutcomeAction> {
    crate::fabric::FabricRegistry::open_default()
        .ok()
        .and_then(|reg| {
            record_acp_surface_outcome_in(&reg, surface_id, err, crate::fabric::now_unix_secs())
        })
}

fn is_spillover_eligible_outcome(
    action: Option<&crate::fabric::SurfaceOutcomeAction>,
) -> bool {
    matches!(
        action,
        Some(
            crate::fabric::SurfaceOutcomeAction::RateLimited { .. }
                | crate::fabric::SurfaceOutcomeAction::Exhausted { .. }
                | crate::fabric::SurfaceOutcomeAction::AbuseBreakerTripped(_)
        )
    )
}

const WARM_WRAP_UP_NUDGE: &str = "Finish now: do not call any more research or file-reading tools. Immediately call personas_complete_task(...) with your grounded findings so far, and also output your concise final summary directly as plain assistant text.";

fn is_hard_acp_stop_reason(outcome: &crate::protocol::acp::AcpPromptOutcome) -> bool {
    outcome
        .result
        .get("stopReason")
        .or_else(|| outcome.result.get("stop_reason"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .is_some_and(|low| matches!(low.as_str(), "cancelled" | "canceled" | "refusal" | "error"))
}

const WORKCELL_LEASE_WAIT_ENV: &str = "AI_PERSONAS_WORKCELL_LEASE_WAIT_MS";
const WORKCELL_LEASE_WAIT_MAX_MS: u64 = 120_000;
const WORKCELL_LEASE_WAIT_PRIMARY_DEFAULT_MS: u64 = 25_000;
const WORKCELL_LEASE_WAIT_FALLBACK_DEFAULT_MS: u64 = 15_000;
const WORKCELL_LEASE_CONCURRENCY_POLL_MS: u64 = 250;
const WORKCELL_LEASE_SPACING_MAX_POLL_MS: u64 = 500;
const WORKCELL_LEASE_CANCEL_CHECK_SLICE_MS: u64 = 50;
const WORKCELL_LEASE_PROGRESS_REEMIT_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(5);

fn resolve_workcell_lease_wait_budget_ms(is_fallback: bool, env_override: Option<&str>) -> u64 {
    if let Some(raw) = env_override {
        if let Ok(parsed) = raw.trim().parse::<u64>() {
            let clamped = parsed.min(WORKCELL_LEASE_WAIT_MAX_MS);
            return if is_fallback {
                clamped.min(WORKCELL_LEASE_WAIT_FALLBACK_DEFAULT_MS)
            } else {
                clamped
            };
        }
    }
    if is_fallback {
        WORKCELL_LEASE_WAIT_FALLBACK_DEFAULT_MS
    } else {
        WORKCELL_LEASE_WAIT_PRIMARY_DEFAULT_MS
    }
}

fn workcell_lease_wait_budget_ms(is_fallback: bool) -> u64 {
    #[cfg(test)]
    {
        let _ = (is_fallback, WORKCELL_LEASE_WAIT_ENV);
        0
    }
    #[cfg(not(test))]
    {
        let raw = std::env::var(WORKCELL_LEASE_WAIT_ENV).ok();
        resolve_workcell_lease_wait_budget_ms(is_fallback, raw.as_deref())
    }
}

#[derive(Clone, Debug)]
struct WorkcellLeaseError {
    denied: Option<crate::fabric::SurfaceLeaseDenied>,
    message: String,
    is_cancelled: bool,
}

impl WorkcellLeaseError {
    fn from_denied(surface_slug: &str, denied: crate::fabric::SurfaceLeaseDenied) -> Self {
        let message = format!("surface safety gate denied `{surface_slug}`: {denied}");
        Self {
            denied: Some(denied),
            message,
            is_cancelled: false,
        }
    }

    fn cancelled(msg: impl Into<String>) -> Self {
        Self {
            denied: None,
            message: msg.into(),
            is_cancelled: true,
        }
    }

    fn is_capacity_or_quota_denial(&self) -> bool {
        !self.is_cancelled
            && matches!(
                self.denied,
                Some(
                    crate::fabric::SurfaceLeaseDenied::ConcurrencyFull { .. }
                        | crate::fabric::SurfaceLeaseDenied::VelocityBudgetExhausted { .. }
                        | crate::fabric::SurfaceLeaseDenied::Cooldown { .. }
                        | crate::fabric::SurfaceLeaseDenied::LaunchSpacingWait { .. }
                        | crate::fabric::SurfaceLeaseDenied::CircuitOpen { .. }
                )
            )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkcellLeaseDenialAction {
    WaitConcurrency {
        active: u32,
        max: u32,
        poll_ms: u64,
    },
    WaitLaunchSpacing {
        wait_ms: u64,
        poll_ms: u64,
    },
    FailFast,
}

fn evaluate_workcell_lease_denial(
    err: &crate::fabric::SurfaceLeaseDenied,
) -> WorkcellLeaseDenialAction {
    match err {
        crate::fabric::SurfaceLeaseDenied::ConcurrencyFull { active, max, .. } => {
            WorkcellLeaseDenialAction::WaitConcurrency {
                active: *active,
                max: *max,
                poll_ms: WORKCELL_LEASE_CONCURRENCY_POLL_MS,
            }
        }
        crate::fabric::SurfaceLeaseDenied::LaunchSpacingWait { wait_ms, .. } => {
            WorkcellLeaseDenialAction::WaitLaunchSpacing {
                wait_ms: *wait_ms,
                poll_ms: (*wait_ms).clamp(10, WORKCELL_LEASE_SPACING_MAX_POLL_MS),
            }
        }
        crate::fabric::SurfaceLeaseDenied::Cooldown { .. }
        | crate::fabric::SurfaceLeaseDenied::CircuitOpen { .. }
        | crate::fabric::SurfaceLeaseDenied::Disabled { .. }
        | crate::fabric::SurfaceLeaseDenied::VelocityBudgetExhausted { .. }
        | crate::fabric::SurfaceLeaseDenied::RegistryError(_) => {
            WorkcellLeaseDenialAction::FailFast
        }
    }
}

struct WorkcellLeaseProgressCtx<'a> {
    workspace_root: &'a std::path::Path,
    task_id: &'a str,
    surface: &'a str,
    surface_label: &'a str,
    completed_flag: Option<&'a std::sync::atomic::AtomicBool>,
}

struct LeaseWaitProgressEmitter<'a, 'b> {
    ctx: Option<&'a WorkcellLeaseProgressCtx<'b>>,
    last_message: Option<String>,
    last_emitted_at: Option<std::time::Instant>,
    waited: bool,
}

impl<'a, 'b> LeaseWaitProgressEmitter<'a, 'b> {
    fn new(ctx: Option<&'a WorkcellLeaseProgressCtx<'b>>) -> Self {
        Self {
            ctx,
            last_message: None,
            last_emitted_at: None,
            waited: false,
        }
    }

    fn format_wait_message(label: &str, action: WorkcellLeaseDenialAction) -> Option<String> {
        match action {
            WorkcellLeaseDenialAction::WaitConcurrency { active, max, .. } => {
                Some(format!("Waiting for {label} slot ({active}/{max} active)..."))
            }
            WorkcellLeaseDenialAction::WaitLaunchSpacing { wait_ms, .. } => {
                let secs = wait_ms.div_ceil(1000).max(1);
                Some(format!("Waiting for {label} launch spacing ({secs}s)..."))
            }
            WorkcellLeaseDenialAction::FailFast => None,
        }
    }

    fn resolved_label(ctx: &WorkcellLeaseProgressCtx<'b>) -> &'b str {
        let trimmed = ctx.surface_label.trim();
        if trimmed.is_empty() {
            ctx.surface
        } else {
            trimmed
        }
    }

    fn emit_raw(
        ctx: &WorkcellLeaseProgressCtx<'_>,
        cancel_flag: Option<&std::sync::atomic::AtomicBool>,
        msg: &str,
    ) {
        if is_lease_wait_cancelled(cancel_flag) {
            return;
        }
        if ctx
            .completed_flag
            .is_some_and(|f| f.load(std::sync::atomic::Ordering::Acquire))
        {
            return;
        }
        super::live::write_workcell_progress(
            ctx.workspace_root,
            ctx.task_id,
            ctx.surface,
            msg.len().max(1) as u64,
            Some(msg.to_owned()),
            None,
            Some(super::live::LivePreviewKind::Thinking),
        );
    }

    fn on_wait(
        &mut self,
        action: WorkcellLeaseDenialAction,
        cancel_flag: Option<&std::sync::atomic::AtomicBool>,
    ) -> bool {
        self.waited = true;
        let Some(ctx) = self.ctx else {
            return false;
        };
        let label = Self::resolved_label(ctx);
        let Some(msg) = Self::format_wait_message(label, action) else {
            return false;
        };
        let now_inst = std::time::Instant::now();
        let should_emit = self.last_message.as_deref() != Some(msg.as_str())
            || self.last_emitted_at.is_none_or(|t| {
                now_inst.saturating_duration_since(t) >= WORKCELL_LEASE_PROGRESS_REEMIT_INTERVAL
            });
        if should_emit {
            Self::emit_raw(ctx, cancel_flag, &msg);
            self.last_message = Some(msg);
            self.last_emitted_at = Some(now_inst);
            true
        } else {
            false
        }
    }

    fn on_acquired(&mut self, cancel_flag: Option<&std::sync::atomic::AtomicBool>) -> bool {
        if !self.waited {
            return false;
        }
        let Some(ctx) = self.ctx else {
            return false;
        };
        let label = Self::resolved_label(ctx);
        let msg = format!("Acquired {label} slot — starting session…");
        Self::emit_raw(ctx, cancel_flag, &msg);
        self.last_message = Some(msg);
        self.last_emitted_at = Some(std::time::Instant::now());
        true
    }
}

fn is_lease_wait_cancelled(cancel_flag: Option<&std::sync::atomic::AtomicBool>) -> bool {
    cancel_flag.is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed))
}

async fn sleep_lease_wait_async(
    total_ms: u64,
    cancel_flag: Option<&std::sync::atomic::AtomicBool>,
) -> bool {
    if cancel_flag.is_none() {
        if total_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(total_ms)).await;
        }
        return true;
    }
    let end = std::time::Instant::now() + std::time::Duration::from_millis(total_ms);
    loop {
        if is_lease_wait_cancelled(cancel_flag) {
            return false;
        }
        let rem_ms = end
            .saturating_duration_since(std::time::Instant::now())
            .as_millis() as u64;
        if rem_ms == 0 {
            return true;
        }
        let slice_ms = rem_ms.min(WORKCELL_LEASE_CANCEL_CHECK_SLICE_MS);
        tokio::time::sleep(std::time::Duration::from_millis(slice_ms)).await;
    }
}

fn sleep_lease_wait_blocking(
    total_ms: u64,
    cancel_flag: Option<&std::sync::atomic::AtomicBool>,
) -> bool {
    if cancel_flag.is_none() {
        if total_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(total_ms));
        }
        return true;
    }
    let end = std::time::Instant::now() + std::time::Duration::from_millis(total_ms);
    loop {
        if is_lease_wait_cancelled(cancel_flag) {
            return false;
        }
        let rem_ms = end
            .saturating_duration_since(std::time::Instant::now())
            .as_millis() as u64;
        if rem_ms == 0 {
            return true;
        }
        let slice_ms = rem_ms.min(WORKCELL_LEASE_CANCEL_CHECK_SLICE_MS);
        std::thread::sleep(std::time::Duration::from_millis(slice_ms));
    }
}

#[allow(clippy::too_many_arguments)]
async fn acquire_workcell_surface_lease_async_in(
    registry: &crate::fabric::FabricRegistry,
    surface: crate::fabric::PoolSurfaceKind,
    lane_kind: crate::fabric::SurfaceLaneKind,
    owner_label: &str,
    ttl_secs: u64,
    max_wait_ms: u64,
    cancel_flag: Option<&std::sync::atomic::AtomicBool>,
    progress_ctx: Option<&WorkcellLeaseProgressCtx<'_>>,
) -> std::result::Result<crate::fabric::SurfaceLeaseGuard, WorkcellLeaseError> {
    let surface_slug = surface.surface_slug();
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(max_wait_ms);
    let mut progress = LeaseWaitProgressEmitter::new(progress_ctx);

    loop {
        if is_lease_wait_cancelled(cancel_flag) {
            return Err(WorkcellLeaseError::cancelled(
                "workcell cancelled while waiting for surface lease",
            ));
        }
        match registry.try_acquire_surface_lease(surface, lane_kind, owner_label, ttl_secs) {
            Ok(guard) => {
                if is_lease_wait_cancelled(cancel_flag) {
                    guard.complete(
                        "cancelled",
                        None,
                        Some("workcell cancelled during lease acquisition"),
                    );
                    return Err(WorkcellLeaseError::cancelled(
                        "workcell cancelled while waiting for surface lease",
                    ));
                }
                progress.on_acquired(cancel_flag);
                return Ok(guard);
            }
            Err(denied) => {
                let action = evaluate_workcell_lease_denial(&denied);
                match action {
                    WorkcellLeaseDenialAction::FailFast => {
                        return Err(WorkcellLeaseError::from_denied(surface_slug, denied));
                    }
                    WorkcellLeaseDenialAction::WaitConcurrency { poll_ms, .. } => {
                        let rem_ms = deadline
                            .saturating_duration_since(std::time::Instant::now())
                            .as_millis() as u64;
                        if rem_ms == 0 {
                            return Err(WorkcellLeaseError::from_denied(surface_slug, denied));
                        }
                        progress.on_wait(action, cancel_flag);
                        if !sleep_lease_wait_async(poll_ms.min(rem_ms), cancel_flag).await {
                            return Err(WorkcellLeaseError::cancelled(
                                "workcell cancelled while waiting for surface lease",
                            ));
                        }
                    }
                    WorkcellLeaseDenialAction::WaitLaunchSpacing { wait_ms, poll_ms } => {
                        let rem_ms = deadline
                            .saturating_duration_since(std::time::Instant::now())
                            .as_millis() as u64;
                        if rem_ms == 0 || wait_ms > rem_ms {
                            return Err(WorkcellLeaseError::from_denied(surface_slug, denied));
                        }
                        progress.on_wait(action, cancel_flag);
                        if !sleep_lease_wait_async(poll_ms.min(rem_ms), cancel_flag).await {
                            return Err(WorkcellLeaseError::cancelled(
                                "workcell cancelled while waiting for surface lease",
                            ));
                        }
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn acquire_workcell_surface_lease_async(
    surface_slug: &str,
    lane_kind: crate::fabric::SurfaceLaneKind,
    owner_label: &str,
    ttl_secs: u64,
    max_wait_ms: u64,
    cancel_flag: Option<&std::sync::atomic::AtomicBool>,
    progress_ctx: Option<&WorkcellLeaseProgressCtx<'_>>,
) -> std::result::Result<Option<crate::fabric::SurfaceLeaseGuard>, WorkcellLeaseError> {
    if is_lease_wait_cancelled(cancel_flag) {
        return Err(WorkcellLeaseError::cancelled(
            "workcell cancelled while waiting for surface lease",
        ));
    }
    let Some(kind) = crate::fabric::parse_surface_kind(surface_slug) else {
        return Ok(None);
    };
    let Some(db_path) = crate::fabric::default_fabric_registry_path() else {
        return Ok(None);
    };
    let registry = crate::fabric::FabricRegistry::open(&db_path).map_err(|err| {
        WorkcellLeaseError::from_denied(
            surface_slug,
            crate::fabric::SurfaceLeaseDenied::RegistryError(err),
        )
    })?;
    acquire_workcell_surface_lease_async_in(
        &registry,
        kind,
        lane_kind,
        owner_label,
        ttl_secs,
        max_wait_ms,
        cancel_flag,
        progress_ctx,
    )
    .await
    .map(Some)
}

#[allow(clippy::too_many_arguments)]
fn acquire_workcell_surface_lease_blocking_in(
    registry: &crate::fabric::FabricRegistry,
    surface: crate::fabric::PoolSurfaceKind,
    lane_kind: crate::fabric::SurfaceLaneKind,
    owner_label: &str,
    ttl_secs: u64,
    max_wait_ms: u64,
    cancel_flag: Option<&std::sync::atomic::AtomicBool>,
    progress_ctx: Option<&WorkcellLeaseProgressCtx<'_>>,
) -> std::result::Result<crate::fabric::SurfaceLeaseGuard, WorkcellLeaseError> {
    let surface_slug = surface.surface_slug();
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(max_wait_ms);
    let mut progress = LeaseWaitProgressEmitter::new(progress_ctx);

    loop {
        if is_lease_wait_cancelled(cancel_flag) {
            return Err(WorkcellLeaseError::cancelled(
                "workcell cancelled while waiting for surface lease",
            ));
        }
        match registry.try_acquire_surface_lease(surface, lane_kind, owner_label, ttl_secs) {
            Ok(guard) => {
                if is_lease_wait_cancelled(cancel_flag) {
                    guard.complete(
                        "cancelled",
                        None,
                        Some("workcell cancelled during lease acquisition"),
                    );
                    return Err(WorkcellLeaseError::cancelled(
                        "workcell cancelled while waiting for surface lease",
                    ));
                }
                progress.on_acquired(cancel_flag);
                return Ok(guard);
            }
            Err(denied) => {
                let action = evaluate_workcell_lease_denial(&denied);
                match action {
                    WorkcellLeaseDenialAction::FailFast => {
                        return Err(WorkcellLeaseError::from_denied(surface_slug, denied));
                    }
                    WorkcellLeaseDenialAction::WaitConcurrency { poll_ms, .. } => {
                        let rem_ms = deadline
                            .saturating_duration_since(std::time::Instant::now())
                            .as_millis() as u64;
                        if rem_ms == 0 {
                            return Err(WorkcellLeaseError::from_denied(surface_slug, denied));
                        }
                        progress.on_wait(action, cancel_flag);
                        if !sleep_lease_wait_blocking(poll_ms.min(rem_ms), cancel_flag) {
                            return Err(WorkcellLeaseError::cancelled(
                                "workcell cancelled while waiting for surface lease",
                            ));
                        }
                    }
                    WorkcellLeaseDenialAction::WaitLaunchSpacing { wait_ms, poll_ms } => {
                        let rem_ms = deadline
                            .saturating_duration_since(std::time::Instant::now())
                            .as_millis() as u64;
                        if rem_ms == 0 || wait_ms > rem_ms {
                            return Err(WorkcellLeaseError::from_denied(surface_slug, denied));
                        }
                        progress.on_wait(action, cancel_flag);
                        if !sleep_lease_wait_blocking(poll_ms.min(rem_ms), cancel_flag) {
                            return Err(WorkcellLeaseError::cancelled(
                                "workcell cancelled while waiting for surface lease",
                            ));
                        }
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn acquire_workcell_surface_lease_blocking(
    surface_slug: &str,
    lane_kind: crate::fabric::SurfaceLaneKind,
    owner_label: &str,
    ttl_secs: u64,
    max_wait_ms: u64,
    cancel_flag: Option<&std::sync::atomic::AtomicBool>,
    progress_ctx: Option<&WorkcellLeaseProgressCtx<'_>>,
) -> std::result::Result<Option<crate::fabric::SurfaceLeaseGuard>, WorkcellLeaseError> {
    if is_lease_wait_cancelled(cancel_flag) {
        return Err(WorkcellLeaseError::cancelled(
            "workcell cancelled while waiting for surface lease",
        ));
    }
    let Some(kind) = crate::fabric::parse_surface_kind(surface_slug) else {
        return Ok(None);
    };
    let Some(db_path) = crate::fabric::default_fabric_registry_path() else {
        return Ok(None);
    };
    let registry = crate::fabric::FabricRegistry::open(&db_path).map_err(|err| {
        WorkcellLeaseError::from_denied(
            surface_slug,
            crate::fabric::SurfaceLeaseDenied::RegistryError(err),
        )
    })?;
    acquire_workcell_surface_lease_blocking_in(
        &registry,
        kind,
        lane_kind,
        owner_label,
        ttl_secs,
        max_wait_ms,
        cancel_flag,
        progress_ctx,
    )
    .map(Some)
}

fn ingest_claude_ndjson_line(
    report: &mut crate::protocol::acp::ClaudeHeadlessReport,
    val: &Value,
) {
    if let Some(m) = crate::protocol::acp::extract_claude_stream_model(val) {
        report.resolved_model = Some(m);
    }
    if val.get("is_error").and_then(Value::as_bool) == Some(true) {
        report.is_error = true;
    }
    let event_type = val.get("type").and_then(Value::as_str);
    if event_type == Some("system")
        && val.get("subtype").and_then(Value::as_str) == Some("init")
    {
        if let Some(errs) = val.get("mcp_server_errors").and_then(Value::as_array) {
            for e in errs {
                if report.mcp_server_errors.len() < 64 {
                    report.mcp_server_errors.push(e.to_string());
                }
            }
        }
    } else if event_type == Some("result") {
        if let Some(res) = val.get("result").and_then(Value::as_str) {
            report.final_result = Some(res.to_owned());
        }
    }
}

struct AcpStreamState {
    total_bytes: u64,
    reasoning_buf: String,
    clean_reasoning_buf: String,
    message_buf: String,
    clean_output_buf: String,
    last_flush: std::time::Instant,
    last_lease_renew: std::time::Instant,
}

impl AcpStreamState {
    const MAX_CLEAN_OUTPUT_BYTES: usize = 64 * 1024;
    const LEASE_RENEW_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

    fn new() -> Self {
        let now_inst = std::time::Instant::now();
        Self {
            total_bytes: 0,
            reasoning_buf: String::new(),
            clean_reasoning_buf: String::new(),
            message_buf: String::new(),
            clean_output_buf: String::new(),
            last_flush: now_inst
                .checked_sub(std::time::Duration::from_secs(1))
                .unwrap_or(now_inst),
            last_lease_renew: now_inst
                .checked_sub(Self::LEASE_RENEW_INTERVAL)
                .unwrap_or(now_inst),
        }
    }

    fn absorb_fallback_text(&mut self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(trimmed.len() as u64);
        append_preview_tail(&mut self.message_buf, trimmed, 1800);
        push_bounded_utf8(
            &mut self.clean_output_buf,
            trimmed,
            Self::MAX_CLEAN_OUTPUT_BYTES,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_chunk(
        &mut self,
        chunk: &crate::protocol::acp::AcpPreviewChunk,
        force: bool,
        cancel_flag: &std::sync::atomic::AtomicBool,
        completed_flag: &std::sync::atomic::AtomicBool,
        root: &std::path::Path,
        task_id: &str,
        surface: &str,
        model_pair: (Option<String>, Option<String>),
        failover_meta: Option<(&str, &str, &str)>,
    ) {
        if cancel_flag.load(std::sync::atomic::Ordering::Relaxed)
            || completed_flag.load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        if !chunk.text.is_empty() {
            self.total_bytes = self.total_bytes.saturating_add(chunk.text.len() as u64);
            if chunk.is_thought {
                append_preview_tail(&mut self.reasoning_buf, &chunk.text, 1800);
                push_bounded_utf8(
                    &mut self.clean_reasoning_buf,
                    &chunk.text,
                    Self::MAX_CLEAN_OUTPUT_BYTES,
                );
            } else {
                append_preview_tail(&mut self.message_buf, &chunk.text, 1800);
                if !chunk.is_tool_status {
                    push_bounded_utf8(
                        &mut self.clean_output_buf,
                        &chunk.text,
                        Self::MAX_CLEAN_OUTPUT_BYTES,
                    );
                }
            }
        }
        if force || self.last_flush.elapsed() >= std::time::Duration::from_millis(150) {
            self.last_flush = std::time::Instant::now();
            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed)
                || completed_flag.load(std::sync::atomic::Ordering::Acquire)
            {
                return;
            }
            let preview = (!self.message_buf.trim().is_empty()).then(|| self.message_buf.clone());
            let reasoning =
                (!self.reasoning_buf.trim().is_empty()).then(|| self.reasoning_buf.clone());
            let kind = if preview.is_some() {
                Some(super::live::LivePreviewKind::Decision)
            } else {
                Some(super::live::LivePreviewKind::Thinking)
            };
            let prev_live = failover_meta.and_then(|_| super::live::read_workcell(root, task_id));
            super::live::write_workcell_progress_with_model(
                root,
                task_id,
                surface,
                self.total_bytes.max(1),
                preview,
                reasoning,
                kind,
                model_pair.0,
                model_pair.1,
            );
            if let Some((exec_surf, exec_transport, reason)) = failover_meta {
                let meta_changed = prev_live.as_ref().is_none_or(|p| {
                    p.workcell_execution_surface.as_deref() != Some(exec_surf)
                        || p.workcell_execution_transport.as_deref() != Some(exec_transport)
                });
                if meta_changed {
                    let clean_reason = (!reason.trim().is_empty()).then(|| reason.to_owned());
                    super::live::write_workcell_execution_meta(
                        root,
                        task_id,
                        surface,
                        Some(exec_surf.to_owned()),
                        Some(exec_transport.to_owned()),
                        clean_reason,
                    );
                }
            }
            if self.last_lease_renew.elapsed() >= Self::LEASE_RENEW_INTERVAL {
                self.last_lease_renew = std::time::Instant::now();
                if let Ok(st) = super::store::Store::open_lightweight(root) {
                    renew_active_task_lease(&st.db, task_id, 600, 7200);
                }
            }
        }
    }
}

fn check_acp_prompt_stop_reason(
    outcome: &crate::protocol::acp::AcpPromptOutcome,
    clean_out_empty: bool,
) -> Option<String> {
    let stop_reason = outcome
        .result
        .get("stopReason")
        .or_else(|| outcome.result.get("stop_reason"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let low = stop_reason.to_ascii_lowercase();
    let bad = matches!(low.as_str(), "cancelled" | "canceled" | "refusal" | "error")
        || (matches!(low.as_str(), "max_tokens" | "max_turn_requests") && clean_out_empty);
    bad.then(|| format!("ACP turn ended with stopReason={stop_reason}"))
}

fn format_reasoning_only_failure(context: &str, clean_reason: &str) -> String {
    let trimmed = clean_reason.trim();
    let header = if context.trim().is_empty() {
        "ACP workcell exited without final output or calling personas_complete_task (reasoning only)"
            .to_owned()
    } else {
        format!(
            "ACP workcell exited without final output or calling personas_complete_task (reasoning only) [{context}]"
        )
    };
    if trimmed.is_empty() {
        return header;
    }
    let excerpt: String = trimmed.chars().take(1200).collect();
    let ellipsis = if trimmed.chars().count() > 1200 {
        "…"
    } else {
        ""
    };
    format!("{header}\n\nPartial reasoning excerpt:\n{excerpt}{ellipsis}")
}

#[derive(Debug, PartialEq, Eq)]
enum AcpTurnResolution {
    Complete {
        summary: String,
        surface_err: Option<String>,
    },
    Fail {
        error: String,
    },
}

fn resolve_acp_turn_outcome(
    acp_err: Option<&str>,
    clean_out: &str,
    clean_reason: &str,
    context: &str,
) -> AcpTurnResolution {
    let out_trimmed = clean_out.trim();
    let reason_trimmed = clean_reason.trim();
    if let Some(err) = acp_err {
        if out_trimmed.is_empty() {
            let msg = if reason_trimmed.is_empty() {
                format!("ACP workcell ({context}) error: {err}")
            } else {
                let excerpt: String = reason_trimmed.chars().take(1200).collect();
                let ellipsis = if reason_trimmed.chars().count() > 1200 {
                    "…"
                } else {
                    ""
                };
                format!(
                    "ACP workcell ({context}) error: {err}\n\nPartial reasoning excerpt:\n{excerpt}{ellipsis}"
                )
            };
            AcpTurnResolution::Fail { error: msg }
        } else {
            AcpTurnResolution::Complete {
                summary: format!(
                    "{out_trimmed}\n\n[ACP workcell ({context}) interrupted with error: {err}]"
                ),
                surface_err: Some(err.to_owned()),
            }
        }
    } else if !out_trimmed.is_empty() {
        AcpTurnResolution::Complete {
            summary: out_trimmed.to_owned(),
            surface_err: None,
        }
    } else if !reason_trimmed.is_empty() {
        AcpTurnResolution::Fail {
            error: format_reasoning_only_failure(context, reason_trimmed),
        }
    } else {
        AcpTurnResolution::Fail {
            error: format!(
                "ACP workcell ({context}) exited without final output or calling personas_complete_task."
            ),
        }
    }
}

pub(crate) fn summarize_failover_cause(msg: &str) -> String {
    let first_line = msg
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("surface error");
    let clipped: String = first_line.chars().take(180).collect();
    if first_line.chars().count() > 180 {
        format!("{clipped}…")
    } else {
        clipped
    }
}

fn is_sqlite_busy_or_locked(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(inner, _)
            if matches!(
                inner.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

fn read_delegated_task_status(root: &std::path::Path, task_id: &str) -> Option<String> {
    for attempt in 0..2u8 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
        let st = match super::store::Store::open_lightweight(root) {
            Ok(st) => st,
            Err(err)
                if attempt == 0
                    && err
                        .downcast_ref::<rusqlite::Error>()
                        .is_some_and(is_sqlite_busy_or_locked) =>
            {
                continue;
            }
            Err(_) => return None,
        };
        match st.db.query_row(
            "SELECT status FROM delegated_tasks WHERE task_id=?1",
            params![task_id],
            |r| r.get::<_, String>(0),
        ) {
            Ok(status) => return Some(status),
            Err(err) if attempt == 0 && is_sqlite_busy_or_locked(&err) => continue,
            Err(_) => return None,
        }
    }
    None
}

fn is_delegated_task_open_status(status: &str) -> bool {
    matches!(status, "queued" | "running" | "waiting_consultation")
}

fn commit_terminal_workcell_status(
    root: &std::path::Path,
    task_id: &str,
    final_model: Option<(&str, Option<&str>)>,
    completed: bool,
    summary_or_error: &str,
) -> bool {
    for attempt in 0..3u64 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(120 * attempt));
        }
        let Ok(mut st) = super::store::Store::open_lightweight(root) else {
            continue;
        };
        let tx_res = st.transaction(|tx| {
            let still_open = tx
                .query_row(
                    "SELECT status FROM delegated_tasks WHERE task_id=?1",
                    params![task_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .as_deref()
                .is_some_and(is_delegated_task_open_status);
            if !still_open {
                return Ok(false);
            }
            if let Some((m_id, m_name)) = final_model {
                update_task_effective_model(tx, task_id, m_id, m_name);
            }
            if completed {
                complete_task_internal(tx, task_id, summary_or_error, &[])?;
            } else {
                fail_task_internal(tx, task_id, summary_or_error)?;
            }
            Ok(true)
        });
        match tx_res {
            Ok(true) => {
                super::runner::notify_workspace_wakeup(root);
                return true;
            }
            Ok(false) => {
                return true;
            }
            Err(_) => {}
        }
    }
    false
}

enum AcpFailoverHopOutcome {
    Completed,
    CancelledOrAlreadyTerminal,
    StoreError { error: String },
    LeaseDenied { error: String, capacity_or_quota: bool },
    Failed { error: String },
}

#[derive(Clone, Debug)]
pub(crate) struct BrowserFailoverSpec {
    pub workspace_root: std::path::PathBuf,
    pub working_directory: std::path::PathBuf,
    pub task_id: String,
    pub work: String,
    pub actor: String,
    pub requested_surface: String,
    pub mode: String,
    pub brief: String,
    pub expected_output: Option<String>,
    pub lease_token: String,
    pub mcp_url: String,
    pub fallback_desc: crate::protocol::acp::AcpAgentDescriptor,
    pub reason: String,
    pub already_claimed_in_db: bool,
}

pub(crate) fn spawn_browser_cli_acp_failover(
    spec: BrowserFailoverSpec,
) -> std::result::Result<(), String> {
    if forbids_cli_acp_failover(&spec.requested_surface, Some(&spec.mode)) {
        return Err(gemini_web_agent_no_failover_error(
            &spec.requested_surface,
            &spec.reason,
        ));
    }
    let reg = register_active_workcell(
        &spec.workspace_root,
        &spec.task_id,
        &spec.work,
        &spec.actor,
        true,
    );
    let finished_ref = std::sync::Arc::clone(&reg.finished);
    let task_id_key = spec.task_id.clone();
    let thread_name = format!("browser-failover-{}", spec.task_id);
    let handle = std::thread::Builder::new()
        .name(thread_name)
        .spawn(move || {
            let _active_guard = reg.guard;
            run_honest_cli_acp_failover(
                &spec.workspace_root,
                &spec.working_directory,
                &spec.task_id,
                &spec.work,
                &spec.actor,
                &spec.requested_surface,
                &spec.mode,
                &spec.brief,
                spec.expected_output.as_deref(),
                &spec.lease_token,
                &spec.mcp_url,
                &spec.fallback_desc,
                &spec.reason,
                false,
                spec.already_claimed_in_db,
                Some("chrome_extension"),
                reg.cancel_flag,
                reg.completed_flag,
                reg.child_pid,
            );
        })
        .map_err(|e| format!("failed to spawn browser CLI ACP failover thread: {e}"))?;
    attach_workcell_join_handle(&task_id_key, &finished_ref, handle);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_honest_cli_acp_failover_hop(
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
    already_claimed_in_db: bool,
    expected_source_transport: Option<&str>,
    cancel_fb: std::sync::Arc<std::sync::atomic::AtomicBool>,
    completed_fb: std::sync::Arc<std::sync::atomic::AtomicBool>,
    child_pid_fb: std::sync::Arc<std::sync::atomic::AtomicU32>,
) -> AcpFailoverHopOutcome {
    if cancel_fb.load(std::sync::atomic::Ordering::Relaxed) {
        return AcpFailoverHopOutcome::CancelledOrAlreadyTerminal;
    }
    if !already_claimed_in_db {
        let mut claim_res: std::result::Result<(bool, bool), String> =
            Err("state store unavailable".to_owned());
        for attempt in 0..3u64 {
            if cancel_fb.load(std::sync::atomic::Ordering::Relaxed) {
                return AcpFailoverHopOutcome::CancelledOrAlreadyTerminal;
            }
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(120 * attempt));
            }
            match super::store::Store::open_lightweight(root_fb).and_then(|mut st| {
                st.transaction(|tx| {
                    let ts_fb = now();
                    let has_exec_cols =
                        store::Store::delegated_tasks_has_execution_columns(tx);
                    let changed = if has_exec_cols {
                        match (require_queued, expected_source_transport) {
                            (true, Some(expected_tr)) => tx.execute(
                                "UPDATE delegated_tasks
                                 SET status='running',
                                     execution_surface=?3,
                                     execution_transport='cli_acp_failover',
                                     failover_reason=?4,
                                     revision=revision+1,
                                     updated=?2
                                 WHERE task_id=?1
                                   AND status='queued'
                                   AND (execution_transport IS NULL OR TRIM(execution_transport) IN ('', ?5))",
                                params![task_id_fb, ts_fb, &desc.id, reason, expected_tr],
                            )?,
                            (false, Some(expected_tr)) => tx.execute(
                                "UPDATE delegated_tasks
                                 SET status='running',
                                     execution_surface=?3,
                                     execution_transport='cli_acp_failover',
                                     failover_reason=?4,
                                     revision=revision+1,
                                     updated=?2
                                 WHERE task_id=?1
                                   AND status IN ('queued','running','waiting_consultation')
                                   AND (execution_transport IS NULL OR TRIM(execution_transport) IN ('', ?5))",
                                params![task_id_fb, ts_fb, &desc.id, reason, expected_tr],
                            )?,
                            (true, None) => tx.execute(
                                "UPDATE delegated_tasks
                                 SET status='running',
                                     execution_surface=?3,
                                     execution_transport='cli_acp_failover',
                                     failover_reason=?4,
                                     revision=revision+1,
                                     updated=?2
                                 WHERE task_id=?1 AND status='queued'",
                                params![task_id_fb, ts_fb, &desc.id, reason],
                            )?,
                            (false, None) => tx.execute(
                                "UPDATE delegated_tasks
                                 SET status='running',
                                     execution_surface=?3,
                                     execution_transport='cli_acp_failover',
                                     failover_reason=?4,
                                     revision=revision+1,
                                     updated=?2
                                 WHERE task_id=?1
                                   AND status IN ('queued','running','waiting_consultation')",
                                params![task_id_fb, ts_fb, &desc.id, reason],
                            )?,
                        }
                    } else if require_queued {
                        tx.execute(
                            "UPDATE delegated_tasks SET status='running', revision=revision+1, updated=?2
                             WHERE task_id=?1 AND status='queued'",
                            params![task_id_fb, ts_fb],
                        )?
                    } else {
                        tx.execute(
                            "UPDATE delegated_tasks SET status='running', revision=revision+1, updated=?2
                             WHERE task_id=?1 AND status IN ('queued','running','waiting_consultation')",
                            params![task_id_fb, ts_fb],
                        )?
                    };
                    let mut expired_consultations = 0usize;
                    if changed > 0 {
                        expired_consultations = tx.execute(
                            "UPDATE delegated_consultations SET status='expired' WHERE task_id=?1 AND status='pending'",
                            params![task_id_fb],
                        )?;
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
                    Ok((changed > 0, expired_consultations > 0))
                })
            }) {
                Ok(claimed) => {
                    claim_res = Ok(claimed);
                    break;
                }
                Err(err) => {
                    claim_res = Err(err.to_string());
                }
            }
        }
        match claim_res {
            Ok((true, expired_any)) => {
                if expired_any {
                    super::mcp_gateway::notify_workspace_consultation(root_fb);
                }
            }
            Ok((false, _)) => return AcpFailoverHopOutcome::CancelledOrAlreadyTerminal,
            Err(err) => {
                return AcpFailoverHopOutcome::StoreError {
                    error: format!(
                        "ACP failover ({}) could not claim task in state store: {err}",
                        desc.id
                    ),
                };
            }
        }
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
    let owner_stance_fb = super::store::Store::open_lightweight(root_fb)
        .ok()
        .and_then(|st| load_owner_persona_stance_snippet(&st.db, work_fb, actor_fb));
    let agent_prompt = format_acp_execution_prompt_with_stance(
        task_id_fb,
        actor_fb,
        mode_fb,
        None,
        workdir_fb,
        &workspace_files,
        brief_fb,
        expected_fb,
        owner_stance_fb.as_deref(),
    );

    let mut stream = AcpStreamState::new();
    let mut acp_err: Option<String> = None;
    let mut lease_denied_err: Option<WorkcellLeaseError> = None;
    let mut prompt_outcome: Option<crate::protocol::acp::AcpPromptOutcome> = None;
    let active_model = std::sync::Arc::new(std::sync::Mutex::new((
        None::<String>,
        None::<String>,
    )));
    let persisted_pid = std::sync::atomic::AtomicU32::new(0);
    let canon_slug = canonical_acp_surface_key(&desc.id);
    let owner_label = format!("workcell_failover:{task_id_fb}:{}", desc.id);
    let failover_lease_progress_ctx = WorkcellLeaseProgressCtx {
        workspace_root: root_fb,
        task_id: task_id_fb,
        surface: &desc.id,
        surface_label: &desc.display_name,
        completed_flag: Some(completed_fb.as_ref()),
    };

    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => {
            let lease_guard = match rt.block_on(acquire_workcell_surface_lease_async(
                &canon_slug,
                crate::fabric::SurfaceLaneKind::WorkcellAcp,
                &owner_label,
                900,
                workcell_lease_wait_budget_ms(true),
                Some(cancel_fb.as_ref()),
                Some(&failover_lease_progress_ctx),
            )) {
                Ok(g) => g,
                Err(e) => {
                    lease_denied_err = Some(e);
                    None
                }
            };
            if lease_denied_err.is_none() {
                let cfg = crate::protocol::acp::StdioAcpSessionConfig {
                    prompt_timeout: acp_workcell_prompt_timeout(),
                    cancel_flag: Some(std::sync::Arc::clone(&cancel_fb)),
                    completed_flag: Some(std::sync::Arc::clone(&completed_fb)),
                    active_child_pid: Some(std::sync::Arc::clone(&child_pid_fb)),
                    ..Default::default()
                };

                if desc.transport == crate::protocol::acp::AcpTransport::CodexAppServer {
                    let am_cb = std::sync::Arc::clone(&active_model);
                    let run_res = rt.block_on(
                        crate::protocol::acp::CodexAppServerSession::run_single_turn_with_callbacks(
                            desc,
                            workdir_fb,
                            mcp_url_fb,
                            Some(lease_fb),
                            None,
                            None,
                            &agent_prompt,
                            cfg,
                            |notif| {
                                sync_persisted_child_pid(
                                    root_fb,
                                    task_id_fb,
                                    &child_pid_fb,
                                    &persisted_pid,
                                );
                                if let Some(chunk) =
                                    crate::protocol::acp::extract_acp_update_chunk(notif)
                                {
                                    let mp = active_model
                                        .lock()
                                        .ok()
                                        .map(|g| g.clone())
                                        .unwrap_or((None, None));
                                    stream.emit_chunk(
                                        &chunk,
                                        false,
                                        &cancel_fb,
                                        &completed_fb,
                                        root_fb,
                                        task_id_fb,
                                        &desc.id,
                                        mp,
                                        Some((desc.id.as_str(), "cli_acp_failover", reason)),
                                    );
                                }
                            },
                            |m_id, m_name, all_models| {
                                sync_persisted_child_pid(
                                    root_fb,
                                    task_id_fb,
                                    &child_pid_fb,
                                    &persisted_pid,
                                );
                                crate::protocol::acp::cache_acp_models(desc, all_models.clone());
                                if let Ok(mut g) = am_cb.lock() {
                                    g.0 = Some(m_id.to_owned());
                                    g.1 = m_name.map(ToOwned::to_owned);
                                }
                                if let Ok(st) = super::store::Store::open_lightweight(root_fb) {
                                    update_task_effective_model(&st.db, task_id_fb, m_id, m_name);
                                }
                            },
                        ),
                    );
                    match run_res {
                        Ok(outcome) => {
                            if stream.clean_output_buf.trim().is_empty() {
                                if let Some(fb_text) =
                                    crate::protocol::acp::extract_acp_result_fallback_text(
                                        &outcome.result,
                                    )
                                {
                                    stream.absorb_fallback_text(&fb_text);
                                }
                            }
                            prompt_outcome = Some(outcome);
                        }
                        Err(e) => acp_err = Some(e),
                    }
                } else {
                    let blocks = [json!({ "type": "text", "text": agent_prompt })];
                    let am_cb = std::sync::Arc::clone(&active_model);
                    let run_res = rt.block_on(async {
                        let (mut session, mut outcome) =
                            crate::protocol::acp::StdioAcpSession::connect_and_prompt_with_callbacks(
                                desc,
                                workdir_fb,
                                Some(mcp_url_fb),
                                Some(lease_fb),
                                None,
                                None,
                                &blocks,
                                cfg,
                                |notif| {
                                    sync_persisted_child_pid(
                                        root_fb,
                                        task_id_fb,
                                        &child_pid_fb,
                                        &persisted_pid,
                                    );
                                    if let Some(chunk) =
                                        crate::protocol::acp::extract_acp_update_chunk(notif)
                                    {
                                        let mp = active_model
                                            .lock()
                                            .ok()
                                            .map(|g| g.clone())
                                            .unwrap_or((None, None));
                                        stream.emit_chunk(
                                            &chunk,
                                            false,
                                            &cancel_fb,
                                            &completed_fb,
                                            root_fb,
                                            task_id_fb,
                                            &desc.id,
                                            mp,
                                            Some((desc.id.as_str(), "cli_acp_failover", reason)),
                                        );
                                    }
                                },
                                |m_id, m_name, all_models| {
                                    sync_persisted_child_pid(
                                        root_fb,
                                        task_id_fb,
                                        &child_pid_fb,
                                        &persisted_pid,
                                    );
                                    crate::protocol::acp::cache_acp_models(
                                        desc,
                                        all_models.clone(),
                                    );
                                    if let Ok(mut g) = am_cb.lock() {
                                        g.0 = Some(m_id.to_owned());
                                        g.1 = m_name.map(ToOwned::to_owned);
                                    }
                                    if let Ok(st) = super::store::Store::open_lightweight(root_fb) {
                                        update_task_effective_model(
                                            &st.db,
                                            task_id_fb,
                                            m_id,
                                            m_name,
                                        );
                                    }
                                },
                            )
                            .await?;

                        if stream.clean_output_buf.trim().is_empty() {
                            if let Some(fb_text) =
                                crate::protocol::acp::extract_acp_result_fallback_text(
                                    &outcome.result,
                                )
                            {
                                stream.absorb_fallback_text(&fb_text);
                            }
                        }

                        let completed_via_mcp = completed_fb
                            .load(std::sync::atomic::Ordering::Acquire)
                            || outcome
                                .result
                                .get("completed_via_mcp")
                                .and_then(Value::as_bool)
                                == Some(true)
                            || read_delegated_task_status(root_fb, task_id_fb)
                                .is_some_and(|s| !is_delegated_task_open_status(&s));
                        if stream.clean_output_buf.trim().is_empty()
                            && !completed_via_mcp
                            && !cancel_fb.load(std::sync::atomic::Ordering::Relaxed)
                            && !is_hard_acp_stop_reason(&outcome)
                        {
                            session.set_prompt_timeouts(
                                std::time::Duration::from_secs(120),
                                std::time::Duration::from_secs(30),
                                std::time::Duration::from_secs(60),
                            );
                            match session
                                .prompt_with_updates(WARM_WRAP_UP_NUDGE, |notif| {
                                    if let Some(chunk) =
                                        crate::protocol::acp::extract_acp_update_chunk(notif)
                                    {
                                        let mp = active_model
                                            .lock()
                                            .ok()
                                            .map(|g| g.clone())
                                            .unwrap_or((None, None));
                                        stream.emit_chunk(
                                            &chunk,
                                            false,
                                            &cancel_fb,
                                            &completed_fb,
                                            root_fb,
                                            task_id_fb,
                                            &desc.id,
                                            mp,
                                            Some((desc.id.as_str(), "cli_acp_failover", reason)),
                                        );
                                    }
                                })
                                .await
                            {
                                Ok(nudge_outcome) => {
                                    if stream.clean_output_buf.trim().is_empty() {
                                        if let Some(fb_text) =
                                            crate::protocol::acp::extract_acp_result_fallback_text(
                                                &nudge_outcome.result,
                                            )
                                        {
                                            stream.absorb_fallback_text(&fb_text);
                                        }
                                    }
                                    outcome = nudge_outcome;
                                }
                                Err(nudge_err) => {
                                    if !completed_fb.load(std::sync::atomic::Ordering::Acquire)
                                        && stream.clean_output_buf.trim().is_empty()
                                    {
                                        session.shutdown().await;
                                        return Err(nudge_err);
                                    }
                                }
                            }
                        }

                        session.shutdown().await;
                        Ok(outcome)
                    });
                    match run_res {
                        Ok(outcome) => prompt_outcome = Some(outcome),
                        Err(e) => acp_err = Some(e),
                    }
                }
            }
            if let Some(guard) = lease_guard {
                let outcome_tag = if acp_err.is_none() { "ok" } else { "error" };
                guard.complete(outcome_tag, None, acp_err.as_deref());
            }
        }
        Err(e) => {
            acp_err = Some(format!(
                "failed to create tokio runtime for ACP failover: {e}"
            ));
        }
    }

    if let Some(lease_err) = lease_denied_err {
        if lease_err.is_cancelled || cancel_fb.load(std::sync::atomic::Ordering::Relaxed) {
            return AcpFailoverHopOutcome::CancelledOrAlreadyTerminal;
        }
        return AcpFailoverHopOutcome::LeaseDenied {
            capacity_or_quota: lease_err.is_capacity_or_quota_denial(),
            error: lease_err.message,
        };
    }

    let mp_final = active_model
        .lock()
        .ok()
        .map(|g| g.clone())
        .unwrap_or((None, None));
    stream.emit_chunk(
        &crate::protocol::acp::AcpPreviewChunk {
            is_thought: false,
            is_tool_status: false,
            text: String::new(),
        },
        true,
        &cancel_fb,
        &completed_fb,
        root_fb,
        task_id_fb,
        &desc.id,
        mp_final,
        Some((desc.id.as_str(), "cli_acp_failover", reason)),
    );
    if acp_err.is_none() && !completed_fb.load(std::sync::atomic::Ordering::Acquire) {
        if let Some(ref outcome) = prompt_outcome {
            if let Some(stop_err) =
                check_acp_prompt_stop_reason(outcome, stream.clean_output_buf.trim().is_empty())
            {
                acp_err = Some(stop_err);
            }
        }
    }
    if cancel_fb.load(std::sync::atomic::Ordering::Relaxed) {
        return AcpFailoverHopOutcome::CancelledOrAlreadyTerminal;
    }

    let final_model = active_model
        .lock()
        .ok()
        .map(|g| g.clone())
        .unwrap_or((None, None));
    if let Some(ref m_id) = final_model.0 {
        if let Ok(st) = super::store::Store::open_lightweight(root_fb) {
            update_task_effective_model(&st.db, task_id_fb, m_id, final_model.1.as_deref());
        }
    }

    if let Some(cur_status) = read_delegated_task_status(root_fb, task_id_fb) {
        if !is_delegated_task_open_status(&cur_status) {
            if cur_status == "completed" {
                record_acp_surface_outcome(&desc.id, None);
                return AcpFailoverHopOutcome::Completed;
            }
            return AcpFailoverHopOutcome::CancelledOrAlreadyTerminal;
        }
    }

    let model_pair = final_model
        .0
        .as_deref()
        .map(|m_id| (m_id, final_model.1.as_deref()));

    match resolve_acp_turn_outcome(
        acp_err.as_deref(),
        stream.clean_output_buf.trim(),
        stream.clean_reasoning_buf.trim(),
        &desc.id,
    ) {
        AcpTurnResolution::Complete {
            summary,
            surface_err,
        } => {
            record_acp_surface_outcome(&desc.id, surface_err.as_deref());
            commit_terminal_workcell_status(root_fb, task_id_fb, model_pair, true, &summary);
            AcpFailoverHopOutcome::Completed
        }
        AcpTurnResolution::Fail { error } => AcpFailoverHopOutcome::Failed { error },
    }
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
    already_claimed_in_db: bool,
    expected_source_transport: Option<&str>,
    cancel_fb: std::sync::Arc<std::sync::atomic::AtomicBool>,
    completed_fb: std::sync::Arc<std::sync::atomic::AtomicBool>,
    child_pid_fb: std::sync::Arc<std::sync::atomic::AtomicU32>,
) {
    if forbids_cli_acp_failover(surface_fb, Some(mode_fb)) {
        let msg = gemini_web_agent_no_failover_error(surface_fb, reason);
        commit_terminal_workcell_status(root_fb, task_id_fb, None, false, &msg);
        super::live::remove_workcell(root_fb, task_id_fb);
        return;
    }
    let mut tried_surfaces: Vec<String> = vec![surface_fb.to_owned()];
    if !desc.id.eq_ignore_ascii_case(surface_fb) {
        tried_surfaces.push(desc.id.clone());
    }
    let mut current_desc = desc.clone();
    let mut current_reason = reason.to_owned();
    let mut current_require_queued = require_queued;
    let mut current_already_claimed = already_claimed_in_db;
    let mut current_expected_transport: Option<&str> = expected_source_transport;
    let mut final_failure: Option<String> = None;

    for hop in 1..=MAX_ACP_FAILOVER_HOPS {
        match run_honest_cli_acp_failover_hop(
            root_fb,
            workdir_fb,
            task_id_fb,
            work_fb,
            actor_fb,
            surface_fb,
            mode_fb,
            brief_fb,
            expected_fb,
            lease_fb,
            mcp_url_fb,
            &current_desc,
            &current_reason,
            current_require_queued,
            current_already_claimed,
            current_expected_transport,
            std::sync::Arc::clone(&cancel_fb),
            std::sync::Arc::clone(&completed_fb),
            std::sync::Arc::clone(&child_pid_fb),
        ) {
            AcpFailoverHopOutcome::Completed
            | AcpFailoverHopOutcome::CancelledOrAlreadyTerminal => {
                final_failure = None;
                break;
            }
            AcpFailoverHopOutcome::StoreError { error } => {
                final_failure.get_or_insert(error);
                break;
            }
            AcpFailoverHopOutcome::LeaseDenied { error, .. } => {
                final_failure = Some(error.clone());
                if hop >= MAX_ACP_FAILOVER_HOPS
                    || cancel_fb.load(std::sync::atomic::Ordering::Relaxed)
                {
                    break;
                }
                let exclude_refs: Vec<&str> =
                    tried_surfaces.iter().map(String::as_str).collect();
                let Some(next_desc) = select_fallback_acp_surface(
                    &exclude_refs,
                    crate::fabric::now_unix_secs(),
                ) else {
                    break;
                };
                let failed_id = current_desc.id.clone();
                current_reason = format!(
                    "Failover ACP surface ({failed_id}) gated ({}) — hop {}/{MAX_ACP_FAILOVER_HOPS} failover to {} ({})",
                    summarize_failover_cause(&error),
                    hop + 1,
                    next_desc.display_name,
                    next_desc.id,
                );
                tried_surfaces.push(next_desc.id.clone());
                current_desc = next_desc;
                current_require_queued = false;
                current_already_claimed = false;
                current_expected_transport = Some("cli_acp_failover");
            }
            AcpFailoverHopOutcome::Failed { error } => {
                record_acp_surface_outcome(&current_desc.id, Some(&error));
                final_failure = Some(error.clone());
                if hop >= MAX_ACP_FAILOVER_HOPS
                    || cancel_fb.load(std::sync::atomic::Ordering::Relaxed)
                {
                    break;
                }
                let exclude_refs: Vec<&str> =
                    tried_surfaces.iter().map(String::as_str).collect();
                let Some(next_desc) = select_fallback_acp_surface(
                    &exclude_refs,
                    crate::fabric::now_unix_secs(),
                ) else {
                    break;
                };
                let failed_id = current_desc.id.clone();
                current_reason = format!(
                    "Failover ACP surface ({failed_id}) failed ({}) — hop {}/{MAX_ACP_FAILOVER_HOPS} failover to {} ({})",
                    summarize_failover_cause(&error),
                    hop + 1,
                    next_desc.display_name,
                    next_desc.id,
                );
                tried_surfaces.push(next_desc.id.clone());
                current_desc = next_desc;
                current_require_queued = false;
                current_already_claimed = false;
                current_expected_transport = Some("cli_acp_failover");
            }
        }
    }

    if let Some(err_msg) = final_failure {
        if !cancel_fb.load(std::sync::atomic::Ordering::Relaxed) {
            commit_terminal_workcell_status(root_fb, task_id_fb, None, false, &err_msg);
        }
    }
    super::live::remove_workcell(root_fb, task_id_fb);
}

fn effective_browser_claim_grace_secs() -> u64 {
    let grace_secs: u64 = std::env::var("AI_PERSONAS_BROWSER_CLAIM_GRACE_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(60);
    if grace_secs == 0 {
        15
    } else {
        grace_secs.clamp(3, 300)
    }
}

#[derive(Clone, Debug)]
struct BrowserWatchdogSpec {
    workspace_root: std::path::PathBuf,
    working_directory: std::path::PathBuf,
    task_id: String,
    work: String,
    actor: String,
    browser_surface: String,
    mode: String,
    brief: String,
    expected_output: Option<String>,
    lease_token: String,
    mcp_url: String,
    effective_grace_secs: u64,
    bridge_started_live: bool,
}

fn spawn_browser_watchdog(spec: BrowserWatchdogSpec) {
    let BrowserWatchdogSpec {
        workspace_root: root_fb,
        working_directory: workdir_fb,
        task_id: task_id_fb,
        work: work_fb,
        actor: actor_fb,
        browser_surface: surface_fb,
        mode: mode_fb,
        brief: brief_fb,
        expected_output: expected_fb,
        lease_token: lease_fb,
        mcp_url: mcp_url_fb,
        effective_grace_secs,
        bridge_started_live,
    } = spec;
    let reg_fb = register_active_workcell(
        &root_fb,
        &task_id_fb,
        &work_fb,
        &actor_fb,
        false,
    );
    let cancel_fb = std::sync::Arc::clone(&reg_fb.cancel_flag);
    let completed_fb = std::sync::Arc::clone(&reg_fb.completed_flag);
    let child_pid_fb = std::sync::Arc::clone(&reg_fb.child_pid);
    let finished_fb = std::sync::Arc::clone(&reg_fb.finished);
    let finished_for_attach = std::sync::Arc::clone(&reg_fb.finished);
    let guard_fb = reg_fb.guard;
    let tid_attach = task_id_fb.clone();
    let thread_name = format!("browser-watchdog-{task_id_fb}");
    if let Ok(handle) = std::thread::Builder::new()
        .name(thread_name)
        .spawn(move || {
            let _active_guard = guard_fb;
            // Phase 1: Monitor unclaimed `queued` state with grace period.
            let initial_grace = if bridge_started_live {
                effective_grace_secs.min(45)
            } else {
                effective_grace_secs
            };
            let max_total_grace = if bridge_started_live {
                45
            } else {
                (effective_grace_secs * 3).clamp(45, 180)
            };
            let started = std::time::Instant::now();
            let mut deadline = started + std::time::Duration::from_secs(initial_grace);
            let max_extended_deadline =
                started + std::time::Duration::from_secs(max_total_grace);
            let mut bridge_seen_live = bridge_started_live;
            let mut cb_tripped_reason: Option<String> = None;
            let mut claimed_for_phase2 = false;
            while std::time::Instant::now() < deadline {
                if cancel_fb.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                let row_state: Option<(String, Option<String>)> =
                    super::store::Store::open_lightweight(&root_fb)
                        .ok()
                        .and_then(|st| {
                            let has_exec =
                                store::Store::delegated_tasks_has_execution_columns(&st.db);
                            let q = if has_exec {
                                "SELECT status, execution_transport FROM delegated_tasks WHERE task_id=?1"
                            } else {
                                "SELECT status, NULL FROM delegated_tasks WHERE task_id=?1"
                            };
                            st.db
                                .query_row(q, params![task_id_fb], |r| {
                                    Ok((
                                        r.get::<_, String>(0)?,
                                        r.get::<_, Option<String>>(1)?,
                                    ))
                                })
                                .ok()
                        });
                match row_state {
                    Some((ref st, _)) if st == "queued" => {}
                    Some((ref st, ref tr))
                        if matches!(st.as_str(), "running" | "waiting_consultation") =>
                    {
                        let t = tr.as_deref().map(str::trim).unwrap_or("");
                        if t.is_empty() || t == "chrome_extension" {
                            claimed_for_phase2 = true;
                            break;
                        }
                        return;
                    }
                    _ => return,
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
                        + std::time::Duration::from_secs(15))
                    .min(max_extended_deadline);
                    if extended > deadline {
                        deadline = extended;
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            if cancel_fb.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }

            // Phase 2: Claimed-running orphan monitor for `chrome_extension`
            // (45s bridge-disconnected / 30s missing from active_sessions / 240s zero-progress stall).
            if claimed_for_phase2 {
                const BRIDGE_DISCONNECTED_ORPHAN_SECS: u64 = 45;
                const MISSING_SESSION_ORPHAN_SECS: u64 = 30;
                const ZERO_PROGRESS_STALL_SECS: u64 = 240;

                let mut disconnected_since: Option<std::time::Instant> = None;
                let mut missing_session_since: Option<std::time::Instant> = None;
                let mut last_progress_at = std::time::Instant::now();
                let mut last_seen_stream_bytes: u64 =
                    super::live::read_workcell(&root_fb, &task_id_fb)
                        .map_or(0, |p| p.stream_bytes);
                let mut last_seen_updated: i64 = 0;
                let orphan_reason: Option<String>;

                loop {
                    if cancel_fb.load(std::sync::atomic::Ordering::Relaxed)
                        || completed_fb.load(std::sync::atomic::Ordering::Acquire)
                    {
                        return;
                    }
                    let db_state: Option<(String, i64, Option<String>)> =
                        super::store::Store::open_lightweight(&root_fb)
                            .ok()
                            .and_then(|st| {
                                let has_exec =
                                    store::Store::delegated_tasks_has_execution_columns(
                                        &st.db,
                                    );
                                let q = if has_exec {
                                    "SELECT status, updated, execution_transport FROM delegated_tasks WHERE task_id=?1"
                                } else {
                                    "SELECT status, updated, NULL FROM delegated_tasks WHERE task_id=?1"
                                };
                                st.db
                                    .query_row(q, params![task_id_fb], |r| {
                                        Ok((
                                            r.get::<_, String>(0)?,
                                            r.get::<_, i64>(1)?,
                                            r.get::<_, Option<String>>(2)?,
                                        ))
                                    })
                                    .ok()
                            });
                    let Some((status_now, updated_now, tr_now)) = db_state else {
                        return;
                    };
                    if !is_delegated_task_open_status(&status_now) {
                        return;
                    }
                    let tr_str = tr_now.as_deref().map(str::trim).unwrap_or("");
                    if !tr_str.is_empty() && tr_str != "chrome_extension" {
                        return;
                    }
                    if status_now == "waiting_consultation" {
                        last_progress_at = std::time::Instant::now();
                    }
                    let cur_bytes = super::live::read_workcell(&root_fb, &task_id_fb)
                        .map_or(0, |p| p.stream_bytes);
                    if cur_bytes > last_seen_stream_bytes
                        || (last_seen_updated > 0 && updated_now > last_seen_updated)
                    {
                        last_seen_stream_bytes = cur_bytes;
                        last_seen_updated = updated_now;
                        last_progress_at = std::time::Instant::now();
                    } else if last_seen_updated == 0 {
                        last_seen_updated = updated_now;
                    }

                    if let Some((_, cb_reason)) =
                        super::mcp_gateway::browser_circuit_breaker_state(&root_fb)
                    {
                        orphan_reason = Some(format!(
                            "circuit breaker tripped while running ({cb_reason})"
                        ));
                        break;
                    }

                    let br = super::mcp_gateway::browser_bridge_status_live(&root_fb);
                    if !br.connected {
                        missing_session_since = None;
                        let since = *disconnected_since
                            .get_or_insert_with(std::time::Instant::now);
                        if since.elapsed()
                            >= std::time::Duration::from_secs(BRIDGE_DISCONNECTED_ORPHAN_SECS)
                        {
                            orphan_reason = Some(format!(
                                "Chrome extension bridge disconnected for >{BRIDGE_DISCONNECTED_ORPHAN_SECS}s while running"
                            ));
                            break;
                        }
                    } else {
                        disconnected_since = None;
                        if let Some(sess) = br
                            .active_sessions
                            .iter()
                            .find(|s| s.task_id.trim() == task_id_fb)
                        {
                            missing_session_since = None;
                            if sess.stream_bytes > last_seen_stream_bytes {
                                last_seen_stream_bytes = sess.stream_bytes;
                                last_progress_at = std::time::Instant::now();
                            }
                        } else {
                            let since = *missing_session_since
                                .get_or_insert_with(std::time::Instant::now);
                            if since.elapsed()
                                >= std::time::Duration::from_secs(
                                    MISSING_SESSION_ORPHAN_SECS,
                                )
                            {
                                orphan_reason = Some(format!(
                                    "Chrome extension stopped reporting task in active_sessions for >{MISSING_SESSION_ORPHAN_SECS}s"
                                ));
                                break;
                            }
                        }
                    }

                    if status_now != "waiting_consultation"
                        && last_progress_at.elapsed()
                            >= std::time::Duration::from_secs(ZERO_PROGRESS_STALL_SECS)
                    {
                        orphan_reason = Some(format!(
                            "Chrome extension task stalled with zero progress for >{ZERO_PROGRESS_STALL_SECS}s"
                        ));
                        break;
                    }

                    std::thread::sleep(std::time::Duration::from_secs(1));
                }

                if cancel_fb.load(std::sync::atomic::Ordering::Relaxed)
                    || completed_fb.load(std::sync::atomic::Ordering::Acquire)
                {
                    return;
                }
                let Some(cause) = orphan_reason else {
                    return;
                };
                super::mcp_gateway::clear_browser_task_runtime_state(&root_fb, &task_id_fb);
                super::mcp_gateway::record_browser_task_activity(&root_fb);
                if let Ok(reg) = crate::fabric::FabricRegistry::open_default() {
                    let _ = reg.record_browser_pacing(
                        browser_inter_task_cooldown_with_jitter_secs_in(Some(&reg)),
                        crate::fabric::now_unix_secs(),
                    );
                }
                if forbids_cli_acp_failover(&surface_fb, Some(&mode_fb)) {
                    let msg = gemini_web_agent_no_failover_error(
                        &surface_fb,
                        &format!("Chrome browser orphaned: {cause}"),
                    );
                    commit_terminal_workcell_status(&root_fb, &task_id_fb, None, false, &msg);
                    super::live::remove_workcell(&root_fb, &task_id_fb);
                    return;
                }
                if let Some(desc) = select_fallback_acp_surface(
                    &[surface_fb.as_str()],
                    crate::fabric::now_unix_secs(),
                ) {
                    let reason = format!(
                        "Chrome browser ({surface_fb}) orphaned ({cause}) — failed over to {} ({})",
                        desc.display_name, desc.id
                    );
                    mark_active_workcell_in_process(&task_id_fb, &finished_fb);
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
                        false,
                        false,
                        Some("chrome_extension"),
                        cancel_fb,
                        completed_fb,
                        child_pid_fb,
                    );
                } else {
                    let msg = format!(
                        "Chrome browser ({surface_fb}) orphaned ({cause}) and no CLI ACP fallback is available."
                    );
                    commit_terminal_workcell_status(&root_fb, &task_id_fb, None, false, &msg);
                    super::live::remove_workcell(&root_fb, &task_id_fb);
                }
                return;
            }

            if forbids_cli_acp_failover(&surface_fb, Some(&mode_fb)) {
                let waited_secs = started.elapsed().as_secs().max(initial_grace);
                let cause = if let Some(cb_reason) = cb_tripped_reason {
                    format!("Chrome browser paused by circuit breaker before claim: {cb_reason}")
                } else {
                    format!("Chrome browser unclaimed after {waited_secs}s")
                };
                let msg = gemini_web_agent_no_failover_error(&surface_fb, &cause);
                if let Ok(mut st) = super::store::Store::open_lightweight(&root_fb) {
                    let failed = st
                        .transaction(|tx| {
                            let still_queued = tx
                                .query_row(
                                    "SELECT status FROM delegated_tasks WHERE task_id=?1",
                                    params![task_id_fb],
                                    |r| r.get::<_, String>(0),
                                )
                                .optional()?
                                .as_deref()
                                == Some("queued");
                            if !still_queued {
                                return Ok(false);
                            }
                            fail_task_internal(tx, &task_id_fb, &msg)?;
                            Ok(true)
                        })
                        .unwrap_or(false);
                    if failed {
                        super::runner::notify_workspace_wakeup(&root_fb);
                        super::live::remove_workcell(&root_fb, &task_id_fb);
                    }
                }
                return;
            }

            let Some(desc) = select_fallback_acp_surface(
                &[surface_fb.as_str()],
                crate::fabric::now_unix_secs(),
            ) else {
                if let Some(cb_reason) = cb_tripped_reason {
                    if let Ok(mut st) = super::store::Store::open_lightweight(&root_fb) {
                        let msg = format!(
                            "Gemini Browser ACP paused by circuit breaker before claim: {cb_reason}"
                        );
                        if st
                            .transaction(|tx| fail_task_internal(tx, &task_id_fb, &msg))
                            .is_ok()
                        {
                            super::runner::notify_workspace_wakeup(&root_fb);
                        }
                    }
                    super::live::remove_workcell(&root_fb, &task_id_fb);
                }
                return;
            };
            let waited_secs = started.elapsed().as_secs().max(initial_grace);
            let reason = if let Some(cb_reason) = cb_tripped_reason {
                format!(
                    "Chrome browser ({surface_fb}) paused by circuit breaker ({cb_reason}) — failed over to {} ({})",
                    desc.display_name, desc.id
                )
            } else {
                format!(
                    "Chrome browser ({surface_fb}) unclaimed after {waited_secs}s — failed over to {} ({})",
                    desc.display_name, desc.id
                )
            };
            mark_active_workcell_in_process(&task_id_fb, &finished_fb);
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
                false,
                Some("chrome_extension"),
                cancel_fb,
                completed_fb,
                child_pid_fb,
            );
        })
    {
        attach_workcell_join_handle(&tid_attach, &finished_for_attach, handle);
    }
}

static BROWSER_SPILLOVER_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
    std::sync::OnceLock::new();

#[derive(Clone, Debug)]
struct CliAcpBrowserSpilloverSpec {
    workspace_root: std::path::PathBuf,
    working_directory: std::path::PathBuf,
    task_id: String,
    work: String,
    actor: String,
    requested_surface: String,
    mode: String,
    brief: String,
    expected_output: Option<String>,
    lease_token: String,
    mcp_url: String,
    confidential_workspace: bool,
    reason: String,
}

fn try_spillover_cli_acp_to_browser_extension(spec: CliAcpBrowserSpilloverSpec) -> bool {
    if spec.confidential_workspace {
        return false;
    }
    let _spillover_guard = BROWSER_SPILLOVER_LOCK
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    if !super::mcp_gateway::check_browser_bridge_connected(
        &spec.workspace_root,
        Some(spec.mcp_url.as_str()),
    ) {
        return false;
    }
    let bridge = super::mcp_gateway::browser_bridge_status(&spec.workspace_root);
    if !bridge.active_sessions.is_empty() {
        return false;
    }
    if super::mcp_gateway::browser_circuit_breaker_state(&spec.workspace_root).is_some() {
        return false;
    }

    let Ok(reg) = crate::fabric::FabricRegistry::open_default() else {
        return false;
    };
    let now_ms = crate::fabric::now_unix_ms();
    let now_u = now_ms / 1000;
    if reg.is_surface_explicitly_disabled("gemini_web_tasks") {
        return false;
    }
    if reg
        .active_surface_circuit_breaker("gemini_web_tasks", now_u)
        .ok()
        .flatten()
        .is_some()
    {
        return false;
    }
    let Ok(snap) = reg.surface_safety_snapshot(
        crate::fabric::PoolSurfaceKind::GeminiWebTasks,
        None,
        now_ms,
    ) else {
        return false;
    };
    if snap.explicitly_disabled
        || snap.circuit_breaker.is_some()
        || snap.active_inflight > 0
        || snap.spacing_wait_ms > 0
    {
        return false;
    }
    let Ok(budget) = reg.browser_budget_snapshot(now_u) else {
        return false;
    };
    if budget.breaker_until_unix.is_some()
        || budget.hourly_used >= budget.hourly_cap
        || budget.daily_used >= budget.daily_cap
        || budget.next_allowed_unix.is_some_and(|u| u > now_u)
    {
        return false;
    }
    let local_cooldown_secs = browser_inter_task_cooldown_secs_in(Some(&reg));
    if local_cooldown_secs > 0
        && super::mcp_gateway::browser_cooldown_remaining_secs(
            &spec.workspace_root,
            local_cooldown_secs,
        ) > 0
    {
        return false;
    }

    let Ok(mut st) = super::store::Store::open_lightweight(&spec.workspace_root) else {
        return false;
    };
    let tx_outcome = st.transaction(|tx| {
        let cfg_confidential = store::head(tx, "config", "runtime")
            .ok()
            .flatten()
            .and_then(|c| c.body["confidential_workspace"].as_bool())
            .unwrap_or(false);
        if cfg_confidential {
            return Ok((false, false));
        }
        if !store::Store::delegated_tasks_has_execution_columns(tx) {
            return Ok((false, false));
        }
        let ts = now();
        let occupied_by_other = {
            let mut stmt = tx.prepare(
                "SELECT task_id, surface, execution_surface, execution_transport
                 FROM delegated_tasks
                 WHERE task_id != ?1
                   AND status IN ('queued','running','waiting_consultation')
                   AND lease_expires_at >= ?2
                   AND COALESCE(execution_transport, '') != 'cli_acp_failover'",
            )?;
            let rows = stmt
                .query_map(params![spec.task_id, ts], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.into_iter().any(|(_, surf, exec_surf, exec_tr)| {
                row_occupies_gemini_browser_tab(
                    &surf,
                    exec_surf.as_deref(),
                    exec_tr.as_deref(),
                )
            })
        };
        if occupied_by_other {
            return Ok((false, false));
        }
        let changed = tx.execute(
            "UPDATE delegated_tasks
             SET status='queued',
                 execution_surface='gemini_web_tasks',
                 execution_transport='chrome_extension',
                 failover_reason=?2,
                 pid=NULL,
                 proc_start_ticks=NULL,
                 revision=revision+1,
                 updated=?3
             WHERE task_id=?1 AND status IN ('queued','running','waiting_consultation')",
            params![spec.task_id, spec.reason, ts],
        )?;
        if changed == 0 {
            return Ok((false, false));
        }
        let expired_consultations = tx.execute(
            "UPDATE delegated_consultations SET status='expired' WHERE task_id=?1 AND status='pending'",
            params![spec.task_id],
        )?;
        let spillover_payload = json!({
            "task_id": spec.task_id,
            "milestone": spec.reason,
            "requested_surface": spec.requested_surface,
            "execution_surface": "gemini_web_tasks",
            "execution_transport": "chrome_extension",
            "failover_reason": spec.reason,
            "reported_at": ts,
        });
        let digest = store::put_bytes(
            tx,
            "application/json",
            &serde_json::to_vec(&spillover_payload)?,
        )?;
        tx.execute(
            "INSERT INTO events(work, actor, target, kind, digest, invocation, created) VALUES(?1, ?2, ?3, ?4, ?5, NULL, ?6)",
            params![
                spec.work,
                format!("workcell:{}", spec.task_id),
                spec.actor,
                TASK_PROGRESS_EVENT_KIND,
                digest,
                ts,
            ],
        )?;
        Ok((true, expired_consultations > 0))
    });

    let Ok((committed, expired_any)) = tx_outcome else {
        return false;
    };
    if !committed {
        return false;
    }

    let _ = reg.record_browser_dispatch(&spec.task_id, now_u);
    super::mcp_gateway::record_browser_task_activity(&spec.workspace_root);
    if expired_any {
        super::mcp_gateway::notify_workspace_consultation(&spec.workspace_root);
    }
    let preview = format!(
        "ACP · Gemini Browser ({}) queued via CLI ACP spillover (reusing extension tab)… {}",
        spec.mode, spec.reason
    );
    super::live::write_workcell_progress_with_model(
        &spec.workspace_root,
        &spec.task_id,
        "gemini_web_tasks",
        preview.len() as u64,
        Some(preview),
        None,
        Some(super::live::LivePreviewKind::Thinking),
        None,
        None,
    );
    super::live::write_workcell_execution_meta(
        &spec.workspace_root,
        &spec.task_id,
        "gemini_web_tasks",
        Some("gemini_web_tasks".to_owned()),
        Some("chrome_extension".to_owned()),
        Some(spec.reason),
    );
    super::live::notify_studio_wakeup(&spec.workspace_root);
    spawn_browser_watchdog(BrowserWatchdogSpec {
        workspace_root: spec.workspace_root,
        working_directory: spec.working_directory,
        task_id: spec.task_id,
        work: spec.work,
        actor: spec.actor,
        browser_surface: "gemini_web_tasks".to_owned(),
        mode: spec.mode,
        brief: spec.brief,
        expected_output: spec.expected_output,
        lease_token: spec.lease_token,
        mcp_url: spec.mcp_url,
        effective_grace_secs: effective_browser_claim_grace_secs(),
        bridge_started_live: true,
    });
    true
}

fn should_prefer_browser_extension_over_cdp(
    transport_pref: &str,
    extension_connected: bool,
    _cdp_tabs_json: Option<&str>,
) -> bool {
    let pref = transport_pref.trim().to_ascii_lowercase();
    if pref == "extension" {
        return true;
    }
    if pref == "cdp" {
        return false;
    }
    extension_connected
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

fn mcp_config_has_non_empty_bearer(path: &std::path::Path) -> bool {
    let Ok(raw) = std::fs::read(path) else {
        return false;
    };
    let Ok(val) = serde_json::from_slice::<Value>(&raw) else {
        return false;
    };
    val.pointer("/mcpServers/ai-personas/headers/Authorization")
        .and_then(Value::as_str)
        .and_then(|auth| auth.trim().split_once(' '))
        .is_some_and(|(scheme, tok)| {
            scheme.eq_ignore_ascii_case("bearer") && !tok.trim().is_empty()
        })
}

fn execute_workcell_actuation_with_store(
    store_opt: Option<&mut store::Store>,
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

    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let canonical_workdir = std::fs::canonicalize(effective_workdir)
        .unwrap_or_else(|_| effective_workdir.to_path_buf());
    let workdir_differs_from_root = canonical_workdir != canonical_root;

    let shared_mcp_config_path = root.join(".agents").join("mcp_config.json");
    let mcp_config_path = if let Some(ref url) = item.mcp_url {
        let bootstrap_token = super::mcp_gateway::active_gateway_bootstrap_token(root)
            .filter(|t| !t.trim().is_empty());
        let task_token = (!item.lease_token.trim().is_empty()).then_some(item.lease_token.as_str());

        // Never overwrite or create `root/.agents/mcp_config.json` with an empty token.
        let root_cfg = if shared_mcp_config_path.exists()
            && mcp_config_has_non_empty_bearer(&shared_mcp_config_path)
        {
            Some(shared_mcp_config_path)
        } else if let Some(ref boot_tok) = bootstrap_token {
            crate::protocol::acp::write_workspace_agents_mcp_config(root, url, boot_tok).ok()
        } else {
            None
        };

        if workdir_differs_from_root {
            let workdir_token = task_token.or(bootstrap_token.as_deref());
            workdir_token
                .and_then(|tok| {
                    crate::protocol::acp::write_workspace_agents_mcp_config(
                        effective_workdir,
                        url,
                        tok,
                    )
                    .ok()
                })
                .or(root_cfg)
        } else {
            root_cfg.or_else(|| {
                task_token.and_then(|tok| {
                    let task_mcp_cfg = json!({
                        "mcpServers": {
                            "ai-personas": {
                                "type": "http",
                                "serverUrl": url,
                                "url": url,
                                "headers": {
                                    "Authorization": format!("Bearer {tok}")
                                }
                            }
                        }
                    });
                    write_private_manifest(
                        root,
                        &format!("{}.mcp_config", item.task_id),
                        &task_mcp_cfg,
                    )
                    .ok()
                })
            })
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
        crate::neural::web_handoff::format_browser_acp_bootstrap_prompt_with_stance(
            &item.task_id,
            &item.actor,
            &item.surface,
            &item.effective_mode,
            item.effective_model.as_deref(),
            &workspace_files_for_web,
            &item.brief,
            item.expected_output.as_deref(),
            item.owner_persona_stance.as_deref(),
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
        let browser_transport_pref = std::env::var("AI_PERSONAS_BROWSER_TRANSPORT")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let extension_connected = target.is_gemini()
            && (super::mcp_gateway::browser_bridge_status(root).connected
                || super::mcp_gateway::check_browser_bridge_connected(
                    root,
                    item.mcp_url.as_deref(),
                ));
        let cdp_url_opt = if target.is_gemini()
            && !should_prefer_browser_extension_over_cdp(
                &browser_transport_pref,
                extension_connected,
                None,
            )
        {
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
            if target.is_gemini() {
                super::mcp_gateway::record_browser_task_activity(root);
            }
            let normalized_cdp_mode = match item.effective_mode.trim().to_ascii_lowercase().as_str()
            {
                "planning" | "chat" => "chat",
                "notebook" | "notebooklm" => "notebook",
                "agent" => "agent",
                _ => "task",
            };
            let python_bin = std::env::var("AI_PERSONAS_PYTHON_BIN")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "python3".to_owned());
            let desc = crate::protocol::acp::AcpAgentDescriptor {
                id: "browser_acp".to_owned(),
                display_name: format!("Gemini Browser ACP ({normalized_cdp_mode})"),
                bin: python_bin.clone(),
                args: vec![
                    script_path.display().to_string(),
                    "--cdp-url".to_owned(),
                    cdp_url.clone(),
                    "--mode".to_owned(),
                    normalized_cdp_mode.to_owned(),
                ],
                transport: crate::protocol::acp::AcpTransport::StdioAcp,
                installed: true,
                resolved_path: Some(std::path::PathBuf::from(&python_bin)),
                custom: false,
                env_passthrough: Vec::new(),
            };
            let agent_prompt = acp_bootstrap_prompt.clone().unwrap_or_else(|| {
                crate::neural::web_handoff::format_browser_acp_bootstrap_prompt_with_stance(
                    &item.task_id,
                    &item.actor,
                    &item.surface,
                    normalized_cdp_mode,
                    item.effective_model.as_deref(),
                    &workspace_files_for_web,
                    &item.brief,
                    item.expected_output.as_deref(),
                    item.owner_persona_stance.as_deref(),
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
            let reg = register_active_workcell(root, &item.task_id, &item.work, &item.actor, true);
            let cancel_flag = std::sync::Arc::clone(&reg.cancel_flag);
            let completed_flag = std::sync::Arc::clone(&reg.completed_flag);
            let child_pid = std::sync::Arc::clone(&reg.child_pid);
            let finished_ref = std::sync::Arc::clone(&reg.finished);
            let active_guard = reg.guard;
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
            if let Some(st) = store_opt {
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
                let _active_guard = active_guard;
                let mut stream = AcpStreamState::new();
                let mut acp_err: Option<String> = None;
                let mut lease_cancelled = false;
                let mut prompt_outcome: Option<crate::protocol::acp::AcpPromptOutcome> = None;
                let persisted_pid = std::sync::atomic::AtomicU32::new(0);

                if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    let owner_label = format!("workcell_cdp:{task_id_owned}");
                    let lease_guard = match rt.block_on(acquire_workcell_surface_lease_async(
                        "gemini_web_tasks",
                        crate::fabric::SurfaceLaneKind::WorkcellBrowser,
                        &owner_label,
                        900,
                        0,
                        Some(cancel_flag.as_ref()),
                        None,
                    )) {
                        Ok(g) => g,
                        Err(e) => {
                            lease_cancelled = e.is_cancelled;
                            acp_err = Some(e.message);
                            None
                        }
                    };
                    if acp_err.is_none() {
                        let cfg = crate::protocol::acp::StdioAcpSessionConfig {
                            prompt_timeout: acp_workcell_prompt_timeout(),
                            first_progress_timeout: std::time::Duration::from_secs(90),
                            cancel_flag: Some(std::sync::Arc::clone(&cancel_flag)),
                            completed_flag: Some(std::sync::Arc::clone(&completed_flag)),
                            active_child_pid: Some(std::sync::Arc::clone(&child_pid)),
                            ..Default::default()
                        };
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
                                    sync_persisted_child_pid(
                                        &root_owned,
                                        &task_id_owned,
                                        &child_pid,
                                        &persisted_pid,
                                    );
                                    if let Some(chunk) =
                                        crate::protocol::acp::extract_acp_update_chunk(notif)
                                    {
                                        let prev_live =
                                            super::live::read_workcell(&root_owned, &task_id_owned);
                                        let preserved_model = prev_live
                                            .as_ref()
                                            .and_then(|p| p.workcell_model.clone())
                                            .or_else(|| Some(format!("gemini-web-{mode_owned}")));
                                        let preserved_model_name = prev_live
                                            .as_ref()
                                            .and_then(|p| p.workcell_model_name.clone());
                                        stream.emit_chunk(
                                            &chunk,
                                            false,
                                            &cancel_flag,
                                            &completed_flag,
                                            &root_owned,
                                            &task_id_owned,
                                            &surface_owned,
                                            (preserved_model, preserved_model_name),
                                            Some((surface_owned.as_str(), "chrome_cdp", "")),
                                        );
                                    }
                                },
                                |m_id, m_name, _| {
                                    sync_persisted_child_pid(
                                        &root_owned,
                                        &task_id_owned,
                                        &child_pid,
                                        &persisted_pid,
                                    );
                                    if let Ok(st) =
                                        super::store::Store::open_lightweight(&root_owned)
                                    {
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
                        match run_res {
                            Ok(outcome) => {
                                if stream.clean_output_buf.trim().is_empty() {
                                    if let Some(fb_text) =
                                        crate::protocol::acp::extract_acp_result_fallback_text(
                                            &outcome.result,
                                        )
                                    {
                                        stream.absorb_fallback_text(&fb_text);
                                    }
                                }
                                prompt_outcome = Some(outcome);
                            }
                            Err(e) => acp_err = Some(e),
                        }
                    }
                    if let Some(guard) = lease_guard {
                        let tag = if acp_err.is_none() { "ok" } else { "error" };
                        guard.complete(tag, None, acp_err.as_deref());
                    }
                }
                {
                    let prev_live = super::live::read_workcell(&root_owned, &task_id_owned);
                    let preserved_model = prev_live
                        .as_ref()
                        .and_then(|p| p.workcell_model.clone())
                        .or_else(|| Some(format!("gemini-web-{mode_owned}")));
                    let preserved_model_name = prev_live
                        .as_ref()
                        .and_then(|p| p.workcell_model_name.clone());
                    stream.emit_chunk(
                        &crate::protocol::acp::AcpPreviewChunk {
                            is_thought: false,
                            is_tool_status: false,
                            text: String::new(),
                        },
                        true,
                        &cancel_flag,
                        &completed_flag,
                        &root_owned,
                        &task_id_owned,
                        &surface_owned,
                        (preserved_model, preserved_model_name),
                        Some((surface_owned.as_str(), "chrome_cdp", "")),
                    );
                }
                if acp_err.is_none() && !completed_flag.load(std::sync::atomic::Ordering::Acquire) {
                    if let Some(ref outcome) = prompt_outcome {
                        if let Some(stop_err) = check_acp_prompt_stop_reason(
                            outcome,
                            stream.clean_output_buf.trim().is_empty(),
                        ) {
                            acp_err = Some(stop_err);
                        }
                    }
                }
                let cdp_needs_signin = acp_err.as_deref().is_some_and(|e| {
                    let low = e.to_ascii_lowercase();
                    low.contains("sign-in required")
                        || low.contains("signin")
                        || low.contains("accounts.google.com")
                });
                let cdp_unusual_traffic = acp_err
                    .as_deref()
                    .is_some_and(super::mcp_gateway::is_browser_unusual_traffic_error);
                let mut cb_secs_triggered = 0u64;
                if cdp_unusual_traffic {
                    if let Some(ref err) = acp_err {
                        let cb_secs = if super::mcp_gateway::is_severe_browser_safety_error(err) {
                            super::mcp_gateway::SEVERE_BROWSER_CIRCUIT_BREAKER_SECS
                        } else {
                            super::mcp_gateway::default_browser_circuit_breaker_secs()
                        };
                        cb_secs_triggered = cb_secs;
                        super::mcp_gateway::trigger_browser_circuit_breaker(
                            &root_owned,
                            cb_secs,
                            err,
                        );
                    }
                }
                let cdp_still_open = read_delegated_task_status(&root_owned, &task_id_owned)
                    .is_none_or(|s| is_delegated_task_open_status(&s));
                let allow_cdp_failover = std::env::var("AI_PERSONAS_BROWSER_CLAIM_GRACE_SECS")
                    .ok()
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(60)
                    > 0;
                let cdp_reasoning_only =
                    acp_err.is_none() && !stream.clean_reasoning_buf.trim().is_empty();
                let cdp_unrecoverable = acp_err.is_some()
                    || cdp_reasoning_only
                    || stream.clean_output_buf.trim().is_empty();
                if cdp_still_open
                    && cdp_unrecoverable
                    && stream.clean_output_buf.trim().is_empty()
                    && !lease_cancelled
                    && !cancel_flag.load(std::sync::atomic::Ordering::Relaxed)
                {
                    if forbids_cli_acp_failover(&surface_owned, Some(&mode_owned)) {
                        let cause = if cdp_unusual_traffic {
                            format!(
                                "ACP Chrome triggered Google unusual-traffic/rate-limit check (circuit breaker active {}s)",
                                cb_secs_triggered.max(super::mcp_gateway::default_browser_circuit_breaker_secs())
                            )
                        } else if cdp_needs_signin {
                            "ACP Chrome redirected to Google sign-in — sign in once in Chrome or install the extension in your signed-in Chrome".to_owned()
                        } else if let Some(ref err) = acp_err {
                            summarize_failover_cause(err)
                        } else if cdp_reasoning_only {
                            "ACP Chrome exited with reasoning only and no final output".to_owned()
                        } else {
                            "ACP Chrome exited without final output".to_owned()
                        };
                        let msg = gemini_web_agent_no_failover_error(&surface_owned, &cause);
                        commit_terminal_workcell_status(
                            &root_owned,
                            &task_id_owned,
                            None,
                            false,
                            &msg,
                        );
                        super::live::remove_workcell(&root_owned, &task_id_owned);
                        return;
                    }
                    if allow_cdp_failover {
                        if let Some(desc) = select_fallback_acp_surface(
                            &[surface_owned.as_str()],
                            crate::fabric::now_unix_secs(),
                        ) {
                            let reason = if cdp_unusual_traffic {
                                format!(
                                    "ACP Chrome ({surface_owned}) triggered Google unusual-traffic/rate-limit check (circuit breaker active {}s) — failed over to {} ({})",
                                    cb_secs_triggered.max(super::mcp_gateway::default_browser_circuit_breaker_secs()),
                                    desc.display_name,
                                    desc.id
                                )
                            } else if cdp_needs_signin {
                                format!(
                                    "ACP Chrome ({surface_owned}) redirected to Google sign-in — sign in once in the ACP Chrome window or install the extension in your signed-in Chrome; failed over to {} ({})",
                                    desc.display_name, desc.id
                                )
                            } else if let Some(ref err) = acp_err {
                                format!(
                                    "ACP Chrome ({surface_owned}) failed ({}) — failed over to {} ({})",
                                    summarize_failover_cause(err),
                                    desc.display_name,
                                    desc.id
                                )
                            } else if cdp_reasoning_only {
                                format!(
                                    "ACP Chrome ({surface_owned}) exited with reasoning only and no final output — failed over to {} ({})",
                                    desc.display_name, desc.id
                                )
                            } else {
                                format!(
                                    "ACP Chrome ({surface_owned}) exited without final output — failed over to {} ({})",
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
                                false,
                                Some("chrome_cdp"),
                                cancel_flag,
                                completed_flag,
                                child_pid,
                            );
                            return;
                        }
                    }
                }
                if !lease_cancelled && !cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                    match resolve_acp_turn_outcome(
                        acp_err.as_deref(),
                        stream.clean_output_buf.trim(),
                        stream.clean_reasoning_buf.trim(),
                        "browser_cdp",
                    ) {
                        AcpTurnResolution::Complete { summary, .. } => {
                            commit_terminal_workcell_status(
                                &root_owned,
                                &task_id_owned,
                                None,
                                true,
                                &summary,
                            );
                        }
                        AcpTurnResolution::Fail { error } => {
                            commit_terminal_workcell_status(
                                &root_owned,
                                &task_id_owned,
                                None,
                                false,
                                &error,
                            );
                        }
                    }
                }
                super::live::remove_workcell(&root_owned, &task_id_owned);
            });
            match spawn_res {
                Ok(handle) => {
                    attach_workcell_join_handle(&item.task_id, &finished_ref, handle);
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
                    super::live::remove_workcell(root, &item.task_id);
                    json!({
                        "state": "web_surface_launch_failed",
                        "target": target.surface_key(),
                        "error": e.to_string(),
                    })
                }
            }
        } else {
            if target.is_gemini() {
                super::mcp_gateway::record_browser_task_activity(root);
                if let Ok(reg) = crate::fabric::FabricRegistry::open_default() {
                    let _ = reg.record_browser_dispatch(
                        &item.task_id,
                        crate::fabric::now_unix_secs(),
                    );
                }
            }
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
            let effective_grace_secs = effective_browser_claim_grace_secs();
            let launch_browser_watchdog = |bridge_started_live: bool| {
                if let Some(mcp_url) = item.mcp_url.clone() {
                    spawn_browser_watchdog(BrowserWatchdogSpec {
                        workspace_root: root.to_path_buf(),
                        working_directory: effective_workdir.to_path_buf(),
                        task_id: item.task_id.clone(),
                        work: item.work.clone(),
                        actor: item.actor.clone(),
                        browser_surface: item.surface.clone(),
                        mode: item.effective_mode.clone(),
                        brief: item.brief.clone(),
                        expected_output: item.expected_output.clone(),
                        lease_token: item.lease_token.clone(),
                        mcp_url,
                        effective_grace_secs,
                        bridge_started_live,
                    });
                }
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
                launch_browser_watchdog(true);
                json!({
                    "state": "browser_acp_queued_for_extension",
                    "target": target.surface_key(),
                    "mode": item.effective_mode,
                    "model": item.effective_model,
                    "bridge_connected": true,
                    "reusing_extension_tab": true,
                    "self_sufficient_failover_secs": effective_grace_secs.min(45),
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
                        launch_browser_watchdog(false);
                        json!({
                            "state": "web_surface_launched",
                            "target": target.surface_key(),
                            "mode": item.effective_mode,
                            "model": item.effective_model,
                            "launch_url": launch_url,
                            "bridge_connected": false,
                            "reusing_extension_tab": false,
                            "self_sufficient_failover_secs": effective_grace_secs,
                            "companion_url": item.companion_url,
                            "browser": browser,
                        })
                    }
                    Err(err) => {
                        if forbids_cli_acp_failover(&item.surface, Some(&item.effective_mode)) {
                            json!({
                                "state": "web_surface_launch_failed",
                                "target": target.surface_key(),
                                "error": gemini_web_agent_no_failover_error(&item.surface, &err),
                            })
                        } else if let (Some(mcp_url), Some(desc)) = (
                            item.mcp_url.clone(),
                            select_fallback_acp_surface(
                                &[item.surface.as_str()],
                                crate::fabric::now_unix_secs(),
                            ),
                        ) {
                            let reason = format!(
                                "Chrome browser ({}) launch failed ({}) — failed over to {} ({})",
                                item.surface,
                                summarize_failover_cause(&err),
                                desc.display_name,
                                desc.id,
                            );
                            let spec = BrowserFailoverSpec {
                                workspace_root: root.to_path_buf(),
                                working_directory: effective_workdir.to_path_buf(),
                                task_id: item.task_id.clone(),
                                work: item.work.clone(),
                                actor: item.actor.clone(),
                                requested_surface: item.surface.clone(),
                                mode: item.effective_mode.clone(),
                                brief: item.brief.clone(),
                                expected_output: item.expected_output.clone(),
                                lease_token: item.lease_token.clone(),
                                mcp_url,
                                fallback_desc: desc.clone(),
                                reason: reason.clone(),
                                already_claimed_in_db: false,
                            };
                            if spawn_browser_cli_acp_failover(spec).is_ok() {
                                status = "running";
                                json!({
                                    "state": "browser_launch_failed_over_to_cli_acp",
                                    "target": target.surface_key(),
                                    "execution_surface": desc.id,
                                    "execution_transport": "cli_acp_failover",
                                    "failover_reason": reason,
                                    "launch_error": err,
                                })
                            } else {
                                json!({
                                    "state": "web_surface_launch_failed",
                                    "target": target.surface_key(),
                                    "error": err,
                                })
                            }
                        } else {
                            json!({
                                "state": "web_surface_launch_failed",
                                "target": target.surface_key(),
                                "error": err,
                            })
                        }
                    }
                }
            }
        }
    } else if let Some(agent_id) = item.acp_id.as_deref() {
        let installed_desc = crate::protocol::acp::scan_installed_acp_agents()
            .into_iter()
            .find(|d| {
                d.id.eq_ignore_ascii_case(agent_id)
                    && d.installed
                    && (!d.custom
                        || matches!(
                            d.transport,
                            crate::protocol::acp::AcpTransport::StdioAcp
                                | crate::protocol::acp::AcpTransport::CodexAppServer
                        ))
            });
        match (installed_desc, item.mcp_url.clone(), mcp_config_path) {
            (Some(desc), Some(url), Some(cfg_path)) => {
                let workspace_files = std::fs::canonicalize(effective_workdir)
                    .ok()
                    .map(|canon| list_workspace_files_bounded(&canon, &canon, 3, 40))
                    .unwrap_or_default();
                let agent_prompt = format_acp_execution_prompt_with_stance(
                    &item.task_id,
                    &item.actor,
                    &item.effective_mode,
                    item.effective_model.as_deref(),
                    effective_workdir,
                    &workspace_files,
                    &item.brief,
                    item.expected_output.as_deref(),
                    item.owner_persona_stance.as_deref(),
                );
                let root_owned = root.to_path_buf();
                let workdir_owned = effective_workdir.to_path_buf();
                let lease_owned = item.lease_token.clone();
                let model_owned = item.effective_model.clone();
                let task_id_owned = item.task_id.clone();
                let work_owned = item.work.clone();
                let actor_owned = item.actor.clone();
                let surface_owned = item.surface.clone();
                let mode_owned = item.effective_mode.clone();
                let brief_owned = item.brief.clone();
                let expected_owned = item.expected_output.clone();
                let primary_agent_id = desc.id.clone();
                let confidential_owned = item.confidential_workspace;
                let reg = register_active_workcell(root, &item.task_id, &item.work, &item.actor, true);
                let cancel_flag = std::sync::Arc::clone(&reg.cancel_flag);
                let completed_flag = std::sync::Arc::clone(&reg.completed_flag);
                let child_pid = std::sync::Arc::clone(&reg.child_pid);
                let finished_ref = std::sync::Arc::clone(&reg.finished);
                let active_guard = reg.guard;
                let direct_transport = match desc.transport {
                    crate::protocol::acp::AcpTransport::ClaudeHeadless => "claude_headless",
                    crate::protocol::acp::AcpTransport::CodexAppServer => "codex_app_server",
                    crate::protocol::acp::AcpTransport::StdioAcp => "stdio_acp",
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
                if let Some(st) = store_opt {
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
                        let _active_guard = active_guard;
                        let mut stream = AcpStreamState::new();
                        let active_model_state = std::sync::Arc::new(std::sync::Mutex::new((
                            model_owned.clone(),
                            None::<String>,
                        )));
                        let persisted_pid = std::sync::atomic::AtomicU32::new(0);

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
                                if let Ok(st) =
                                    super::store::Store::open_lightweight(&root_owned)
                                {
                                    update_task_effective_model(
                                        &st.db,
                                        &task_id_owned,
                                        clean_id,
                                        clean_name.as_deref(),
                                    );
                                }
                                if !cancel_flag.load(std::sync::atomic::Ordering::Relaxed)
                                    && !completed_flag.load(std::sync::atomic::Ordering::Acquire)
                                {
                                    let (m_id, m_name) = active_model_state
                                        .lock()
                                        .ok()
                                        .map(|g| g.clone())
                                        .unwrap_or((Some(clean_id.to_owned()), clean_name));
                                    super::live::write_workcell_progress_with_model(
                                        &root_owned,
                                        &task_id_owned,
                                        &surface_owned,
                                        1,
                                        None,
                                        None,
                                        Some(super::live::LivePreviewKind::Thinking),
                                        m_id,
                                        m_name,
                                    );
                                }
                            }
                        };

                        let mut acp_err: Option<String> = None;
                        let mut primary_lease_denied = false;
                        let mut primary_lease_cancelled = false;
                        let mut primary_lease_capacity_or_quota = false;
                        let mut prompt_outcome: Option<crate::protocol::acp::AcpPromptOutcome> =
                            None;
                        let canon_primary_slug = canonical_acp_surface_key(&primary_agent_id);
                        let owner_label = format!("workcell:{task_id_owned}:{primary_agent_id}");
                        let primary_lease_wait_ms = workcell_lease_wait_budget_ms(false);
                        let primary_lease_progress_ctx = WorkcellLeaseProgressCtx {
                            workspace_root: &root_owned,
                            task_id: &task_id_owned,
                            surface: &surface_owned,
                            surface_label: &desc.display_name,
                            completed_flag: Some(completed_flag.as_ref()),
                        };

                        if desc.transport == crate::protocol::acp::AcpTransport::ClaudeHeadless {
                            let lease_guard = match acquire_workcell_surface_lease_blocking(
                                &canon_primary_slug,
                                crate::fabric::SurfaceLaneKind::WorkcellAcp,
                                &owner_label,
                                900,
                                primary_lease_wait_ms,
                                Some(cancel_flag.as_ref()),
                                Some(&primary_lease_progress_ctx),
                            ) {
                                Ok(g) => g,
                                Err(e) => {
                                    primary_lease_denied = true;
                                    primary_lease_cancelled = e.is_cancelled;
                                    primary_lease_capacity_or_quota =
                                        e.is_capacity_or_quota_denial();
                                    acp_err = Some(e.message);
                                    None
                                }
                            };
                            if acp_err.is_none() {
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
                                        let pid = child.id();
                                        child_pid.store(pid, std::sync::atomic::Ordering::Release);
                                        persist_workcell_child_pid(
                                            &root_owned,
                                            &task_id_owned,
                                            pid,
                                        );
                                        const CLAUDE_IDLE_TIMEOUT: std::time::Duration =
                                            std::time::Duration::from_secs(120);
                                        const CLAUDE_TOTAL_TIMEOUT: std::time::Duration =
                                            std::time::Duration::from_secs(900);
                                        const CLAUDE_POLL_INTERVAL: std::time::Duration =
                                            std::time::Duration::from_millis(250);

                                        let stderr_tail = std::sync::Arc::new(
                                            std::sync::Mutex::new(String::new()),
                                        );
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
                                        let (line_tx, line_rx) =
                                            std::sync::mpsc::channel::<String>();
                                        let stdout_handle = child.stdout.take().map(|stdout| {
                                            std::thread::spawn(move || {
                                                use std::io::BufRead;
                                                let reader = std::io::BufReader::new(stdout);
                                                for line in reader
                                                    .lines()
                                                    .map_while(std::result::Result::ok)
                                                {
                                                    if line_tx.send(line).is_err() {
                                                        break;
                                                    }
                                                }
                                            })
                                        });
                                        let mut report =
                                            crate::protocol::acp::ClaudeHeadlessReport::default();
                                        let started_at = std::time::Instant::now();
                                        let mut last_activity = std::time::Instant::now();
                                        let mut completed_seen_at: Option<std::time::Instant> =
                                            None;
                                        const CLAUDE_COMPLETED_WRAPUP: std::time::Duration =
                                            std::time::Duration::from_secs(5);
                                        let mut terminated_early = false;
                                        let mut killed_after_completion = false;
                                        if stdout_handle.is_some() {
                                            loop {
                                                if cancel_flag
                                                    .load(std::sync::atomic::Ordering::Relaxed)
                                                {
                                                    crate::platform::kill_process_tree(&mut child);
                                                    acp_err = Some(
                                                        "Claude workcell cancelled".to_owned(),
                                                    );
                                                    terminated_early = true;
                                                    break;
                                                }
                                                if completed_flag
                                                    .load(std::sync::atomic::Ordering::Acquire)
                                                {
                                                    let since = *completed_seen_at
                                                        .get_or_insert_with(
                                                            std::time::Instant::now,
                                                        );
                                                    if since.elapsed() >= CLAUDE_COMPLETED_WRAPUP {
                                                        crate::platform::kill_process_tree(
                                                            &mut child,
                                                        );
                                                        terminated_early = true;
                                                        killed_after_completion = true;
                                                        break;
                                                    }
                                                }
                                                if started_at.elapsed() >= CLAUDE_TOTAL_TIMEOUT {
                                                    crate::platform::kill_process_tree(&mut child);
                                                    acp_err = Some(format!(
                                                        "Claude workcell exceeded total timeout ({}s)",
                                                        CLAUDE_TOTAL_TIMEOUT.as_secs()
                                                    ));
                                                    terminated_early = true;
                                                    break;
                                                }
                                                if last_activity.elapsed() >= CLAUDE_IDLE_TIMEOUT {
                                                    crate::platform::kill_process_tree(&mut child);
                                                    acp_err = Some(format!(
                                                        "Claude workcell idle timeout after {}s with no output",
                                                        CLAUDE_IDLE_TIMEOUT.as_secs()
                                                    ));
                                                    terminated_early = true;
                                                    break;
                                                }
                                                match line_rx.recv_timeout(CLAUDE_POLL_INTERVAL) {
                                                    Ok(line) => {
                                                        last_activity = std::time::Instant::now();
                                                        let trimmed_line = line.trim();
                                                        if !trimmed_line.is_empty() {
                                                            if let Ok(val) =
                                                                serde_json::from_str::<Value>(
                                                                    trimmed_line,
                                                                )
                                                            {
                                                                ingest_claude_ndjson_line(
                                                                    &mut report,
                                                                    &val,
                                                                );
                                                                if let Some(m) = crate::protocol::acp::extract_claude_stream_model(&val) {
                                                                    record_active_model(&m, None);
                                                                }
                                                                if let Some(chunk) = crate::protocol::acp::extract_claude_stream_chunk(&val) {
                                                                    let mp = active_model_state
                                                                        .lock()
                                                                        .ok()
                                                                        .map(|g| g.clone())
                                                                        .unwrap_or((None, None));
                                                                    stream.emit_chunk(
                                                                        &chunk,
                                                                        false,
                                                                        &cancel_flag,
                                                                        &completed_flag,
                                                                        &root_owned,
                                                                        &task_id_owned,
                                                                        &surface_owned,
                                                                        mp,
                                                                        None,
                                                                    );
                                                                }
                                                            }
                                                        }
                                                    }
                                                    Err(
                                                        std::sync::mpsc::RecvTimeoutError::Timeout,
                                                    ) => {}
                                                    Err(
                                                        std::sync::mpsc::RecvTimeoutError::Disconnected,
                                                    ) => break,
                                                }
                                            }
                                        }
                                        drop(line_rx);
                                        let exit_status = if terminated_early {
                                            child.wait().ok()
                                        } else {
                                            loop {
                                                match child.try_wait() {
                                                    Ok(Some(st)) => break Some(st),
                                                    Ok(None) => {
                                                        if cancel_flag.load(
                                                            std::sync::atomic::Ordering::Relaxed,
                                                        ) {
                                                            crate::platform::kill_process_tree(
                                                                &mut child,
                                                            );
                                                            acp_err = Some(
                                                                "Claude workcell cancelled"
                                                                    .to_owned(),
                                                            );
                                                            break child.wait().ok();
                                                        }
                                                        if completed_flag.load(
                                                            std::sync::atomic::Ordering::Acquire,
                                                        ) {
                                                            let since = *completed_seen_at
                                                                .get_or_insert_with(
                                                                    std::time::Instant::now,
                                                                );
                                                            if since.elapsed()
                                                                >= CLAUDE_COMPLETED_WRAPUP
                                                            {
                                                                crate::platform::kill_process_tree(
                                                                    &mut child,
                                                                );
                                                                killed_after_completion = true;
                                                                break child.wait().ok();
                                                            }
                                                        }
                                                        if started_at.elapsed()
                                                            >= CLAUDE_TOTAL_TIMEOUT
                                                        {
                                                            crate::platform::kill_process_tree(
                                                                &mut child,
                                                            );
                                                            acp_err = Some(format!(
                                                                "Claude workcell exceeded total timeout ({}s)",
                                                                CLAUDE_TOTAL_TIMEOUT.as_secs()
                                                            ));
                                                            break child.wait().ok();
                                                        }
                                                        if last_activity.elapsed()
                                                            >= CLAUDE_IDLE_TIMEOUT
                                                        {
                                                            crate::platform::kill_process_tree(
                                                                &mut child,
                                                            );
                                                            acp_err = Some(format!(
                                                                "Claude workcell idle timeout after {}s with no output",
                                                                CLAUDE_IDLE_TIMEOUT.as_secs()
                                                            ));
                                                            break child.wait().ok();
                                                        }
                                                        std::thread::sleep(CLAUDE_POLL_INTERVAL);
                                                    }
                                                    Err(_) => break None,
                                                }
                                            }
                                        };
                                        child_pid.store(0, std::sync::atomic::Ordering::Release);
                                        if let Some(h) = stdout_handle {
                                            let _ = h.join();
                                        }
                                        if let Some(h) = stderr_handle {
                                            let _ = h.join();
                                        }
                                        if let Some(ref rm) = report.resolved_model {
                                            record_active_model(rm, None);
                                        }
                                        if stream.clean_output_buf.trim().is_empty()
                                            && !report.is_error
                                        {
                                            if let Some(ref final_res) = report.final_result {
                                                stream.absorb_fallback_text(final_res);
                                            }
                                        }
                                        let completed_cleanly = killed_after_completion
                                            || completed_flag
                                                .load(std::sync::atomic::Ordering::Acquire);
                                        if acp_err.is_none()
                                            && !completed_cleanly
                                            && (report.is_error
                                                || !report.mcp_server_errors.is_empty())
                                        {
                                            let err_detail = if !report.mcp_server_errors.is_empty()
                                            {
                                                report.mcp_server_errors.join("; ")
                                            } else {
                                                report.final_result.unwrap_or_else(|| {
                                                    "Claude returned is_error=true".to_owned()
                                                })
                                            };
                                            acp_err = Some(err_detail);
                                        } else if let Some(st) = exit_status {
                                            if !st.success()
                                                && acp_err.is_none()
                                                && !completed_cleanly
                                            {
                                                let serr = stderr_tail
                                                    .lock()
                                                    .ok()
                                                    .map(|s| s.clone())
                                                    .unwrap_or_default();
                                                acp_err = Some(if serr.is_empty() {
                                                    format!("claude exited with status {st}")
                                                } else {
                                                    format!(
                                                        "claude exited with status {st}: {serr}"
                                                    )
                                                });
                                            }
                                        }
                                    }
                                    Err(e) => acp_err = Some(e.to_string()),
                                }
                            }
                            if let Some(guard) = lease_guard {
                                let tag = if acp_err.is_none() { "ok" } else { "error" };
                                guard.complete(tag, None, acp_err.as_deref());
                            }
                        } else if desc.transport
                            == crate::protocol::acp::AcpTransport::CodexAppServer
                        {
                            match tokio::runtime::Builder::new_current_thread()
                                .enable_all()
                                .build()
                            {
                                Ok(rt) => {
                                    let lease_guard = match rt.block_on(
                                        acquire_workcell_surface_lease_async(
                                            &canon_primary_slug,
                                            crate::fabric::SurfaceLaneKind::WorkcellAcp,
                                            &owner_label,
                                            900,
                                            primary_lease_wait_ms,
                                            Some(cancel_flag.as_ref()),
                                            Some(&primary_lease_progress_ctx),
                                        ),
                                    ) {
                                        Ok(g) => g,
                                        Err(e) => {
                                            primary_lease_denied = true;
                                            primary_lease_cancelled = e.is_cancelled;
                                            primary_lease_capacity_or_quota =
                                                e.is_capacity_or_quota_denial();
                                            acp_err = Some(e.message);
                                            None
                                        }
                                    };
                                    if acp_err.is_none() {
                                        let cfg = crate::protocol::acp::StdioAcpSessionConfig {
                                            prompt_timeout: acp_workcell_prompt_timeout(),
                                            cancel_flag: Some(std::sync::Arc::clone(&cancel_flag)),
                                            completed_flag: Some(std::sync::Arc::clone(
                                                &completed_flag,
                                            )),
                                            active_child_pid: Some(std::sync::Arc::clone(
                                                &child_pid,
                                            )),
                                            ..Default::default()
                                        };
                                        let run_res = rt.block_on(
                                            crate::protocol::acp::CodexAppServerSession::run_single_turn_with_callbacks(
                                                &desc,
                                                &workdir_owned,
                                                &url,
                                                Some(&lease_owned),
                                                model_owned.as_deref(),
                                                None,
                                                &agent_prompt,
                                                cfg,
                                                |notif| {
                                                    sync_persisted_child_pid(
                                                        &root_owned,
                                                        &task_id_owned,
                                                        &child_pid,
                                                        &persisted_pid,
                                                    );
                                                    if let Some(chunk) =
                                                        crate::protocol::acp::extract_acp_update_chunk(
                                                            notif,
                                                        )
                                                    {
                                                        let mp = active_model_state
                                                            .lock()
                                                            .ok()
                                                            .map(|g| g.clone())
                                                            .unwrap_or((None, None));
                                                        stream.emit_chunk(
                                                            &chunk,
                                                            false,
                                                            &cancel_flag,
                                                            &completed_flag,
                                                            &root_owned,
                                                            &task_id_owned,
                                                            &surface_owned,
                                                            mp,
                                                            None,
                                                        );
                                                    }
                                                },
                                                |model_id, model_name, all_models| {
                                                    sync_persisted_child_pid(
                                                        &root_owned,
                                                        &task_id_owned,
                                                        &child_pid,
                                                        &persisted_pid,
                                                    );
                                                    crate::protocol::acp::cache_acp_models(
                                                        &desc,
                                                        all_models.clone(),
                                                    );
                                                    record_active_model(model_id, model_name);
                                                },
                                            ),
                                        );
                                        match run_res {
                                            Ok(outcome) => {
                                                if stream.clean_output_buf.trim().is_empty() {
                                                    if let Some(fb_text) =
                                                        crate::protocol::acp::extract_acp_result_fallback_text(
                                                            &outcome.result,
                                                        )
                                                    {
                                                        stream.absorb_fallback_text(&fb_text);
                                                    }
                                                }
                                                prompt_outcome = Some(outcome);
                                            }
                                            Err(e) => acp_err = Some(e),
                                        }
                                    }
                                    if let Some(guard) = lease_guard {
                                        let tag = if acp_err.is_none() { "ok" } else { "error" };
                                        guard.complete(tag, None, acp_err.as_deref());
                                    }
                                }
                                Err(e) => {
                                    acp_err = Some(format!(
                                        "failed to create tokio runtime for Codex app-server workcell: {e}"
                                    ));
                                }
                            }
                        } else {
                            match tokio::runtime::Builder::new_current_thread()
                                .enable_all()
                                .build()
                            {
                                Ok(rt) => {
                                    let lease_guard = match rt.block_on(
                                        acquire_workcell_surface_lease_async(
                                            &canon_primary_slug,
                                            crate::fabric::SurfaceLaneKind::WorkcellAcp,
                                            &owner_label,
                                            900,
                                            primary_lease_wait_ms,
                                            Some(cancel_flag.as_ref()),
                                            Some(&primary_lease_progress_ctx),
                                        ),
                                    ) {
                                        Ok(g) => g,
                                        Err(e) => {
                                            primary_lease_denied = true;
                                            primary_lease_cancelled = e.is_cancelled;
                                            primary_lease_capacity_or_quota =
                                                e.is_capacity_or_quota_denial();
                                            acp_err = Some(e.message);
                                            None
                                        }
                                    };
                                    if acp_err.is_none() {
                                        let cfg = crate::protocol::acp::StdioAcpSessionConfig {
                                            prompt_timeout: acp_workcell_prompt_timeout(),
                                            cancel_flag: Some(std::sync::Arc::clone(&cancel_flag)),
                                            completed_flag: Some(std::sync::Arc::clone(
                                                &completed_flag,
                                            )),
                                            active_child_pid: Some(std::sync::Arc::clone(
                                                &child_pid,
                                            )),
                                            ..Default::default()
                                        };
                                        let blocks = [json!({ "type": "text", "text": agent_prompt })];
                                        let run_res = rt.block_on(async {
                                            let (mut session, mut outcome) =
                                                crate::protocol::acp::StdioAcpSession::connect_and_prompt_with_callbacks(
                                                    &desc,
                                                    &workdir_owned,
                                                    Some(&url),
                                                    Some(&lease_owned),
                                                    model_owned.as_deref(),
                                                    None,
                                                    &blocks,
                                                    cfg,
                                                    |notif| {
                                                        sync_persisted_child_pid(
                                                            &root_owned,
                                                            &task_id_owned,
                                                            &child_pid,
                                                            &persisted_pid,
                                                        );
                                                        if let Some(chunk) =
                                                            crate::protocol::acp::extract_acp_update_chunk(
                                                                notif,
                                                            )
                                                        {
                                                            let mp = active_model_state
                                                                .lock()
                                                                .ok()
                                                                .map(|g| g.clone())
                                                                .unwrap_or((None, None));
                                                            stream.emit_chunk(
                                                                &chunk,
                                                                false,
                                                                &cancel_flag,
                                                                &completed_flag,
                                                                &root_owned,
                                                                &task_id_owned,
                                                                &surface_owned,
                                                                mp,
                                                                None,
                                                            );
                                                        }
                                                    },
                                                    |model_id, model_name, all_models| {
                                                        sync_persisted_child_pid(
                                                            &root_owned,
                                                            &task_id_owned,
                                                            &child_pid,
                                                            &persisted_pid,
                                                        );
                                                        crate::protocol::acp::cache_acp_models(
                                                            &desc,
                                                            all_models.clone(),
                                                        );
                                                        record_active_model(model_id, model_name);
                                                    },
                                                )
                                                .await?;

                                            if stream.clean_output_buf.trim().is_empty() {
                                                if let Some(fb_text) =
                                                    crate::protocol::acp::extract_acp_result_fallback_text(
                                                        &outcome.result,
                                                    )
                                                {
                                                    stream.absorb_fallback_text(&fb_text);
                                                }
                                            }

                                            let completed_via_mcp = completed_flag
                                                .load(std::sync::atomic::Ordering::Acquire)
                                                || outcome
                                                    .result
                                                    .get("completed_via_mcp")
                                                    .and_then(Value::as_bool)
                                                    == Some(true)
                                                || read_delegated_task_status(
                                                    &root_owned,
                                                    &task_id_owned,
                                                )
                                                .is_some_and(|s| {
                                                    !is_delegated_task_open_status(&s)
                                                });

                                            if stream.clean_output_buf.trim().is_empty()
                                                && !completed_via_mcp
                                                && !cancel_flag
                                                    .load(std::sync::atomic::Ordering::Relaxed)
                                                && !is_hard_acp_stop_reason(&outcome)
                                            {
                                                session.set_prompt_timeouts(
                                                    std::time::Duration::from_secs(120),
                                                    std::time::Duration::from_secs(30),
                                                    std::time::Duration::from_secs(60),
                                                );
                                                match session
                                                    .prompt_with_updates(
                                                        WARM_WRAP_UP_NUDGE,
                                                        |notif| {
                                                            if let Some(chunk) =
                                                                crate::protocol::acp::extract_acp_update_chunk(
                                                                    notif,
                                                                )
                                                            {
                                                                let mp = active_model_state
                                                                    .lock()
                                                                    .ok()
                                                                    .map(|g| g.clone())
                                                                    .unwrap_or((None, None));
                                                                stream.emit_chunk(
                                                                    &chunk,
                                                                    false,
                                                                    &cancel_flag,
                                                                    &completed_flag,
                                                                    &root_owned,
                                                                    &task_id_owned,
                                                                    &surface_owned,
                                                                    mp,
                                                                    None,
                                                                );
                                                            }
                                                        },
                                                    )
                                                    .await
                                                {
                                                    Ok(nudge_outcome) => {
                                                        if stream.clean_output_buf.trim().is_empty()
                                                        {
                                                            if let Some(fb_text) =
                                                                crate::protocol::acp::extract_acp_result_fallback_text(
                                                                    &nudge_outcome.result,
                                                                )
                                                            {
                                                                stream.absorb_fallback_text(
                                                                    &fb_text,
                                                                );
                                                            }
                                                        }
                                                        outcome = nudge_outcome;
                                                    }
                                                    Err(nudge_err) => {
                                                        if !completed_flag.load(
                                                            std::sync::atomic::Ordering::Acquire,
                                                        ) && stream
                                                            .clean_output_buf
                                                            .trim()
                                                            .is_empty()
                                                        {
                                                            session.shutdown().await;
                                                            return Err(nudge_err);
                                                        }
                                                    }
                                                }
                                            }

                                            session.shutdown().await;
                                            Ok(outcome)
                                        });
                                        match run_res {
                                            Ok(outcome) => prompt_outcome = Some(outcome),
                                            Err(e) => acp_err = Some(e),
                                        }
                                    }
                                    if let Some(guard) = lease_guard {
                                        let tag = if acp_err.is_none() { "ok" } else { "error" };
                                        guard.complete(tag, None, acp_err.as_deref());
                                    }
                                }
                                Err(e) => {
                                    acp_err = Some(format!(
                                        "failed to create tokio runtime for ACP workcell: {e}"
                                    ));
                                }
                            }
                        }

                        if !primary_lease_denied {
                            let mp = active_model_state
                                .lock()
                                .ok()
                                .map(|g| g.clone())
                                .unwrap_or((None, None));
                            stream.emit_chunk(
                                &crate::protocol::acp::AcpPreviewChunk {
                                    is_thought: false,
                                    is_tool_status: false,
                                    text: String::new(),
                                },
                                true,
                                &cancel_flag,
                                &completed_flag,
                                &root_owned,
                                &task_id_owned,
                                &surface_owned,
                                mp,
                                None,
                            );
                        }
                        if acp_err.is_none()
                            && !completed_flag.load(std::sync::atomic::Ordering::Acquire)
                        {
                            if let Some(ref outcome) = prompt_outcome {
                                if let Some(stop_err) = check_acp_prompt_stop_reason(
                                    outcome,
                                    stream.clean_output_buf.trim().is_empty(),
                                ) {
                                    acp_err = Some(stop_err);
                                }
                            }
                        }

                        if !primary_lease_cancelled
                            && !cancel_flag.load(std::sync::atomic::Ordering::Relaxed)
                        {
                            let final_model = active_model_state
                                .lock()
                                .ok()
                                .map(|g| g.clone())
                                .unwrap_or((None, None));
                            if let Some(ref m_id) = final_model.0 {
                                if let Ok(st) =
                                    super::store::Store::open_lightweight(&root_owned)
                                {
                                    update_task_effective_model(
                                        &st.db,
                                        &task_id_owned,
                                        m_id,
                                        final_model.1.as_deref(),
                                    );
                                }
                            }
                            let cur_status =
                                read_delegated_task_status(&root_owned, &task_id_owned);
                            if let Some(ref st_str) = cur_status {
                                if !is_delegated_task_open_status(st_str) {
                                    if st_str == "completed" {
                                        record_acp_surface_outcome(&primary_agent_id, None);
                                    }
                                    super::live::remove_workcell(&root_owned, &task_id_owned);
                                    return;
                                }
                            }

                            let model_pair = final_model
                                .0
                                .as_deref()
                                .map(|m_id| (m_id, final_model.1.as_deref()));
                            match resolve_acp_turn_outcome(
                                acp_err.as_deref(),
                                stream.clean_output_buf.trim(),
                                stream.clean_reasoning_buf.trim(),
                                &primary_agent_id,
                            ) {
                                AcpTurnResolution::Complete {
                                    summary,
                                    surface_err,
                                } => {
                                    if !primary_lease_denied {
                                        record_acp_surface_outcome(
                                            &primary_agent_id,
                                            surface_err.as_deref(),
                                        );
                                    }
                                    commit_terminal_workcell_status(
                                        &root_owned,
                                        &task_id_owned,
                                        model_pair,
                                        true,
                                        &summary,
                                    );
                                }
                                AcpTurnResolution::Fail { error } => {
                                    let mut saw_capacity_or_quota_failure =
                                        primary_lease_capacity_or_quota;
                                    if !primary_lease_denied {
                                        let primary_action = record_acp_surface_outcome(
                                            &primary_agent_id,
                                            Some(&error),
                                        );
                                        if is_spillover_eligible_outcome(primary_action.as_ref()) {
                                            saw_capacity_or_quota_failure = true;
                                        }
                                    }
                                    let mut tried_surfaces: Vec<String> =
                                        vec![primary_agent_id.clone()];
                                    if !surface_owned.eq_ignore_ascii_case(&primary_agent_id) {
                                        tried_surfaces.push(surface_owned.clone());
                                    }
                                    let mut last_failed_surface = primary_agent_id.clone();
                                    let mut last_failure_msg = error;
                                    let mut handled = false;

                                    for hop in 1..=MAX_ACP_FAILOVER_HOPS {
                                        if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                                            handled = true;
                                            break;
                                        }
                                        let exclude_refs: Vec<&str> =
                                            tried_surfaces.iter().map(String::as_str).collect();
                                        let Some(fb_desc) = select_fallback_acp_surface(
                                            &exclude_refs,
                                            crate::fabric::now_unix_secs(),
                                        ) else {
                                            break;
                                        };
                                        let hop_reason = format!(
                                            "ACP surface ({last_failed_surface}) failed ({}) — hop {hop}/{MAX_ACP_FAILOVER_HOPS} failover to {} ({})",
                                            summarize_failover_cause(&last_failure_msg),
                                            fb_desc.display_name,
                                            fb_desc.id,
                                        );
                                        tried_surfaces.push(fb_desc.id.clone());
                                        let expected_src = if hop == 1 {
                                            Some(direct_transport)
                                        } else {
                                            Some("cli_acp_failover")
                                        };
                                        match run_honest_cli_acp_failover_hop(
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
                                            &url,
                                            &fb_desc,
                                            &hop_reason,
                                            false,
                                            false,
                                            expected_src,
                                            std::sync::Arc::clone(&cancel_flag),
                                            std::sync::Arc::clone(&completed_flag),
                                            std::sync::Arc::clone(&child_pid),
                                        ) {
                                            AcpFailoverHopOutcome::Completed
                                            | AcpFailoverHopOutcome::CancelledOrAlreadyTerminal => {
                                                handled = true;
                                                break;
                                            }
                                            AcpFailoverHopOutcome::StoreError {
                                                error: store_err,
                                            } => {
                                                last_failure_msg = format!(
                                                    "{last_failure_msg} (failover claim error: {store_err})"
                                                );
                                                break;
                                            }
                                            AcpFailoverHopOutcome::LeaseDenied {
                                                error: lease_err,
                                                capacity_or_quota,
                                            } => {
                                                if capacity_or_quota {
                                                    saw_capacity_or_quota_failure = true;
                                                }
                                                last_failed_surface = fb_desc.id.clone();
                                                last_failure_msg = lease_err;
                                            }
                                            AcpFailoverHopOutcome::Failed { error: hop_err } => {
                                                let hop_action = record_acp_surface_outcome(
                                                    &fb_desc.id,
                                                    Some(&hop_err),
                                                );
                                                if is_spillover_eligible_outcome(
                                                    hop_action.as_ref(),
                                                ) {
                                                    saw_capacity_or_quota_failure = true;
                                                }
                                                last_failed_surface = fb_desc.id.clone();
                                                last_failure_msg = hop_err;
                                            }
                                        }
                                    }

                                    if !handled
                                        && !cancel_flag.load(std::sync::atomic::Ordering::Relaxed)
                                    {
                                        let now_u = crate::fabric::now_unix_secs();
                                        let exclude_refs: Vec<&str> =
                                            tried_surfaces.iter().map(String::as_str).collect();
                                        if crate::protocol::acp::find_acp_surface(
                                            &primary_agent_id,
                                        )
                                        .is_some()
                                            && !confidential_owned
                                            && saw_capacity_or_quota_failure
                                            && select_fallback_acp_surface(&exclude_refs, now_u)
                                                .is_none()
                                        {
                                            let spillover_reason = format!(
                                                "CLI ACP exhausted/at capacity (last: {last_failed_surface}: {}) — spilled over to Gemini Browser extension (gemini_web_tasks)",
                                                summarize_failover_cause(&last_failure_msg),
                                            );
                                            let spec = CliAcpBrowserSpilloverSpec {
                                                workspace_root: root_owned.clone(),
                                                working_directory: workdir_owned.clone(),
                                                task_id: task_id_owned.clone(),
                                                work: work_owned.clone(),
                                                actor: actor_owned.clone(),
                                                requested_surface: surface_owned.clone(),
                                                mode: mode_owned.clone(),
                                                brief: brief_owned.clone(),
                                                expected_output: expected_owned.clone(),
                                                lease_token: lease_owned.clone(),
                                                mcp_url: url.clone(),
                                                confidential_workspace: confidential_owned,
                                                reason: spillover_reason,
                                            };
                                            if try_spillover_cli_acp_to_browser_extension(spec) {
                                                return;
                                            }
                                        }
                                        commit_terminal_workcell_status(
                                            &root_owned,
                                            &task_id_owned,
                                            None,
                                            false,
                                            &last_failure_msg,
                                        );
                                    }
                                }
                            }
                        }
                        super::live::remove_workcell(&root_owned, &task_id_owned);
                    });
                match spawn_res {
                    Ok(handle) => {
                        attach_workcell_join_handle(&item.task_id, &finished_ref, handle);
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
    let ts = now();
    let guard_root = workspace_root
        .map(std::path::Path::to_path_buf)
        .or_else(|| workspace_root_from_conn(db));
    let auto_selected = is_auto_workcell_surface(&input.surface);
    let resolved_surface = if auto_selected {
        resolve_auto_workcell_surface(
            db,
            work,
            ts,
            input.confidential_workspace,
            input.mode.as_deref(),
            guard_root.as_deref(),
        )?
    } else {
        input.surface.clone()
    };
    assert_confidential_surface_allowed(&resolved_surface, input.confidential_workspace)?;
    let ttl = input
        .lease_ttl_secs
        .unwrap_or(DEFAULT_LEASE_TTL_SECS)
        .clamp(60, 7200);
    let lease_expires_at = ts + ttl;
    let (lease_token, lease_token_hash) = mint_lease_token()?;

    let surface_lower = resolved_surface.trim().to_ascii_lowercase();
    let web_target = resolve_web_surface(&surface_lower);
    let acp_id = resolve_acp_surface_id(&surface_lower);
    let canonical_surface = web_target
        .map(|t| t.surface_key())
        .or(acp_id.as_deref())
        .unwrap_or(surface_lower.as_str());
    let fabric_reg = crate::fabric::FabricRegistry::open_default().ok();
    if let Some(ref reg) = fabric_reg {
        let disabled = reg.is_surface_explicitly_disabled(canonical_surface)
            || (matches!(
                canonical_surface,
                "gemini_web_chat" | "gemini_web_notebook" | "gemini_web_agent"
            ) && reg.is_surface_explicitly_disabled("gemini_web_tasks"));
        if disabled {
            return Err(failure(format!(
                "delegated workcell surface '{}' is currently unselected in Studio Connection settings; proceed directly or use an enabled surface",
                resolved_surface
            )));
        }
    }
    // Commit-time circuit-breaker, bounded global browser concurrency, and inter-task cooldown
    // guards for Gemini Browser ACP surfaces so personas maximize parallel throughput across ALL
    // healthy lanes without tripping Google unusual-traffic / rate-limit gates.
    if is_gemini_browser_surface(canonical_surface) || is_gemini_browser_surface(&resolved_surface) {
        // 1. Circuit Breaker Check (persistent fabric.sqlite + local JSON/in-mem)
        let now_u = ts.max(0) as u64;
        if let Some(ref reg) = fabric_reg {
            if let Ok(Some(cb)) = reg.active_surface_circuit_breaker("gemini_web_tasks", now_u) {
                let status_detail = if cb.requires_manual_reset && cb.reset_at_unix <= now_u {
                    "manual reset required".to_owned()
                } else {
                    let remaining = cb.reset_at_unix.saturating_sub(now_u).max(1);
                    format!("{remaining}s left, manual_reset={}", cb.requires_manual_reset)
                };
                return Err(failure(format!(
                    "Gemini Browser ACP is paused in cooldown ({status_detail}) due to: {}. Do not retry browser surfaces yet — use direct workspace tools, Local LLM/Colab, or installed CLI ACP (antigravity, gemini_cli, opencode).",
                    cb.reason
                )));
            }
        }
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
        if let Some(ref reg) = fabric_reg {
            if let Ok(budget) = reg.browser_budget_snapshot(now_u) {
                if let Some(until) = budget.breaker_until_unix {
                    let status_detail = if until <= now_u {
                        "manual reset required".to_owned()
                    } else {
                        format!("{}s left", until.saturating_sub(now_u).max(1))
                    };
                    let reason = budget
                        .breaker_reason
                        .as_deref()
                        .unwrap_or("safety circuit breaker active");
                    return Err(failure(format!(
                        "Gemini Browser ACP is paused in cooldown ({status_detail}) due to: {reason}. Do not retry browser surfaces yet — use direct workspace tools, Local LLM/Colab, or installed CLI ACP (antigravity, gemini_cli, opencode)."
                    )));
                }
                if budget.hourly_used >= budget.hourly_cap {
                    let rem = budget
                        .next_budget_slot_unix
                        .unwrap_or(now_u.saturating_add(60))
                        .saturating_sub(now_u)
                        .max(1);
                    return Err(failure(format!(
                        "Gemini Browser ACP hourly budget reached ({}/{} tasks in the past hour; next slot in {rem}s) to prevent Google unusual-traffic triggers. Use direct workspace tools, Local LLM/Colab, or installed CLI ACP (antigravity, gemini_cli, opencode).",
                        budget.hourly_used, budget.hourly_cap
                    )));
                }
                if budget.daily_used >= budget.daily_cap {
                    let rem = budget
                        .next_budget_slot_unix
                        .unwrap_or(now_u.saturating_add(600))
                        .saturating_sub(now_u)
                        .max(1);
                    return Err(failure(format!(
                        "Gemini Browser ACP daily budget reached ({}/{} tasks in the past 24 hours; next slot in {rem}s) to prevent Google unusual-traffic triggers. Use direct workspace tools, Local LLM/Colab, or installed CLI ACP (antigravity, gemini_cli, opencode).",
                        budget.daily_used, budget.daily_cap
                    )));
                }
                if let Some(until) = budget.next_allowed_unix {
                    if until > now_u {
                        let rem = until.saturating_sub(now_u).max(1);
                        return Err(failure(format!(
                            "Gemini Browser ACP inter-task cooldown active ({rem}s remaining) to avoid unusual-traffic triggers. Use direct workspace tools or an installed CLI ACP surface (antigravity, gemini_cli, opencode), or retry after cooldown."
                        )));
                    }
                }
            }
        }

        // 2. Global Bounded Browser Concurrency (hard-locked to 1 reusable tab)
        let has_exec_cols = store::Store::delegated_tasks_has_execution_columns(db);
        let active_sql = if has_exec_cols {
            "SELECT task_id, work, actor, surface, execution_surface, execution_transport FROM delegated_tasks
             WHERE status IN ('queued','running','waiting_consultation')
               AND lease_expires_at >= ?1
               AND COALESCE(execution_transport, '') != 'cli_acp_failover'
             ORDER BY created ASC"
        } else {
            "SELECT task_id, work, actor, surface, NULL, NULL FROM delegated_tasks
             WHERE status IN ('queued','running','waiting_consultation')
               AND lease_expires_at >= ?1
             ORDER BY created ASC"
        };
        struct ActiveTaskOccupancyRow {
            task_id: String,
            work: String,
            actor: String,
            surface: String,
            execution_surface: Option<String>,
            execution_transport: Option<String>,
        }
        let mut occ_stmt = db.prepare(active_sql)?;
        let active_rows: Vec<ActiveTaskOccupancyRow> = occ_stmt
            .query_map(params![ts], |r| {
                Ok(ActiveTaskOccupancyRow {
                    task_id: r.get(0)?,
                    work: r.get(1)?,
                    actor: r.get(2)?,
                    surface: r.get(3)?,
                    execution_surface: r.get(4)?,
                    execution_transport: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let active_gemini_rows: Vec<(String, String, String, String)> = active_rows
            .into_iter()
            .filter(|row| {
                row_occupies_gemini_browser_tab(
                    &row.surface,
                    row.execution_surface.as_deref(),
                    row.execution_transport.as_deref(),
                )
            })
            .map(|row| {
                let effective_surf = row
                    .execution_surface
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && is_gemini_browser_surface(s))
                    .map(ToOwned::to_owned)
                    .unwrap_or(row.surface);
                (row.task_id, row.work, row.actor, effective_surf)
            })
            .collect();

        let max_conc = super::mcp_gateway::browser_max_concurrency().min(1);
        if active_gemini_rows.len() >= max_conc {
            let holders = active_gemini_rows
                .iter()
                .map(|(tid, _, _, surf)| format!("{tid} on {surf}"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(failure(format!(
                "Gemini Browser ACP runs at most {max_conc} browser session at a time (single reusable tab; currently active: {holders}) to prevent unusual-traffic triggers. Maximize parallel throughput with direct workspace tools or an installed CLI ACP surface (antigravity, gemini_cli, opencode) instead."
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

        // 3. Inter-Task Cooldown (tier-synced 45s Pro/Ultra or 60s Standard + 0..=30s jitter; 0 allowed only in #[cfg(test)])
        if let Some(ref root_dir) = guard_root {
            let cooldown_secs = browser_inter_task_cooldown_secs_in(fabric_reg.as_ref());
            if active_gemini_rows.is_empty() && cooldown_secs > 0 {
                let rem =
                    super::mcp_gateway::browser_cooldown_remaining_secs(root_dir, cooldown_secs);
                if rem > 0 {
                    return Err(failure(format!(
                        "Gemini Browser ACP inter-task cooldown active ({rem}s remaining) to avoid unusual-traffic triggers. Use direct workspace tools or an installed CLI ACP surface (antigravity, gemini_cli, opencode), or retry after cooldown."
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
            fabric_reg
                .as_ref()
                .and_then(|reg| reg.preferred_surface_model(canonical_surface))
        });

    let brief_payload = json!({
        "surface": resolved_surface,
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
            resolved_surface,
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
            surface: resolved_surface.clone(),
            confidential_workspace: input.confidential_workspace,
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
            owner_persona_stance: load_owner_persona_stance_snippet(db, work, actor),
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
                "surface": resolved_surface,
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

    let mut out = json!({
        "task_id": task_id,
        "surface": resolved_surface,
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
    });
    if auto_selected {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("auto_selected".to_owned(), json!(true));
            obj.insert("requested_surface".to_owned(), json!(input.surface));
        }
    }
    Ok(out)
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
    let changed = db.execute(
        "UPDATE delegated_consultations
         SET answer_digest=?2, answer_invocation=?3, status='answered', answered_at=?4
         WHERE consultation_id=?1 AND status='pending' AND expires_at >= ?4",
        params![consultation_id, ans_digest, answer_invocation, ts],
    )?;
    if changed == 0 {
        return Err(failure(format!(
            "consultation '{consultation_id}' was already answered or expired"
        )));
    }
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
    struct ConsultationListRow {
        consultation_id: String,
        task_id: String,
        work: String,
        target_actor: String,
        question_digest: String,
        answer_digest: Option<String>,
        status: String,
        created: i64,
        answered_at: Option<i64>,
        expires_at: i64,
    }
    let mut cstmt = db.prepare(sql_cons)?;
    let map_cons = |r: &rusqlite::Row<'_>| -> rusqlite::Result<ConsultationListRow> {
        Ok(ConsultationListRow {
            consultation_id: r.get(0)?,
            task_id: r.get(1)?,
            work: r.get(2)?,
            target_actor: r.get(3)?,
            question_digest: r.get(4)?,
            answer_digest: r.get(5)?,
            status: r.get(6)?,
            created: r.get(7)?,
            answered_at: r.get(8)?,
            expires_at: r.get(9)?,
        })
    };
    let crows: Vec<ConsultationListRow> = if let Some(w) = work_filter {
        cstmt.query_map(params![w], map_cons)?.collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        cstmt.query_map([], map_cons)?.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for ConsultationListRow {
        consultation_id: cid,
        task_id: tid,
        work: w,
        target_actor: target,
        question_digest: qd,
        answer_digest: ad,
        status: st,
        created: cr,
        answered_at: ans_at,
        expires_at: exp,
    } in crows
    {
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
pub(crate) fn test_env_lock() -> &'static std::sync::Mutex<()> {
    crate::fabric::test_env_lock()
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
        let mut custom_codex_app = crate::protocol::acp::AcpAgentDescriptor::custom(
            "custom_codex_app",
            "Custom Codex App",
            "codex",
            vec!["app-server".to_owned()],
            crate::protocol::acp::AcpTransport::CodexAppServer,
        );
        custom_codex_app.installed = true;
        let mut custom_claude_headless = crate::protocol::acp::AcpAgentDescriptor::custom(
            "custom_claude_headless",
            "Custom Claude Headless",
            "claude",
            vec!["-p".to_owned()],
            crate::protocol::acp::AcpTransport::ClaudeHeadless,
        );
        custom_claude_headless.installed = true;

        let descriptors = vec![custom_stdio, custom_codex_app, custom_claude_headless];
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
            resolve_acp_surface_id_in("custom_codex_app", &descriptors).as_deref(),
            Some("custom_codex_app")
        );
        assert_eq!(
            resolve_acp_surface_id_in("custom_claude_headless", &descriptors),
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

        fn unset(key: &'static str) -> Self {
            let prev = std::env::var(key).ok();
            std::env::remove_var(key);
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
        let _env_guard = test_env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let fabric_db = tmp.path().join("fabric.sqlite");
        let _fabric_iso = ScopedEnvVar::set(
            "AI_PERSONAS_FABRIC_DB",
            &fabric_db.to_string_lossy(),
        );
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

        // 6. Verify 6/hr browser budget enforcement in fabric.sqlite
        {
            let reg = crate::fabric::FabricRegistry::open(&fabric_db).expect("open fabric");
            let now_u = crate::fabric::now_unix_secs();
            for i in 0..6 {
                reg.record_browser_dispatch(&format!("wc_budget_{i}"), now_u.saturating_sub(120 + i))
                    .expect("record dispatch");
            }
            let budget_err = dispatch_task_conn_with_root_and_workdir_deferred(
                &store.db,
                "w_conc",
                "maya",
                "inv_c1",
                &make_input("gemini_web_tasks", "task"),
                Some(&state_dir),
                Some(&workdir),
                true,
            )
            .expect_err("6/hr browser budget should block 7th dispatch")
            .to_string();
            assert!(
                budget_err.contains("hourly budget"),
                "expected hourly budget error, got: {budget_err}"
            );
        }

        discard_staged_workcell_effects("inv_c1");
    }

    fn make_installed_stdio_desc(id: &str, custom: bool) -> crate::protocol::acp::AcpAgentDescriptor {
        crate::protocol::acp::AcpAgentDescriptor {
            id: id.to_owned(),
            display_name: format!("Test {id}"),
            transport: crate::protocol::acp::AcpTransport::StdioAcp,
            bin: id.to_owned(),
            args: vec!["acp".to_owned()],
            resolved_path: Some(std::path::PathBuf::from(format!("/usr/bin/{id}"))),
            installed: true,
            custom,
            env_passthrough: Vec::new(),
        }
    }

    #[test]
    fn select_fallback_acp_surface_excludes_tried_disabled_and_unhealthy_and_ranks_headroom() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let reg = crate::fabric::FabricRegistry::open(&tmp.path().join("fabric.sqlite"))
            .expect("open fabric");
        let now_u = crate::fabric::now_unix_secs();

        let mut codex_app_desc = make_installed_stdio_desc("codex", false);
        codex_app_desc.transport = crate::protocol::acp::AcpTransport::CodexAppServer;

        let installed = vec![
            make_installed_stdio_desc("antigravity", false),
            make_installed_stdio_desc("opencode", false),
            make_installed_stdio_desc("gemini_cli", false),
            codex_app_desc,
            make_installed_stdio_desc("goose_acp", true),
        ];

        // Mark antigravity rate-limited (unroutable) and gemini_cli explicitly disabled.
        record_acp_surface_outcome_in(
            &reg,
            "antigravity",
            Some("HTTP 429 RESOURCE_EXHAUSTED"),
            now_u,
        );
        reg.set_surface_enabled("gemini_cli", false)
            .expect("disable gemini_cli");

        // Mark opencode healthy with lower headroom (0.5) and codex (CodexAppServer) healthy with headroom 1.0.
        record_acp_surface_outcome_in(&reg, "opencode", Some("transient stall"), now_u);
        record_acp_surface_outcome_in(&reg, "codex", None, now_u);
        // Also seed goose_acp as degraded (0.5).
        record_acp_surface_outcome_in(&reg, "goose_acp", Some("transient stall"), now_u);

        // With empty exclude: antigravity is rate-limited, gemini_cli is disabled, codex (CodexAppServer) has headroom 1.0 > opencode 0.5 / goose_acp 0.5.
        let pick1 = select_fallback_acp_surface_in(&installed, Some(&reg), &[], now_u)
            .expect("should pick healthy codex");
        assert_eq!(pick1.id, "codex");

        // Exclude codex via canonical alias "codex_acp" -> should pick opencode (tiebreak rank before custom goose_acp).
        let pick2 = select_fallback_acp_surface_in(&installed, Some(&reg), &["codex_acp"], now_u)
            .expect("should pick opencode");
        assert_eq!(pick2.id, "opencode");

        // Trip abuse circuit breaker on opencode -> should skip opencode and pick custom goose_acp.
        reg.record_surface_abuse_breaker("opencode", None, "unusual traffic detected")
            .expect("trip breaker on opencode");
        let pick3 = select_fallback_acp_surface_in(&installed, Some(&reg), &["codex"], now_u)
            .expect("should skip circuit-broken opencode and pick goose_acp");
        assert_eq!(pick3.id, "goose_acp");

        // Exclude all remaining healthy -> None.
        assert!(select_fallback_acp_surface_in(
            &installed,
            Some(&reg),
            &["codex", "opencode", "goose_acp"],
            now_u,
        )
        .is_none());

        // Once antigravity's 180s cooldown expires, antigravity becomes routable again.
        let pick_after_cooldown = select_fallback_acp_surface_in(
            &installed,
            Some(&reg),
            &["codex", "opencode", "goose_acp"],
            now_u + 200,
        )
        .expect("antigravity routable after 180s cooldown");
        assert_eq!(pick_after_cooldown.id, "antigravity");
    }

    #[test]
    fn record_acp_surface_outcome_updates_fabric_sqlite_health_states() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let reg = crate::fabric::FabricRegistry::open(&tmp.path().join("fabric.sqlite"))
            .expect("open fabric");
        let now_u = crate::fabric::now_unix_secs();

        // 1. 429 -> RateLimited with >=180s cooldown.
        record_acp_surface_outcome_in(
            &reg,
            "antigravity",
            Some("ACP RPC error: 429 provider.quota retry loop"),
            now_u,
        );
        let wins = reg.list_quota_windows().expect("windows");
        assert_eq!(wins.len(), 1);
        match wins[0].health {
            crate::fabric::PoolHealthState::RateLimited { retry_after_unix } => {
                assert!(retry_after_unix >= now_u + 180);
                assert!(!wins[0].health.is_routable_at(now_u + 60));
                assert!(wins[0].health.is_routable_at(retry_after_unix));
            }
            ref other => panic!("expected RateLimited, got {other:?}"),
        }

        // 2. camelCase usageLimitExceeded + explicit resets_at=<unix> -> Exhausted.
        let explicit_reset = now_u + 3600;
        record_acp_surface_outcome_in(
            &reg,
            "antigravity",
            Some(&format!(
                "codex error: usageLimitExceeded resets_at={explicit_reset}"
            )),
            now_u,
        );
        let wins = reg.list_quota_windows().expect("windows");
        match wins[0].health {
            crate::fabric::PoolHealthState::Exhausted { reset_at_unix } => {
                assert!(reset_at_unix >= explicit_reset);
            }
            ref other => panic!("expected Exhausted, got {other:?}"),
        }

        // 3. Success -> Healthy with headroom 1.0.
        record_acp_surface_outcome_in(&reg, "antigravity", None, now_u);
        let wins = reg.list_quota_windows().expect("windows");
        assert_eq!(wins[0].health, crate::fabric::PoolHealthState::Healthy);
        assert!((wins[0].headroom - 1.0).abs() < f64::EPSILON);

        // 4. Auth error on healthy surface -> Unauthenticated.
        record_acp_surface_outcome_in(
            &reg,
            "antigravity",
            Some("Authentication required: invalid API key (401)"),
            now_u,
        );
        let wins = reg.list_quota_windows().expect("windows");
        assert_eq!(wins[0].health, crate::fabric::PoolHealthState::Unauthenticated);
        assert!(!wins[0].health.is_routable_at(now_u + 10_000));

        // 5. Abuse signal trips persistent 6h-24h manual-reset circuit breaker.
        record_acp_surface_outcome_in(
            &reg,
            "antigravity",
            Some("Our systems detected unusual traffic from your network"),
            now_u,
        );
        let cb = reg
            .active_surface_circuit_breaker("antigravity", now_u)
            .expect("query cb")
            .expect("abuse breaker must trip");
        assert!(cb.requires_manual_reset);
        assert!(cb.reset_at_unix >= now_u + 21_600);
    }

    #[test]
    fn reasoning_only_exit_and_bad_stop_reason_never_mark_task_completed() {
        // 1. stopReason checks.
        let make_outcome = |res: Value| crate::protocol::acp::AcpPromptOutcome {
            session_id: "s1".to_owned(),
            result: res,
            notifications: Vec::new(),
            resolved_model: None,
            resolved_model_name: None,
            available_models: Vec::new(),
        };
        assert!(check_acp_prompt_stop_reason(&make_outcome(json!({"stopReason": "cancelled"})), false).is_some());
        assert!(check_acp_prompt_stop_reason(&make_outcome(json!({"stop_reason": "refusal"})), false).is_some());
        assert!(check_acp_prompt_stop_reason(&make_outcome(json!({"stopReason": "error"})), false).is_some());
        assert!(check_acp_prompt_stop_reason(&make_outcome(json!({"stopReason": "max_tokens"})), true).is_some());
        assert!(check_acp_prompt_stop_reason(&make_outcome(json!({"stopReason": "max_tokens"})), false).is_none());
        assert!(check_acp_prompt_stop_reason(&make_outcome(json!({"stopReason": "max_turn_requests"})), true).is_some());
        assert!(check_acp_prompt_stop_reason(&make_outcome(json!({"stopReason": "max_turn_requests"})), false).is_none());
        assert!(check_acp_prompt_stop_reason(&make_outcome(json!({"stopReason": "end_turn"})), true).is_none());

        // 2. Reasoning-only exit resolves to Fail (NEVER Complete).
        let res = resolve_acp_turn_outcome(
            None,
            "   ",
            "I should first check the workspace files before calling a tool...",
            "antigravity",
        );
        let fail_err = match res {
            AcpTurnResolution::Fail { error } => error,
            AcpTurnResolution::Complete { summary, .. } => {
                panic!("reasoning-only output must NEVER resolve to Complete, got: {summary}");
            }
        };
        assert!(
            fail_err.contains("reasoning only"),
            "expected reasoning-only failure explanation, got: {fail_err}"
        );

        // 3. Persisting failed workcells marks DB status 'failed' and wires homeostasis friction.
        let tmp = tempfile::tempdir().expect("tempdir");
        let state_dir = tmp.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("state_dir");
        let mut store = store::Store::create(&state_dir, |tx| {
            let snap_digest = store::put(tx, &json!({ "purpose": "work", "work": "w_reason" }))?;
            let ts = now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_r1', 'w_reason', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                params![snap_digest, ts],
            )?;
            Ok(())
        })
        .expect("create store");

        let make_input = || WorkcellDispatchInput {
            surface: "antigravity".to_owned(),
            title: Some("Reasoning-only test".to_owned()),
            brief: "Analyze repo".to_owned(),
            expected_output: None,
            lease_ttl_secs: Some(600),
            confidential_workspace: false,
            mode: Some("task".to_owned()),
            model: None,
            parent_task_id: None,
        };

        for _ in 0..3 {
            let receipt = store
                .transaction(|tx| dispatch_task(tx, "w_reason", "maya", "inv_r1", None, &make_input()))
                .expect("dispatch_task");
            store
                .transaction(|tx| fail_task_internal(tx, &receipt.task_id, &fail_err))
                .expect("fail_task_internal");
            let status: String = store
                .db
                .query_row(
                    "SELECT status FROM delegated_tasks WHERE task_id=?1",
                    params![receipt.task_id],
                    |r| r.get(0),
                )
                .expect("query status");
            assert_eq!(status, "failed");
        }

        // 3 workcell failures on 'antigravity' for actor 'maya' must persist 1 homeostasis proposal.
        let proposals = crate::neural::homeostasis::list_proposals(&store.db, Some("w_reason"))
            .expect("list_proposals");
        assert_eq!(proposals.len(), 1);
        assert_eq!(
            proposals[0].trigger_kind,
            crate::neural::homeostasis::FrictionKind::WorkcellFailure
        );
        assert_eq!(proposals[0].source_organ, "antigravity");
    }

    #[test]
    fn browser_routing_prefers_connected_extension_over_unsigned_in_cdp() {
        assert!(should_prefer_browser_extension_over_cdp("extension", false, None));
        assert!(should_prefer_browser_extension_over_cdp("extension", true, None));
        assert!(!should_prefer_browser_extension_over_cdp("cdp", true, None));
        assert!(!should_prefer_browser_extension_over_cdp("cdp", false, None));
        assert!(!should_prefer_browser_extension_over_cdp("", false, None));
        assert!(!should_prefer_browser_extension_over_cdp("auto", false, None));
        let signin_tabs =
            r#"[{"type":"page","url":"https://accounts.google.com/v3/signin/identifier"}]"#;
        assert!(should_prefer_browser_extension_over_cdp(
            "",
            true,
            Some(signin_tabs)
        ));
        let signed_in_tabs = r#"[{"type":"page","url":"https://gemini.google.com/app"}]"#;
        // Extension-first default: when connected, prefer the MV3 extension over CDP
        // unless explicitly overridden via `AI_PERSONAS_BROWSER_TRANSPORT=cdp`.
        assert!(should_prefer_browser_extension_over_cdp(
            "",
            true,
            Some(signed_in_tabs)
        ));
        assert!(should_prefer_browser_extension_over_cdp(
            "auto",
            true,
            Some(signed_in_tabs)
        ));
    }

    #[test]
    fn commit_terminal_workcell_status_does_not_overwrite_model_on_terminal_task() {
        let _env_guard = test_env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let fabric_db = tmp.path().join("fabric.sqlite");
        let _fabric_iso = ScopedEnvVar::set(
            "AI_PERSONAS_FABRIC_DB",
            &fabric_db.to_string_lossy(),
        );
        let state_dir = tmp.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("state_dir");
        let mut store = store::Store::create(&state_dir, |tx| {
            let snap_digest = store::put(tx, &json!({ "purpose": "work", "work": "w_guard" }))?;
            let ts = now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_g1', 'w_guard', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                params![snap_digest, ts],
            )?;
            Ok(())
        })
        .expect("create store");

        let receipt = store
            .transaction(|tx| {
                dispatch_task(
                    tx,
                    "w_guard",
                    "maya",
                    "inv_g1",
                    None,
                    &WorkcellDispatchInput {
                        surface: "antigravity".to_owned(),
                        title: Some("Model guard test".to_owned()),
                        brief: "Guard effective_model on terminal tasks".to_owned(),
                        expected_output: None,
                        lease_ttl_secs: Some(600),
                        confidential_workspace: false,
                        mode: Some("task".to_owned()),
                        model: Some("gemini-2.5-pro".to_owned()),
                        parent_task_id: None,
                    },
                )
            })
            .expect("dispatch_task");
        update_task_effective_model(
            &store.db,
            &receipt.task_id,
            "gemini-2.5-pro",
            Some("Gemini 2.5 Pro"),
        );
        store
            .transaction(|tx| complete_task_internal(tx, &receipt.task_id, "Completed cleanly", &[]))
            .expect("complete_task_internal");
        assert_eq!(
            read_delegated_task_status(&state_dir, &receipt.task_id).as_deref(),
            Some("completed")
        );
        assert!(read_delegated_task_status(&state_dir, "wc_nonexistent").is_none());

        assert!(commit_terminal_workcell_status(
            &state_dir,
            &receipt.task_id,
            Some(("wrong-model", Some("Wrong Model"))),
            false,
            "stale failure",
        ));
        let (eff_model, eff_name): (Option<String>, Option<String>) = store
            .db
            .query_row(
                "SELECT effective_model, effective_model_name FROM delegated_tasks WHERE task_id=?1",
                params![receipt.task_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("query effective_model");
        assert_eq!(eff_model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(eff_name.as_deref(), Some("Gemini 2.5 Pro"));
    }

    #[test]
    fn reconcile_delegated_tasks_scoped_and_shutdown_active_workcells_settle_orphans_cleanly() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state_dir = tmp.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("state_dir");
        let mut store = store::Store::create(&state_dir, |tx| {
            let snap_digest = store::put(tx, &json!({ "purpose": "work", "work": "w_rec" }))?;
            let ts = now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_rec', 'w_rec', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                params![snap_digest, ts],
            )?;
            Ok(())
        })
        .expect("create store");

        let mk = |surf: &str| WorkcellDispatchInput {
            surface: surf.to_owned(),
            title: Some(format!("Task {surf}")),
            brief: "Test reconciliation".to_owned(),
            expected_output: None,
            lease_ttl_secs: Some(600),
            confidential_workspace: false,
            mode: Some("task".to_owned()),
            model: None,
            parent_task_id: None,
        };

        let orphan_acp = store
            .transaction(|tx| dispatch_task(tx, "w_rec", "maya", "inv_rec", None, &mk("antigravity")))
            .expect("dispatch orphan_acp");
        let live_acp = store
            .transaction(|tx| dispatch_task(tx, "w_rec", "maya", "inv_rec", None, &mk("antigravity")))
            .expect("dispatch live_acp");
        let ext_browser = store
            .transaction(|tx| dispatch_task(tx, "w_rec", "maya", "inv_rec", None, &mk("gemini_web_tasks")))
            .expect("dispatch ext_browser");

        update_task_execution_provenance(&store.db, &orphan_acp.task_id, Some("antigravity"), Some("stdio_acp"), None);
        update_task_execution_provenance(&store.db, &live_acp.task_id, Some("antigravity"), Some("stdio_acp"), None);
        update_task_execution_provenance(&store.db, &ext_browser.task_id, Some("gemini_web_tasks"), Some("chrome_extension"), None);

        // Register `live_acp` as actively running in this process.
        let reg = register_active_workcell(&state_dir, &live_acp.task_id, "w_rec", "maya", true);
        let cancel_seen = std::sync::Arc::clone(&reg.cancel_flag);
        let finished_ref = std::sync::Arc::clone(&reg.finished);
        let worker_guard = reg.guard;
        let handle = std::thread::spawn(move || {
            let _g = worker_guard;
            while !cancel_seen.load(std::sync::atomic::Ordering::Acquire) {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        });
        attach_workcell_join_handle(&live_acp.task_id, &finished_ref, handle);
        assert!(has_active_in_process_workcells(&state_dir));

        let reconciled = store
            .transaction(|tx| reconcile_delegated_tasks_scoped(tx, Some("w_rec"), Some("maya")))
            .expect("reconcile_delegated_tasks_scoped");
        assert_eq!(reconciled, vec![orphan_acp.task_id.clone()]);

        let status_of = |db: &Connection, tid: &str| -> String {
            db.query_row(
                "SELECT status FROM delegated_tasks WHERE task_id=?1",
                params![tid],
                |r| r.get(0),
            )
            .expect("query status")
        };
        assert_eq!(status_of(&store.db, &orphan_acp.task_id), "uncertain");
        assert_eq!(status_of(&store.db, &live_acp.task_id), "running");
        assert_eq!(status_of(&store.db, &ext_browser.task_id), "running");

        // Graceful shutdown cancels `live_acp` with zero homeostasis friction and leaves `ext_browser` intact.
        let stopped = shutdown_active_workcells(Some(&mut store), &state_dir, "test shutdown");
        assert_eq!(stopped, 1);
        assert!(!has_active_in_process_workcells(&state_dir));
        assert_eq!(status_of(&store.db, &live_acp.task_id), "cancelled");
        assert_eq!(status_of(&store.db, &ext_browser.task_id), "running");
        let proposals = crate::neural::homeostasis::list_proposals(&store.db, Some("w_rec"))
            .expect("list_proposals");
        assert!(proposals.is_empty(), "shutdown cancel must record zero homeostasis friction");
    }

    fn write_connected_browser_bridge(state_dir: &std::path::Path) {
        let agents_dir = state_dir.join(".agents");
        std::fs::create_dir_all(&agents_dir).expect("create .agents");
        let payload = json!({
            "connected": true,
            "bridge_id": "test-bridge",
            "browser": "chrome",
            "extension_version": "1.0.0",
            "active_gemini_tabs": 1,
            "detected_model": "Gemini 2.5 Pro",
            "last_heartbeat_unix": now(),
            "active_sessions": [],
        });
        let bytes = serde_json::to_vec_pretty(&payload).expect("serialize bridge status");
        std::fs::write(agents_dir.join("browser_bridge_status.json"), bytes)
            .expect("write browser_bridge_status.json");
    }

    fn enroll_test_workcell_pool(
        reg: &crate::fabric::FabricRegistry,
        kind: crate::fabric::PoolSurfaceKind,
        account: &str,
        label: &str,
        plan_slug: Option<&str>,
        monthly_list_usd: Option<f64>,
        now_u: u64,
    ) {
        let pool_id =
            crate::fabric::QuotaPoolId::new(kind.vendor_slug(), kind.surface_slug(), account);
        let pool = crate::fabric::EnrolledPool {
            pool_id: pool_id.clone(),
            vendor: kind.vendor_slug().to_owned(),
            surface: kind.surface_slug().to_owned(),
            role: kind.constitutional_role(),
            label: label.to_owned(),
            account_hint: account.to_owned(),
            endpoint: None,
            default_model: None,
            plan_slug: plan_slug.map(ToOwned::to_owned),
            monthly_list_usd,
            included_units: None,
            enabled: true,
            updated_unix: now_u,
        };
        reg.upsert_pool(&pool).expect("upsert_pool");
        let win = crate::fabric::QuotaWindow {
            pool_id,
            window_name: kind.surface_slug().to_owned(),
            headroom: 1.0,
            remaining_units: None,
            total_units: None,
            reset_at_unix: None,
            server_clock_skew_secs: 0,
            health: crate::fabric::PoolHealthState::Healthy,
            queue_depth: 0,
            ewma_latency_ms: 1500.0,
            marginal_usd: 0.0,
            updated_unix: now_u,
        };
        reg.upsert_quota_window(&win).expect("upsert_quota_window");
    }

    #[test]
    fn auto_workcell_surface_resolves_idle_surface_and_blocks_confidential() {
        let _env_guard = test_env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let fabric_db = tmp.path().join("fabric.sqlite");
        let _fabric_iso =
            ScopedEnvVar::set("AI_PERSONAS_FABRIC_DB", &fabric_db.to_string_lossy());
        let _cooldown_zero = ScopedEnvVar::set("AI_PERSONAS_BROWSER_COOLDOWN_SECS", "0");
        let _strategy_unset = ScopedEnvVar::unset("AI_PERSONAS_ROUTING_STRATEGY");

        assert!(is_auto_workcell_surface("auto"));
        assert!(is_auto_workcell_surface(" AUTO "));
        assert!(is_auto_workcell_surface("best"));
        assert!(is_auto_workcell_surface("Best"));
        assert!(!is_auto_workcell_surface("antigravity"));

        let state_dir = tmp.path().join("state");
        let workdir = tmp.path().join("workspace");
        std::fs::create_dir_all(&state_dir).expect("state_dir");
        std::fs::create_dir_all(&workdir).expect("workdir");
        write_connected_browser_bridge(&state_dir);

        let mut store = store::Store::create(&state_dir, |tx| {
            let workdir_str = workdir.to_string_lossy().into_owned();
            store::write(
                tx,
                "config",
                "runtime",
                0,
                &json!({ "working_directory": workdir_str, "confidential_workspace": false }),
                None,
            )?;
            let snap_digest = store::put(tx, &json!({ "purpose": "work", "work": "w_auto" }))?;
            let ts = now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_auto', 'w_auto', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                params![snap_digest, ts],
            )?;
            Ok(())
        })
        .expect("create store");

        let reg = crate::fabric::FabricRegistry::open(&fabric_db).expect("open fabric");
        let now_u = crate::fabric::now_unix_secs();
        enroll_test_workcell_pool(
            &reg,
            crate::fabric::PoolSurfaceKind::Antigravity,
            "acct-a",
            "Antigravity",
            None,
            None,
            now_u,
        );
        enroll_test_workcell_pool(
            &reg,
            crate::fabric::PoolSurfaceKind::GeminiCli,
            "acct-b",
            "Gemini CLI",
            None,
            None,
            now_u,
        );
        enroll_test_workcell_pool(
            &reg,
            crate::fabric::PoolSurfaceKind::GeminiWebTasks,
            "acct-c",
            "Gemini Browser",
            None,
            None,
            now_u,
        );

        let installed = vec![
            make_installed_stdio_desc("antigravity", false),
            make_installed_stdio_desc("gemini_cli", false),
        ];
        let ts = now();

        // 1. Both CLI ACP surfaces idle -> resolves to an installed CLI ACP surface.
        let pick1 = resolve_auto_workcell_surface_in(
            &store.db,
            "w_auto",
            ts,
            false,
            Some("task"),
            Some(&state_dir),
            &installed,
            Some(&reg),
        )
        .expect("auto surface should pick an idle CLI ACP surface");
        assert!(
            pick1 == "antigravity" || pick1 == "gemini_cli",
            "expected antigravity or gemini_cli, got {pick1}"
        );

        // 2. Occupy pick1 in `w_auto` -> auto resolves to the OTHER idle surface.
        let occ_input = WorkcellDispatchInput {
            surface: pick1.clone(),
            title: Some("Occupy pick1".to_owned()),
            brief: "Running slice on pick1".to_owned(),
            expected_output: None,
            lease_ttl_secs: Some(600),
            confidential_workspace: false,
            mode: Some("task".to_owned()),
            model: None,
            parent_task_id: None,
        };
        let _occ = store
            .transaction(|tx| dispatch_task(tx, "w_auto", "maya", "inv_auto", None, &occ_input))
            .expect("occupy pick1");

        let pick2 = resolve_auto_workcell_surface_in(
            &store.db,
            "w_auto",
            ts,
            false,
            Some("task"),
            Some(&state_dir),
            &installed,
            Some(&reg),
        )
        .expect("auto surface should spread to another idle surface");
        assert_ne!(
            pick2, pick1,
            "auto resolution must spread away from surface already occupied in work"
        );

        // 3. No installed CLI ACP -> resolves to live/idle Chrome extension mapped by mode.
        let browser_chat = resolve_auto_workcell_surface_in(
            &store.db,
            "w_auto",
            ts,
            false,
            Some("chat"),
            Some(&state_dir),
            &[],
            Some(&reg),
        )
        .expect("auto surface should fall back to live/idle Gemini Browser extension");
        assert_eq!(browser_chat, "gemini_web_chat");

        // 4. Confidential workspace must strictly reject ConsumerPlan CLI ACP and browser surfaces.
        let conf_err = resolve_auto_workcell_surface_in(
            &store.db,
            "w_auto",
            ts,
            true,
            Some("task"),
            Some(&state_dir),
            &installed,
            Some(&reg),
        )
        .expect_err("confidential workspace must block ConsumerPlan auto selection")
        .to_string();
        assert!(
            conf_err.to_ascii_lowercase().contains("confidential"),
            "expected confidential rejection error, got: {conf_err}"
        );

        // 5. End-to-end `dispatch_task_conn_with_root_and_workdir_deferred` with `surface: "auto"`.
        let conf_dispatch_err = dispatch_task_conn_with_root_and_workdir_deferred(
            &store.db,
            "w_auto",
            "maya",
            "inv_auto",
            &WorkcellDispatchInput {
                surface: "auto".to_owned(),
                title: Some("Confidential auto".to_owned()),
                brief: "Should be blocked".to_owned(),
                expected_output: None,
                lease_ttl_secs: Some(600),
                confidential_workspace: true,
                mode: Some("task".to_owned()),
                model: None,
                parent_task_id: None,
            },
            Some(&state_dir),
            Some(&workdir),
            true,
        );
        assert!(
            conf_dispatch_err.is_err(),
            "surface='auto' must fail closed in confidential_workspace"
        );

        let auto_res = dispatch_task_conn_with_root_and_workdir_deferred(
            &store.db,
            "w_auto",
            "maya",
            "inv_auto",
            &WorkcellDispatchInput {
                surface: "auto".to_owned(),
                title: Some("Auto dispatch".to_owned()),
                brief: "Select idle workcell automatically".to_owned(),
                expected_output: None,
                lease_ttl_secs: Some(600),
                confidential_workspace: false,
                mode: Some("task".to_owned()),
                model: None,
                parent_task_id: None,
            },
            Some(&state_dir),
            Some(&workdir),
            true,
        )
        .expect("non-confidential surface='auto' dispatch should succeed with live browser bridge");
        assert_eq!(auto_res["auto_selected"], json!(true));
        assert_eq!(auto_res["requested_surface"], json!("auto"));
        let resolved_surf = auto_res["surface"]
            .as_str()
            .expect("resolved surface string");
        assert!(!is_auto_workcell_surface(resolved_surf));
        let auto_tid = auto_res["task_id"].as_str().expect("auto task_id");
        let persisted_surf: String = store
            .db
            .query_row(
                "SELECT surface FROM delegated_tasks WHERE task_id=?1",
                params![auto_tid],
                |r| r.get(0),
            )
            .expect("query persisted surface");
        assert_eq!(persisted_surf, resolved_surf);
        discard_staged_workcell_effects("inv_auto");
    }

    #[test]
    fn browser_inter_task_cooldown_secs_in_syncs_tier_and_enforces_floor() {
        let _env_guard = test_env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let _preset_unset = ScopedEnvVar::unset("AI_PERSONAS_BROWSER_BUDGET_PRESET");

        // Standard tier (no detected Pro/Ultra plan): 60s base.
        let std_db = tmp.path().join("fabric_std.sqlite");
        let _fabric_iso = ScopedEnvVar::set("AI_PERSONAS_FABRIC_DB", &std_db.to_string_lossy());
        let reg_std = crate::fabric::FabricRegistry::open(&std_db).expect("open std fabric");

        // Pro tier: 45s base.
        let pro_db = tmp.path().join("fabric_pro.sqlite");
        let reg_pro = crate::fabric::FabricRegistry::open(&pro_db).expect("open pro fabric");
        reg_pro
            .record_detected_browser_plan(crate::fabric::BrowserPlanTier::Pro)
            .expect("record pro browser plan");

        // Ultra tier: 45s base.
        let ultra_db = tmp.path().join("fabric_ultra.sqlite");
        let reg_ultra = crate::fabric::FabricRegistry::open(&ultra_db).expect("open ultra fabric");
        reg_ultra
            .record_detected_browser_plan(crate::fabric::BrowserPlanTier::Ultra)
            .expect("record ultra browser plan");

        {
            let _unset = ScopedEnvVar::unset("AI_PERSONAS_BROWSER_COOLDOWN_SECS");
            assert_eq!(browser_inter_task_cooldown_secs_in(Some(&reg_std)), 60);
            assert_eq!(browser_inter_task_cooldown_secs_in(Some(&reg_pro)), 45);
            assert_eq!(browser_inter_task_cooldown_secs_in(Some(&reg_ultra)), 45);
            assert_eq!(browser_inter_task_cooldown_secs_in(None), 60);
            let jittered = browser_inter_task_cooldown_with_jitter_secs_in(Some(&reg_pro));
            assert!(
                (45..=75).contains(&jittered),
                "Pro jittered cooldown should be in 45..=75s, got {jittered}"
            );
        }

        // Low env override cannot lower below resolved tier base or immutable 45s floor.
        {
            let _low = ScopedEnvVar::set("AI_PERSONAS_BROWSER_COOLDOWN_SECS", "10");
            assert_eq!(browser_inter_task_cooldown_secs_in(Some(&reg_std)), 60);
            assert_eq!(browser_inter_task_cooldown_secs_in(Some(&reg_pro)), 45);
            assert_eq!(browser_inter_task_cooldown_secs_in(Some(&reg_ultra)), 45);
        }

        // Higher env override raises above tier base cleanly.
        {
            let _high = ScopedEnvVar::set("AI_PERSONAS_BROWSER_COOLDOWN_SECS", "95");
            assert_eq!(browser_inter_task_cooldown_secs_in(Some(&reg_std)), 95);
            assert_eq!(browser_inter_task_cooldown_secs_in(Some(&reg_pro)), 95);
        }

        // Test-only zero escape hatch remains available under #[cfg(test)].
        {
            let _zero = ScopedEnvVar::set("AI_PERSONAS_BROWSER_COOLDOWN_SECS", "0");
            assert_eq!(browser_inter_task_cooldown_secs_in(Some(&reg_std)), 0);
            assert_eq!(browser_inter_task_cooldown_secs_in(Some(&reg_pro)), 0);
            assert_eq!(
                browser_inter_task_cooldown_with_jitter_secs_in(Some(&reg_pro)),
                0
            );
        }
    }

    #[test]
    fn cli_acp_browser_spillover_updates_db_atomically_and_enforces_guards() {
        let _env_guard = test_env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let fabric_db = tmp.path().join("fabric.sqlite");
        let _fabric_iso =
            ScopedEnvVar::set("AI_PERSONAS_FABRIC_DB", &fabric_db.to_string_lossy());
        let _cooldown_zero = ScopedEnvVar::set("AI_PERSONAS_BROWSER_COOLDOWN_SECS", "0");

        let state_dir = tmp.path().join("state");
        let workdir = tmp.path().join("workspace");
        std::fs::create_dir_all(&state_dir).expect("state_dir");
        std::fs::create_dir_all(&workdir).expect("workdir");
        write_connected_browser_bridge(&state_dir);

        let mut store = store::Store::create(&state_dir, |tx| {
            let workdir_str = workdir.to_string_lossy().into_owned();
            store::write(
                tx,
                "config",
                "runtime",
                0,
                &json!({ "working_directory": workdir_str, "confidential_workspace": false }),
                None,
            )?;
            let snap_digest = store::put(tx, &json!({ "purpose": "work", "work": "w_spill" }))?;
            let ts = now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_sp1', 'w_spill', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                params![snap_digest, ts],
            )?;
            Ok(())
        })
        .expect("create store");

        let cli_receipt = store
            .transaction(|tx| {
                dispatch_task(
                    tx,
                    "w_spill",
                    "maya",
                    "inv_sp1",
                    None,
                    &WorkcellDispatchInput {
                        surface: "antigravity".to_owned(),
                        title: Some("Spillover candidate".to_owned()),
                        brief: "Analyze architecture".to_owned(),
                        expected_output: None,
                        lease_ttl_secs: Some(600),
                        confidential_workspace: false,
                        mode: Some("task".to_owned()),
                        model: None,
                        parent_task_id: None,
                    },
                )
            })
            .expect("dispatch CLI ACP task");
        // Seed dead subprocess PID + stdio_acp provenance to verify spillover clears pid/proc_start_ticks.
        store
            .db
            .execute(
                "UPDATE delegated_tasks
                 SET pid=999999,
                     proc_start_ticks=42,
                     execution_surface='antigravity',
                     execution_transport='stdio_acp'
                 WHERE task_id=?1",
                params![cli_receipt.task_id],
            )
            .expect("seed pid and provenance");

        let make_spec = |confidential: bool| CliAcpBrowserSpilloverSpec {
            workspace_root: state_dir.clone(),
            working_directory: workdir.clone(),
            task_id: cli_receipt.task_id.clone(),
            work: "w_spill".to_owned(),
            actor: "maya".to_owned(),
            requested_surface: "antigravity".to_owned(),
            mode: "task".to_owned(),
            brief: "Analyze architecture".to_owned(),
            expected_output: None,
            lease_token: cli_receipt.lease_token.clone(),
            mcp_url: "http://127.0.0.1:18090/mcp".to_owned(),
            confidential_workspace: confidential,
            reason: "CLI ACP exhausted (HTTP 429) — spilled over to Gemini Browser".to_owned(),
        };

        // 1. Blocked when spec.confidential_workspace == true.
        assert!(
            !try_spillover_cli_acp_to_browser_extension(make_spec(true)),
            "confidential spec must block CLI ACP -> browser spillover"
        );

        // 2. Blocked when config:runtime has confidential_workspace == true.
        let workdir_str = workdir.to_string_lossy().into_owned();
        store
            .transaction(|tx| {
                store::write(
                    tx,
                    "config",
                    "runtime",
                    1,
                    &json!({ "working_directory": workdir_str, "confidential_workspace": true }),
                    None,
                )?;
                Ok(())
            })
            .expect("enable confidential config");
        assert!(
            !try_spillover_cli_acp_to_browser_extension(make_spec(false)),
            "confidential config:runtime must block CLI ACP -> browser spillover"
        );
        store
            .transaction(|tx| {
                store::write(
                    tx,
                    "config",
                    "runtime",
                    2,
                    &json!({ "working_directory": workdir_str, "confidential_workspace": false }),
                    None,
                )?;
                Ok(())
            })
            .expect("restore non-confidential config");

        // 3. Blocked when another open unexpired row occupies the single Gemini browser tab.
        let occ_browser = store
            .transaction(|tx| {
                dispatch_task(
                    tx,
                    "w_spill",
                    "alex",
                    "inv_sp1",
                    None,
                    &WorkcellDispatchInput {
                        surface: "gemini_web_tasks".to_owned(),
                        title: Some("Occupying browser task".to_owned()),
                        brief: "Hold tab".to_owned(),
                        expected_output: None,
                        lease_ttl_secs: Some(600),
                        confidential_workspace: false,
                        mode: Some("task".to_owned()),
                        model: None,
                        parent_task_id: None,
                    },
                )
            })
            .expect("dispatch occupying browser task");
        assert!(
            !try_spillover_cli_acp_to_browser_extension(make_spec(false)),
            "occupied browser tab must block spillover"
        );
        store
            .transaction(|tx| complete_task_internal(tx, &occ_browser.task_id, "Tab freed", &[]))
            .expect("complete occupying browser task");

        // 4. Succeeds atomically once browser is idle and non-confidential.
        assert!(
            try_spillover_cli_acp_to_browser_extension(make_spec(false)),
            "spillover should succeed when browser extension is live, idle, and non-confidential"
        );

        struct SpilledTaskRow {
            status: String,
            exec_surf: Option<String>,
            exec_tr: Option<String>,
            reason: Option<String>,
            pid: Option<i64>,
            ticks: Option<i64>,
        }
        let SpilledTaskRow {
            status,
            exec_surf,
            exec_tr,
            reason,
            pid,
            ticks,
        } = store
            .db
            .query_row(
                "SELECT status, execution_surface, execution_transport, failover_reason, pid, proc_start_ticks
                 FROM delegated_tasks WHERE task_id=?1",
                params![cli_receipt.task_id],
                |r| {
                    Ok(SpilledTaskRow {
                        status: r.get(0)?,
                        exec_surf: r.get(1)?,
                        exec_tr: r.get(2)?,
                        reason: r.get(3)?,
                        pid: r.get(4)?,
                        ticks: r.get(5)?,
                    })
                },
            )
            .expect("query spilled-over row");
        assert_eq!(status, "queued");
        assert_eq!(exec_surf.as_deref(), Some("gemini_web_tasks"));
        assert_eq!(exec_tr.as_deref(), Some("chrome_extension"));
        assert!(reason.as_deref().is_some_and(|r| r.contains("spilled over")));
        assert_eq!(pid, None, "spillover must clear pid to prevent false dead-PID orphan reconciliation");
        assert_eq!(ticks, None, "spillover must clear proc_start_ticks");

        // 5. Reconciliation must NOT mark the spilled-over chrome_extension task uncertain.
        let reconciled = store
            .transaction(|tx| reconcile_delegated_tasks_scoped(tx, Some("w_spill"), Some("maya")))
            .expect("reconcile_delegated_tasks_scoped");
        assert!(
            reconciled.is_empty(),
            "spilled-over chrome_extension task with pid=NULL must survive reconciliation"
        );

        // 6. Coupled fix: direct `gemini_web_tasks` dispatch cannot double-book the spilled-over browser tab.
        let double_book = dispatch_task_conn_with_root_and_workdir_deferred(
            &store.db,
            "w_spill",
            "alex",
            "inv_sp1",
            &WorkcellDispatchInput {
                surface: "gemini_web_tasks".to_owned(),
                title: Some("Direct browser dispatch".to_owned()),
                brief: "Should be blocked by spilled-over task".to_owned(),
                expected_output: None,
                lease_ttl_secs: Some(600),
                confidential_workspace: false,
                mode: Some("task".to_owned()),
                model: None,
                parent_task_id: None,
            },
            Some(&state_dir),
            Some(&workdir),
            true,
        );
        let double_err = double_book
            .expect_err("direct browser dispatch must be blocked while spilled-over task holds browser tab")
            .to_string();
        assert!(
            double_err.contains(&cli_receipt.task_id),
            "error should identify holding spilled-over task, got: {double_err}"
        );

        // 7. Coupled fix: browser occupancy / pacing helper recognizes spilled-over rows and excludes cli_acp_failover.
        assert!(row_occupies_gemini_browser_tab(
            "antigravity",
            Some("gemini_web_tasks"),
            Some("chrome_extension"),
        ));
        assert!(!row_occupies_gemini_browser_tab(
            "gemini_web_tasks",
            Some("antigravity"),
            Some("cli_acp_failover"),
        ));

        let _ = shutdown_active_workcells(Some(&mut store), &state_dir, "test cleanup");
    }

    #[test]
    fn workcell_lease_wait_acquires_when_concurrency_slot_releases_mid_wait() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("fabric.sqlite");
        let state_dir = tmp.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("state_dir");
        let reg = crate::fabric::FabricRegistry::open(&db_path).expect("open fabric");
        let max_conc = reg
            .resolve_surface_safety_envelope(crate::fabric::PoolSurfaceKind::LocalLlm, None)
            .max_concurrent_inflight;
        assert!(max_conc >= 1);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        // 1. Async core: fill all slots, release one mid-wait, verify acquisition + live preview.
        let mut held = Vec::new();
        for i in 0..max_conc {
            held.push(
                reg.try_acquire_surface_lease(
                    crate::fabric::PoolSurfaceKind::LocalLlm,
                    crate::fabric::SurfaceLaneKind::WorkcellAcp,
                    &format!("async-holder-{i}"),
                    60,
                )
                .expect("acquire occupying lease"),
            );
        }
        let release_guard = held.pop().expect("at least one guard");
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(80));
            release_guard.complete("ok", None, None);
        });
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let progress_ctx = WorkcellLeaseProgressCtx {
            workspace_root: &state_dir,
            task_id: "wc_wait_async_ok",
            surface: "local",
            surface_label: "Local Test",
            completed_flag: None,
        };
        let acquired = rt
            .block_on(acquire_workcell_surface_lease_async_in(
                &reg,
                crate::fabric::PoolSurfaceKind::LocalLlm,
                crate::fabric::SurfaceLaneKind::WorkcellAcp,
                "async-waiter",
                60,
                1_500,
                Some(&cancel),
                Some(&progress_ctx),
            ))
            .expect("async waiter should acquire once slot releases");
        releaser.join().expect("join releaser");
        assert_eq!(acquired.surface(), crate::fabric::PoolSurfaceKind::LocalLlm);
        let live_after = crate::neural::live::read_workcell(&state_dir, "wc_wait_async_ok")
            .expect("live progress emitted after waiting");
        assert!(
            live_after
                .live_preview
                .as_deref()
                .is_some_and(|p| p.contains("Acquired Local Test slot")),
            "expected Acquired live preview, got: {:?}",
            live_after.live_preview
        );
        acquired.complete("ok", None, None);

        // 2. Blocking core: fill all slots again, release one mid-wait, verify acquisition.
        held.push(
            reg.try_acquire_surface_lease(
                crate::fabric::PoolSurfaceKind::LocalLlm,
                crate::fabric::SurfaceLaneKind::WorkcellAcp,
                "blocking-holder-topup",
                60,
            )
            .expect("re-fill last slot"),
        );
        let release_guard_blk = held.pop().expect("at least one guard");
        let releaser_blk = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(80));
            release_guard_blk.complete("ok", None, None);
        });
        let progress_ctx_blk = WorkcellLeaseProgressCtx {
            workspace_root: &state_dir,
            task_id: "wc_wait_blocking_ok",
            surface: "local",
            surface_label: "Local Test",
            completed_flag: None,
        };
        let acquired_blk = acquire_workcell_surface_lease_blocking_in(
            &reg,
            crate::fabric::PoolSurfaceKind::LocalLlm,
            crate::fabric::SurfaceLaneKind::WorkcellAcp,
            "blocking-waiter",
            60,
            1_500,
            Some(&cancel),
            Some(&progress_ctx_blk),
        )
        .expect("blocking waiter should acquire once slot releases");
        releaser_blk.join().expect("join blocking releaser");
        assert_eq!(
            acquired_blk.surface(),
            crate::fabric::PoolSurfaceKind::LocalLlm
        );
        let live_after_blk = crate::neural::live::read_workcell(&state_dir, "wc_wait_blocking_ok")
            .expect("blocking live progress emitted after waiting");
        assert!(
            live_after_blk
                .live_preview
                .as_deref()
                .is_some_and(|p| p.contains("Acquired Local Test slot")),
            "expected Acquired live preview for blocking waiter, got: {:?}",
            live_after_blk.live_preview
        );
        acquired_blk.complete("ok", None, None);
        drop(held);
    }

    #[test]
    fn workcell_lease_wait_fails_fast_on_velocity_cooldown_circuit_open_and_disabled() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("fabric.sqlite");
        let reg = crate::fabric::FabricRegistry::open(&db_path).expect("open fabric");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        // Seed OpenCode minute velocity exhaustion with short retry_after (~3s < 5s budget)
        // and launched_unix_ms 57s ago (> 3s launch spacing) so VelocityBudgetExhausted triggers directly.
        let rpm_limit = reg
            .resolve_surface_safety_envelope(crate::fabric::PoolSurfaceKind::OpenCode, None)
            .max_requests_per_minute
            .expect("opencode rpm limit");
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("unix epoch")
            .as_millis() as i64;
        let launched_ms = now_ms.saturating_sub(57_000);
        for _ in 0..rpm_limit {
            reg.db
                .execute(
                    "INSERT INTO surface_usage_events(surface, pool_id, lane_kind, outcome, launched_unix_ms, detail)
                     VALUES('opencode', NULL, 'workcell_acp', 'ok', ?1, 'seed-velocity')",
                    params![launched_ms],
                )
                .expect("seed opencode usage event");
        }

        // Seed Cooldown on GeminiCli, CircuitOpen on Antigravity, Disabled on CodexAcp.
        reg.record_surface_rate_limit("gemini_cli", None, Some(600), "HTTP 429")
            .expect("seed rate limit cooldown");
        reg.record_surface_abuse_breaker("antigravity", None, "unusual traffic")
            .expect("seed abuse breaker");
        reg.set_surface_enabled("codex_acp", false)
            .expect("seed disabled surface");

        let fail_fast_budget_ms = 5_000u64;
        let max_fast_elapsed = std::time::Duration::from_millis(200);

        for (kind, expect_cap_or_quota, label) in [
            (
                crate::fabric::PoolSurfaceKind::OpenCode,
                true,
                "VelocityBudgetExhausted",
            ),
            (crate::fabric::PoolSurfaceKind::GeminiCli, true, "Cooldown"),
            (
                crate::fabric::PoolSurfaceKind::Antigravity,
                true,
                "CircuitOpen",
            ),
            (crate::fabric::PoolSurfaceKind::CodexAcp, false, "Disabled"),
        ] {
            let t_async = std::time::Instant::now();
            let err_async = rt
                .block_on(acquire_workcell_surface_lease_async_in(
                    &reg,
                    kind,
                    crate::fabric::SurfaceLaneKind::WorkcellAcp,
                    "fast-fail-async",
                    60,
                    fail_fast_budget_ms,
                    None,
                    None,
                ))
                .expect_err("async must fail fast");
            let d_async = t_async.elapsed();
            assert!(
                d_async < max_fast_elapsed,
                "async {label} must fail fast (< {max_fast_elapsed:?}), took {d_async:?}"
            );
            assert!(!err_async.is_cancelled, "async {label} must not be cancelled");
            assert_eq!(
                err_async.is_capacity_or_quota_denial(),
                expect_cap_or_quota,
                "async {label} capacity_or_quota mismatch: {:?}",
                err_async.denied
            );

            let t_blk = std::time::Instant::now();
            let err_blk = acquire_workcell_surface_lease_blocking_in(
                &reg,
                kind,
                crate::fabric::SurfaceLaneKind::WorkcellAcp,
                "fast-fail-blocking",
                60,
                fail_fast_budget_ms,
                None,
                None,
            )
            .expect_err("blocking must fail fast");
            let d_blk = t_blk.elapsed();
            assert!(
                d_blk < max_fast_elapsed,
                "blocking {label} must fail fast (< {max_fast_elapsed:?}), took {d_blk:?}"
            );
            assert!(
                !err_blk.is_cancelled,
                "blocking {label} must not be cancelled"
            );
            assert_eq!(
                err_blk.is_capacity_or_quota_denial(),
                expect_cap_or_quota,
                "blocking {label} capacity_or_quota mismatch: {:?}",
                err_blk.denied
            );

            match kind {
                crate::fabric::PoolSurfaceKind::OpenCode => {
                    assert!(matches!(
                        err_async.denied,
                        Some(crate::fabric::SurfaceLeaseDenied::VelocityBudgetExhausted { .. })
                    ));
                    assert!(matches!(
                        err_blk.denied,
                        Some(crate::fabric::SurfaceLeaseDenied::VelocityBudgetExhausted { .. })
                    ));
                }
                crate::fabric::PoolSurfaceKind::GeminiCli => {
                    assert!(matches!(
                        err_async.denied,
                        Some(crate::fabric::SurfaceLeaseDenied::Cooldown { .. })
                    ));
                }
                crate::fabric::PoolSurfaceKind::Antigravity => {
                    assert!(matches!(
                        err_async.denied,
                        Some(crate::fabric::SurfaceLeaseDenied::CircuitOpen { .. })
                    ));
                }
                crate::fabric::PoolSurfaceKind::CodexAcp => {
                    assert!(matches!(
                        err_async.denied,
                        Some(crate::fabric::SurfaceLeaseDenied::Disabled { .. })
                    ));
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn workcell_lease_wait_aborts_promptly_when_cancelled_mid_wait() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("fabric.sqlite");
        let reg = crate::fabric::FabricRegistry::open(&db_path).expect("open fabric");
        let max_conc = reg
            .resolve_surface_safety_envelope(crate::fabric::PoolSurfaceKind::LocalLlm, None)
            .max_concurrent_inflight;
        let _held: Vec<_> = (0..max_conc)
            .map(|i| {
                reg.try_acquire_surface_lease(
                    crate::fabric::PoolSurfaceKind::LocalLlm,
                    crate::fabric::SurfaceLaneKind::WorkcellAcp,
                    &format!("cancel-holder-{i}"),
                    60,
                )
                .expect("acquire occupying lease")
            })
            .collect();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        // Async cancellation mid-wait.
        let cancel_async = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_async_bg = std::sync::Arc::clone(&cancel_async);
        let t_cancel_async = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(60));
            cancel_async_bg.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let start_async = std::time::Instant::now();
        let err_async = rt
            .block_on(acquire_workcell_surface_lease_async_in(
                &reg,
                crate::fabric::PoolSurfaceKind::LocalLlm,
                crate::fabric::SurfaceLaneKind::WorkcellAcp,
                "cancel-waiter-async",
                60,
                5_000,
                Some(cancel_async.as_ref()),
                None,
            ))
            .expect_err("async wait should abort on cancel");
        let elapsed_async = start_async.elapsed();
        t_cancel_async.join().expect("join async cancel thread");
        assert!(err_async.is_cancelled, "async error must mark is_cancelled=true");
        assert!(err_async.denied.is_none());
        assert!(!err_async.is_capacity_or_quota_denial());
        assert!(
            elapsed_async < std::time::Duration::from_millis(500),
            "async cancel should abort promptly (<500ms), took {elapsed_async:?}"
        );

        // Blocking cancellation mid-wait.
        let cancel_blk = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_blk_bg = std::sync::Arc::clone(&cancel_blk);
        let t_cancel_blk = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(60));
            cancel_blk_bg.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let start_blk = std::time::Instant::now();
        let err_blk = acquire_workcell_surface_lease_blocking_in(
            &reg,
            crate::fabric::PoolSurfaceKind::LocalLlm,
            crate::fabric::SurfaceLaneKind::WorkcellAcp,
            "cancel-waiter-blocking",
            60,
            5_000,
            Some(cancel_blk.as_ref()),
            None,
        )
        .expect_err("blocking wait should abort on cancel");
        let elapsed_blk = start_blk.elapsed();
        t_cancel_blk.join().expect("join blocking cancel thread");
        assert!(err_blk.is_cancelled, "blocking error must mark is_cancelled=true");
        assert!(err_blk.denied.is_none());
        assert!(!err_blk.is_capacity_or_quota_denial());
        assert!(
            elapsed_blk < std::time::Duration::from_millis(500),
            "blocking cancel should abort promptly (<500ms), took {elapsed_blk:?}"
        );
    }

    #[test]
    fn workcell_lease_wait_concurrency_timeout_returns_non_cancelled_error_for_failover() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("fabric.sqlite");
        let state_dir = tmp.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("state_dir");
        let reg = crate::fabric::FabricRegistry::open(&db_path).expect("open fabric");
        let max_conc = reg
            .resolve_surface_safety_envelope(crate::fabric::PoolSurfaceKind::LocalLlm, None)
            .max_concurrent_inflight;
        let _held: Vec<_> = (0..max_conc)
            .map(|i| {
                reg.try_acquire_surface_lease(
                    crate::fabric::PoolSurfaceKind::LocalLlm,
                    crate::fabric::SurfaceLaneKind::WorkcellAcp,
                    &format!("timeout-holder-{i}"),
                    60,
                )
                .expect("acquire occupying lease")
            })
            .collect();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let progress_ctx = WorkcellLeaseProgressCtx {
            workspace_root: &state_dir,
            task_id: "wc_wait_timeout",
            surface: "local",
            surface_label: "Local Test",
            completed_flag: None,
        };

        let start = std::time::Instant::now();
        let err = rt
            .block_on(acquire_workcell_surface_lease_async_in(
                &reg,
                crate::fabric::PoolSurfaceKind::LocalLlm,
                crate::fabric::SurfaceLaneKind::WorkcellAcp,
                "timeout-waiter-async",
                60,
                300,
                Some(&cancel),
                Some(&progress_ctx),
            ))
            .expect_err("held leases should time out");
        let elapsed = start.elapsed();

        assert!(!err.is_cancelled, "timeout must not be marked cancelled");
        assert!(
            err.is_capacity_or_quota_denial(),
            "timeout must remain eligible for failover/spillover"
        );
        assert!(matches!(
            err.denied,
            Some(crate::fabric::SurfaceLeaseDenied::ConcurrencyFull { .. })
        ));
        assert!(
            elapsed >= std::time::Duration::from_millis(250),
            "should wait across bounded budget, elapsed={elapsed:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(1_500),
            "wait must stay bounded, elapsed={elapsed:?}"
        );
        let live_waiting = crate::neural::live::read_workcell(&state_dir, "wc_wait_timeout")
            .expect("waiting progress should be written");
        assert!(
            live_waiting
                .live_preview
                .as_deref()
                .is_some_and(|p| p.contains("Waiting for Local Test slot")),
            "expected Waiting live preview, got: {:?}",
            live_waiting.live_preview
        );

        let err_blk = acquire_workcell_surface_lease_blocking_in(
            &reg,
            crate::fabric::PoolSurfaceKind::LocalLlm,
            crate::fabric::SurfaceLaneKind::WorkcellAcp,
            "timeout-waiter-blocking",
            60,
            250,
            Some(&cancel),
            None,
        )
        .expect_err("blocking held leases should time out");
        assert!(!err_blk.is_cancelled);
        assert!(err_blk.is_capacity_or_quota_denial());
        assert!(matches!(
            err_blk.denied,
            Some(crate::fabric::SurfaceLeaseDenied::ConcurrencyFull { .. })
        ));
    }

    #[test]
    fn workcell_lease_wait_budget_denial_classification_and_progress_throttle() {
        // Test-mode default is 0ms so unrelated unit tests never stall.
        assert_eq!(workcell_lease_wait_budget_ms(false), 0);
        assert_eq!(workcell_lease_wait_budget_ms(true), 0);

        // Production budget resolution & clamping rules.
        assert_eq!(resolve_workcell_lease_wait_budget_ms(false, None), 25_000);
        assert_eq!(resolve_workcell_lease_wait_budget_ms(true, None), 15_000);
        assert_eq!(
            resolve_workcell_lease_wait_budget_ms(false, Some("45000")),
            45_000
        );
        assert_eq!(
            resolve_workcell_lease_wait_budget_ms(true, Some("45000")),
            15_000
        );
        assert_eq!(
            resolve_workcell_lease_wait_budget_ms(false, Some("500000")),
            120_000
        );
        assert_eq!(
            resolve_workcell_lease_wait_budget_ms(true, Some("500000")),
            15_000
        );
        assert_eq!(
            resolve_workcell_lease_wait_budget_ms(true, Some("4000")),
            4_000
        );
        assert_eq!(resolve_workcell_lease_wait_budget_ms(false, Some("0")), 0);
        assert_eq!(resolve_workcell_lease_wait_budget_ms(true, Some("0")), 0);
        assert_eq!(
            resolve_workcell_lease_wait_budget_ms(false, Some("invalid")),
            25_000
        );

        // Denial classification: only ConcurrencyFull and LaunchSpacingWait are waitable.
        assert_eq!(
            evaluate_workcell_lease_denial(&crate::fabric::SurfaceLeaseDenied::ConcurrencyFull {
                surface: crate::fabric::PoolSurfaceKind::Antigravity,
                active: 2,
                max: 2,
            }),
            WorkcellLeaseDenialAction::WaitConcurrency {
                active: 2,
                max: 2,
                poll_ms: WORKCELL_LEASE_CONCURRENCY_POLL_MS,
            }
        );
        assert_eq!(
            evaluate_workcell_lease_denial(&crate::fabric::SurfaceLeaseDenied::LaunchSpacingWait {
                surface: crate::fabric::PoolSurfaceKind::Antigravity,
                wait_ms: 2_400,
            }),
            WorkcellLeaseDenialAction::WaitLaunchSpacing {
                wait_ms: 2_400,
                poll_ms: WORKCELL_LEASE_SPACING_MAX_POLL_MS,
            }
        );
        for hard in [
            crate::fabric::SurfaceLeaseDenied::Cooldown {
                surface: crate::fabric::PoolSurfaceKind::Antigravity,
                reset_at_unix: 9_999,
                reason: "429".to_owned(),
            },
            crate::fabric::SurfaceLeaseDenied::CircuitOpen {
                surface: crate::fabric::PoolSurfaceKind::Antigravity,
                reset_at_unix: 9_999,
                requires_manual_reset: true,
                reason: "breaker".to_owned(),
            },
            crate::fabric::SurfaceLeaseDenied::Disabled {
                surface: crate::fabric::PoolSurfaceKind::Antigravity,
            },
            crate::fabric::SurfaceLeaseDenied::VelocityBudgetExhausted {
                surface: crate::fabric::PoolSurfaceKind::Antigravity,
                window: "minute",
                used: 6,
                limit: 6,
                retry_after_ms: 1_000,
            },
            crate::fabric::SurfaceLeaseDenied::RegistryError("io".to_owned()),
        ] {
            assert_eq!(
                evaluate_workcell_lease_denial(&hard),
                WorkcellLeaseDenialAction::FailFast
            );
        }

        // Throttled live Studio progress emitter behavior.
        let tmp = tempfile::tempdir().expect("tempdir");
        let state_dir = tmp.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("state_dir");
        let ctx = WorkcellLeaseProgressCtx {
            workspace_root: &state_dir,
            task_id: "wc_throttle",
            surface: "antigravity",
            surface_label: "Antigravity",
            completed_flag: None,
        };
        let mut emitter = LeaseWaitProgressEmitter::new(Some(&ctx));
        assert!(!emitter.on_acquired(None), "no acquired message if never waited");
        assert!(crate::neural::live::read_workcell(&state_dir, "wc_throttle").is_none());

        let conc_action = WorkcellLeaseDenialAction::WaitConcurrency {
            active: 2,
            max: 2,
            poll_ms: 250,
        };
        assert!(emitter.on_wait(conc_action, None));
        assert!(
            !emitter.on_wait(conc_action, None),
            "identical consecutive status within 5s must be throttled"
        );
        let snap1 = crate::neural::live::read_workcell(&state_dir, "wc_throttle").expect("snap1");
        assert_eq!(
            snap1.live_preview.as_deref(),
            Some("Waiting for Antigravity slot (2/2 active)...")
        );

        let spacing_action = WorkcellLeaseDenialAction::WaitLaunchSpacing {
            wait_ms: 2_400,
            poll_ms: 500,
        };
        assert!(
            emitter.on_wait(spacing_action, None),
            "changed status text must emit immediately"
        );
        let snap2 = crate::neural::live::read_workcell(&state_dir, "wc_throttle").expect("snap2");
        assert_eq!(
            snap2.live_preview.as_deref(),
            Some("Waiting for Antigravity launch spacing (3s)...")
        );

        assert!(emitter.on_acquired(None));
        let snap3 = crate::neural::live::read_workcell(&state_dir, "wc_throttle").expect("snap3");
        assert_eq!(
            snap3.live_preview.as_deref(),
            Some("Acquired Antigravity slot — starting session…")
        );
    }

    #[test]
    fn renew_active_task_lease_extends_up_to_max_lifetime_cap() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state_dir = tmp.path().join("state_renew_lease");
        std::fs::create_dir_all(&state_dir).expect("state_dir");

        let mut store = store::Store::create(&state_dir, |tx| {
            let snap_digest =
                store::put(tx, &json!({ "purpose": "work", "work": "w_renew" }))?;
            let ts = now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_renew', 'w_renew', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                params![snap_digest, ts],
            )?;
            Ok(())
        })
        .expect("create store");

        let t1 = store
            .transaction(|tx| {
                dispatch_task(
                    tx,
                    "w_renew",
                    "maya",
                    "inv_renew",
                    None,
                    &WorkcellDispatchInput {
                        surface: "gemini_web_tasks".to_owned(),
                        title: Some("Sliding lease task".to_owned()),
                        brief: "Long-running streaming browser workcell".to_owned(),
                        expected_output: None,
                        lease_ttl_secs: Some(120),
                        confidential_workspace: false,
                        mode: Some("task".to_owned()),
                        model: None,
                        parent_task_id: None,
                    },
                )
            })
            .expect("dispatch t1");
        let t2 = store
            .transaction(|tx| {
                dispatch_task(
                    tx,
                    "w_renew",
                    "alex",
                    "inv_renew",
                    None,
                    &WorkcellDispatchInput {
                        surface: "antigravity".to_owned(),
                        title: Some("Terminal task".to_owned()),
                        brief: "Completed task must not renew".to_owned(),
                        expected_output: None,
                        lease_ttl_secs: Some(120),
                        confidential_workspace: false,
                        mode: None,
                        model: None,
                        parent_task_id: None,
                    },
                )
            })
            .expect("dispatch t2");

        let (t1_created, initial_exp): (i64, i64) = store
            .db
            .query_row(
                "SELECT created, lease_expires_at FROM delegated_tasks WHERE task_id = ?1",
                params![&t1.task_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("query initial t1");
        assert_eq!(initial_exp, t1_created + 120);

        // 1. Sliding renewal extends active task lease from +120s to at least +600s.
        renew_active_task_lease(&store.db, &t1.task_id, 600, 7200);
        let extended_exp: i64 = store
            .db
            .query_row(
                "SELECT lease_expires_at FROM delegated_tasks WHERE task_id = ?1",
                params![&t1.task_id],
                |r| r.get(0),
            )
            .expect("query extended t1");
        assert!(
            extended_exp >= t1_created + 600 && extended_exp <= t1_created + 7200,
            "expected lease_expires_at in [created+600, created+7200], got {extended_exp} (created={t1_created})"
        );

        // 2. Progress reporting also extends lease_expires_at up to created + 7200.
        let now_s = now();
        let prog_created = now_s - 200;
        store
            .db
            .execute(
                "UPDATE delegated_tasks SET created = ?2, updated = ?3, lease_expires_at = ?4 WHERE task_id = ?1",
                params![&t1.task_id, prog_created, now_s - 50, now_s + 90],
            )
            .expect("seed progress lease");
        let _prog = store
            .transaction(|tx| {
                report_task_progress_with_auth(
                    tx,
                    &t1.task_id,
                    &t1.lease_token,
                    false,
                    "checkpoint 1",
                )
            })
            .expect("report_task_progress_with_auth");
        let exp_after_prog: i64 = store
            .db
            .query_row(
                "SELECT lease_expires_at FROM delegated_tasks WHERE task_id = ?1",
                params![&t1.task_id],
                |r| r.get(0),
            )
            .expect("query exp after progress");
        assert!(
            exp_after_prog >= now_s + 600 && exp_after_prog <= prog_created + 7200,
            "progress update must slide lease forward up to created+7200, got {exp_after_prog}"
        );

        // 3. Renewal strictly respects max_total_lifetime_secs cap (created + 7200).
        let now_s = now();
        let near_cap_created = now_s - 7000;
        store
            .db
            .execute(
                "UPDATE delegated_tasks SET created = ?2, updated = ?3, lease_expires_at = ?4 WHERE task_id = ?1",
                params![&t1.task_id, near_cap_created, now_s, now_s + 100],
            )
            .expect("seed near-cap task");
        renew_active_task_lease(&store.db, &t1.task_id, 600, 7200);
        let capped_exp: i64 = store
            .db
            .query_row(
                "SELECT lease_expires_at FROM delegated_tasks WHERE task_id = ?1",
                params![&t1.task_id],
                |r| r.get(0),
            )
            .expect("query capped exp");
        assert_eq!(
            capped_exp,
            near_cap_created + 7200,
            "lease extension must be strictly capped at created + max_total_lifetime_secs"
        );
        renew_active_task_lease(&store.db, &t1.task_id, 600, 7200);
        let capped_exp_again: i64 = store
            .db
            .query_row(
                "SELECT lease_expires_at FROM delegated_tasks WHERE task_id = ?1",
                params![&t1.task_id],
                |r| r.get(0),
            )
            .expect("query capped exp again");
        assert_eq!(capped_exp_again, near_cap_created + 7200);

        // 4. Expired lease must never be resurrected.
        let expired_ts = now() - 10;
        store
            .db
            .execute(
                "UPDATE delegated_tasks SET created = ?2, updated = ?3, lease_expires_at = ?4 WHERE task_id = ?1",
                params![&t1.task_id, now() - 1000, now() - 100, expired_ts],
            )
            .expect("seed expired lease");
        renew_active_task_lease(&store.db, &t1.task_id, 600, 7200);
        let still_expired: i64 = store
            .db
            .query_row(
                "SELECT lease_expires_at FROM delegated_tasks WHERE task_id = ?1",
                params![&t1.task_id],
                |r| r.get(0),
            )
            .expect("query expired lease");
        assert_eq!(still_expired, expired_ts);

        // 5. Terminal task must never be renewed.
        store
            .transaction(|tx| complete_task_internal(tx, &t2.task_id, "done", &[]))
            .expect("complete t2");
        let term_exp = now() + 60;
        store
            .db
            .execute(
                "UPDATE delegated_tasks SET updated = ?2, lease_expires_at = ?3 WHERE task_id = ?1",
                params![&t2.task_id, now() - 60, term_exp],
            )
            .expect("seed terminal exp");
        renew_active_task_lease(&store.db, &t2.task_id, 600, 7200);
        let term_exp_after: i64 = store
            .db
            .query_row(
                "SELECT lease_expires_at FROM delegated_tasks WHERE task_id = ?1",
                params![&t2.task_id],
                |r| r.get(0),
            )
            .expect("query terminal exp");
        assert_eq!(term_exp_after, term_exp);
    }

    #[test]
    fn auto_surface_selects_power_ultra_browser_when_cli_acps_hourly_capped_and_honors_tos_ceilings() {
        let _env_guard = test_env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let fabric_db = tmp.path().join("fabric_power_ultra_auto.sqlite");
        let _fabric_iso =
            ScopedEnvVar::set("AI_PERSONAS_FABRIC_DB", &fabric_db.to_string_lossy());
        let _strategy_unset = ScopedEnvVar::unset("AI_PERSONAS_ROUTING_STRATEGY");
        let _preset_unset = ScopedEnvVar::unset("AI_PERSONAS_BROWSER_BUDGET_PRESET");
        let _hourly_unset = ScopedEnvVar::unset("AI_PERSONAS_BROWSER_HOURLY_CAP");
        let _daily_unset = ScopedEnvVar::unset("AI_PERSONAS_BROWSER_DAILY_CAP");
        let _cooldown_unset = ScopedEnvVar::unset("AI_PERSONAS_BROWSER_COOLDOWN_SECS");
        let _conc_unset =
            ScopedEnvVar::unset("AI_PERSONAS_SURFACE_MAX_CONCURRENCY_GEMINI_WEB_TASKS");

        let state_dir = tmp.path().join("state_ultra");
        let workdir = tmp.path().join("workspace_ultra");
        std::fs::create_dir_all(&state_dir).expect("state_dir");
        std::fs::create_dir_all(&workdir).expect("workdir");
        write_connected_browser_bridge(&state_dir);

        let store = store::Store::create(&state_dir, |tx| {
            let workdir_str = workdir.to_string_lossy().into_owned();
            store::write(
                tx,
                "config",
                "runtime",
                0,
                &json!({ "working_directory": workdir_str, "confidential_workspace": false }),
                None,
            )?;
            let snap_digest =
                store::put(tx, &json!({ "purpose": "work", "work": "w_ultra_auto" }))?;
            let ts = now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_ultra_auto', 'w_ultra_auto', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                params![snap_digest, ts],
            )?;
            Ok(())
        })
        .expect("create store");

        let reg = crate::fabric::FabricRegistry::open(&fabric_db).expect("open fabric");
        let now_u = crate::fabric::now_unix_secs();
        reg.record_detected_browser_plan(crate::fabric::BrowserPlanTier::Ultra)
            .expect("record ultra plan");
        reg.set_browser_budget_preset(crate::fabric::BrowserBudgetPreset::PowerUltra)
            .expect("set power_ultra preset");

        enroll_test_workcell_pool(
            &reg,
            crate::fabric::PoolSurfaceKind::Antigravity,
            "acct-agy",
            "Antigravity",
            None,
            None,
            now_u,
        );
        enroll_test_workcell_pool(
            &reg,
            crate::fabric::PoolSurfaceKind::GeminiCli,
            "acct-gcli",
            "Gemini CLI",
            None,
            None,
            now_u,
        );
        enroll_test_workcell_pool(
            &reg,
            crate::fabric::PoolSurfaceKind::GeminiWebTasks,
            "acct-web",
            "Gemini Browser",
            Some("ultra"),
            None,
            now_u,
        );

        // Verify Power Ultra limits and hard-locked ToS ceilings.
        let browser_env = reg
            .resolve_surface_safety_envelope(crate::fabric::PoolSurfaceKind::GeminiWebTasks, None);
        assert_eq!(
            browser_env.max_concurrent_inflight,
            crate::fabric::BROWSER_TOS_MAX_CONCURRENT
        );
        assert_eq!(
            browser_env.max_requests_per_minute,
            Some(crate::fabric::BROWSER_TOS_MAX_PER_MINUTE)
        );
        assert_eq!(browser_env.max_requests_per_hour, Some(12));
        assert_eq!(browser_env.max_requests_per_day, Some(60));
        assert_eq!(
            browser_env.min_launch_spacing_ms,
            crate::fabric::BROWSER_TOS_MIN_LAUNCH_SPACING_MS
        );
        assert_eq!(browser_inter_task_cooldown_secs_in(Some(&reg)), 45);

        // Hostile env overrides must never breach immutable ToS ceilings/floors.
        {
            let _h = ScopedEnvVar::set("AI_PERSONAS_BROWSER_HOURLY_CAP", "999");
            let _d = ScopedEnvVar::set("AI_PERSONAS_BROWSER_DAILY_CAP", "999");
            let _c = ScopedEnvVar::set("AI_PERSONAS_BROWSER_COOLDOWN_SECS", "5");
            let _m = ScopedEnvVar::set(
                "AI_PERSONAS_SURFACE_MAX_CONCURRENCY_GEMINI_WEB_TASKS",
                "8",
            );
            let clamped = reg.resolve_surface_safety_envelope(
                crate::fabric::PoolSurfaceKind::GeminiWebTasks,
                None,
            );
            assert_eq!(
                clamped.max_concurrent_inflight,
                crate::fabric::BROWSER_TOS_MAX_CONCURRENT
            );
            assert_eq!(
                clamped.max_requests_per_minute,
                Some(crate::fabric::BROWSER_TOS_MAX_PER_MINUTE)
            );
            assert_eq!(
                clamped.max_requests_per_hour,
                Some(crate::fabric::BROWSER_TOS_MAX_HOURLY_CAP)
            );
            assert_eq!(
                clamped.max_requests_per_day,
                Some(crate::fabric::BROWSER_TOS_MAX_DAILY_CAP)
            );
            assert_eq!(
                clamped.min_launch_spacing_ms,
                crate::fabric::BROWSER_TOS_MIN_LAUNCH_SPACING_MS
            );
        }

        // Exhaust hourly caps on both installed CLI ACP surfaces (events 2m ago -> hourly cap hit).
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("unix epoch")
            .as_millis() as i64;
        let seeded_ms = now_ms.saturating_sub(120_000);
        for (kind, slug) in [
            (crate::fabric::PoolSurfaceKind::Antigravity, "antigravity"),
            (crate::fabric::PoolSurfaceKind::GeminiCli, "gemini_cli"),
        ] {
            let hourly_limit = reg
                .resolve_surface_safety_envelope(kind, None)
                .max_requests_per_hour
                .expect("CLI ACP hourly limit");
            for _ in 0..hourly_limit {
                reg.db
                    .execute(
                        "INSERT INTO surface_usage_events(surface, pool_id, lane_kind, outcome, launched_unix_ms, detail)
                         VALUES(?1, NULL, 'workcell_acp', 'ok', ?2, 'seed-hourly-cap')",
                        params![slug, seeded_ms],
                    )
                    .expect("seed cli hourly usage");
            }
        }

        let installed = vec![
            make_installed_stdio_desc("antigravity", false),
            make_installed_stdio_desc("gemini_cli", false),
        ];
        let ts = now();

        // With CLI ACPs hourly-capped and Power Ultra browser live & idle, auto selects gemini_web_tasks.
        let picked = resolve_auto_workcell_surface_in(
            &store.db,
            "w_ultra_auto",
            ts,
            false,
            Some("task"),
            Some(&state_dir),
            &installed,
            Some(&reg),
        )
        .expect("auto surface must select Power Ultra browser when CLI ACPs are hourly-capped");
        assert_eq!(picked, "gemini_web_tasks");

        // Once Power Ultra's 12/hr browser cap is also exhausted, auto selection must refuse (ToS ceiling enforced).
        for i in 0..12i64 {
            reg.db
                .execute(
                    "INSERT INTO surface_usage_events(surface, pool_id, lane_kind, outcome, launched_unix_ms, detail)
                     VALUES('gemini_web_tasks', NULL, 'workcell_browser', 'ok', ?1, 'seed-browser-hourly')",
                    params![now_ms.saturating_sub(120_000 + i * 60_000)],
                )
                .expect("seed browser hourly usage");
        }
        let snap = reg
            .browser_budget_snapshot(crate::fabric::now_unix_secs())
            .expect("browser budget snapshot");
        assert_eq!(snap.hourly_used, 12);
        assert_eq!(snap.hourly_cap, 12);
        assert_eq!(snap.daily_cap, 60);
        assert_eq!(snap.min_spacing_secs, 45);

        let capped_err = resolve_auto_workcell_surface_in(
            &store.db,
            "w_ultra_auto",
            now(),
            false,
            Some("task"),
            Some(&state_dir),
            &installed,
            Some(&reg),
        );
        assert!(
            capped_err.is_err(),
            "auto selection must fail closed once Power Ultra 12/hr browser ceiling is exhausted: {capped_err:?}"
        );
    }

    #[test]
    fn answer_consultation_conn_inner_rejects_double_answer_and_expired_rows() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state_dir = tmp.path().join("state_cons_guard");
        std::fs::create_dir_all(&state_dir).expect("state_dir");
        let mut store = store::Store::create(&state_dir, |tx| {
            let snap_digest = store::put(tx, &json!({ "purpose": "work", "work": "w_cons_guard" }))?;
            let ts = now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_cg1', 'w_cons_guard', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                params![snap_digest, ts],
            )?;
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_ans_1', 'w_cons_guard', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                params![snap_digest, ts],
            )?;
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_ans_2', 'w_cons_guard', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                params![snap_digest, ts],
            )?;
            Ok(())
        })
        .expect("create store");

        let disp = store
            .transaction(|tx| {
                dispatch_task(
                    tx,
                    "w_cons_guard",
                    "maya",
                    "inv_cg1",
                    None,
                    &WorkcellDispatchInput {
                        surface: "antigravity".to_owned(),
                        title: Some("Consultation double-answer guard".to_owned()),
                        brief: "Check consultation single-answer atomicity".to_owned(),
                        expected_output: None,
                        lease_ttl_secs: Some(600),
                        confidential_workspace: false,
                        mode: Some("task".to_owned()),
                        model: None,
                        parent_task_id: None,
                    },
                )
            })
            .expect("dispatch_task");

        let (cid, _seq) = store
            .transaction(|tx| {
                open_consultation_with_auth(
                    tx,
                    &disp.task_id,
                    &disp.lease_token,
                    false,
                    "maya",
                    "Which serialization format?",
                    &[],
                )
            })
            .expect("open consultation");

        // First answer succeeds.
        let first = answer_consultation_conn_inner(
            &store.db,
            Some("w_cons_guard"),
            Some("maya"),
            &cid,
            "inv_ans_1",
            "Use canonical JSON.",
        )
        .expect("first answer must succeed");
        assert_eq!(first["status"], "answered");

        // Second answer must be rejected and must NOT overwrite the original reply.
        let second = answer_consultation_conn_inner(
            &store.db,
            Some("w_cons_guard"),
            Some("maya"),
            &cid,
            "inv_ans_2",
            "Overwritten reply",
        );
        assert!(second.is_err(), "second answer to already-answered consultation must fail");

        let (stored_inv, ans_digest): (Option<String>, Option<String>) = store
            .db
            .query_row(
                "SELECT answer_invocation, answer_digest FROM delegated_consultations WHERE consultation_id=?1",
                params![&cid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("query consultation");
        assert_eq!(stored_inv.as_deref(), Some("inv_ans_1"));
        let ans_obj = ans_digest
            .as_deref()
            .and_then(|d| load_json_object(&store.db, d))
            .expect("answer object");
        assert_eq!(ans_obj["reply"], "Use canonical JSON.");
    }

    #[test]
    fn non_terminal_guards_protect_model_and_provenance_and_artifact_ingestion_redacts_confines() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state_dir = tmp.path().join("state_art");
        let workdir = tmp.path().join("project_art");
        std::fs::create_dir_all(&state_dir).expect("state_dir");
        std::fs::create_dir_all(&workdir).expect("workdir");

        // Place a file inside working_directory containing a secret, and another in state_dir outside working_directory.
        let secret_key = "sk-proj-Ab9Cd8Ef7Gh6Ij5Kl4Mn3Op2Qr1St0UvWx";
        std::fs::write(
            workdir.join("report.md"),
            format!("# Report\nkey={secret_key}\n"),
        )
        .expect("write workdir report");
        std::fs::write(state_dir.join("state_only.txt"), "STATE_ROOT_ONLY_DATA\n")
            .expect("write state_dir file");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                state_dir.join("state_only.txt"),
                workdir.join("escape_symlink.txt"),
            )
            .expect("create escape symlink");
        }

        let workdir_str = workdir.to_string_lossy().into_owned();
        let mut store = store::Store::create(&state_dir, |tx| {
            store::write(
                tx,
                "config",
                "runtime",
                0,
                &json!({ "working_directory": workdir_str }),
                None,
            )?;
            let snap_digest = store::put(tx, &json!({ "purpose": "work", "work": "w_art" }))?;
            let ts = now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_art', 'w_art', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                params![snap_digest, ts],
            )?;
            Ok(())
        })
        .expect("create store");

        let disp = store
            .transaction(|tx| {
                dispatch_task(
                    tx,
                    "w_art",
                    "maya",
                    "inv_art",
                    None,
                    &WorkcellDispatchInput {
                        surface: "gemini_web_tasks".to_owned(),
                        title: Some("Artifact and terminal guard test".to_owned()),
                        brief: "Produce report.md".to_owned(),
                        expected_output: None,
                        lease_ttl_secs: Some(600),
                        confidential_workspace: false,
                        mode: Some("task".to_owned()),
                        model: None,
                        parent_task_id: None,
                    },
                )
            })
            .expect("dispatch_task");

        update_task_effective_model(&store.db, &disp.task_id, "gemini-3.1-pro", Some("Gemini 3.1 Pro"));
        update_task_execution_provenance(
            &store.db,
            &disp.task_id,
            Some("gemini_web_tasks"),
            Some("chrome_extension"),
            None,
        );

        let artifacts_in = vec![
            json!({ "path": "report.md" }),
            json!({ "path": state_dir.join("state_only.txt").to_string_lossy().into_owned() }),
            json!({ "path": "escape_symlink.txt" }),
        ];
        let receipt = store
            .transaction(|tx| {
                complete_task_via_mcp_with_auth(
                    tx,
                    &disp.task_id,
                    &disp.lease_token,
                    false,
                    "Finished report",
                    &artifacts_in,
                )
            })
            .expect("complete task with artifacts");

        let res_obj = load_json_object(&store.db, &receipt.result_digest).expect("result obj");
        let res_arts = res_obj["artifacts"].as_array().expect("artifacts array");
        assert_eq!(res_arts.len(), 3);
        let ingested_ref = res_arts[0]["content_reference"]
            .as_str()
            .expect("workdir report.md must be ingested");
        let digest = ingested_ref
            .strip_prefix("object:")
            .expect("object: prefix");
        let stored_bytes: Vec<u8> = store
            .db
            .query_row(
                "SELECT bytes FROM objects WHERE digest=?1",
                params![digest],
                |r| r.get(0),
            )
            .expect("read ingested artifact");
        let stored_text = String::from_utf8(stored_bytes).expect("utf8 artifact");
        assert!(
            !stored_text.contains(secret_key),
            "ingested artifact must redact secrets: {stored_text}"
        );
        assert!(
            res_arts[1].get("content_reference").is_none(),
            "file in state_dir outside working_directory must NOT be ingested"
        );
        assert!(
            res_arts[2].get("content_reference").is_none(),
            "symlink escaping working_directory must NOT be ingested"
        );

        // Terminal task must reject late updates to effective_model and execution_provenance.
        update_task_effective_model(&store.db, &disp.task_id, "stale-model", Some("Stale Model"));
        update_task_execution_provenance(
            &store.db,
            &disp.task_id,
            Some("stale_surface"),
            Some("stale_transport"),
            Some("late overwrite"),
        );
        let (eff_m, exec_s, exec_t): (Option<String>, Option<String>, Option<String>) = store
            .db
            .query_row(
                "SELECT effective_model, execution_surface, execution_transport
                 FROM delegated_tasks WHERE task_id=?1",
                params![&disp.task_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .expect("query terminal task");
        assert_eq!(eff_m.as_deref(), Some("gemini-3.1-pro"));
        assert_eq!(exec_s.as_deref(), Some("gemini_web_tasks"));
        assert_eq!(exec_t.as_deref(), Some("chrome_extension"));
    }

    #[test]
    fn cdp_liveness_helpers_enforce_loopback_only() {
        assert!(!is_http_cdp_json_version_alive("http://169.254.169.254:9222"));
        assert!(!is_http_cdp_json_version_alive("http://8.8.8.8:9222"));
        assert!(!is_http_cdp_json_version_alive("http://example.com:9222"));
        assert!(!is_http_cdp_json_version_alive("http://user:pass@127.0.0.1:9222"));
        assert!(!is_loopback_mcp_url_alive("ws://169.254.169.254:9222/devtools/browser/1"));
        assert!(!is_loopback_mcp_url_alive("https://8.8.8.8:443/mcp"));
    }

    #[test]
    fn acp_stream_state_renews_short_ttl_lease_and_claude_ndjson_handles_large_streams() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state_dir = tmp.path().join("state_stream_renew");
        std::fs::create_dir_all(&state_dir).expect("state_dir");
        let mut store = store::Store::create(&state_dir, |tx| {
            let snap_digest = store::put(tx, &json!({ "purpose": "work", "work": "w_renew" }))?;
            let ts = now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_rn', 'w_renew', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                params![snap_digest, ts],
            )?;
            Ok(())
        })
        .expect("create store");

        let disp = store
            .transaction(|tx| {
                dispatch_task(
                    tx,
                    "w_renew",
                    "maya",
                    "inv_rn",
                    None,
                    &WorkcellDispatchInput {
                        surface: "antigravity".to_owned(),
                        title: Some("Short lease streaming renewal".to_owned()),
                        brief: "Stream long workcell".to_owned(),
                        expected_output: None,
                        lease_ttl_secs: Some(60),
                        confidential_workspace: false,
                        mode: Some("task".to_owned()),
                        model: None,
                        parent_task_id: None,
                    },
                )
            })
            .expect("dispatch_task");

        let before_exp: i64 = store
            .db
            .query_row(
                "SELECT lease_expires_at FROM delegated_tasks WHERE task_id=?1",
                params![&disp.task_id],
                |r| r.get(0),
            )
            .expect("before exp");

        let mut stream = AcpStreamState::new();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let completed = std::sync::atomic::AtomicBool::new(false);
        stream.emit_chunk(
            &crate::protocol::acp::AcpPreviewChunk {
                is_thought: false,
                is_tool_status: false,
                text: "Streaming analysis chunk".to_owned(),
            },
            true,
            &cancel,
            &completed,
            &state_dir,
            &disp.task_id,
            "antigravity",
            (None, None),
            None,
        );

        let after_exp: i64 = store
            .db
            .query_row(
                "SELECT lease_expires_at FROM delegated_tasks WHERE task_id=?1",
                params![&disp.task_id],
                |r| r.get(0),
            )
            .expect("after exp");
        assert!(
            after_exp >= before_exp + 500,
            "AcpStreamState::emit_chunk must extend short-TTL lease (before={before_exp}, after={after_exp})"
        );

        // Incremental Claude NDJSON line ingestion handles >128 KiB streams without dropping trailing result.
        let mut report = crate::protocol::acp::ClaudeHeadlessReport::default();
        let pad = "x".repeat(4096);
        for _ in 0..40 {
            let chunk_val = json!({
                "type": "assistant",
                "message": { "model": "claude-sonnet-4-5", "content": [{ "type": "text", "text": pad }] }
            });
            ingest_claude_ndjson_line(&mut report, &chunk_val);
        }
        let trailing_result = json!({
            "type": "result",
            "is_error": true,
            "result": "trailing error beyond 128 KiB",
            "modelUsage": { "claude-opus-4-6": { "inputTokens": 100 } }
        });
        ingest_claude_ndjson_line(&mut report, &trailing_result);
        assert!(report.is_error);
        assert_eq!(
            report.final_result.as_deref(),
            Some("trailing error beyond 128 KiB")
        );
        assert_eq!(report.resolved_model.as_deref(), Some("claude-opus-4-6"));
    }

    #[test]
    fn watchdog_failover_cas_rejects_concurrent_failover_once_transport_claimed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state_dir = tmp.path().join("state_cas");
        std::fs::create_dir_all(&state_dir).expect("state_dir");
        let mut store = store::Store::create(&state_dir, |tx| {
            let snap_digest = store::put(tx, &json!({ "purpose": "work", "work": "w_cas" }))?;
            let ts = now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_cas', 'w_cas', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                params![snap_digest, ts],
            )?;
            Ok(())
        })
        .expect("create store");

        let disp = store
            .transaction(|tx| {
                dispatch_task(
                    tx,
                    "w_cas",
                    "maya",
                    "inv_cas",
                    None,
                    &WorkcellDispatchInput {
                        surface: "gemini_web_tasks".to_owned(),
                        title: Some("CAS failover guard".to_owned()),
                        brief: "Ensure single failover winner".to_owned(),
                        expected_output: None,
                        lease_ttl_secs: Some(600),
                        confidential_workspace: false,
                        mode: Some("task".to_owned()),
                        model: None,
                        parent_task_id: None,
                    },
                )
            })
            .expect("dispatch_task");

        // Simulate handle_browser_fail having already transitioned execution_transport to cli_acp_failover.
        store
            .db
            .execute(
                "UPDATE delegated_tasks
                 SET status='running', execution_surface='antigravity', execution_transport='cli_acp_failover'
                 WHERE task_id=?1",
                params![&disp.task_id],
            )
            .expect("mark already failed over");

        let desc = make_installed_stdio_desc("gemini_cli", false);
        let outcome = run_honest_cli_acp_failover_hop(
            &state_dir,
            &state_dir,
            &disp.task_id,
            "w_cas",
            "maya",
            "gemini_web_tasks",
            "task",
            "Ensure single failover winner",
            None,
            &disp.lease_token,
            "http://127.0.0.1:18090/mcp",
            &desc,
            "concurrent watchdog failover attempt",
            false,
            false,
            Some("chrome_extension"),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
        );
        assert!(
            matches!(outcome, AcpFailoverHopOutcome::CancelledOrAlreadyTerminal),
            "watchdog failover hop must bail out when execution_transport is already cli_acp_failover"
        );
        let exec_surf: Option<String> = store
            .db
            .query_row(
                "SELECT execution_surface FROM delegated_tasks WHERE task_id=?1",
                params![&disp.task_id],
                |r| r.get(0),
            )
            .expect("query execution_surface");
        assert_eq!(
            exec_surf.as_deref(),
            Some("antigravity"),
            "losing failover CAS must not overwrite winning execution_surface"
        );
    }

    #[test]
    fn owner_persona_stance_loads_from_store_and_formats_into_prompts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let contract = crate::persona_model::FeatureContract::standard();
        let contract_digest = contract.digest().expect("contract digest");
        let out_idx = |name: &str| {
            contract
                .outputs
                .iter()
                .position(|a| a.id == name)
                .unwrap_or_else(|| panic!("missing output axis {name}"))
        };
        let verif_row = out_idx("verification");
        let clarif_row = out_idx("clarification");
        let warmth_row = out_idx("warmth");
        let mut pkg = crate::persona_model::ModelPackage {
            version: 1,
            persona: "kai".to_owned(),
            contract: contract_digest,
            predecessor: None,
            hidden_units: 0,
            parameters: vec![
                crate::persona_model::Parameter {
                    tensor: crate::persona_model::Tensor::Bias,
                    row: verif_row,
                    column: 0,
                    value: 1.1,
                },
                crate::persona_model::Parameter {
                    tensor: crate::persona_model::Tensor::Bias,
                    row: clarif_row,
                    column: 0,
                    value: 0.9,
                },
                crate::persona_model::Parameter {
                    tensor: crate::persona_model::Tensor::Bias,
                    row: warmth_row,
                    column: 0,
                    value: -0.85,
                },
                crate::persona_model::Parameter {
                    tensor: crate::persona_model::Tensor::Direct,
                    row: clarif_row,
                    column: 0,
                    value: 0.7,
                },
                crate::persona_model::Parameter {
                    tensor: crate::persona_model::Tensor::Direct,
                    row: verif_row,
                    column: 0,
                    value: 0.5,
                },
            ],
            intent: "rigorous skeptic".to_owned(),
            evidence: Vec::new(),
        };
        pkg.canonicalize();
        let pkg_digest = pkg.digest().expect("pkg digest");

        let mut features = std::collections::BTreeMap::new();
        if let Some(in_axis) = contract.inputs.first() {
            features.insert(
                in_axis.id.clone(),
                crate::persona_model::FeatureValue {
                    value: Some(0.9),
                    evidence: vec!["work:w_stance@1".to_owned()],
                    interpretation: "high situational uncertainty".to_owned(),
                },
            );
        }
        let eval = pkg
            .evaluate(
                &contract,
                &crate::persona_model::Appraisal {
                    features,
                    reconsideration: None,
                },
            )
            .expect("evaluate contextual");

        let st = store::Store::create(dir.path(), |tx| {
            let stored_pkg_d = store::put(tx, &pkg)?;
            assert_eq!(stored_pkg_d, pkg_digest);
            let eval_d = store::put(tx, &eval)?;
            store::write(
                tx,
                "persona",
                "kai",
                0,
                &json!({
                    "id": "kai",
                    "label": "Kai Voss",
                    "seed": "rigorous",
                    "seed_author": "user",
                    "model": pkg_digest,
                    "epoch": 2,
                    "lifecycle": "active",
                }),
                None,
            )?;
            store::write(
                tx,
                "participation",
                "w_stance/kai",
                0,
                &json!({
                    "persona": "kai",
                    "work": "w_stance",
                    "accepted": true,
                    "declined": false,
                    "last_evaluation": format!("object:{eval_d}"),
                }),
                None,
            )?;
            Ok(())
        })
        .expect("create store");

        let snippet = load_owner_persona_stance_snippet(&st.db, "w_stance", "kai")
            .expect("load owner persona stance");
        assert!(snippet.contains("Kai Voss (epoch 2)"), "got: {snippet}");
        assert!(snippet.contains("dominant_poles:"), "got: {snippet}");
        assert!(snippet.contains("verification"), "got: {snippet}");
        assert!(snippet.contains("restrained_poles:"), "got: {snippet}");
        assert!(snippet.contains("warmth"), "got: {snippet}");
        assert!(snippet.contains("situational_shifts:"), "got: {snippet}");

        let acp_prompt = format_acp_execution_prompt_with_stance(
            "wc_12345678",
            "kai",
            "task",
            None,
            dir.path(),
            &[],
            "Verify parser invariants.",
            Some("reports/invariants.md"),
            Some(&snippet),
        );
        assert!(acp_prompt.contains("Owner Persona Stance (read-only):"));
        assert!(acp_prompt.contains("Kai Voss (epoch 2)"));

        let browser_prompt = crate::neural::web_handoff::format_browser_acp_bootstrap_prompt_with_stance(
            "wc_12345678",
            "kai",
            "gemini_web_tasks",
            "task",
            None,
            &[],
            "Verify parser invariants.",
            Some("reports/invariants.md"),
            Some(&snippet),
        );
        assert!(browser_prompt.contains("Owner Persona Stance (read-only):"));
        assert!(browser_prompt.contains("Kai Voss (epoch 2)"));
    }

    #[test]
    fn cancel_task_targets_owner_and_mcp_domain_failure_skips_homeostasis_friction() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut st = store::Store::create(dir.path(), |tx| {
            let ts = now();
            for (call_id, work) in [
                ("call-cancel-1", "w_cancel"),
                ("call-fail-domain", "w_fail"),
                ("call-fail-harness", "w_fail"),
            ] {
                let snap_digest = store::put(tx, &json!({ "purpose": "work", "work": work }))?;
                tx.execute(
                    "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                     VALUES(?1, ?2, 'maya', 'accepted', ?3, NULL, NULL, ?4, ?4)",
                    params![call_id, work, snap_digest, ts],
                )?;
            }
            Ok(())
        })
        .expect("create store");

        // 1. Cancelled task emits `delegated_task_cancelled` targeted at owning persona (`maya`),
        // not `"workcell:<task_id>"`.
        let disp_cancel = st
            .transaction(|tx| {
                dispatch_task(
                    tx,
                    "w_cancel",
                    "maya",
                    "call-cancel-1",
                    None,
                    &WorkcellDispatchInput {
                        surface: "browser_envelope".to_owned(),
                        title: Some("Cancel target check".to_owned()),
                        brief: "Check cancel visibility".to_owned(),
                        expected_output: None,
                        lease_ttl_secs: None,
                        confidential_workspace: false,
                        mode: None,
                        model: None,
                        parent_task_id: None,
                    },
                )
            })
            .expect("dispatch cancel task");
        cancel_task_conn(
            &st.db,
            "w_cancel",
            "user",
            &WorkcellCancelInput {
                task_id: disp_cancel.task_id.clone(),
                reason: "operator cancelled".to_owned(),
            },
        )
        .expect("cancel task");
        let cancel_target: String = st
            .db
            .query_row(
                "SELECT target FROM events WHERE work='w_cancel' AND kind='delegated_task_cancelled' ORDER BY seq DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .expect("cancel event target");
        assert_eq!(cancel_target, "maya");

        // 2. Normal MCP-reported domain failure does NOT emit `homeostasis.friction`,
        // whereas internal harness failure (`fail_task_internal`) DOES emit `homeostasis.friction`.
        let disp_domain = st
            .transaction(|tx| {
                dispatch_task(
                    tx,
                    "w_fail",
                    "maya",
                    "call-fail-domain",
                    None,
                    &WorkcellDispatchInput {
                        surface: "browser_envelope".to_owned(),
                        title: Some("Domain fail".to_owned()),
                        brief: "Run suite".to_owned(),
                        expected_output: None,
                        lease_ttl_secs: None,
                        confidential_workspace: false,
                        mode: None,
                        model: None,
                        parent_task_id: None,
                    },
                )
            })
            .expect("dispatch domain task");
        st.transaction(|tx| {
            fail_task_via_mcp_with_auth(
                tx,
                &disp_domain.task_id,
                &disp_domain.lease_token,
                false,
                "Project unit tests failed on assertion mismatch in parser.rs",
            )
        })
        .expect("domain fail via mcp");
        let friction_after_domain: i64 = st
            .db
            .query_row(
                "SELECT COUNT(*) FROM events WHERE kind='homeostasis.friction'",
                [],
                |r| r.get(0),
            )
            .expect("count friction after domain fail");
        assert_eq!(
            friction_after_domain, 0,
            "normal MCP domain failure must not record homeostasis.friction"
        );

        let disp_harness = st
            .transaction(|tx| {
                dispatch_task(
                    tx,
                    "w_fail",
                    "maya",
                    "call-fail-harness",
                    None,
                    &WorkcellDispatchInput {
                        surface: "browser_envelope".to_owned(),
                        title: Some("Harness fail".to_owned()),
                        brief: "Run suite".to_owned(),
                        expected_output: None,
                        lease_ttl_secs: None,
                        confidential_workspace: false,
                        mode: None,
                        model: None,
                        parent_task_id: None,
                    },
                )
            })
            .expect("dispatch harness task");
        st.transaction(|tx| {
            fail_task_internal(tx, &disp_harness.task_id, "ACP workcell error: bridge process exited")
        })
        .expect("harness fail internal");
        let friction_after_harness: i64 = st
            .db
            .query_row(
                "SELECT COUNT(*) FROM events WHERE kind='homeostasis.friction'",
                [],
                |r| r.get(0),
            )
            .expect("count friction after harness fail");
        assert_eq!(
            friction_after_harness, 1,
            "internal harness workcell failure must record homeostasis.friction"
        );
    }

    #[test]
    fn gemini_web_agent_refuses_silent_downgrade_to_cli_acp() {
        let _env_guard = test_env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let fabric_db = tmp.path().join("fabric.sqlite");
        let _fabric_iso = ScopedEnvVar::set(
            "AI_PERSONAS_FABRIC_DB",
            &fabric_db.to_string_lossy(),
        );

        // 1. Predicate blocks `gemini_web_agent` / `gemini_agent` and Gemini browser `mode == "agent"`,
        //    while preserving CLI ACP failover eligibility for tasks/chat/notebook modes.
        assert!(forbids_cli_acp_failover("gemini_web_agent", Some("agent")));
        assert!(forbids_cli_acp_failover("gemini_web_agent", None));
        assert!(forbids_cli_acp_failover("gemini_agent", None));
        assert!(forbids_cli_acp_failover("gemini_web_tasks", Some("agent")));
        assert!(!forbids_cli_acp_failover("gemini_web_tasks", Some("task")));
        assert!(!forbids_cli_acp_failover("gemini_web_chat", Some("chat")));
        assert!(!forbids_cli_acp_failover("gemini_web_notebook", Some("notebook")));
        assert!(!forbids_cli_acp_failover("claude", Some("agent")));

        // 2. Public failover selector returns None whenever `gemini_web_agent` is the excluded source.
        assert!(
            select_fallback_acp_surface(&["gemini_web_agent"], crate::fabric::now_unix_secs())
                .is_none(),
            "select_fallback_acp_surface must refuse CLI ACP failover for gemini_web_agent"
        );

        let state_dir = tmp.path().join("state_no_downgrade");
        std::fs::create_dir_all(&state_dir).expect("state_dir");
        let mut store = store::Store::create(&state_dir, |tx| {
            let snap_digest = store::put(tx, &json!({ "purpose": "work", "work": "w_agent" }))?;
            let ts = now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_agent', 'w_agent', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                params![snap_digest, ts],
            )?;
            Ok(())
        })
        .expect("create store");

        let disp = store
            .transaction(|tx| {
                dispatch_task(
                    tx,
                    "w_agent",
                    "maya",
                    "inv_agent",
                    None,
                    &WorkcellDispatchInput {
                        surface: "gemini_web_agent".to_owned(),
                        title: Some("Interactive forum check".to_owned()),
                        brief: "Visit forum thread in live browser".to_owned(),
                        expected_output: None,
                        lease_ttl_secs: Some(600),
                        confidential_workspace: false,
                        mode: Some("agent".to_owned()),
                        model: None,
                        parent_task_id: None,
                    },
                )
            })
            .expect("dispatch gemini_web_agent");

        let fallback_desc = make_installed_stdio_desc("antigravity", false);

        // 3. `spawn_browser_cli_acp_failover` rejects `gemini_web_agent` with actionable guidance.
        let spawn_err = spawn_browser_cli_acp_failover(BrowserFailoverSpec {
            workspace_root: state_dir.clone(),
            working_directory: state_dir.clone(),
            task_id: disp.task_id.clone(),
            work: "w_agent".to_owned(),
            actor: "maya".to_owned(),
            requested_surface: "gemini_web_agent".to_owned(),
            mode: "agent".to_owned(),
            brief: "Visit forum thread in live browser".to_owned(),
            expected_output: None,
            lease_token: disp.lease_token.clone(),
            mcp_url: "http://127.0.0.1:18090/mcp".to_owned(),
            fallback_desc: fallback_desc.clone(),
            reason: "Chrome extension disconnected".to_owned(),
            already_claimed_in_db: false,
        })
        .expect_err("spawn_browser_cli_acp_failover must reject gemini_web_agent");
        assert!(spawn_err.contains("gemini_web_agent"), "got: {spawn_err}");
        assert!(
            spawn_err.contains("cannot silently downgrade"),
            "got: {spawn_err}"
        );
        assert!(spawn_err.contains("web.browse"), "got: {spawn_err}");
        assert!(spawn_err.contains("command.local"), "got: {spawn_err}");
        assert!(spawn_err.contains("human.request"), "got: {spawn_err}");

        // 4. `run_honest_cli_acp_failover` fails the task honestly without setting `cli_acp_failover`.
        run_honest_cli_acp_failover(
            &state_dir,
            &state_dir,
            &disp.task_id,
            "w_agent",
            "maya",
            "gemini_web_agent",
            "agent",
            "Visit forum thread in live browser",
            None,
            &disp.lease_token,
            "http://127.0.0.1:18090/mcp",
            &fallback_desc,
            "Chrome browser unclaimed after 45s",
            true,
            false,
            Some("chrome_extension"),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
        );

        let (status, exec_transport, result_digest): (String, Option<String>, Option<String>) = store
            .db
            .query_row(
                "SELECT status, execution_transport, result_digest FROM delegated_tasks WHERE task_id=?1",
                params![&disp.task_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .expect("query failed task row");
        assert_eq!(status, "failed");
        assert_ne!(
            exec_transport.as_deref(),
            Some("cli_acp_failover"),
            "gemini_web_agent must never transition to cli_acp_failover"
        );
        let digest = result_digest.expect("failed task must store result_digest");
        let payload: Value = store::object(&store.db, &digest).expect("read failure payload");
        let summary = payload["summary"].as_str().unwrap_or("");
        assert!(
            summary.contains("cannot silently downgrade") && summary.contains("human.request"),
            "failure summary should explain no-downgrade policy and next steps: {summary}"
        );
    }
}
