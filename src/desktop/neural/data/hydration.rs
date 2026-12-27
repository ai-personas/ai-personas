use super::{
    assets::{
        load_active_calls, load_active_effects, load_assets_delivery_only, load_assets_full,
        load_candidates_and_assessments, load_characters_and_recovery, load_decisions_all_unknown,
        load_decisions_chunk, load_decisions_live, load_evaluations, load_event_seeds,
        load_events_after, load_events_before, load_events_newest,
    },
    read_fast_json,
    status::{enrich_status, fast_status, load_status_cached},
    BackfillPhase, BackfillPriority, DelegatedTaskSummary, HydrationState, Monitor, ReadTxGuard,
    Refresh, Snapshot, SnapshotCache,
};
use ai_personas::neural::{self, store};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

const INITIAL_EVENT_WINDOW: i64 = 300;
const BACKFILL_EVENT_CHUNK: i64 = 2500;
const BACKFILL_DECISION_CHUNK: i64 = 1200;
const MAX_RECENT_INACTIVE_DELEGATED_TASKS: i64 = 24;
const PERIODIC_ACTIVE_DB_SHRINK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(120);

thread_local! {
    static LAST_DB_SHRINK: std::cell::Cell<Option<std::time::Instant>> =
        const { std::cell::Cell::new(None) };
}

fn clean_opt_str(raw: Option<String>) -> Option<String> {
    raw.and_then(|s| {
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

fn table_exists(db: &Connection, name: &str) -> bool {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |r| r.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

fn load_delegated_tasks_db(db: &Connection) -> Vec<DelegatedTaskSummary> {
    if !table_exists(db, "delegated_tasks") {
        return Vec::new();
    }
    let has_model_cols = store::Store::delegated_tasks_has_model_columns(db);
    let has_exec_cols = store::Store::delegated_tasks_has_execution_columns(db);
    let (active_sql, recent_sql) = match (has_model_cols, has_exec_cols) {
        (true, true) => (
            "SELECT task_id, work, actor, surface, status, brief_digest, result_digest,
                    lease_expires_at, created, updated, effective_model, effective_model_name,
                    execution_surface, execution_transport, failover_reason
             FROM delegated_tasks
             WHERE status IN ('queued', 'running', 'waiting_consultation')
             ORDER BY updated DESC, task_id ASC",
            "SELECT task_id, work, actor, surface, status, brief_digest, result_digest,
                    lease_expires_at, created, updated, effective_model, effective_model_name,
                    execution_surface, execution_transport, failover_reason
             FROM delegated_tasks
             WHERE status NOT IN ('queued', 'running', 'waiting_consultation')
             ORDER BY updated DESC, task_id ASC
             LIMIT ?1",
        ),
        (true, false) => (
            "SELECT task_id, work, actor, surface, status, brief_digest, result_digest,
                    lease_expires_at, created, updated, effective_model, effective_model_name,
                    NULL, NULL, NULL
             FROM delegated_tasks
             WHERE status IN ('queued', 'running', 'waiting_consultation')
             ORDER BY updated DESC, task_id ASC",
            "SELECT task_id, work, actor, surface, status, brief_digest, result_digest,
                    lease_expires_at, created, updated, effective_model, effective_model_name,
                    NULL, NULL, NULL
             FROM delegated_tasks
             WHERE status NOT IN ('queued', 'running', 'waiting_consultation')
             ORDER BY updated DESC, task_id ASC
             LIMIT ?1",
        ),
        (false, true) => (
            "SELECT task_id, work, actor, surface, status, brief_digest, result_digest,
                    lease_expires_at, created, updated, NULL, NULL,
                    execution_surface, execution_transport, failover_reason
             FROM delegated_tasks
             WHERE status IN ('queued', 'running', 'waiting_consultation')
             ORDER BY updated DESC, task_id ASC",
            "SELECT task_id, work, actor, surface, status, brief_digest, result_digest,
                    lease_expires_at, created, updated, NULL, NULL,
                    execution_surface, execution_transport, failover_reason
             FROM delegated_tasks
             WHERE status NOT IN ('queued', 'running', 'waiting_consultation')
             ORDER BY updated DESC, task_id ASC
             LIMIT ?1",
        ),
        (false, false) => (
            "SELECT task_id, work, actor, surface, status, brief_digest, result_digest,
                    lease_expires_at, created, updated, NULL, NULL,
                    NULL, NULL, NULL
             FROM delegated_tasks
             WHERE status IN ('queued', 'running', 'waiting_consultation')
             ORDER BY updated DESC, task_id ASC",
            "SELECT task_id, work, actor, surface, status, brief_digest, result_digest,
                    lease_expires_at, created, updated, NULL, NULL,
                    NULL, NULL, NULL
             FROM delegated_tasks
             WHERE status NOT IN ('queued', 'running', 'waiting_consultation')
             ORDER BY updated DESC, task_id ASC
             LIMIT ?1",
        ),
    };

    type RawRow = (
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
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );

    let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<RawRow> {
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
        ))
    };

    let mut raw_rows: Vec<RawRow> = Vec::new();
    if let Ok(mut stmt) = db.prepare_cached(active_sql) {
        if let Ok(rows) = stmt.query_map([], map_row) {
            raw_rows.extend(rows.flatten());
        }
    }
    if let Ok(mut stmt) = db.prepare_cached(recent_sql) {
        if let Ok(rows) = stmt.query_map([MAX_RECENT_INACTIVE_DELEGATED_TASKS], map_row) {
            raw_rows.extend(rows.flatten());
        }
    }

    let mut tasks = Vec::with_capacity(raw_rows.len());
    for (
        task_id,
        work,
        actor,
        surface,
        status,
        brief_digest,
        result_digest,
        lease_expires_at,
        created,
        updated,
        col_model,
        col_model_name,
        col_exec_surface,
        col_exec_transport,
        col_failover_reason,
    ) in raw_rows
    {
        let brief_obj = read_fast_json(db, &brief_digest).ok();
        let requested_model = brief_obj
            .as_ref()
            .and_then(|v| v.get("model").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let brief_title = brief_obj
            .as_ref()
            .and_then(|v| v.get("title").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let res_obj = result_digest
            .as_deref()
            .and_then(|d| read_fast_json(db, d).ok());
        let effective_model = clean_opt_str(col_model).or_else(|| {
            res_obj
                .as_ref()
                .and_then(|v| v.get("effective_model").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
        let effective_model_name = clean_opt_str(col_model_name).or_else(|| {
            res_obj
                .as_ref()
                .and_then(|v| v.get("effective_model_name").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
        let execution_surface = clean_opt_str(col_exec_surface).or_else(|| {
            res_obj
                .as_ref()
                .and_then(|v| v.get("execution_surface").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
        let execution_transport = clean_opt_str(col_exec_transport).or_else(|| {
            res_obj
                .as_ref()
                .and_then(|v| v.get("execution_transport").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
        let failover_reason = clean_opt_str(col_failover_reason).or_else(|| {
            res_obj
                .as_ref()
                .and_then(|v| v.get("failover_reason").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });

        tasks.push(DelegatedTaskSummary {
            task_id,
            work,
            actor,
            surface,
            execution_surface,
            execution_transport,
            failover_reason,
            status,
            requested_model,
            effective_model,
            effective_model_name,
            brief_title,
            lease_expires_at,
            created,
            updated,
        });
    }
    tasks
}

fn merge_live_workcells(root: &Path, tasks: &mut [DelegatedTaskSummary]) {
    for task in tasks {
        if !task.is_active()
            && task.effective_model.is_some()
            && task.effective_model_name.is_some()
            && task.execution_surface.is_some()
            && task.execution_transport.is_some()
        {
            continue;
        }
        let Some(live_wc) = neural::live::read_workcell(root, &task.task_id) else {
            continue;
        };
        let live_newer = live_wc.observed_at >= task.updated;
        if let Some(m) = live_wc
            .workcell_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if task.effective_model.is_none() || live_newer {
                task.effective_model = Some(m.to_owned());
            }
        }
        if let Some(name) = live_wc
            .workcell_model_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if task.effective_model_name.is_none() || live_newer {
                task.effective_model_name = Some(name.to_owned());
            }
        }
        if let Some(es) = live_wc
            .workcell_execution_surface
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if task.execution_surface.is_none() || live_newer {
                task.execution_surface = Some(es.to_owned());
            }
        }
        if let Some(et) = live_wc
            .workcell_execution_transport
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if task.execution_transport.is_none() || live_newer {
                task.execution_transport = Some(et.to_owned());
            }
        }
        if let Some(fr) = live_wc
            .workcell_failover_reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if task.failover_reason.is_none() || live_newer {
                task.failover_reason = Some(fr.to_owned());
            }
        }
    }
}

fn workcell_stream_path(root: &Path, task_id: &str) -> std::path::PathBuf {
    root.join(format!(
        ".stream-wc-{}",
        ai_personas::store::sha256_bytes(task_id.as_bytes())
    ))
}

fn clone_workcell_progress(p: &neural::live::Progress) -> neural::live::Progress {
    let mut out = neural::live::Progress::default();
    out.stream_bytes = p.stream_bytes;
    out.observed_at = p.observed_at;
    out.reply_draft = p.reply_draft.clone();
    out.live_preview = p.live_preview.clone();
    out.live_reasoning = p.live_reasoning.clone();
    out.live_peer_target = p.live_peer_target.clone();
    out.live_peer_text = p.live_peer_text.clone();
    out.live_kind = p.live_kind;
    out.workcell_model = p.workcell_model.clone();
    out.workcell_model_name = p.workcell_model_name.clone();
    out.workcell_execution_surface = p.workcell_execution_surface.clone();
    out.workcell_execution_transport = p.workcell_execution_transport.clone();
    out.workcell_failover_reason = p.workcell_failover_reason.clone();
    out
}

fn read_workcell_cached<'a>(
    cache: &'a mut HashMap<
        String,
        (
            Option<std::time::SystemTime>,
            u64,
            Option<neural::live::Progress>,
        ),
    >,
    root: &Path,
    task_id: &str,
) -> Option<&'a neural::live::Progress> {
    let path = workcell_stream_path(root, task_id);
    let Ok(meta) = std::fs::metadata(&path) else {
        cache.remove(task_id);
        return None;
    };
    let mtime = meta.modified().ok();
    let len = meta.len();
    let hit = cache
        .get(task_id)
        .is_some_and(|(cm, cl, _)| mtime.is_some() && *cm == mtime && *cl == len);
    if !hit {
        let fresh = neural::live::read_workcell(root, task_id);
        cache.insert(task_id.to_owned(), (mtime, len, fresh));
    }
    cache.get(task_id).and_then(|(_, _, p)| p.as_ref())
}

struct ToolchainInFlightGuard(Arc<AtomicBool>);

impl Drop for ToolchainInFlightGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Monitor {
    fn reset_workspace_state(&mut self, root: &Path) {
        self.root = root.to_path_buf();
        self.connection = None;
        self.version = None;
        self.appraisal_deadline = None;
        self.cache = SnapshotCache::default();
        self.phase = BackfillPhase::InitialFast;
        self.priority = None;
        self.hydration = HydrationState::default();
        self.total_events = 0;
        self.loaded_events = 0;
        self.backfill_before_seq = 0;
        self.decisions_before_rowid = None;
        self.decision_live_after_updated = 0;
        self.decision_live_after_rowid = 0;
        self.live_preemptions = 0;
        self.last_cursor = 0;
        self.last_active.clear();
        self.last_uncertain_calls.clear();
        self.last_active_effects.clear();
        self.last_delegated_tasks.clear();
        self.working_directory.clear();
        self.last_toolchain_scan = None;
        self.last_toolchain = None;
        self.toolchain_dirty = false;
        self.workcell_stream_cache.clear();
        self.workcell_byte_progress.clear();
        self.idle_since = None;
        self.memory_shrunk_while_idle = false;
        LAST_DB_SHRINK.with(|cell| cell.set(None));
    }

    pub fn refresh(&mut self, root: &Path, after: i64, known: &BTreeSet<String>, active: &[Value]) -> neural::Result<Refresh> {
        if self.root.as_os_str().is_empty() {
            self.root = root.to_path_buf();
        } else if self.root != root {
            self.reset_workspace_state(root);
        }
        if self.connection.is_none() {
            let db = Connection::open_with_flags(root.join("neural.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            db.busy_timeout(std::time::Duration::from_secs(5))?;
            let _ = db.execute_batch(
                "PRAGMA trusted_schema = OFF;
                 PRAGMA query_only = ON;
                 PRAGMA temp_store = MEMORY;
                 PRAGMA cache_size = -4096;
                 PRAGMA mmap_size = 0;",
            );
            let format: String = db.query_row(
                "SELECT value FROM metadata WHERE key='format'",
                [],
                |row| row.get(0),
            )?;
            if format != "neural-runtime-v3" {
                return Err(neural::failure("Unsupported workspace format"));
            }
            self.connection = Some(db);
        }
        let version = match self
            .connection
            .as_ref()
            .unwrap()
            .query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
        {
            Ok(v) => v,
            Err(err) => {
                self.connection = None;
                return Err(err.into());
            }
        };
        let version_changed = self.version != Some(version);
        let deadline_reached = self.appraisal_deadline.is_some_and(|time| neural::now() >= time);
        let mut dir_changed = false;
        let snapshot = match self.phase {
            BackfillPhase::InitialFast if after == 0 => {
                let db = self.connection.as_ref().unwrap();
                let outcome = match phase0_initial_fast(db, root, &mut self.cache) {
                    Ok(outcome) => outcome,
                    Err(err) => {
                        self.connection = None;
                        return Err(err);
                    }
                };
                self.total_events = outcome.total_events;
                self.loaded_events = outcome.loaded_events;
                self.backfill_before_seq = outcome.backfill_before_seq;
                self.decisions_before_rowid = None;
                self.decision_live_after_updated = outcome.decision_live_after_updated;
                self.decision_live_after_rowid = outcome.decision_live_after_rowid;
                self.hydration = outcome.snapshot.hydration.clone();
                self.phase = BackfillPhase::HeavyMetadata;
                self.live_preemptions = 0;
                self.appraisal_deadline =
                    next_appraisal_deadline(&outcome.snapshot.appraisal_provenance);
                self.version = Some(version);
                self.last_cursor = outcome.snapshot.cursor;
                self.last_active = outcome.snapshot.active.clone();
                self.last_uncertain_calls = outcome.snapshot.uncertain_calls.clone();
                self.last_active_effects = outcome.snapshot.active_effects.clone();
                self.last_delegated_tasks = outcome.snapshot.delegated_tasks.clone();
                if self.working_directory != outcome.snapshot.directory {
                    self.working_directory = outcome.snapshot.directory.clone();
                    dir_changed = true;
                }
                Some(outcome.snapshot)
            }
            BackfillPhase::InitialFast => {
                let db = self.connection.as_ref().unwrap();
                let outcome = match steady_state_snapshot(
                    db,
                    root,
                    after,
                    known,
                    &mut self.cache,
                    DecisionScanMode::AllUnknown,
                    &HydrationState::complete(),
                    0,
                    0,
                    0,
                    None,
                    None,
                    false,
                ) {
                    Ok(outcome) => outcome,
                    Err(err) => {
                        self.connection = None;
                        return Err(err);
                    }
                };
                self.decision_live_after_updated = outcome.decision_live_after_updated;
                self.decision_live_after_rowid = outcome.decision_live_after_rowid;
                self.total_events = outcome.total_events;
                self.loaded_events = outcome.loaded_events;
                self.backfill_before_seq = outcome.backfill_before_seq;
                self.hydration = outcome.snapshot.hydration.clone();
                self.phase = BackfillPhase::Complete;
                self.priority = None;
                self.live_preemptions = 0;
                self.appraisal_deadline =
                    next_appraisal_deadline(&outcome.snapshot.appraisal_provenance);
                self.version = Some(version);
                self.last_cursor = outcome.snapshot.cursor;
                self.last_active = outcome.snapshot.active.clone();
                self.last_uncertain_calls = outcome.snapshot.uncertain_calls.clone();
                self.last_active_effects = outcome.snapshot.active_effects.clone();
                self.last_delegated_tasks = outcome.snapshot.delegated_tasks.clone();
                if self.working_directory != outcome.snapshot.directory {
                    self.working_directory = outcome.snapshot.directory.clone();
                    dir_changed = true;
                }
                Some(outcome.snapshot)
            }
            BackfillPhase::HeavyMetadata => {
                let db = self.connection.as_ref().unwrap();
                let outcome = match phase1_heavy_metadata(
                    db,
                    root,
                    after,
                    known,
                    version_changed,
                    self.decision_live_after_updated,
                    self.decision_live_after_rowid,
                    &self.hydration,
                    self.loaded_events,
                    self.total_events,
                    self.backfill_before_seq,
                    &mut self.cache,
                ) {
                    Ok(outcome) => outcome,
                    Err(err) => {
                        self.connection = None;
                        return Err(err);
                    }
                };
                self.decision_live_after_updated = outcome.decision_live_after_updated;
                self.decision_live_after_rowid = outcome.decision_live_after_rowid;
                self.loaded_events = outcome.loaded_events;
                self.total_events = outcome.total_events;
                self.backfill_before_seq = outcome.backfill_before_seq;
                self.hydration = outcome.snapshot.hydration.clone();
                if matches!(
                    self.priority,
                    Some(BackfillPriority::Assets | BackfillPriority::FullStatus)
                ) {
                    self.priority = None;
                }
                self.phase = if self.hydration.is_complete() {
                    self.priority = None;
                    BackfillPhase::Complete
                } else {
                    BackfillPhase::EventsAndDecisions
                };
                self.live_preemptions = 0;
                self.appraisal_deadline =
                    next_appraisal_deadline(&outcome.snapshot.appraisal_provenance);
                self.version = Some(version);
                self.last_cursor = outcome.snapshot.cursor;
                self.last_active = outcome.snapshot.active.clone();
                self.last_uncertain_calls = outcome.snapshot.uncertain_calls.clone();
                self.last_active_effects = outcome.snapshot.active_effects.clone();
                self.last_delegated_tasks = outcome.snapshot.delegated_tasks.clone();
                if self.working_directory != outcome.snapshot.directory {
                    self.working_directory = outcome.snapshot.directory.clone();
                    dir_changed = true;
                }
                Some(outcome.snapshot)
            }
            BackfillPhase::EventsAndDecisions => {
                if self.hydration.is_complete() {
                    self.phase = BackfillPhase::Complete;
                    self.priority = None;
                    if !version_changed && !deadline_reached {
                        None
                    } else {
                        let db = self.connection.as_ref().unwrap();
                        let outcome = match steady_state_snapshot(
                            db,
                            root,
                            after,
                            known,
                            &mut self.cache,
                            DecisionScanMode::Incremental {
                                after_updated: self.decision_live_after_updated,
                                after_rowid: self.decision_live_after_rowid,
                            },
                            &self.hydration,
                            self.loaded_events,
                            self.total_events,
                            self.backfill_before_seq,
                            self.decisions_before_rowid,
                            self.priority,
                            false,
                        ) {
                            Ok(outcome) => outcome,
                            Err(err) => {
                                self.connection = None;
                                return Err(err);
                            }
                        };
                        self.decision_live_after_updated = outcome.decision_live_after_updated;
                        self.decision_live_after_rowid = outcome.decision_live_after_rowid;
                        self.loaded_events = outcome.loaded_events;
                        self.total_events = outcome.total_events;
                        self.backfill_before_seq = outcome.backfill_before_seq;
                        self.hydration = outcome.snapshot.hydration.clone();
                        self.appraisal_deadline =
                            next_appraisal_deadline(&outcome.snapshot.appraisal_provenance);
                        self.version = Some(version);
                        self.last_cursor = outcome.snapshot.cursor;
                        self.last_active = outcome.snapshot.active.clone();
                        self.last_uncertain_calls = outcome.snapshot.uncertain_calls.clone();
                        self.last_active_effects = outcome.snapshot.active_effects.clone();
                        self.last_delegated_tasks = outcome.snapshot.delegated_tasks.clone();
                        if self.working_directory != outcome.snapshot.directory {
                            self.working_directory = outcome.snapshot.directory.clone();
                            dir_changed = true;
                        }
                        Some(outcome.snapshot)
                    }
                } else if version_changed || deadline_reached {
                    let also_backfill = self.live_preemptions >= 4;
                    let db = self.connection.as_ref().unwrap();
                    let outcome = match steady_state_snapshot(
                        db,
                        root,
                        after,
                        known,
                        &mut self.cache,
                        DecisionScanMode::Incremental {
                            after_updated: self.decision_live_after_updated,
                            after_rowid: self.decision_live_after_rowid,
                        },
                        &self.hydration,
                        self.loaded_events,
                        self.total_events,
                        self.backfill_before_seq,
                        self.decisions_before_rowid,
                        self.priority,
                        also_backfill,
                    ) {
                        Ok(outcome) => outcome,
                        Err(err) => {
                            self.connection = None;
                            return Err(err);
                        }
                    };
                    self.decision_live_after_updated = outcome.decision_live_after_updated;
                    self.decision_live_after_rowid = outcome.decision_live_after_rowid;
                    self.loaded_events = outcome.loaded_events;
                    self.total_events = outcome.total_events;
                    self.backfill_before_seq = outcome.backfill_before_seq;
                    self.decisions_before_rowid = outcome.decisions_before_rowid;
                    self.hydration = outcome.snapshot.hydration.clone();
                    if outcome.clear_priority {
                        self.priority = None;
                    }
                    if also_backfill {
                        self.live_preemptions = 0;
                    } else {
                        self.live_preemptions = self.live_preemptions.saturating_add(1);
                    }
                    if self.hydration.is_complete() {
                        self.phase = BackfillPhase::Complete;
                        self.priority = None;
                    }
                    self.appraisal_deadline =
                        next_appraisal_deadline(&outcome.snapshot.appraisal_provenance);
                    self.version = Some(version);
                    self.last_cursor = outcome.snapshot.cursor;
                    self.last_active = outcome.snapshot.active.clone();
                    self.last_uncertain_calls = outcome.snapshot.uncertain_calls.clone();
                    self.last_active_effects = outcome.snapshot.active_effects.clone();
                    self.last_delegated_tasks = outcome.snapshot.delegated_tasks.clone();
                    if self.working_directory != outcome.snapshot.directory {
                        self.working_directory = outcome.snapshot.directory.clone();
                        dir_changed = true;
                    }
                    Some(outcome.snapshot)
                } else {
                    self.live_preemptions = 0;
                    let db = self.connection.as_ref().unwrap();
                    let outcome = match phase2_backfill_chunk(
                        db,
                        known,
                        &self.hydration,
                        self.loaded_events,
                        self.total_events,
                        self.backfill_before_seq,
                        self.decisions_before_rowid,
                        self.priority,
                        self.last_cursor,
                        &self.cache,
                        &self.last_active,
                        &self.last_uncertain_calls,
                        &self.last_active_effects,
                        &self.last_delegated_tasks,
                        &self.working_directory,
                    ) {
                        Ok(outcome) => outcome,
                        Err(err) => {
                            self.connection = None;
                            return Err(err);
                        }
                    };
                    self.loaded_events = outcome.loaded_events;
                    self.total_events = outcome.total_events;
                    self.backfill_before_seq = outcome.backfill_before_seq;
                    self.decisions_before_rowid = outcome.decisions_before_rowid;
                    self.hydration = outcome.snapshot.hydration.clone();
                    if outcome.clear_priority {
                        self.priority = None;
                    }
                    if self.hydration.is_complete() {
                        self.phase = BackfillPhase::Complete;
                        self.priority = None;
                    }
                    Some(outcome.snapshot)
                }
            }
            BackfillPhase::Complete => {
                if !version_changed && !deadline_reached {
                    None
                } else {
                    let db = self.connection.as_ref().unwrap();
                    let outcome = match steady_state_snapshot(
                        db,
                        root,
                        after,
                        known,
                        &mut self.cache,
                        DecisionScanMode::Incremental {
                            after_updated: self.decision_live_after_updated,
                            after_rowid: self.decision_live_after_rowid,
                        },
                        &self.hydration,
                        self.loaded_events,
                        self.total_events,
                        self.backfill_before_seq,
                        self.decisions_before_rowid,
                        None,
                        false,
                    ) {
                        Ok(outcome) => outcome,
                        Err(err) => {
                            self.connection = None;
                            return Err(err);
                        }
                    };
                    self.decision_live_after_updated = outcome.decision_live_after_updated;
                    self.decision_live_after_rowid = outcome.decision_live_after_rowid;
                    self.loaded_events = outcome.loaded_events;
                    self.total_events = outcome.total_events;
                    self.backfill_before_seq = outcome.backfill_before_seq;
                    self.hydration = outcome.snapshot.hydration.clone();
                    self.appraisal_deadline =
                        next_appraisal_deadline(&outcome.snapshot.appraisal_provenance);
                    self.version = Some(version);
                    self.last_cursor = outcome.snapshot.cursor;
                    self.last_active = outcome.snapshot.active.clone();
                    self.last_uncertain_calls = outcome.snapshot.uncertain_calls.clone();
                    self.last_active_effects = outcome.snapshot.active_effects.clone();
                    self.last_delegated_tasks = outcome.snapshot.delegated_tasks.clone();
                    if self.working_directory != outcome.snapshot.directory {
                        self.working_directory = outcome.snapshot.directory.clone();
                        dir_changed = true;
                    }
                    Some(outcome.snapshot)
                }
            }
        };
        let runner = neural::live::observe_runner(root, self.connection.as_ref().unwrap());
        let runner_live = matches!(runner, neural::live::RunnerObservation::Observed { .. });
        if version_changed || dir_changed {
            self.toolchain_dirty = true;
        }
        if dir_changed {
            self.last_toolchain_scan = None;
        }
        let mut toolchain = None;
        if self.working_directory.as_os_str().is_empty() {
            let empty = ai_personas::neural::context::WorkspaceToolchain::default();
            if dir_changed || self.last_toolchain.as_ref() != Some(&empty) {
                self.last_toolchain = Some(empty.clone());
                toolchain = Some(empty);
            }
            self.toolchain_dirty = false;
        } else {
            if let Ok(mut guard) = self.toolchain_result.try_lock() {
                if let Some((scanned_dir, scanned)) = guard.take() {
                    if scanned_dir == self.working_directory
                        && self.last_toolchain.as_ref() != Some(&scanned)
                    {
                        self.last_toolchain = Some(scanned.clone());
                        toolchain = Some(scanned);
                    }
                }
            }
            let should_spawn = match self.last_toolchain_scan {
                None => true,
                Some(last) => {
                    let elapsed = last.elapsed();
                    (self.toolchain_dirty && elapsed >= std::time::Duration::from_secs(10))
                        || (runner_live && elapsed >= std::time::Duration::from_secs(300))
                }
            };
            if should_spawn
                && self
                    .toolchain_in_flight
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                self.last_toolchain_scan = Some(std::time::Instant::now());
                self.toolchain_dirty = false;
                let dir = self.working_directory.clone();
                let slot = Arc::clone(&self.toolchain_result);
                let in_flight = Arc::clone(&self.toolchain_in_flight);
                let spawned = std::thread::Builder::new()
                    .name("toolchain-scan".into())
                    .spawn(move || {
                        let _guard = ToolchainInFlightGuard(in_flight);
                        let scanned =
                            ai_personas::neural::context::scan_workspace_toolchain(&dir)
                                .unwrap_or_default();
                        if let Ok(mut guard) = slot.lock() {
                            *guard = Some((dir, scanned));
                        }
                    });
                if spawned.is_err() {
                    self.toolchain_in_flight.store(false, Ordering::Release);
                }
            }
        }
        let calls = snapshot.as_ref().map_or(active, |s| &s.active);
        let mut streams: std::collections::BTreeMap<String, neural::live::Progress> = if runner_live
        {
            let db = self.connection.as_ref().unwrap();
            calls
                .iter()
                .filter(|c| matches!(c["state"].as_str(), Some("dispatched" | "probe_dispatched")))
                .filter_map(|c| {
                    let id = c["id"].as_str()?;
                    let mut progress = neural::live::read(root, id)?;
                    if progress.has_live_text() {
                        let worker_active = c["work"]
                            .as_str()
                            .zip(c["actor"].as_str())
                            .is_some_and(|(work, actor)| {
                                runner.has_worker(work, actor)
                                    && matches!(store::stopped(db, work, actor), Ok(None))
                            });
                        if progress.reply_draft.is_some()
                            && (c["state"] != "dispatched"
                                || !matches!(
                                    c["stage"].as_str(),
                                    Some("ordinary" | "context_recovery")
                                )
                                || !worker_active)
                        {
                            progress.reply_draft = None;
                        }
                        // Preserve live preview telemetry across all active live stages
                        // (appraisal, ordinary, probe/assessment, initialization, context_recovery).
                        if progress.has_live_preview_fields() && !worker_active {
                            progress.clear_live_preview_fields();
                        }
                    }
                    Some((id.to_owned(), progress))
                })
                .collect()
        } else {
            std::collections::BTreeMap::new()
        };
        // Surface live delegated workcell streams (ACP session/update chunks & MCP/Gemini
        // browser milestones) alongside direct persona streams so Stage cards & Living Mind
        // Cards update in real time while a workcell is active (strictly scoped by work + actor,
        // preferring actively streaming workcells with the freshest observed_at and preserving
        // each task's true `created` timestamp so the live elapsed timer never resets to 00:00).
        let active_delegated_tasks = snapshot
            .as_ref()
            .map_or(self.last_delegated_tasks.as_slice(), |s| {
                s.delegated_tasks.as_slice()
            });
        let now_unix = neural::now();
        let now_inst = std::time::Instant::now();
        const STALE_UNOBSERVED_WORKCELL_SECS: i64 = 10;
        let mut seen_wc_tasks: HashSet<&str> = HashSet::new();
        for task in active_delegated_tasks
            .iter()
            .filter(|t| t.is_active())
            .take(32)
        {
            seen_wc_tasks.insert(task.task_id.as_str());
            if !runner_live {
                if let Some(transport) = task
                    .execution_transport
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if !transport.eq_ignore_ascii_case("chrome_extension") {
                        continue;
                    }
                }
            }
            let key = format!("workcell:{}:{}", task.work, task.actor);
            let live_progress =
                read_workcell_cached(&mut self.workcell_stream_cache, root, &task.task_id);
            let bytes_advanced_recently = if let Some(p) = live_progress {
                match self.workcell_byte_progress.get_mut(&task.task_id) {
                    Some((last_bytes, last_advance_at)) => {
                        if p.stream_bytes > *last_bytes {
                            *last_bytes = p.stream_bytes;
                            *last_advance_at = now_inst;
                            true
                        } else {
                            p.stream_bytes > 0
                                && last_advance_at.elapsed()
                                    <= std::time::Duration::from_secs(
                                        STALE_UNOBSERVED_WORKCELL_SECS as u64,
                                    )
                        }
                    }
                    None => {
                        let age_secs = if p.observed_at > 0 {
                            now_unix.saturating_sub(p.observed_at).max(0) as u64
                        } else {
                            (STALE_UNOBSERVED_WORKCELL_SECS as u64).saturating_add(1)
                        };
                        let seeded_at = now_inst
                            .checked_sub(std::time::Duration::from_secs(age_secs.min(3600)))
                            .unwrap_or(now_inst);
                        self.workcell_byte_progress
                            .insert(task.task_id.clone(), (p.stream_bytes, seeded_at));
                        p.stream_bytes > 0
                            && age_secs <= STALE_UNOBSERVED_WORKCELL_SECS as u64
                    }
                }
            } else {
                false
            };
            if !runner_live {
                let is_chrome_ext = live_progress
                    .and_then(|p| p.workcell_execution_transport.as_deref())
                    .or(task.execution_transport.as_deref())
                    .map(str::trim)
                    .is_some_and(|t| t.eq_ignore_ascii_case("chrome_extension"));
                if !is_chrome_ext {
                    continue;
                }
                let is_fresh_stream = live_progress.is_some_and(|p| {
                    p.observed_at > 0
                        && now_unix.saturating_sub(p.observed_at) <= STALE_UNOBSERVED_WORKCELL_SECS
                });
                if !is_fresh_stream || !bytes_advanced_recently {
                    continue;
                }
            }
            let exec_surface: String = live_progress
                .and_then(|p| p.workcell_execution_surface.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| task.effective_execution_surface())
                .to_owned();
            let mut progress = live_progress
                .map(clone_workcell_progress)
                .unwrap_or_else(|| {
                    let label =
                        ai_personas::protocol::acp::workcell_surface_label(&exec_surface, true);
                    let preview = match task.display_model() {
                        Some(m) => format!(
                            "{label} · {} · {}",
                            crate::desktop::design::short_model_badge(m),
                            task.status
                        ),
                        None => format!("{label} · {}", task.status),
                    };
                    neural::live::Progress::workcell_placeholder(
                        &task.task_id,
                        &exec_surface,
                        task.updated,
                        preview,
                    )
                })
                .with_workcell_created(&task.task_id, &exec_surface, task.created);
            if progress
                .workcell_model
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                progress.workcell_model = task
                    .effective_model
                    .clone()
                    .or_else(|| task.requested_model.clone());
            }
            if progress
                .workcell_model_name
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                progress.workcell_model_name = task.effective_model_name.clone();
            }
            if progress
                .workcell_execution_surface
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                progress.workcell_execution_surface = task.execution_surface.clone();
            }
            if progress
                .workcell_execution_transport
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                progress.workcell_execution_transport = task.execution_transport.clone();
            }
            if progress
                .workcell_failover_reason
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                progress.workcell_failover_reason = task.failover_reason.clone();
            }
            let should_insert = match streams.get(&key) {
                None => true,
                Some(existing) => {
                    (progress.stream_bytes > 0 && existing.stream_bytes == 0)
                        || progress.observed_at > existing.observed_at
                }
            };
            if should_insert {
                streams.insert(key, progress);
            }
        }
        self.workcell_stream_cache
            .retain(|tid, _| seen_wc_tasks.contains(tid.as_str()));
        self.workcell_byte_progress
            .retain(|tid, _| seen_wc_tasks.contains(tid.as_str()));
        let idle_shrink = if snapshot.is_none()
            && self.phase == BackfillPhase::Complete
            && !runner_live
            && streams.is_empty()
        {
            let idle_since = *self
                .idle_since
                .get_or_insert_with(std::time::Instant::now);
            !self.memory_shrunk_while_idle
                && idle_since.elapsed() >= std::time::Duration::from_secs(15)
        } else {
            self.idle_since = None;
            self.memory_shrunk_while_idle = false;
            false
        };
        let periodic_active_shrink = LAST_DB_SHRINK
            .with(std::cell::Cell::get)
            .is_none_or(|t| t.elapsed() >= PERIODIC_ACTIVE_DB_SHRINK_INTERVAL);
        if idle_shrink || periodic_active_shrink {
            if let Some(db) = self.connection.as_ref() {
                let _ = db.execute_batch("PRAGMA shrink_memory;");
                if idle_shrink {
                    self.memory_shrunk_while_idle = true;
                }
                LAST_DB_SHRINK.with(|cell| cell.set(Some(std::time::Instant::now())));
            }
        }
        Ok(Refresh { snapshot, streams, runner, toolchain, stage: None, home_index: None })
    }
}

fn next_appraisal_deadline(provenance: &BTreeMap<(String, String), Value>) -> Option<i64> {
    provenance
        .values()
        .map(|p| &p["reconsideration"])
        .filter(|review| review["time_reached"] == false)
        .filter_map(|review| review["at_unix"].as_i64())
        .min()
}

struct Phase0Outcome {
    snapshot: Snapshot,
    total_events: usize,
    loaded_events: usize,
    backfill_before_seq: i64,
    decision_live_after_updated: i64,
    decision_live_after_rowid: i64,
}

fn phase0_initial_fast(
    db: &Connection,
    root: &Path,
    cache: &mut SnapshotCache,
) -> neural::Result<Phase0Outcome> {
    let tx = ReadTxGuard::begin(db)?;
    let (status, directory) = fast_status(db)?;
    let (active, uncertain_calls) = load_active_calls(db, cache)?;
    let active_effects = load_active_effects(db, &status)?;
    let mut delegated_tasks = load_delegated_tasks_db(db);
    let cursor: i64 = db.query_row("SELECT COALESCE(MAX(seq),0) FROM events", [], |r| r.get(0))?;
    let total_events: usize = db
        .query_row("SELECT COUNT(*) FROM events", [], |r| r.get::<_, i64>(0))?
        .max(0) as usize;
    let events = load_events_newest(db, INITIAL_EVENT_WINDOW)?;
    let loaded_events = events.len();
    let oldest_loaded_seq = events
        .first()
        .and_then(|e| e["event"].as_i64())
        .unwrap_or(0);
    let events_complete = loaded_events >= total_events || oldest_loaded_seq <= 1;
    let seeds = load_event_seeds(db)?;
    let (assets, assets_version, assets_complete, _) =
        load_assets_delivery_only(db, &status, cache)?;
    let (characters, inference_recovery, characters_complete) =
        load_characters_and_recovery(db, &status, cache, true)?;
    let (evaluations, appraisal_provenance) = load_evaluations(db, &status, cache, true)?;
    let has_any_accepted: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM invocations WHERE state='accepted')",
        [],
        |r| r.get(0),
    )?;
    let decision_live_after_updated: i64 = db.query_row(
        "SELECT COALESCE(MAX(updated),0) FROM invocations WHERE state='accepted'",
        [],
        |r| r.get(0),
    )?;
    let decision_live_after_rowid: i64 = db.query_row(
        "SELECT COALESCE(MAX(rowid),0) FROM invocations",
        [],
        |r| r.get(0),
    )?;
    tx.commit()?;
    merge_live_workcells(root, &mut delegated_tasks);

    let hydration = HydrationState {
        status_complete: false,
        assets_complete,
        characters_complete,
        decisions_complete: !has_any_accepted,
        events_complete,
        loaded_events,
        total_events,
        oldest_loaded_seq,
    };
    Ok(Phase0Outcome {
        snapshot: Snapshot {
            status,
            events,
            older_events: Vec::new(),
            event_seeds: Some(seeds),
            hydration,
            is_backfill_only: false,
            cursor,
            assets,
            assets_version,
            characters,
            evaluations,
            appraisal_provenance,
            candidates: Vec::new(),
            assessments: Vec::new(),
            character_decisions: Vec::new(),
            active,
            uncertain_calls,
            inference_recovery,
            active_effects,
            delegated_tasks,
            directory,
        },
        total_events,
        loaded_events,
        backfill_before_seq: oldest_loaded_seq,
        decision_live_after_updated,
        decision_live_after_rowid,
    })
}

struct Phase1Outcome {
    snapshot: Snapshot,
    decision_live_after_updated: i64,
    decision_live_after_rowid: i64,
    loaded_events: usize,
    total_events: usize,
    backfill_before_seq: i64,
}

#[allow(clippy::too_many_arguments)]
fn phase1_heavy_metadata(
    db: &Connection,
    root: &Path,
    after: i64,
    known_decisions: &BTreeSet<String>,
    version_changed: bool,
    decision_live_after_updated: i64,
    decision_live_after_rowid: i64,
    prior_hydration: &HydrationState,
    prior_loaded_events: usize,
    prior_total_events: usize,
    prior_before_seq: i64,
    cache: &mut SnapshotCache,
) -> neural::Result<Phase1Outcome> {
    let tx = ReadTxGuard::begin(db)?;
    let (mut status, directory) = load_status_cached(db, cache)?;
    enrich_status(db, &mut status)?;
    let events = load_events_after(db, after)?;
    let cursor: i64 = db.query_row("SELECT COALESCE(MAX(seq),0) FROM events", [], |r| r.get(0))?;
    let (assets, assets_version, _) = load_assets_full(db, &status, cache)?;
    let (characters, inference_recovery, _) =
        load_characters_and_recovery(db, &status, cache, false)?;
    let (evaluations, appraisal_provenance) = load_evaluations(db, &status, cache, false)?;
    let (candidates, assessments) = load_candidates_and_assessments(db, cache)?;
    let (character_decisions, next_updated, next_rowid) = if version_changed {
        load_decisions_live(
            db,
            decision_live_after_updated,
            decision_live_after_rowid,
            known_decisions,
        )?
    } else {
        (
            Vec::new(),
            decision_live_after_updated,
            decision_live_after_rowid,
        )
    };
    let (active, uncertain_calls) = load_active_calls(db, cache)?;
    let active_effects = load_active_effects(db, &status)?;
    let mut delegated_tasks = load_delegated_tasks_db(db);
    tx.commit()?;
    merge_live_workcells(root, &mut delegated_tasks);

    let loaded_events = prior_loaded_events + events.len();
    let total_events = (prior_total_events + events.len()).max(loaded_events);
    let backfill_before_seq = if prior_before_seq == 0 {
        events
            .first()
            .and_then(|e| e["event"].as_i64())
            .unwrap_or(0)
    } else {
        prior_before_seq
    };
    let hydration = HydrationState {
        status_complete: true,
        assets_complete: true,
        characters_complete: true,
        decisions_complete: prior_hydration.decisions_complete,
        events_complete: prior_hydration.events_complete,
        loaded_events,
        total_events,
        oldest_loaded_seq: backfill_before_seq,
    };

    Ok(Phase1Outcome {
        snapshot: Snapshot {
            status,
            events,
            older_events: Vec::new(),
            event_seeds: None,
            hydration,
            is_backfill_only: false,
            cursor,
            assets,
            assets_version,
            characters,
            evaluations,
            appraisal_provenance,
            candidates,
            assessments,
            character_decisions,
            active,
            uncertain_calls,
            inference_recovery,
            active_effects,
            delegated_tasks,
            directory,
        },
        decision_live_after_updated: next_updated,
        decision_live_after_rowid: next_rowid,
        loaded_events,
        total_events,
        backfill_before_seq,
    })
}

struct BackfillChunkOutcome {
    snapshot: Snapshot,
    loaded_events: usize,
    total_events: usize,
    backfill_before_seq: i64,
    decisions_before_rowid: Option<i64>,
    clear_priority: bool,
}

fn choose_backfill_decisions(
    hydration: &HydrationState,
    priority: Option<BackfillPriority>,
) -> bool {
    match priority {
        Some(BackfillPriority::Decisions) if !hydration.decisions_complete => true,
        Some(BackfillPriority::Events) if !hydration.events_complete => false,
        _ => hydration.events_complete && !hydration.decisions_complete,
    }
}

#[allow(clippy::too_many_arguments)]
fn phase2_backfill_chunk(
    db: &Connection,
    known_decisions: &BTreeSet<String>,
    prior_hydration: &HydrationState,
    prior_loaded_events: usize,
    prior_total_events: usize,
    prior_before_seq: i64,
    prior_decisions_before_rowid: Option<i64>,
    priority: Option<BackfillPriority>,
    last_cursor: i64,
    cache: &SnapshotCache,
    last_active: &[Value],
    last_uncertain_calls: &[Value],
    last_active_effects: &[Value],
    last_delegated_tasks: &[DelegatedTaskSummary],
    working_directory: &Path,
) -> neural::Result<BackfillChunkOutcome> {
    let tx = ReadTxGuard::begin(db)?;
    let mut hydration = prior_hydration.clone();
    let mut loaded_events = prior_loaded_events;
    let mut total_events = prior_total_events;
    let mut backfill_before_seq = prior_before_seq;
    let mut decisions_before_rowid = prior_decisions_before_rowid;
    let mut older_events = Vec::new();
    let mut character_decisions = Vec::new();
    let mut clear_priority = false;

    if choose_backfill_decisions(&hydration, priority) {
        let (chunk, min_rowid, has_more) = load_decisions_chunk(
            db,
            decisions_before_rowid,
            BACKFILL_DECISION_CHUNK,
            known_decisions,
            None,
        )?;
        character_decisions = chunk;
        if let Some(min_id) = min_rowid {
            decisions_before_rowid = Some(min_id);
        }
        if !has_more || min_rowid.is_none_or(|id| id <= 1) {
            hydration.decisions_complete = true;
            if priority == Some(BackfillPriority::Decisions) {
                clear_priority = true;
            }
        }
    } else if !hydration.events_complete {
        let (chunk, has_more) =
            load_events_before(db, backfill_before_seq, BACKFILL_EVENT_CHUNK, cache)?;
        let oldest = chunk
            .first()
            .and_then(|e| e["event"].as_i64())
            .unwrap_or(0);
        loaded_events += chunk.len();
        total_events = total_events.max(loaded_events);
        if oldest > 0 {
            backfill_before_seq = oldest;
        }
        if !has_more || oldest <= 1 || chunk.is_empty() {
            hydration.events_complete = true;
            if priority == Some(BackfillPriority::Events) {
                clear_priority = true;
            }
        }
        older_events = chunk;
    }
    tx.commit()?;

    hydration.loaded_events = loaded_events;
    hydration.total_events = total_events;
    hydration.oldest_loaded_seq = backfill_before_seq;

    Ok(BackfillChunkOutcome {
        snapshot: Snapshot {
            status: Value::Null,
            events: Vec::new(),
            older_events,
            event_seeds: None,
            hydration,
            is_backfill_only: true,
            cursor: last_cursor,
            assets: cache.cached_assets.clone(),
            assets_version: cache.assets_version,
            characters: BTreeMap::new(),
            evaluations: BTreeMap::new(),
            appraisal_provenance: BTreeMap::new(),
            candidates: Vec::new(),
            assessments: Vec::new(),
            character_decisions,
            active: last_active.to_vec(),
            uncertain_calls: last_uncertain_calls.to_vec(),
            inference_recovery: BTreeMap::new(),
            active_effects: last_active_effects.to_vec(),
            delegated_tasks: last_delegated_tasks.to_vec(),
            directory: working_directory.to_path_buf(),
        },
        loaded_events,
        total_events,
        backfill_before_seq,
        decisions_before_rowid,
        clear_priority,
    })
}

enum DecisionScanMode {
    AllUnknown,
    Incremental { after_updated: i64, after_rowid: i64 },
}

struct SteadyOutcome {
    snapshot: Snapshot,
    decision_live_after_updated: i64,
    decision_live_after_rowid: i64,
    loaded_events: usize,
    total_events: usize,
    backfill_before_seq: i64,
    decisions_before_rowid: Option<i64>,
    clear_priority: bool,
}

#[allow(clippy::too_many_arguments)]
fn steady_state_snapshot(
    db: &Connection,
    root: &Path,
    after: i64,
    known_decisions: &BTreeSet<String>,
    cache: &mut SnapshotCache,
    decision_mode: DecisionScanMode,
    prior_hydration: &HydrationState,
    prior_loaded_events: usize,
    prior_total_events: usize,
    prior_before_seq: i64,
    prior_decisions_before_rowid: Option<i64>,
    priority: Option<BackfillPriority>,
    also_backfill: bool,
) -> neural::Result<SteadyOutcome> {
    let tx = ReadTxGuard::begin(db)?;
    let (mut status, directory) = load_status_cached(db, cache)?;
    enrich_status(db, &mut status)?;
    // Each new tool result is verified once, then reduced to outcome metadata.
    // Keep commands, log bodies and provider payloads out of the activity feed.
    let events = load_events_after(db, after)?;
    if !events.is_empty() && !cache.dissolved_provenance.is_empty() {
        let touched: HashSet<&str> = events
            .iter()
            .filter_map(|e| e["work"].as_str())
            .collect();
        if !touched.is_empty() {
            cache
                .dissolved_provenance
                .retain(|(work, _), _| !touched.contains(work.as_str()));
        }
    }
    let cursor: i64 = db.query_row("SELECT COALESCE(MAX(seq),0) FROM events", [], |r| r.get(0))?;
    let (assets, assets_version, _) = load_assets_full(db, &status, cache)?;
    let (characters, inference_recovery, _) =
        load_characters_and_recovery(db, &status, cache, false)?;
    let (evaluations, appraisal_provenance) = load_evaluations(db, &status, cache, false)?;
    let (candidates, assessments) = load_candidates_and_assessments(db, cache)?;

    let (mut character_decisions, next_updated, next_rowid) = match decision_mode {
        DecisionScanMode::AllUnknown => load_decisions_all_unknown(db, known_decisions)?,
        DecisionScanMode::Incremental {
            after_updated,
            after_rowid,
        } => load_decisions_live(db, after_updated, after_rowid, known_decisions)?,
    };

    let mut hydration = prior_hydration.clone();
    hydration.status_complete = true;
    hydration.assets_complete = true;
    hydration.characters_complete = true;

    let (mut loaded_events, mut total_events, mut backfill_before_seq) =
        if matches!(decision_mode, DecisionScanMode::AllUnknown) {
            let total: usize = db
                .query_row("SELECT COUNT(*) FROM events", [], |r| r.get::<_, i64>(0))?
                .max(0) as usize;
            let oldest: i64 =
                db.query_row("SELECT COALESCE(MIN(seq),0) FROM events", [], |r| r.get(0))?;
            hydration.decisions_complete = true;
            hydration.events_complete = true;
            (total, total, oldest)
        } else {
            let loaded = prior_loaded_events + events.len();
            let total = (prior_total_events + events.len()).max(loaded);
            let before = if prior_before_seq == 0 {
                events
                    .first()
                    .and_then(|e| e["event"].as_i64())
                    .unwrap_or(0)
            } else {
                prior_before_seq
            };
            (loaded, total, before)
        };

    let mut decisions_before_rowid = prior_decisions_before_rowid;
    let mut older_events = Vec::new();
    let mut clear_priority = false;
    if also_backfill && !hydration.is_complete() {
        if choose_backfill_decisions(&hydration, priority) {
            let live_seen: HashSet<String> = character_decisions
                .iter()
                .filter_map(|d| d["invocation"].as_str().map(str::to_owned))
                .collect();
            let (mut chunk, min_rowid, has_more) = load_decisions_chunk(
                db,
                decisions_before_rowid,
                BACKFILL_DECISION_CHUNK,
                known_decisions,
                Some(&live_seen),
            )?;
            character_decisions.append(&mut chunk);
            if let Some(min_id) = min_rowid {
                decisions_before_rowid = Some(min_id);
            }
            if !has_more || min_rowid.is_none_or(|id| id <= 1) {
                hydration.decisions_complete = true;
                if priority == Some(BackfillPriority::Decisions) {
                    clear_priority = true;
                }
            }
        } else if !hydration.events_complete {
            let (chunk, has_more) =
                load_events_before(db, backfill_before_seq, BACKFILL_EVENT_CHUNK, cache)?;
            let oldest = chunk
                .first()
                .and_then(|e| e["event"].as_i64())
                .unwrap_or(0);
            loaded_events += chunk.len();
            total_events = total_events.max(loaded_events);
            if oldest > 0 {
                backfill_before_seq = oldest;
            }
            if !has_more || oldest <= 1 || chunk.is_empty() {
                hydration.events_complete = true;
                if priority == Some(BackfillPriority::Events) {
                    clear_priority = true;
                }
            }
            older_events = chunk;
        }
    }

    let (active, uncertain_calls) = load_active_calls(db, cache)?;
    let active_effects = load_active_effects(db, &status)?;
    let mut delegated_tasks = load_delegated_tasks_db(db);
    tx.commit()?;
    merge_live_workcells(root, &mut delegated_tasks);

    hydration.loaded_events = loaded_events;
    hydration.total_events = total_events;
    hydration.oldest_loaded_seq = backfill_before_seq;

    Ok(SteadyOutcome {
        snapshot: Snapshot {
            status,
            events,
            older_events,
            event_seeds: None,
            hydration,
            is_backfill_only: false,
            cursor,
            assets,
            assets_version,
            characters,
            evaluations,
            appraisal_provenance,
            candidates,
            assessments,
            character_decisions,
            active,
            uncertain_calls,
            inference_recovery,
            active_effects,
            delegated_tasks,
            directory,
        },
        decision_live_after_updated: next_updated,
        decision_live_after_rowid: next_rowid,
        loaded_events,
        total_events,
        backfill_before_seq,
        decisions_before_rowid,
        clear_priority,
    })
}
