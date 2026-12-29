//! Off-thread persistent read-only SQLite ledger tracker & lazy detail loader
//! for the Live Inter-Persona & Command Execution Flow module.
//!
//! Architecture & performance guarantees:
//! - Single dedicated worker thread owns a persistent read-only SQLite connection
//!   (`SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`, `busy_timeout = 2500ms`,
//!   `PRAGMA query_only=ON; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-2048;
//!    PRAGMA mmap_size=0;`).
//! - Strict 0.0 Hz idle: blocks on `cmd_rx.recv()` when quiescent — zero timer polling.
//! - WAL-safe RAII `ReadTxGuard`: transactions are opened per batch and committed before
//!   returning to idle so WAL checkpoints are never blocked.
//! - `PRAGMA data_version` fast gate: no-op `nudge()` exits in < 0.01 ms.
//! - All `versions` scans use unary `+v.kind` + `ORDER BY v.rowid DESC LIMIT ?` to avoid
//!   temp B-tree sorts on multi-GB databases.
//! - Every `objects` blob read is gated by `SELECT length(bytes), CASE WHEN length(bytes) <= cap ...`
//!   (never `substr(bytes, ...)` on huge blobs, and never reads > 1 MiB into RAM).

use super::{
    format_directory_label, meaningful_output_line, CommandRunSummary, FlowDetail, FlowDetailKey,
    FlowLedger, FlowRelay, FlowRelayKind, HottestHandoff, NextTurnReaction, PairFlowEdge,
    PersonaFlowSummary, RelayTarget, TurnResponseSummary,
};
use crate::desktop::design::short_model_badge;
use crate::desktop::fmt::{fnv1a_64, fnv1a_64_mix, format_bytes_iec, truncate_chars};
use crate::desktop::sqlite_ro::{open_readonly_db, ReadTxGuard};
use ai_personas::protocol::acp::workcell_surface_label;
use eframe::egui;
use rusqlite::{params, Connection, InterruptHandle, OptionalExtension};
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const MAX_SUMMARY_OBJECT_BYTES: i64 = 262_144;
const MAX_RESPONSE_SUMMARY_BYTES: i64 = 524_288;
const MAX_DETAIL_OBJECT_BYTES: i64 = 1_048_576;
const MAX_PORTABLE_EXCERPT_BYTES: i64 = 65_536;
const PORTABLE_EXCERPT_CACHE_MAX_ENTRIES: usize = 512;
const INSTALLATION_NAME_CACHE_MAX_ENTRIES: usize = 512;

const INITIAL_COMMANDS_LIMIT: usize = 100;
const INITIAL_TURNS_LIMIT: usize = 120;
const INITIAL_EVENTS_LIMIT: usize = 200;
const INITIAL_PARTICIPATIONS_LIMIT: usize = 400;
const INITIAL_ASSETS_LIMIT: usize = 400;
const INITIAL_DELIVERIES_LIMIT: usize = 160;
const INITIAL_REVIEWS_LIMIT: usize = 120;

const MAX_INCREMENTAL_EVENTS: usize = 500;
const MAX_INCREMENTAL_TURNS: usize = 250;
const MAX_INCREMENTAL_COMMANDS: usize = 200;
const MAX_WORKCELL_TASKS: usize = 64;
const MAX_PRODUCER_ENTRIES: usize = 512;
const SHRINK_IDLE_TIMEOUT: Duration = Duration::from_secs(15);
const SHRINK_PERIODIC_INTERVAL: Duration = Duration::from_secs(60);

const RECENT_PER_PERSONA_CAP: usize = 20;
const HEADLINE_MAX_CHARS: usize = 240;
const BODY_PREVIEW_MAX_CHARS: usize = 360;
const STREAM_PREVIEW_MAX_CHARS: usize = 2048;
const CMD_LINE_PREVIEW_MAX_CHARS: usize = 260;
const WORKING_NOTE_PREVIEW_MAX_CHARS: usize = 2048;
const OP_SUMMARY_MAX_CHARS: usize = 220;

const DIRECT_AND_REVIEW_EVENT_SQL_LIST: &str = "'message','reply','user_message','invitation',\
    'invitation_response','contribution_proposal','requester_message','request_reply',\
    'handoff_offered','handoff_resolved','agreement_proposed','agreement_response',\
    'asset_feedback','human_request','human_request_packet','human_request_progress',\
    'requirements_amended','explicit_resume','delivery','delivery_check','package_review',\
    'user_acceptance','requester_review','tool_result',\
    'delegated_task_claimed','delegated_task_progress','delegated_task_completed',\
    'delegated_task_cancelled','delegated_consultation'";

// ---------------------------------------------------------------------------
// Public FlowWorker API
// ---------------------------------------------------------------------------

enum WorkerCommand {
    Nudge,
    RequestDetail(FlowDetailKey),
    LoadOlder(usize),
    Shutdown,
}

enum WorkerOutput {
    Ledger(Arc<FlowLedger>),
    Detail(FlowDetailKey, Arc<FlowDetail>),
}

/// Persistent background worker for `FlowLedger` refreshes, pagination, and lazy
/// full-detail fetching. Blocks completely idle on `mpsc::Receiver::recv()` when
/// quiescent (strict 0.0 Hz idle).
pub struct FlowWorker {
    cmd_tx: Mutex<Option<mpsc::Sender<WorkerCommand>>>,
    out_rx: Mutex<mpsc::Receiver<WorkerOutput>>,
    handle: Mutex<Option<JoinHandle<()>>>,
    shutdown: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    interrupt_handle: Arc<Mutex<Option<InterruptHandle>>>,
}

impl FlowWorker {
    pub fn spawn(root: PathBuf, ctx: egui::Context) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCommand>();
        let (out_tx, out_rx) = mpsc::channel::<WorkerOutput>();
        let shutdown = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let interrupt_handle = Arc::new(Mutex::new(None));
        let worker_shutdown = Arc::clone(&shutdown);
        let worker_alive = Arc::clone(&alive);
        let worker_interrupt = Arc::clone(&interrupt_handle);

        let spawned = thread::Builder::new()
            .name("flow-ledger".to_owned())
            .spawn(move || {
                worker_loop(
                    root,
                    ctx,
                    cmd_rx,
                    out_tx,
                    worker_shutdown,
                    worker_alive,
                    worker_interrupt,
                )
            });

        let (cmd_tx_opt, handle_opt) = match spawned {
            Ok(handle) => {
                let _ = cmd_tx.send(WorkerCommand::Nudge);
                (Some(cmd_tx), Some(handle))
            }
            Err(_) => {
                alive.store(false, Ordering::Release);
                (None, None)
            }
        };

        Self {
            cmd_tx: Mutex::new(cmd_tx_opt),
            out_rx: Mutex::new(out_rx),
            handle: Mutex::new(handle_opt),
            shutdown,
            alive,
            interrupt_handle,
        }
    }

    /// Returns `true` while the background worker thread is running and ready to serve requests.
    #[allow(dead_code)]
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire) && !self.shutdown.load(Ordering::Acquire)
    }

    /// Signals the worker to check `PRAGMA data_version` and incrementally ingest any
    /// newly committed SQLite records or live `outbox` changes.
    pub fn nudge(&self) {
        let guard = self
            .cmd_tx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(WorkerCommand::Nudge);
        }
    }

    /// Enqueues a lazy on-demand detail fetch (full streams, full turn response, or
    /// full peer exchange text) prioritized ahead of background refreshes.
    /// Returns `true` if the request was accepted by a live worker channel.
    pub fn request_detail(&self, key: FlowDetailKey) -> bool {
        if !self.alive.load(Ordering::Acquire) || self.shutdown.load(Ordering::Acquire) {
            return false;
        }
        let guard = self
            .cmd_tx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .as_ref()
            .is_some_and(|tx| tx.send(WorkerCommand::RequestDetail(key)).is_ok())
    }

    /// Loads up to `limit` older commands, turns, and exchanges prior to the currently
    /// loaded window and publishes a rebuilt `FlowLedger`.
    pub fn load_older(&self, limit: usize) {
        let guard = self
            .cmd_tx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(WorkerCommand::LoadOlder(limit.max(1)));
        }
    }

    /// Non-blocking UI-thread drain of any newly published `FlowLedger` snapshot and
    /// completed lazy `FlowDetail` expansions.
    #[allow(clippy::type_complexity)]
    pub fn poll(&self) -> (Option<Arc<FlowLedger>>, Vec<(FlowDetailKey, Arc<FlowDetail>)>) {
        let mut latest_ledger: Option<Arc<FlowLedger>> = None;
        let mut details: Vec<(FlowDetailKey, Arc<FlowDetail>)> = Vec::new();
        let rx = self
            .out_rx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            match rx.try_recv() {
                Ok(WorkerOutput::Ledger(ledger)) => {
                    latest_ledger = Some(ledger);
                }
                Ok(WorkerOutput::Detail(key, detail)) => {
                    details.push((key, detail));
                }
                Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => break,
            }
        }
        (latest_ledger, details)
    }

    /// Cleanly signals and interrupts the worker thread without blocking the UI thread. Idempotent.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        {
            let guard = self
                .interrupt_handle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(ih) = guard.as_ref() {
                ih.interrupt();
            }
        }
        let tx = {
            let mut guard = self
                .cmd_tx
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.take()
        };
        if let Some(tx) = tx {
            let _ = tx.send(WorkerCommand::Shutdown);
        }
        let handle = {
            let mut guard = self
                .handle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.take()
        };
        if let Some(handle) = handle {
            if handle.is_finished() {
                let _ = handle.join();
            }
            // Otherwise drop the JoinHandle to detach cleanly so the UI thread never blocks
            // waiting on SQLite I/O; the interrupt handle + shutdown flag unwind the worker.
        }
    }
}

impl Drop for FlowWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn worker_loop(
    root: PathBuf,
    ctx: egui::Context,
    cmd_rx: mpsc::Receiver<WorkerCommand>,
    out_tx: mpsc::Sender<WorkerOutput>,
    shutdown_flag: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    interrupt_slot: Arc<Mutex<Option<InterruptHandle>>>,
) {
    struct AliveGuard(Arc<AtomicBool>);
    impl Drop for AliveGuard {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    let _alive_guard = AliveGuard(alive);

    let mut engine = FlowEngine::new(root, Arc::clone(&shutdown_flag), interrupt_slot);
    let mut last_shrink = Instant::now();

    while !shutdown_flag.load(Ordering::Acquire) {
        if engine.needs_shrink() && last_shrink.elapsed() >= SHRINK_PERIODIC_INTERVAL {
            engine.shrink_memory();
            last_shrink = Instant::now();
        }
        let first_cmd = if engine.needs_shrink() {
            match cmd_rx.recv_timeout(SHRINK_IDLE_TIMEOUT) {
                Ok(cmd) => cmd,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !shutdown_flag.load(Ordering::Acquire) {
                        engine.shrink_memory();
                        last_shrink = Instant::now();
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            let Ok(cmd) = cmd_rx.recv() else {
                break;
            };
            cmd
        };
        let mut need_nudge = false;
        let mut load_older_limit: Option<usize> = None;
        let mut detail_keys: Vec<FlowDetailKey> = Vec::new();
        let mut shutdown = shutdown_flag.load(Ordering::Acquire);

        let mut pending_cmd = Some(first_cmd);
        while !shutdown {
            let Some(cmd) = pending_cmd.take() else {
                break;
            };
            match cmd {
                WorkerCommand::Nudge => need_nudge = true,
                WorkerCommand::RequestDetail(key) => {
                    if !detail_keys.contains(&key) {
                        detail_keys.push(key);
                    }
                }
                WorkerCommand::LoadOlder(limit) => {
                    load_older_limit =
                        Some(load_older_limit.map_or(limit, |prev| prev.max(limit)));
                }
                WorkerCommand::Shutdown => {
                    shutdown = true;
                    break;
                }
            }
            match cmd_rx.try_recv() {
                Ok(next) => pending_cmd = Some(next),
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    shutdown = true;
                    break;
                }
            }
        }
        if shutdown || shutdown_flag.load(Ordering::Acquire) {
            break;
        }

        // Prioritize interactive detail requests for minimal click-to-expand latency.
        for key in detail_keys {
            if shutdown_flag.load(Ordering::Acquire) {
                return;
            }
            let detail = engine.fetch_detail(&key);
            if shutdown_flag.load(Ordering::Acquire) {
                return;
            }
            if out_tx
                .send(WorkerOutput::Detail(key, Arc::new(detail)))
                .is_err()
            {
                return;
            }
            crate::desktop::design::request_data_repaint(&ctx);
        }

        if shutdown_flag.load(Ordering::Acquire) {
            break;
        }
        if let Some(limit) = load_older_limit {
            if let Some(ledger) = engine.load_older(limit) {
                if shutdown_flag.load(Ordering::Acquire) {
                    return;
                }
                if out_tx.send(WorkerOutput::Ledger(ledger)).is_err() {
                    return;
                }
                crate::desktop::design::request_data_repaint(&ctx);
            }
        }

        if shutdown_flag.load(Ordering::Acquire) {
            break;
        }
        if need_nudge {
            if let Some(ledger) = engine.refresh() {
                if shutdown_flag.load(Ordering::Acquire) {
                    return;
                }
                if out_tx.send(WorkerOutput::Ledger(ledger)).is_err() {
                    return;
                }
                crate::desktop::design::request_data_repaint(&ctx);
            }
        }

        if engine.needs_shrink() && last_shrink.elapsed() >= SHRINK_PERIODIC_INTERVAL {
            engine.shrink_memory();
            last_shrink = Instant::now();
        }
    }
}

// ---------------------------------------------------------------------------
// WAL-safe SQLite connection & RAII read transaction
// ---------------------------------------------------------------------------

fn open_ro_connection(root: &Path) -> rusqlite::Result<Connection> {
    let db_path = root.join("neural.sqlite");
    let conn = open_readonly_db(&db_path)?;
    conn.busy_timeout(Duration::from_millis(2500))?;
    conn.execute_batch(
        "PRAGMA cache_size = -2048;
         PRAGMA mmap_size = 0;",
    )?;
    Ok(conn)
}

fn read_object_capped(
    conn: &Connection,
    digest_or_ref: &str,
    max_bytes: i64,
) -> rusqlite::Result<Option<(u64, Option<Vec<u8>>)>> {
    let bare = strip_object_prefix(digest_or_ref);
    if bare.is_empty() {
        return Ok(None);
    }
    let mut stmt = conn.prepare_cached(
        "SELECT length(bytes), CASE WHEN length(bytes) <= ?2 THEN bytes ELSE NULL END
         FROM objects WHERE digest = ?1",
    )?;
    stmt.query_row(params![bare, max_bytes], |row| {
        let len: i64 = row.get(0)?;
        let bytes: Option<Vec<u8>> = row.get(1)?;
        Ok((u64::try_from(len).unwrap_or(0), bytes))
    })
    .optional()
}

// ---------------------------------------------------------------------------
// Deterministic IDs & string helpers
// ---------------------------------------------------------------------------

fn stable_id(tag: &str, key: &str) -> u64 {
    let hash = fnv1a_64_mix(fnv1a_64_mix(fnv1a_64(tag.as_bytes()), b":"), key.as_bytes());
    if hash == 0 { 1 } else { hash }
}

fn strip_object_prefix(s: &str) -> &str {
    let trimmed = s.trim();
    trimmed.strip_prefix("object:").unwrap_or(trimmed)
}

fn non_empty_trimmed(opt: Option<&str>) -> Option<String> {
    opt.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn normalize_path(path: &str) -> String {
    let trimmed = path.trim();
    trimmed.strip_prefix("./").unwrap_or(trimmed).to_owned()
}

fn parse_typed_handle<'a>(handle: &'a str, expected_kind: &str) -> Option<(&'a str, i64)> {
    let prefix = format!("{expected_kind}:");
    let rest = handle.trim().strip_prefix(&prefix)?;
    let (id, rev_str) = rest.rsplit_once('@')?;
    if id.is_empty() {
        return None;
    }
    let rev = rev_str.parse::<i64>().ok()?;
    Some((id, rev))
}

fn strip_rev_suffix(handle: &str) -> &str {
    handle
        .rsplit_once('@')
        .map(|(head, _)| head)
        .unwrap_or(handle)
}

fn collapse_single_line(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut last_ws = true;
    let mut count = 0usize;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !last_ws {
                if count + 1 >= max_chars {
                    out.push('\u{2026}');
                    return out;
                }
                out.push(' ');
                count += 1;
                last_ws = true;
            }
        } else {
            if count + 1 >= max_chars {
                let trimmed = out.trim_end().to_owned();
                return format!("{trimmed}\u{2026}");
            }
            out.push(ch);
            count += 1;
            last_ws = false;
        }
    }
    out.trim_end().to_owned()
}

fn format_command_line(program: &str, args: &[String], max_chars: Option<usize>) -> String {
    let mut parts = String::new();
    let prog = program.trim();
    if !prog.is_empty() {
        parts.push_str(prog);
    }
    for arg in args {
        if !parts.is_empty() {
            parts.push(' ');
        }
        let needs_quote = arg.is_empty()
            || arg
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | ';' | '|' | '&' | '$'));
        if max_chars.is_some() {
            let compact_arg = collapse_single_line(arg, 160);
            if needs_quote {
                parts.push('\'');
                parts.push_str(&compact_arg.replace('\'', "\\'"));
                parts.push('\'');
            } else {
                parts.push_str(&compact_arg);
            }
        } else if needs_quote {
            parts.push('\'');
            parts.push_str(&arg.replace('\'', "'\\''"));
            parts.push('\'');
        } else {
            parts.push_str(arg);
        }
        if let Some(cap) = max_chars {
            if parts.chars().count() >= cap {
                return truncate_chars(&parts, cap);
            }
        }
    }
    match max_chars {
        Some(cap) => truncate_chars(&parts, cap),
        None => parts,
    }
}

fn elapsed_ms_between(started: Option<i64>, finished: Option<i64>) -> Option<u64> {
    let (s, f) = (started?, finished?);
    if f < s {
        return None;
    }
    let delta = u64::try_from(f - s).ok()?;
    if f > 1_000_000_000_000 {
        Some(delta)
    } else {
        delta.checked_mul(1000)
    }
}

fn is_problem_verdict(verdict: &str) -> bool {
    let lower = verdict.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "fail"
            | "failed"
            | "reject"
            | "rejected"
            | "defect"
            | "defective"
            | "unsatisfied"
            | "insufficient"
            | "incomplete"
            | "needs_revision"
            | "blocked"
            | "error"
            | "invalid"
            | "disputed"
            | "dissent"
            | "dissented"
            | "problem"
            | "contradicted"
            | "declined"
            | "withdrawn"
            | "concern"
            | "concerning"
    ) || lower.contains("fail")
        || lower.contains("reject")
        || lower.contains("defect")
        || lower.contains("insufficient")
}

fn basename_of(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['/', '\\']);
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed)
}

fn summarize_paths(paths: &[String]) -> String {
    match paths.len() {
        0 => "files".to_owned(),
        1 => basename_of(&paths[0]).to_owned(),
        n => format!("{} +{} files", basename_of(&paths[0]), n - 1),
    }
}

fn is_workcell_actor(actor: &str) -> bool {
    let t = actor.trim();
    t.eq_ignore_ascii_case("workcell") || t.starts_with("workcell:")
}

fn is_workcell_problem_status(status: Option<&str>) -> bool {
    let Some(raw) = status.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let lower = raw.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "failed" | "error" | "uncertain" | "cancelled" | "canceled" | "timed_out" | "timeout"
    ) || is_problem_verdict(raw)
}

fn format_workcell_origin(
    surface: Option<&str>,
    effective_model_name: Option<&str>,
    effective_model: Option<&str>,
) -> String {
    let surface_label = surface
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| workcell_surface_label(s, true))
        .unwrap_or_else(|| "Workcell".to_owned());

    let model_raw = effective_model_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| effective_model.map(str::trim).filter(|s| !s.is_empty()));

    if let Some(raw_model) = model_raw {
        let badge = short_model_badge(raw_model);
        let badge_trimmed = badge.trim();
        if !badge_trimmed.is_empty()
            && !badge_trimmed.eq_ignore_ascii_case("model")
            && !surface_label
                .to_ascii_lowercase()
                .contains(&badge_trimmed.to_ascii_lowercase())
        {
            return format!("{surface_label} \u{00b7} {badge_trimmed}");
        }
    }
    surface_label
}

fn classify_target(target: &str, from_actor: &str, work_id: &str) -> RelayTarget {
    let t = target.trim();
    if t.is_empty() || t == "*" {
        RelayTarget::Team(work_id.to_owned())
    } else if t.eq_ignore_ascii_case("user") {
        RelayTarget::User
    } else if let Some(op) = t.strip_prefix("operator:") {
        RelayTarget::Operator(op.trim().to_owned())
    } else if t == "runtime" {
        RelayTarget::Runtime
    } else if let Some(wc) = t.strip_prefix("workcell:") {
        let clean = wc.trim();
        RelayTarget::Workcell(if clean.is_empty() {
            "Workcell".to_owned()
        } else {
            clean.to_owned()
        })
    } else if t.eq_ignore_ascii_case("workcell") {
        RelayTarget::Workcell("Workcell".to_owned())
    } else if t == from_actor {
        RelayTarget::SelfLoop { turn: 0, streak: 1 }
    } else {
        RelayTarget::Peer(t.to_owned())
    }
}

fn relay_target_to_hottest_to(target: &RelayTarget, from_actor: &str) -> String {
    match target {
        RelayTarget::Peer(p) => p.clone(),
        RelayTarget::User => "user".to_owned(),
        RelayTarget::Operator(o) => o.clone(),
        RelayTarget::Team(_) => "*".to_owned(),
        RelayTarget::Runtime => "runtime".to_owned(),
        RelayTarget::Workcell(w) => {
            let trimmed = w.trim();
            if trimmed.is_empty() {
                "workcell".to_owned()
            } else {
                trimmed.to_owned()
            }
        }
        RelayTarget::SelfLoop { .. } => from_actor.to_owned(),
    }
}

fn is_persona_actor(actor: &str, from_is_operator: bool) -> bool {
    !from_is_operator
        && !actor.is_empty()
        && actor != "*"
        && actor != "runtime"
        && !actor.eq_ignore_ascii_case("user")
        && !actor.starts_with("operator:")
        && !is_workcell_actor(actor)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum SelfLoopTurnKey {
    Invocation(String),
    Turn(u64),
    Relay(u64),
}

#[derive(Clone, Debug, Default)]
struct SelfLoopStreakState {
    seen_turns: HashSet<SelfLoopTurnKey>,
}

impl SelfLoopStreakState {
    fn streak(&self) -> u32 {
        u32::try_from(self.seen_turns.len()).unwrap_or(u32::MAX)
    }

    fn record_turn(&mut self, key: SelfLoopTurnKey) -> u32 {
        self.seen_turns.insert(key);
        self.streak()
    }

    fn reset(&mut self) {
        self.seen_turns.clear();
    }
}

fn self_loop_turn_key(relay: &FlowRelay) -> SelfLoopTurnKey {
    if let Some(inv) = relay
        .command
        .as_ref()
        .and_then(|c| c.invocation_id.as_deref())
        .or_else(|| relay.response.as_ref().map(|r| r.invocation_id.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return SelfLoopTurnKey::Invocation(inv.to_owned());
    }
    if let RelayTarget::SelfLoop { turn, .. } = relay.to {
        if turn > 0 {
            return SelfLoopTurnKey::Turn(turn);
        }
    }
    SelfLoopTurnKey::Relay(relay.id)
}

fn update_self_loop_streak(
    streak_by_persona: &mut HashMap<String, SelfLoopStreakState>,
    relay: &mut FlowRelay,
) {
    if !is_persona_actor(&relay.from_actor, relay.from_is_operator) {
        return;
    }
    if relay.is_self_loop {
        let key = self_loop_turn_key(relay);
        let current_streak = streak_by_persona
            .entry(relay.from_actor.clone())
            .or_default()
            .record_turn(key);
        if let RelayTarget::SelfLoop { turn, .. } = relay.to {
            relay.to = RelayTarget::SelfLoop {
                turn,
                streak: current_streak,
            };
        }
    } else {
        streak_by_persona
            .entry(relay.from_actor.clone())
            .or_default()
            .reset();
    }
}

// ---------------------------------------------------------------------------
// Custom low-allocation Serde helpers
// ---------------------------------------------------------------------------

#[derive(Default)]
struct BoundedPreview<const MAX_CHARS: usize>(String);

impl<'de, const MAX_CHARS: usize> Deserialize<'de> for BoundedPreview<MAX_CHARS> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PreviewVisitor<const N: usize>;
        impl<'de, const N: usize> Visitor<'de> for PreviewVisitor<N> {
            type Value = BoundedPreview<N>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string or ignorable JSON value")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(BoundedPreview(truncate_chars(v.trim(), N)))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(BoundedPreview(truncate_chars(v.trim(), N)))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(BoundedPreview(String::new()))
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(BoundedPreview(String::new()))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(BoundedPreview(String::new()))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(BoundedPreview(String::new()))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(BoundedPreview(String::new()))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(BoundedPreview(String::new()))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(BoundedPreview(String::new()))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(BoundedPreview(String::new()))
            }
        }
        deserializer.deserialize_any(PreviewVisitor::<MAX_CHARS>)
    }
}

#[derive(Default)]
struct FlexText(Option<String>);

impl<'de> Deserialize<'de> for FlexText {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FlexVisitor;
        impl<'de> Visitor<'de> for FlexVisitor {
            type Value = FlexText;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("string, object with label, or null")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(FlexText(non_empty_trimmed(Some(v))))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(FlexText(non_empty_trimmed(Some(&v))))
            }
            fn visit_bool<E: de::Error>(self, b: bool) -> Result<Self::Value, E> {
                Ok(FlexText(Some(if b { "true" } else { "false" }.to_owned())))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(FlexText(Some(v.to_string())))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(FlexText(Some(v.to_string())))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(FlexText(None))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(FlexText(None))
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(FlexText(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(FlexText(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut found: Option<String> = None;
                while let Some(key) = map.next_key::<String>()? {
                    if matches!(key.as_str(), "kind" | "verdict" | "status" | "state" | "label")
                        && found.is_none()
                    {
                        let val: BoundedPreview<120> = map.next_value()?;
                        if !val.0.is_empty() {
                            found = Some(val.0);
                        }
                    } else {
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
                Ok(FlexText(found))
            }
        }
        deserializer.deserialize_any(FlexVisitor)
    }
}

// ---------------------------------------------------------------------------
// Lightweight JSON schemas for SQLite objects
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct DecisionWorkLite {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Deserialize)]
struct DecisionContinuationLite {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    purpose: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

impl DecisionContinuationLite {
    fn detail(&self) -> String {
        non_empty_trimmed(self.purpose.as_deref())
            .or_else(|| non_empty_trimmed(self.reason.as_deref()))
            .unwrap_or_default()
    }
}

#[derive(Deserialize)]
struct DecisionMaintenanceSubLite {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    question: Option<String>,
}

impl DecisionMaintenanceSubLite {
    fn summary(&self) -> Option<String> {
        let kind = non_empty_trimmed(self.kind.as_deref())?;
        let detail = non_empty_trimmed(self.reason.as_deref())
            .or_else(|| non_empty_trimmed(self.question.as_deref()));
        match detail {
            Some(d) => Some(format!("{kind}: {}", collapse_single_line(&d, 140))),
            None => Some(kind),
        }
    }
}

#[derive(Deserialize)]
struct DecisionMaintenanceLite {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    character: Option<DecisionMaintenanceSubLite>,
    #[serde(default)]
    archive: Option<DecisionMaintenanceSubLite>,
}

impl DecisionMaintenanceLite {
    fn summary(&self) -> Option<String> {
        let kind = non_empty_trimmed(self.kind.as_deref());
        let char_s = self
            .character
            .as_ref()
            .and_then(DecisionMaintenanceSubLite::summary);
        let arch_s = self
            .archive
            .as_ref()
            .and_then(DecisionMaintenanceSubLite::summary);
        let mut parts = Vec::new();
        if let Some(c) = char_s {
            parts.push(format!("character={c}"));
        }
        if let Some(a) = arch_s {
            parts.push(format!("archive={a}"));
        }
        if !parts.is_empty() {
            return Some(parts.join("; "));
        }
        let reason = non_empty_trimmed(self.reason.as_deref());
        match (kind, reason) {
            (Some(k), Some(r)) => Some(format!("{k}: {}", collapse_single_line(&r, 160))),
            (Some(k), None) => Some(k),
            (None, Some(r)) => Some(collapse_single_line(&r, 160)),
            (None, None) => None,
        }
    }
}

#[derive(Deserialize)]
struct DecisionNextModelLite {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    candidate: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

impl DecisionNextModelLite {
    fn summary(&self) -> Option<String> {
        let kind = non_empty_trimmed(self.kind.as_deref())?;
        let target = non_empty_trimmed(self.candidate.as_deref())
            .or_else(|| non_empty_trimmed(self.model.as_deref()));
        let reason = non_empty_trimmed(self.reason.as_deref());
        match (target, reason) {
            (Some(t), Some(r)) => Some(format!("{kind} {t} ({})", collapse_single_line(&r, 140))),
            (Some(t), None) => Some(format!("{kind} {t}")),
            (None, Some(r)) => Some(format!("{kind}: {}", collapse_single_line(&r, 140))),
            (None, None) => Some(kind),
        }
    }
}

#[derive(Deserialize)]
struct DecisionAppraisalLite {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

impl DecisionAppraisalLite {
    fn summary(&self) -> Option<String> {
        let kind = non_empty_trimmed(self.kind.as_deref())?;
        match non_empty_trimmed(self.reason.as_deref()) {
            Some(r) => Some(format!("{kind}: {}", collapse_single_line(&r, 140))),
            None => Some(kind),
        }
    }
}

#[derive(Deserialize)]
struct DecisionNextContextLite {
    #[serde(default)]
    working_note: Option<String>,
    #[serde(default)]
    appraisal: Option<DecisionAppraisalLite>,
}

/// Summary-mode operation parser: extracts `tool` while skipping giant
/// `workspace.write` / `asset.write` `input` payloads via `IgnoredAny`.
struct DecisionOpSummaryLite {
    tool: String,
}

impl<'de> Deserialize<'de> for DecisionOpSummaryLite {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OpVisitor;
        impl<'de> Visitor<'de> for OpVisitor {
            type Value = DecisionOpSummaryLite;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("decision operation object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut tool = String::new();
                while let Some(key) = map.next_key::<String>()? {
                    if key == "tool" {
                        tool = map.next_value::<BoundedPreview<128>>()?.0;
                    } else {
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
                Ok(DecisionOpSummaryLite { tool })
            }
        }
        deserializer.deserialize_map(OpVisitor)
    }
}

#[derive(Deserialize)]
struct DecisionSummaryLite {
    #[serde(default)]
    reply: Option<String>,
    #[serde(default)]
    reply_to: Option<String>,
    #[serde(default)]
    work: Option<DecisionWorkLite>,
    #[serde(default)]
    continuation: Option<DecisionContinuationLite>,
    #[serde(default)]
    maintenance: Option<DecisionMaintenanceLite>,
    #[serde(default)]
    next_model: Option<DecisionNextModelLite>,
    #[serde(default)]
    next_context: Option<DecisionNextContextLite>,
    #[serde(default)]
    operations: Vec<DecisionOpSummaryLite>,
}

/// Detail-mode operation parser for `FlowDetail::TurnResponse`: extracts concise
/// summaries for every operation without allocating huge file bodies.
struct DecisionOpDetailLite {
    id: String,
    tool: String,
    summary: String,
}

#[derive(Default)]
struct OpDetailInputLite {
    to: Option<String>,
    text: Option<String>,
    path: Option<String>,
    program: Option<String>,
    arguments: Vec<String>,
    installation: Option<String>,
    reference: Option<String>,
    title: Option<String>,
    criterion: Option<String>,
    verdict: Option<String>,
    kind: Option<String>,
    offer: Option<String>,
    query: Option<String>,
    reason: Option<String>,
}

impl<'de> Deserialize<'de> for OpDetailInputLite {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DetailInputVisitor;
        impl<'de> Visitor<'de> for DetailInputVisitor {
            type Value = OpDetailInputLite;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("operation input object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = OpDetailInputLite::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "to" | "persona" => {
                            let val: BoundedPreview<120> = map.next_value()?;
                            if !val.0.is_empty() && out.to.is_none() {
                                out.to = Some(val.0);
                            }
                        }
                        "text" | "finding" => {
                            let val: BoundedPreview<200> = map.next_value()?;
                            if !val.0.is_empty() && out.text.is_none() {
                                out.text = Some(val.0);
                            }
                        }
                        "path" => {
                            let val: BoundedPreview<200> = map.next_value()?;
                            if !val.0.is_empty() {
                                out.path = Some(val.0);
                            }
                        }
                        "program" => {
                            let val: BoundedPreview<120> = map.next_value()?;
                            if !val.0.is_empty() {
                                out.program = Some(val.0);
                            }
                        }
                        "arguments" => {
                            let args: Vec<BoundedPreview<140>> =
                                map.next_value().unwrap_or_default();
                            out.arguments = args.into_iter().take(6).map(|b| b.0).collect();
                        }
                        "installation" => {
                            let val: BoundedPreview<120> = map.next_value()?;
                            if !val.0.is_empty() {
                                out.installation = Some(val.0);
                            }
                        }
                        "reference" | "delivery" | "outcome" => {
                            let val: BoundedPreview<140> = map.next_value()?;
                            if !val.0.is_empty() && out.reference.is_none() {
                                out.reference = Some(val.0);
                            }
                        }
                        "title" => {
                            let val: BoundedPreview<160> = map.next_value()?;
                            if !val.0.is_empty() {
                                out.title = Some(val.0);
                            }
                        }
                        "criterion" => {
                            let val: BoundedPreview<160> = map.next_value()?;
                            if !val.0.is_empty() {
                                out.criterion = Some(val.0);
                            }
                        }
                        "verdict" => {
                            let val: FlexText = map.next_value()?;
                            if val.0.is_some() {
                                out.verdict = val.0;
                            }
                        }
                        "kind" => {
                            let val: BoundedPreview<80> = map.next_value()?;
                            if !val.0.is_empty() {
                                out.kind = Some(val.0);
                            }
                        }
                        "offer" => {
                            let val: BoundedPreview<120> = map.next_value()?;
                            if !val.0.is_empty() {
                                out.offer = Some(val.0);
                            }
                        }
                        "query" => {
                            let val: BoundedPreview<160> = map.next_value()?;
                            if !val.0.is_empty() {
                                out.query = Some(val.0);
                            }
                        }
                        "reason" => {
                            let val: BoundedPreview<180> = map.next_value()?;
                            if !val.0.is_empty() {
                                out.reason = Some(val.0);
                            }
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(out)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OpDetailInputLite::default())
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OpDetailInputLite::default())
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OpDetailInputLite::default())
            }
        }
        deserializer.deserialize_any(DetailInputVisitor)
    }
}

impl OpDetailInputLite {
    fn summarize(&self, tool: &str) -> String {
        let raw = match tool {
            "peer.message" => match (&self.to, &self.text) {
                (Some(to), Some(text)) => format!("to {to}: {}", collapse_single_line(text, 160)),
                (Some(to), None) => format!("to {to}"),
                (None, Some(text)) => collapse_single_line(text, 180),
                (None, None) => String::new(),
            },
            "command.local" => {
                let prog = self.program.as_deref().unwrap_or("local");
                format!(
                    "$ {}",
                    format_command_line(prog, &self.arguments, Some(OP_SUMMARY_MAX_CHARS))
                )
            }
            "command.run" => {
                let prog = self.installation.as_deref().unwrap_or("command.run");
                format_command_line(prog, &self.arguments, Some(OP_SUMMARY_MAX_CHARS))
            }
            "result.review" => match (&self.verdict, &self.criterion) {
                (Some(v), Some(c)) => format!("{v} \u{00b7} {}", collapse_single_line(c, 160)),
                (Some(v), None) => v.clone(),
                (None, Some(c)) => collapse_single_line(c, 180),
                (None, None) => String::new(),
            },
            "work.handoff" => {
                let kind = self.kind.as_deref().unwrap_or("handoff");
                let target = self
                    .to
                    .as_deref()
                    .or(self.offer.as_deref())
                    .or(self.reference.as_deref())
                    .unwrap_or("");
                if target.is_empty() {
                    kind.to_owned()
                } else {
                    format!("{kind} \u{2192} {target}")
                }
            }
            _ => self
                .path
                .as_deref()
                .or(self.title.as_deref())
                .or(self.reference.as_deref())
                .or(self.query.as_deref())
                .or(self.to.as_deref())
                .or(self.reason.as_deref())
                .or(self.text.as_deref())
                .map(|s| collapse_single_line(s, OP_SUMMARY_MAX_CHARS))
                .unwrap_or_default(),
        };
        truncate_chars(&raw, OP_SUMMARY_MAX_CHARS)
    }
}

impl<'de> Deserialize<'de> for DecisionOpDetailLite {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OpDetailVisitor;
        impl<'de> Visitor<'de> for OpDetailVisitor {
            type Value = DecisionOpDetailLite;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("decision operation detail object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut id = String::new();
                let mut tool = String::new();
                let mut input: Option<OpDetailInputLite> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "id" => id = map.next_value::<BoundedPreview<120>>()?.0,
                        "tool" => tool = map.next_value::<BoundedPreview<120>>()?.0,
                        "input" => input = Some(map.next_value::<OpDetailInputLite>()?),
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                let summary = input
                    .as_ref()
                    .map(|inp| inp.summarize(&tool))
                    .unwrap_or_default();
                Ok(DecisionOpDetailLite { id, tool, summary })
            }
        }
        deserializer.deserialize_map(OpDetailVisitor)
    }
}

#[derive(Deserialize)]
struct DecisionDetailLite {
    #[serde(default)]
    reply: Option<String>,
    #[serde(default)]
    reply_to: Option<String>,
    #[serde(default)]
    work: Option<DecisionWorkLite>,
    #[serde(default)]
    continuation: Option<DecisionContinuationLite>,
    #[serde(default)]
    maintenance: Option<DecisionMaintenanceLite>,
    #[serde(default)]
    next_model: Option<DecisionNextModelLite>,
    #[serde(default)]
    next_context: Option<DecisionNextContextLite>,
    #[serde(default)]
    operations: Vec<DecisionOpDetailLite>,
}

fn derive_headline(
    reply: Option<&str>,
    work_reason: &str,
    continuation_detail: &str,
    stance_effect: Option<&str>,
    work_status: &str,
) -> String {
    let raw = non_empty_trimmed(reply)
        .or_else(|| non_empty_trimmed(Some(work_reason)))
        .or_else(|| non_empty_trimmed(Some(continuation_detail)))
        .or_else(|| non_empty_trimmed(stance_effect))
        .or_else(|| non_empty_trimmed(Some(work_status)))
        .unwrap_or_default();
    collapse_single_line(&raw, HEADLINE_MAX_CHARS)
}

#[derive(Deserialize)]
struct StreamFieldLite {
    #[serde(default)]
    bytes: u64,
    #[serde(default)]
    excerpt: Option<String>,
    #[serde(default)]
    excerpt_complete: Option<bool>,
    #[serde(default)]
    object: Option<String>,
}

#[derive(Default)]
struct SuppliedFileFieldLite {
    reference: Option<String>,
    object: Option<String>,
}

impl<'de> Deserialize<'de> for SuppliedFileFieldLite {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SuppliedVisitor;
        impl<'de> Visitor<'de> for SuppliedVisitor {
            type Value = SuppliedFileFieldLite;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("supplied file reference string or object")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                let s = v.trim().to_owned();
                let obj = if s.starts_with("object:") {
                    Some(s.clone())
                } else {
                    None
                };
                Ok(SuppliedFileFieldLite {
                    reference: if s.is_empty() { None } else { Some(s) },
                    object: obj,
                })
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = SuppliedFileFieldLite::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "reference" => {
                            out.reference = map.next_value::<Option<String>>()?;
                        }
                        "object" => {
                            out.object = map.next_value::<Option<String>>()?;
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(out)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(SuppliedFileFieldLite::default())
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(SuppliedFileFieldLite::default())
            }
        }
        deserializer.deserialize_any(SuppliedVisitor)
    }
}

#[derive(Deserialize)]
struct OutputFileFieldLite {
    #[serde(default)]
    object: Option<String>,
    #[serde(default)]
    bytes: Option<u64>,
}

#[derive(Deserialize)]
struct CommandHostLite {
    #[serde(default)]
    directory_mode: Option<String>,
    #[serde(default)]
    working_directory: Option<String>,
}

#[derive(Deserialize)]
struct CommandIntentLite {
    #[serde(default)]
    program: Option<String>,
    #[serde(default)]
    directory: Option<String>,
}

#[derive(Deserialize)]
struct CommandReceivingLite {
    #[serde(default)]
    delivery: Option<String>,
}

#[derive(Deserialize)]
struct CommandRunBodyLite {
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    origin: Option<String>,
    #[serde(default)]
    engine: Option<String>,
    #[serde(default)]
    actor: Option<String>,
    #[serde(default)]
    work: Option<String>,
    #[serde(default)]
    invocation: Option<String>,
    #[serde(default)]
    operation: Option<String>,
    #[serde(default)]
    argv0: Option<String>,
    #[serde(default)]
    arguments: Vec<String>,
    #[serde(default)]
    host: Option<CommandHostLite>,
    #[serde(default)]
    intent: Option<CommandIntentLite>,
    #[serde(default)]
    started: Option<i64>,
    #[serde(default)]
    finished: Option<i64>,
    #[serde(default)]
    exit_code: Option<i64>,
    #[serde(default)]
    signal: Option<i64>,
    #[serde(default)]
    timed_out: bool,
    #[serde(default)]
    cancelled: bool,
    #[serde(default)]
    process_started: Option<bool>,
    #[serde(default)]
    process_succeeded: Option<bool>,
    #[serde(default)]
    success: Option<bool>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    outputs: BTreeMap<String, OutputFileFieldLite>,
    #[serde(default)]
    missing_outputs: Vec<String>,
    #[serde(default)]
    files_supplied: BTreeMap<String, SuppliedFileFieldLite>,
    #[serde(default)]
    receiving: Option<CommandReceivingLite>,
    #[serde(default)]
    stdout: Option<StreamFieldLite>,
    #[serde(default)]
    stderr: Option<StreamFieldLite>,
}

#[derive(Deserialize)]
struct OutboxOpInputLite {
    #[serde(default)]
    program: Option<String>,
    #[serde(default)]
    installation: Option<String>,
    #[serde(default)]
    arguments: Vec<String>,
    #[serde(default)]
    directory: Option<String>,
    #[serde(default)]
    receiving: Option<CommandReceivingLite>,
}

#[derive(Deserialize)]
struct OutboxOpLite {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    tool: Option<String>,
    #[serde(default)]
    input: Option<OutboxOpInputLite>,
}

#[derive(Deserialize)]
struct InstallationBodyLite {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    engine: Option<String>,
}

#[derive(Deserialize)]
struct ParticipationBodyLite {
    #[serde(default)]
    persona: Option<String>,
    #[serde(default)]
    work: Option<String>,
    #[serde(default)]
    cursor: Option<i64>,
    #[serde(default)]
    turn: Option<u64>,
    #[serde(default)]
    continuation: Option<DecisionContinuationLite>,
    #[serde(default)]
    last_judgment: Option<DecisionWorkLite>,
    #[serde(default)]
    tools: Vec<String>,
}

#[derive(Deserialize)]
struct AssetBodyLite {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    blob: Option<String>,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    last_content_author: Option<String>,
    #[serde(default)]
    created_by: Option<String>,
}

#[derive(Deserialize)]
struct DeliveryBodyLite {
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    supported_use: Option<String>,
    #[serde(default)]
    work: Option<String>,
    #[serde(default)]
    artifacts: Vec<String>,
}

#[derive(Deserialize)]
struct PackageMemberLite {
    #[serde(default)]
    reference: Option<String>,
}

#[derive(Deserialize)]
struct PackageSubjectLite {
    #[serde(default)]
    delivery: Option<String>,
    #[serde(default)]
    artifacts: Vec<String>,
    #[serde(default)]
    members: BTreeMap<String, PackageMemberLite>,
}

#[derive(Deserialize)]
struct PackageReviewBodyLite {
    #[serde(default)]
    reference: Option<String>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    author_kind: Option<String>,
    #[serde(default)]
    work: Option<String>,
    #[serde(default)]
    criterion: Option<String>,
    #[serde(default)]
    finding: Option<String>,
    #[serde(default)]
    verdict: FlexText,
    #[serde(default)]
    subject: Option<PackageSubjectLite>,
}

#[derive(Deserialize)]
struct RequesterReviewLite {
    #[serde(default)]
    delivery: Option<String>,
    #[serde(default)]
    accepted: Option<bool>,
}

#[derive(Deserialize)]
struct AcceptanceDecisionLite {
    #[serde(default)]
    delivery: Option<String>,
    #[serde(default)]
    accepted: Option<bool>,
    #[serde(default)]
    rejected: Option<bool>,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    text: Option<String>,
}

struct AttachmentItemLite {
    reference: Option<String>,
    path: Option<String>,
}

impl<'de> Deserialize<'de> for AttachmentItemLite {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct AttVisitor;
        impl<'de> Visitor<'de> for AttVisitor {
            type Value = AttachmentItemLite;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("attachment reference string or object")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(AttachmentItemLite {
                    reference: non_empty_trimmed(Some(v)),
                    path: None,
                })
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut reference = None;
                let mut path = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "reference" | "content_reference" | "asset" | "object" => {
                            let val: BoundedPreview<180> = map.next_value()?;
                            if !val.0.is_empty() && reference.is_none() {
                                reference = Some(val.0);
                            }
                        }
                        "path" | "file" | "name" => {
                            let val: BoundedPreview<200> = map.next_value()?;
                            if !val.0.is_empty() && path.is_none() {
                                path = Some(val.0);
                            }
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(AttachmentItemLite { reference, path })
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(AttachmentItemLite {
                    reference: None,
                    path: None,
                })
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(AttachmentItemLite {
                    reference: None,
                    path: None,
                })
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(AttachmentItemLite {
                    reference: None,
                    path: None,
                })
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(AttachmentItemLite {
                    reference: None,
                    path: None,
                })
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(AttachmentItemLite {
                    reference: None,
                    path: None,
                })
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(AttachmentItemLite {
                    reference: None,
                    path: None,
                })
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(AttachmentItemLite {
                    reference: None,
                    path: None,
                })
            }
        }
        deserializer.deserialize_any(AttVisitor)
    }
}

#[derive(Default, Deserialize)]
struct EventBodyLite {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    contribution: Option<String>,
    #[serde(default)]
    commitment: Option<String>,
    #[serde(default)]
    need: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    accepted: Option<bool>,
    #[serde(default)]
    accept: Option<bool>,
    #[serde(default)]
    position: FlexText,
    #[serde(default)]
    terms: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    criterion: Option<String>,
    #[serde(default)]
    finding: Option<String>,
    #[serde(default)]
    verdict: FlexText,
    #[serde(default)]
    reply_to: Option<String>,
    #[serde(default)]
    reference: Option<String>,
    #[serde(default)]
    references: Vec<String>,
    #[serde(default)]
    artifacts: Option<Vec<AttachmentItemLite>>,
    #[serde(default)]
    deliveries: Vec<String>,
    #[serde(default)]
    evidence: Vec<String>,
    #[serde(default)]
    attachments: Vec<AttachmentItemLite>,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    surface: Option<String>,
    #[serde(default)]
    effective_model: Option<String>,
    #[serde(default)]
    effective_model_name: Option<String>,
    #[serde(default)]
    status: FlexText,
    #[serde(default)]
    milestone: Option<String>,
    #[serde(default)]
    question: Option<String>,
    #[serde(default)]
    options: Option<Vec<BoundedPreview<160>>>,
    #[serde(default)]
    asset: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    content_author: Option<String>,
    #[serde(default)]
    recipient: Option<String>,
    #[serde(default)]
    recipient_kind: Option<String>,
    #[serde(default)]
    delivery: Option<String>,
    #[serde(default)]
    receipt: Option<String>,
    #[serde(default)]
    program: Option<String>,
    #[serde(default)]
    purpose: Option<String>,
    #[serde(default)]
    success: Option<bool>,
    #[serde(default)]
    timed_out: bool,
    #[serde(default)]
    cancelled: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    prior_offer: Option<String>,
    #[serde(default)]
    outcome: Option<String>,
    #[serde(default)]
    agreement: Option<String>,
    #[serde(default)]
    human_request: Option<String>,
    #[serde(default)]
    brief: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    record: Option<DeliveryBodyLite>,
    #[serde(default)]
    decision: Option<AcceptanceDecisionLite>,
    #[serde(default)]
    review: Option<RequesterReviewLite>,
    #[serde(default)]
    tool: Option<String>,
    #[serde(default)]
    operation: Option<String>,
}

impl EventBodyLite {
    fn collect_references(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut push_ref = |s: &str| {
            let trimmed = s.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
                out.push(trimmed.to_owned());
            }
        };

        for r in &self.references {
            push_ref(r);
        }
        if let Some(r) = &self.reference {
            push_ref(r);
        }
        if let Some(r) = &self.asset {
            push_ref(r);
        }
        if let Some(r) = &self.delivery {
            push_ref(r);
        }
        if let Some(r) = &self.receipt {
            push_ref(r);
        }
        if let Some(r) = &self.outcome {
            push_ref(r);
        }
        if let Some(r) = &self.agreement {
            push_ref(r);
        }
        if let Some(r) = &self.human_request {
            push_ref(r);
        }
        if let Some(r) = &self.brief {
            push_ref(r);
        }
        if let Some(r) = &self.prior_offer {
            push_ref(r);
        }
        if let Some(dec) = &self.decision {
            if let Some(d) = &dec.delivery {
                push_ref(d);
            }
        }
        if let Some(rev) = &self.review {
            if let Some(d) = &rev.delivery {
                push_ref(d);
            }
        }
        if let Some(arts) = &self.artifacts {
            for att in arts {
                if let Some(r) = &att.reference {
                    push_ref(r);
                }
            }
        }
        for r in &self.deliveries {
            push_ref(r);
        }
        for r in &self.evidence {
            push_ref(r);
        }
        for att in &self.attachments {
            if let Some(r) = &att.reference {
                push_ref(r);
            }
        }
        out
    }

    fn primary_text(&self) -> String {
        for candidate in [
            self.text.as_deref(),
            self.finding.as_deref(),
            self.action.as_deref(),
            self.purpose.as_deref(),
            self.question.as_deref(),
            self.milestone.as_deref(),
        ] {
            if let Some(text) = non_empty_trimmed(candidate) {
                return text;
            }
        }
        if let Some(commitment) = non_empty_trimmed(self.commitment.as_deref()) {
            if let Some(reason) = non_empty_trimmed(self.reason.as_deref()) {
                if reason != commitment {
                    return format!("{commitment}\n\nReason: {reason}");
                }
            }
            return commitment;
        }
        for candidate in [
            self.contribution.as_deref(),
            self.reason.as_deref(),
            self.terms.as_deref(),
            self.summary.as_deref(),
            self.description.as_deref(),
            self.need.as_deref(),
            self.title.as_deref(),
            self.criterion.as_deref(),
        ] {
            if let Some(text) = non_empty_trimmed(candidate) {
                return text;
            }
        }
        if let Some(rec) = &self.record {
            if let Some(text) = non_empty_trimmed(rec.supported_use.as_deref())
                .or_else(|| non_empty_trimmed(rec.title.as_deref()))
            {
                return text;
            }
        }
        if let Some(dec) = &self.decision {
            if let Some(text) = non_empty_trimmed(dec.note.as_deref())
                .or_else(|| non_empty_trimmed(dec.reason.as_deref()))
                .or_else(|| non_empty_trimmed(dec.text.as_deref()))
            {
                return text;
            }
        }
        String::new()
    }
}

// ---------------------------------------------------------------------------
// Internal stored records inside FlowEngine
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct ProducerInfo {
    author: String,
    path: String,
}

#[derive(Clone)]
struct DeliveryMeta {
    handle: String,
    work_id: String,
    owner: String,
    title: String,
    scope: String,
    supported_use: String,
    artifacts: Vec<String>,
    created: i64,
}

#[derive(Clone)]
struct PackageReviewMeta {
    handle: String,
    work_id: String,
    author: String,
    from_is_operator: bool,
    criterion: String,
    finding: String,
    verdict: Option<String>,
    subject_delivery: Option<String>,
    subject_artifacts: Vec<String>,
    created: i64,
}

#[derive(Clone)]
struct ParticipationTurn {
    rowid: i64,
    work_id: String,
    actor: String,
    invocation_id: String,
    turn_no: u64,
    cursor_seq: i64,
    accepted_at: i64,
    work_status: String,
    work_reason: String,
    continuation_kind: String,
    continuation_detail: String,
    tools: Vec<String>,
}

#[derive(Clone)]
struct RawSuppliedFile {
    path: String,
    reference: Option<String>,
    object_hex: Option<String>,
}

#[derive(Clone)]
struct RawCommandRun {
    rowid: i64,
    id: u64,
    created: i64,
    finished: i64,
    work_id: String,
    actor: String,
    from_is_operator: bool,
    invocation_id: Option<String>,
    operation_id: Option<String>,
    receipt_handle: String,
    receipt_digest: String,
    tool: String,
    program: String,
    command_line: String,
    directory_mode: String,
    working_directory: String,
    exit_code: Option<i64>,
    signal: Option<i64>,
    timed_out: bool,
    cancelled: bool,
    success: bool,
    problem: bool,
    elapsed_ms: Option<u64>,
    error: Option<String>,
    stdout_preview: String,
    stderr_preview: String,
    stdout_bytes: u64,
    stderr_bytes: u64,
    stdout_complete: bool,
    stderr_complete: bool,
    stdout_object: Option<String>,
    stderr_object: Option<String>,
    outputs: Vec<String>,
    missing_outputs: Vec<String>,
    receiving_delivery: Option<String>,
    files_supplied: Vec<RawSuppliedFile>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkcellTaskMeta {
    surface: Option<String>,
    effective_model: Option<String>,
    effective_model_name: Option<String>,
}

#[derive(Clone)]
struct RawEvent {
    seq: i64,
    work_id: String,
    raw_actor: String,
    raw_target: String,
    kind: String,
    digest: String,
    invocation_id: Option<String>,
    created: i64,
    // Extracted lightweight fields (no giant JSON retained)
    primary_text: String,
    title: Option<String>,
    commitment: Option<String>,
    reason: Option<String>,
    criterion: Option<String>,
    finding: Option<String>,
    verdict: Option<String>,
    state: Option<String>,
    accepted: Option<bool>,
    reply_to: Option<String>,
    reference: Option<String>,
    references: Vec<String>,
    attachment_paths: Vec<String>,
    asset_path: Option<String>,
    content_author: Option<String>,
    recipient: Option<String>,
    recipient_kind: Option<String>,
    delivery_ref: Option<String>,
    receipt_ref: Option<String>,
    program: Option<String>,
    purpose: Option<String>,
    check_success: Option<bool>,
    check_timed_out: bool,
    check_cancelled: bool,
    check_error: Option<String>,
    handoff_from: Option<String>,
    handoff_to: Option<String>,
    delivery_title: Option<String>,
    delivery_scope: Option<String>,
    delivery_supported_use: Option<String>,
    delivery_artifacts: Vec<String>,
    acceptance_delivery: Option<String>,
    acceptance_rejected: Option<bool>,
    review_delivery: Option<String>,
    review_accepted: Option<bool>,
    workcell_task_id: Option<String>,
    workcell_surface: Option<String>,
    workcell_effective_model: Option<String>,
    workcell_effective_model_name: Option<String>,
    workcell_status: Option<String>,
    workcell_milestone: Option<String>,
    workcell_summary: Option<String>,
    workcell_question: Option<String>,
}

// ---------------------------------------------------------------------------
// Core FlowEngine (runs exclusively on FlowWorker thread)
// ---------------------------------------------------------------------------

struct FlowEngine {
    root: PathBuf,
    conn: Option<Connection>,
    shutdown_flag: Arc<AtomicBool>,
    interrupt_slot: Arc<Mutex<Option<InterruptHandle>>>,
    last_data_version: Option<i64>,
    initialized: bool,
    generation: u64,

    max_version_rowid: i64,
    max_event_seq: i64,
    max_accepted_updated: i64,
    max_accepted_at_max_count: i64,

    min_cmd_rowid: Option<i64>,
    min_event_seq: Option<i64>,
    min_turn_updated: Option<i64>,
    min_part_rowid: Option<i64>,

    has_older_cmds: bool,
    has_older_events: bool,
    has_older_turns: bool,

    turns_by_inv: HashMap<String, Arc<TurnResponseSummary>>,
    parts_by_rowid: BTreeMap<i64, ParticipationTurn>,
    commands_by_rowid: BTreeMap<i64, RawCommandRun>,
    cmd_seq_by_inv_op: HashMap<(String, String), i64>,
    cmd_seq_by_inv: HashMap<String, i64>,
    events_by_seq: BTreeMap<i64, RawEvent>,

    asset_producers: HashMap<String, ProducerInfo>,
    object_producers: HashMap<String, ProducerInfo>,
    deliveries_by_handle: HashMap<String, DeliveryMeta>,
    delivery_versions: BTreeMap<i64, DeliveryMeta>,
    reviews_by_handle: HashMap<String, PackageReviewMeta>,
    review_versions: BTreeMap<i64, PackageReviewMeta>,
    workcell_tasks: HashMap<String, WorkcellTaskMeta>,
    workcell_task_clock: u64,
    workcell_task_seen: HashMap<String, u64>,
    needs_shrink: bool,

    portable_excerpt_cache: HashMap<String, (String, bool)>,
    portable_excerpt_order: VecDeque<String>,
    installation_name_cache: HashMap<String, String>,
    installation_name_order: VecDeque<String>,

    live_commands: Vec<(Option<String>, Arc<CommandRunSummary>)>,
    live_signature: Vec<(String, String)>,
}

impl Drop for FlowEngine {
    fn drop(&mut self) {
        self.clear_interrupt_handle();
    }
}

impl FlowEngine {
    fn new(
        root: PathBuf,
        shutdown_flag: Arc<AtomicBool>,
        interrupt_slot: Arc<Mutex<Option<InterruptHandle>>>,
    ) -> Self {
        Self {
            root,
            conn: None,
            shutdown_flag,
            interrupt_slot,
            last_data_version: None,
            initialized: false,
            generation: 0,
            max_version_rowid: 0,
            max_event_seq: 0,
            max_accepted_updated: 0,
            max_accepted_at_max_count: 0,
            min_cmd_rowid: None,
            min_event_seq: None,
            min_turn_updated: None,
            min_part_rowid: None,
            has_older_cmds: false,
            has_older_events: false,
            has_older_turns: false,
            turns_by_inv: HashMap::new(),
            parts_by_rowid: BTreeMap::new(),
            commands_by_rowid: BTreeMap::new(),
            cmd_seq_by_inv_op: HashMap::new(),
            cmd_seq_by_inv: HashMap::new(),
            events_by_seq: BTreeMap::new(),
            asset_producers: HashMap::new(),
            object_producers: HashMap::new(),
            deliveries_by_handle: HashMap::new(),
            delivery_versions: BTreeMap::new(),
            reviews_by_handle: HashMap::new(),
            review_versions: BTreeMap::new(),
            workcell_tasks: HashMap::new(),
            workcell_task_clock: 0,
            workcell_task_seen: HashMap::new(),
            needs_shrink: false,
            portable_excerpt_cache: HashMap::new(),
            portable_excerpt_order: VecDeque::new(),
            installation_name_cache: HashMap::new(),
            installation_name_order: VecDeque::new(),
            live_commands: Vec::new(),
            live_signature: Vec::new(),
        }
    }

    fn clear_interrupt_handle(&self) {
        let mut guard = self
            .interrupt_slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
    }

    fn ensure_connection(&mut self) -> Option<&Connection> {
        if self.shutdown_flag.load(Ordering::Acquire) {
            return None;
        }
        if self.conn.is_none() {
            match open_ro_connection(&self.root) {
                Ok(conn) => {
                    let ih = conn.get_interrupt_handle();
                    {
                        let mut guard = self
                            .interrupt_slot
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        *guard = Some(ih);
                    }
                    if self.shutdown_flag.load(Ordering::Acquire) {
                        self.clear_interrupt_handle();
                        return None;
                    }
                    self.conn = Some(conn);
                    self.last_data_version = None;
                }
                Err(_) => return None,
            }
        }
        self.conn.as_ref()
    }

    fn reset_connection(&mut self) {
        self.clear_interrupt_handle();
        self.conn = None;
        self.last_data_version = None;
        self.needs_shrink = false;
    }

    fn needs_shrink(&self) -> bool {
        self.needs_shrink && self.conn.is_some()
    }

    fn shrink_memory(&mut self) {
        if let Some(conn) = self.conn.as_ref() {
            let _ = conn.execute_batch("PRAGMA shrink_memory;");
        }
        self.needs_shrink = false;
    }

    fn touch_workcell_task(&mut self, task_id: &str) {
        self.workcell_task_clock = self.workcell_task_clock.wrapping_add(1);
        let tick = self.workcell_task_clock;
        self.workcell_task_seen.insert(task_id.to_owned(), tick);
    }

    /// Enforce bounded sliding-window caps after incremental updates so long-running
    /// sessions never grow FlowEngine's in-memory maps unboundedly.
    fn enforce_sliding_window_caps(&mut self) {
        // 1. Keep newest 500 events in `events_by_seq`.
        if self.events_by_seq.len() > MAX_INCREMENTAL_EVENTS {
            while self.events_by_seq.len() > MAX_INCREMENTAL_EVENTS {
                self.events_by_seq.pop_first();
            }
            self.has_older_events = true;
            self.min_event_seq = self.events_by_seq.keys().next().copied();
        }

        // 2. Keep newest 250 turns in `turns_by_inv` (ordered by `(updated, created, inv_id)`).
        if self.turns_by_inv.len() > MAX_INCREMENTAL_TURNS {
            let mut ranked: Vec<(i64, i64, String)> = self
                .turns_by_inv
                .iter()
                .map(|(inv_id, turn)| (turn.updated, turn.created, inv_id.clone()))
                .collect();
            ranked.sort_unstable();
            let drop_count = self.turns_by_inv.len().saturating_sub(MAX_INCREMENTAL_TURNS);
            for (_, _, inv_id) in ranked.into_iter().take(drop_count) {
                self.turns_by_inv.remove(&inv_id);
            }
            self.has_older_turns = true;
            self.min_turn_updated = self.turns_by_inv.values().map(|t| t.updated).min();
        }

        // 3. Keep newest 200 commands in `commands_by_rowid` and prune orphaned seq links.
        if self.commands_by_rowid.len() > MAX_INCREMENTAL_COMMANDS {
            while self.commands_by_rowid.len() > MAX_INCREMENTAL_COMMANDS {
                if let Some((_, evicted)) = self.commands_by_rowid.pop_first() {
                    if let (Some(inv), Some(op)) = (evicted.invocation_id, evicted.operation_id) {
                        self.cmd_seq_by_inv_op.remove(&(inv, op));
                    }
                }
            }
            self.has_older_cmds = true;
            self.min_cmd_rowid = self.commands_by_rowid.keys().next().copied();
            if self.cmd_seq_by_inv.len() > MAX_INCREMENTAL_COMMANDS {
                let live_cmd_invs: HashSet<&str> = self
                    .commands_by_rowid
                    .values()
                    .filter_map(|cmd| cmd.invocation_id.as_deref())
                    .collect();
                self.cmd_seq_by_inv
                    .retain(|inv, _| live_cmd_invs.contains(inv.as_str()));
            }
        }

        // 4. Keep newest 64 workcell tasks in `workcell_tasks`.
        if self.workcell_tasks.len() > MAX_WORKCELL_TASKS {
            for ev in self.events_by_seq.values() {
                if let Some(tid) = ev.workcell_task_id.as_deref() {
                    if self.workcell_tasks.contains_key(tid) {
                        self.workcell_task_clock = self.workcell_task_clock.wrapping_add(1);
                        self.workcell_task_seen
                            .insert(tid.to_owned(), self.workcell_task_clock);
                    }
                }
            }
            let mut ranked: Vec<(u64, String)> = self
                .workcell_tasks
                .keys()
                .map(|tid| {
                    (
                        self.workcell_task_seen.get(tid).copied().unwrap_or(0),
                        tid.clone(),
                    )
                })
                .collect();
            ranked.sort_unstable();
            let drop_count = self.workcell_tasks.len().saturating_sub(MAX_WORKCELL_TASKS);
            for (_, tid) in ranked.into_iter().take(drop_count) {
                self.workcell_tasks.remove(&tid);
                self.workcell_task_seen.remove(&tid);
            }
        }

        // 5. Prune stale entries in `asset_producers` / `object_producers` when > 512.
        if self.asset_producers.len() > MAX_PRODUCER_ENTRIES
            || self.object_producers.len() > MAX_PRODUCER_ENTRIES
        {
            fn mark_ref<'a>(
                r: &'a str,
                live_assets: &mut HashSet<&'a str>,
                live_objects: &mut HashSet<&'a str>,
            ) {
                if r.starts_with("asset:") {
                    live_assets.insert(r);
                    live_assets.insert(strip_rev_suffix(r));
                } else if r.starts_with("object:") {
                    live_objects.insert(strip_object_prefix(r));
                }
            }

            let mut live_assets: HashSet<&str> = HashSet::new();
            let mut live_objects: HashSet<&str> = HashSet::new();

            for cmd in self.commands_by_rowid.values() {
                for supplied in &cmd.files_supplied {
                    if let Some(r) = supplied.reference.as_deref() {
                        mark_ref(r, &mut live_assets, &mut live_objects);
                    }
                    if let Some(hex) = supplied.object_hex.as_deref() {
                        live_objects.insert(strip_object_prefix(hex));
                    }
                }
            }
            for ev in self.events_by_seq.values() {
                if let Some(r) = ev.reference.as_deref() {
                    mark_ref(r, &mut live_assets, &mut live_objects);
                }
                for r in &ev.references {
                    mark_ref(r.as_str(), &mut live_assets, &mut live_objects);
                }
                for art in &ev.delivery_artifacts {
                    mark_ref(art.as_str(), &mut live_assets, &mut live_objects);
                }
            }
            for del in self.delivery_versions.values() {
                for art in &del.artifacts {
                    mark_ref(art.as_str(), &mut live_assets, &mut live_objects);
                }
            }
            for rev in self.review_versions.values() {
                for art in &rev.subject_artifacts {
                    mark_ref(art.as_str(), &mut live_assets, &mut live_objects);
                }
            }

            if self.asset_producers.len() > MAX_PRODUCER_ENTRIES {
                self.asset_producers
                    .retain(|k, _| live_assets.contains(k.as_str()));
                if self.asset_producers.len() > MAX_PRODUCER_ENTRIES {
                    let excess = self.asset_producers.len() - MAX_PRODUCER_ENTRIES;
                    let mut keys: Vec<String> = self.asset_producers.keys().cloned().collect();
                    keys.sort_unstable();
                    for k in keys.into_iter().take(excess) {
                        self.asset_producers.remove(&k);
                    }
                }
            }
            if self.object_producers.len() > MAX_PRODUCER_ENTRIES {
                self.object_producers
                    .retain(|k, _| live_objects.contains(k.as_str()));
                if self.object_producers.len() > MAX_PRODUCER_ENTRIES {
                    let excess = self.object_producers.len() - MAX_PRODUCER_ENTRIES;
                    let mut keys: Vec<String> = self.object_producers.keys().cloned().collect();
                    keys.sort_unstable();
                    for k in keys.into_iter().take(excess) {
                        self.object_producers.remove(&k);
                    }
                }
            }
        }
    }

    fn refresh(&mut self) -> Option<Arc<FlowLedger>> {
        self.ensure_connection()?;

        // Ultra-fast PRAGMA data_version check (< 0.01 ms) outside any transaction.
        let data_version: i64 = match self
            .conn
            .as_ref()?
            .query_row("PRAGMA data_version", [], |row| row.get(0))
        {
            Ok(dv) => dv,
            Err(_) => {
                self.reset_connection();
                return None;
            }
        };

        if self.initialized && self.last_data_version == Some(data_version) {
            return None;
        }

        let conn = self.conn.take()?;
        let outcome = self.refresh_with_conn(&conn);
        match outcome {
            Ok(changed) => {
                self.conn = Some(conn);
                self.last_data_version = Some(data_version);
                self.needs_shrink = true;
                if changed {
                    Some(self.publish())
                } else {
                    None
                }
            }
            Err(_) => {
                // Drop connection on unexpected error so next nudge reconnects cleanly.
                self.clear_interrupt_handle();
                self.last_data_version = None;
                self.needs_shrink = false;
                None
            }
        }
    }

    fn refresh_with_conn(&mut self, conn: &Connection) -> rusqlite::Result<bool> {
        let tx = ReadTxGuard::begin(conn)?;

        let cur_max_ver: i64 = conn
            .prepare_cached("SELECT COALESCE(MAX(rowid), 0) FROM versions")?
            .query_row([], |r| r.get(0))?;
        let cur_max_evt: i64 = conn
            .prepare_cached("SELECT COALESCE(MAX(seq), 0) FROM events")?
            .query_row([], |r| r.get(0))?;
        let cur_max_acc_upd: i64 = conn
            .prepare_cached(
                "SELECT COALESCE(MAX(updated), 0) FROM invocations WHERE state = 'accepted'",
            )?
            .query_row([], |r| r.get(0))?;
        let cur_acc_at_max: i64 = if cur_max_acc_upd > 0 {
            conn.prepare_cached(
                "SELECT COUNT(*) FROM invocations WHERE state = 'accepted' AND updated = ?1",
            )?
            .query_row(params![cur_max_acc_upd], |r| r.get(0))?
        } else {
            0
        };

        let changed = if !self.initialized {
            self.load_initial(conn)?;
            self.enforce_sliding_window_caps();
            self.max_version_rowid = cur_max_ver;
            self.max_event_seq = cur_max_evt;
            self.max_accepted_updated = cur_max_acc_upd;
            self.max_accepted_at_max_count = cur_acc_at_max;
            self.initialized = true;
            true
        } else {
            let mut any_changed = false;

            if cur_max_ver > self.max_version_rowid
                && self.load_versions_incremental(conn, self.max_version_rowid)?
            {
                any_changed = true;
            }
            if cur_max_evt > self.max_event_seq
                && self.load_events_incremental(conn, self.max_event_seq)?
            {
                any_changed = true;
            }
            let turns_advanced = cur_max_acc_upd > self.max_accepted_updated
                || (cur_max_acc_upd > 0
                    && cur_max_acc_upd == self.max_accepted_updated
                    && cur_acc_at_max != self.max_accepted_at_max_count);
            if turns_advanced
                && self.load_turns_incremental(conn, self.max_accepted_updated)?
            {
                any_changed = true;
            }
            if self.refresh_workcell_tasks(conn)? {
                any_changed = true;
            }
            if self.refresh_live_outbox(conn)? {
                any_changed = true;
            }

            self.enforce_sliding_window_caps();

            self.max_version_rowid = self.max_version_rowid.max(cur_max_ver);
            self.max_event_seq = self.max_event_seq.max(cur_max_evt);
            if cur_max_acc_upd > self.max_accepted_updated {
                self.max_accepted_updated = cur_max_acc_upd;
                self.max_accepted_at_max_count = cur_acc_at_max;
            } else if cur_max_acc_upd == self.max_accepted_updated {
                self.max_accepted_at_max_count = cur_acc_at_max;
            }

            any_changed
        };

        tx.commit()?;
        Ok(changed)
    }

    fn load_older(&mut self, limit: usize) -> Option<Arc<FlowLedger>> {
        if !self.initialized {
            return self.refresh();
        }
        self.ensure_connection()?;
        let clamped = limit.clamp(10, 500);
        let prev_has_older = self.has_older_cmds || self.has_older_events || self.has_older_turns;
        let conn = self.conn.take()?;
        let res = (|| -> rusqlite::Result<bool> {
            let tx = ReadTxGuard::begin(&conn)?;
            let mut any_loaded = false;

            if self.has_older_cmds {
                if let Some(before) = self.min_cmd_rowid {
                    if self.load_commands_before(&conn, before, clamped)? {
                        any_loaded = true;
                    }
                }
            }
            if self.has_older_events {
                if let Some(before) = self.min_event_seq {
                    if self.load_events_before(&conn, before, clamped.saturating_mul(2))? {
                        any_loaded = true;
                    }
                }
            }
            if self.has_older_turns {
                if let Some(before) = self.min_turn_updated {
                    if self.load_turns_before(&conn, before, clamped)? {
                        any_loaded = true;
                    }
                }
            }
            if let Some(before_part) = self.min_part_rowid {
                let _ = self.load_participations_before(
                    &conn,
                    before_part,
                    clamped.saturating_mul(3),
                )?;
            }

            tx.commit()?;
            let now_has_older =
                self.has_older_cmds || self.has_older_events || self.has_older_turns;
            Ok(any_loaded || now_has_older != prev_has_older)
        })();

        match res {
            Ok(true) => {
                self.conn = Some(conn);
                self.needs_shrink = true;
                Some(self.publish())
            }
            Ok(false) => {
                self.conn = Some(conn);
                self.needs_shrink = true;
                None
            }
            Err(_) => {
                self.clear_interrupt_handle();
                self.last_data_version = None;
                self.needs_shrink = false;
                None
            }
        }
    }

    // -----------------------------------------------------------------------
    // Initial bounded load (< 25 ms target on multi-GB databases)
    // -----------------------------------------------------------------------

    fn load_initial(&mut self, conn: &Connection) -> rusqlite::Result<()> {
        self.load_assets_initial(conn, INITIAL_ASSETS_LIMIT)?;
        self.load_deliveries_initial(conn, INITIAL_DELIVERIES_LIMIT)?;
        self.load_reviews_initial(conn, INITIAL_REVIEWS_LIMIT)?;
        self.load_participations_initial(conn, INITIAL_PARTICIPATIONS_LIMIT)?;
        self.load_turns_initial(conn, INITIAL_TURNS_LIMIT)?;
        self.load_head_persona_turns(conn)?;
        self.load_commands_initial(conn, INITIAL_COMMANDS_LIMIT)?;
        self.refresh_workcell_tasks(conn)?;
        self.load_events_initial(conn, INITIAL_EVENTS_LIMIT)?;
        self.refresh_live_outbox(conn)?;
        Ok(())
    }

    fn count_version_kind(conn: &Connection, kind: &str) -> rusqlite::Result<usize> {
        let count: i64 = conn
            .prepare_cached("SELECT COUNT(*) FROM versions WHERE kind = ?1")?
            .query_row([kind], |r| r.get(0))?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    fn load_assets_initial(&mut self, conn: &Connection, limit: usize) -> rusqlite::Result<()> {
        let total = Self::count_version_kind(conn, "asset")?;
        if total == 0 {
            return Ok(());
        }
        let sql = if total <= limit {
            "SELECT v.id, v.revision, i.actor,
                    CASE WHEN length(o.bytes) <= ?2 THEN o.bytes ELSE NULL END
             FROM versions v
             JOIN objects o ON o.digest = v.digest
             LEFT JOIN invocations i ON i.id = v.invocation
             WHERE v.kind = 'asset'
             LIMIT ?1"
        } else {
            "SELECT v.id, v.revision, i.actor,
                    CASE WHEN length(o.bytes) <= ?2 THEN o.bytes ELSE NULL END
             FROM versions v
             JOIN objects o ON o.digest = v.digest
             LEFT JOIN invocations i ON i.id = v.invocation
             WHERE +v.kind = 'asset'
             ORDER BY v.rowid DESC
             LIMIT ?1"
        };
        let mut stmt = conn.prepare_cached(sql)?;
        let mut rows = stmt.query(params![limit as i64, MAX_SUMMARY_OBJECT_BYTES])?;
        while let Some(row) = rows.next()? {
            let asset_id: String = row.get(0)?;
            let rev: i64 = row.get(1)?;
            let inv_actor: Option<String> = row.get(2)?;
            let bytes: Option<Vec<u8>> = row.get(3)?;
            if let Some(raw) = bytes {
                self.ingest_asset_bytes(&asset_id, rev, inv_actor.as_deref(), &raw);
            }
        }
        Ok(())
    }

    fn ingest_asset_bytes(
        &mut self,
        asset_id: &str,
        rev: i64,
        inv_actor: Option<&str>,
        raw: &[u8],
    ) {
        let Ok(body) = serde_json::from_slice::<AssetBodyLite>(raw) else {
            return;
        };
        let Some(path) = non_empty_trimmed(body.path.as_deref()).map(|p| normalize_path(&p)) else {
            return;
        };
        let author = non_empty_trimmed(body.last_content_author.as_deref())
            .or_else(|| non_empty_trimmed(body.owner.as_deref()))
            .or_else(|| non_empty_trimmed(body.created_by.as_deref()))
            .or_else(|| non_empty_trimmed(inv_actor))
            .unwrap_or_default();
        if author.is_empty() {
            return;
        }
        let info = ProducerInfo { author, path };
        let exact_handle = format!("asset:{asset_id}@{rev}");
        self.asset_producers.insert(exact_handle, info.clone());
        self.asset_producers
            .entry(format!("asset:{asset_id}"))
            .or_insert_with(|| info.clone());
        if let Some(blob) = non_empty_trimmed(body.blob.as_deref()) {
            let bare = strip_object_prefix(&blob).to_owned();
            if !bare.is_empty() {
                self.object_producers.entry(bare).or_insert(info);
            }
        }
    }

    fn lookup_asset_producer(&mut self, conn: &Connection, handle: &str) -> Option<ProducerInfo> {
        if let Some(found) = self.asset_producers.get(handle) {
            return Some(found.clone());
        }
        let (asset_id, rev) = parse_typed_handle(handle, "asset")?;
        let row: Option<(Option<String>, Option<Vec<u8>>)> = conn
            .prepare_cached(
                "SELECT i.actor,
                        CASE WHEN length(o.bytes) <= ?3 THEN o.bytes ELSE NULL END
                 FROM versions v
                 JOIN objects o ON o.digest = v.digest
                 LEFT JOIN invocations i ON i.id = v.invocation
                 WHERE v.kind = 'asset' AND v.id = ?1 AND v.revision = ?2",
            )
            .ok()?
            .query_row(params![asset_id, rev, MAX_SUMMARY_OBJECT_BYTES], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()
            .ok()
            .flatten();
        if let Some((inv_actor, Some(raw))) = row {
            self.ingest_asset_bytes(asset_id, rev, inv_actor.as_deref(), &raw);
            return self.asset_producers.get(handle).cloned();
        }
        None
    }

    fn load_deliveries_initial(&mut self, conn: &Connection, limit: usize) -> rusqlite::Result<()> {
        let total = Self::count_version_kind(conn, "delivery")?;
        if total == 0 {
            return Ok(());
        }
        let sql = if total <= limit {
            "SELECT v.rowid, v.id, v.revision, v.created,
                    CASE WHEN length(o.bytes) <= ?2 THEN o.bytes ELSE NULL END
             FROM versions v
             JOIN objects o ON o.digest = v.digest
             WHERE v.kind = 'delivery'
             LIMIT ?1"
        } else {
            "SELECT v.rowid, v.id, v.revision, v.created,
                    CASE WHEN length(o.bytes) <= ?2 THEN o.bytes ELSE NULL END
             FROM versions v
             JOIN objects o ON o.digest = v.digest
             WHERE +v.kind = 'delivery'
             ORDER BY v.rowid DESC
             LIMIT ?1"
        };
        let mut stmt = conn.prepare_cached(sql)?;
        let mut rows = stmt.query(params![limit as i64, MAX_SUMMARY_OBJECT_BYTES])?;
        let mut pending = Vec::new();
        while let Some(row) = rows.next()? {
            pending.push((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<Vec<u8>>>(4)?,
            ));
        }
        drop(rows);
        drop(stmt);

        for (rowid, id, rev, created, bytes) in pending {
            if let Some(raw) = bytes {
                self.ingest_delivery_bytes(conn, rowid, &id, rev, created, &raw);
            }
        }
        Ok(())
    }

    fn ingest_delivery_bytes(
        &mut self,
        conn: &Connection,
        rowid: i64,
        id: &str,
        rev: i64,
        created: i64,
        raw: &[u8],
    ) {
        let Ok(body) = serde_json::from_slice::<DeliveryBodyLite>(raw) else {
            return;
        };
        for art in &body.artifacts {
            if art.starts_with("asset:") {
                let _ = self.lookup_asset_producer(conn, art);
            }
        }
        let handle = format!("delivery:{id}@{rev}");
        let meta = DeliveryMeta {
            handle: handle.clone(),
            work_id: non_empty_trimmed(body.work.as_deref()).unwrap_or_default(),
            owner: non_empty_trimmed(body.owner.as_deref()).unwrap_or_default(),
            title: non_empty_trimmed(body.title.as_deref()).unwrap_or_else(|| handle.clone()),
            scope: non_empty_trimmed(body.scope.as_deref()).unwrap_or_default(),
            supported_use: non_empty_trimmed(body.supported_use.as_deref()).unwrap_or_default(),
            artifacts: body.artifacts,
            created,
        };
        self.deliveries_by_handle.insert(handle, meta.clone());
        self.delivery_versions.insert(rowid, meta);
    }

    fn lookup_delivery_meta(&mut self, conn: &Connection, handle: &str) -> Option<DeliveryMeta> {
        if let Some(found) = self.deliveries_by_handle.get(handle) {
            return Some(found.clone());
        }
        let (id, rev) = parse_typed_handle(handle, "delivery")?;
        let row = conn
            .prepare_cached(
                "SELECT v.rowid, v.created,
                        CASE WHEN length(o.bytes) <= ?3 THEN o.bytes ELSE NULL END
                 FROM versions v
                 JOIN objects o ON o.digest = v.digest
                 WHERE v.kind = 'delivery' AND v.id = ?1 AND v.revision = ?2",
            )
            .ok()?
            .query_row(params![id, rev, MAX_SUMMARY_OBJECT_BYTES], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<Vec<u8>>>(2)?,
                ))
            })
            .optional()
            .ok()
            .flatten();
        if let Some((rowid, created, Some(raw))) = row {
            self.ingest_delivery_bytes(conn, rowid, id, rev, created, &raw);
            return self.deliveries_by_handle.get(handle).cloned();
        }
        None
    }

    fn load_reviews_initial(&mut self, conn: &Connection, limit: usize) -> rusqlite::Result<()> {
        let total = Self::count_version_kind(conn, "package_review")?;
        if total == 0 {
            return Ok(());
        }
        let sql = if total <= limit {
            "SELECT v.rowid, v.id, v.revision, v.invocation, v.created,
                    CASE WHEN length(o.bytes) <= ?2 THEN o.bytes ELSE NULL END
             FROM versions v
             JOIN objects o ON o.digest = v.digest
             WHERE v.kind = 'package_review'
             LIMIT ?1"
        } else {
            "SELECT v.rowid, v.id, v.revision, v.invocation, v.created,
                    CASE WHEN length(o.bytes) <= ?2 THEN o.bytes ELSE NULL END
             FROM versions v
             JOIN objects o ON o.digest = v.digest
             WHERE +v.kind = 'package_review'
             ORDER BY v.rowid DESC
             LIMIT ?1"
        };
        let mut stmt = conn.prepare_cached(sql)?;
        let mut rows = stmt.query(params![limit as i64, MAX_SUMMARY_OBJECT_BYTES])?;
        let mut pending = Vec::new();
        while let Some(row) = rows.next()? {
            pending.push((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<Vec<u8>>>(5)?,
            ));
        }
        drop(rows);
        drop(stmt);

        for (rowid, id, rev, inv, created, bytes) in pending {
            if let Some(raw) = bytes {
                self.ingest_review_bytes(conn, rowid, &id, rev, inv, created, &raw);
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn ingest_review_bytes(
        &mut self,
        conn: &Connection,
        rowid: i64,
        id: &str,
        rev: i64,
        invocation_id: Option<String>,
        created: i64,
        raw: &[u8],
    ) {
        let Ok(body) = serde_json::from_slice::<PackageReviewBodyLite>(raw) else {
            return;
        };
        let handle = non_empty_trimmed(body.reference.as_deref())
            .unwrap_or_else(|| format!("package_review:{id}@{rev}"));
        let raw_author = non_empty_trimmed(body.author.as_deref()).unwrap_or_default();
        let author = raw_author
            .strip_prefix("operator:")
            .unwrap_or(&raw_author)
            .trim()
            .to_owned();
        let from_is_operator =
            invocation_id.is_none() || body.author_kind.as_deref() == Some("operator");
        let (subject_delivery, subject_artifacts) = match body.subject {
            Some(subj) => {
                let mut arts = subj.artifacts;
                for member in subj.members.into_values() {
                    if let Some(r) = non_empty_trimmed(member.reference.as_deref()) {
                        if !arts.contains(&r) {
                            arts.push(r);
                        }
                    }
                }
                (non_empty_trimmed(subj.delivery.as_deref()), arts)
            }
            None => (None, Vec::new()),
        };
        if let Some(del_ref) = &subject_delivery {
            let _ = self.lookup_delivery_meta(conn, del_ref);
        }
        for art in &subject_artifacts {
            let _ = self.lookup_asset_producer(conn, art);
        }
        let meta = PackageReviewMeta {
            handle: handle.clone(),
            work_id: non_empty_trimmed(body.work.as_deref()).unwrap_or_default(),
            author,
            from_is_operator,
            criterion: non_empty_trimmed(body.criterion.as_deref()).unwrap_or_default(),
            finding: non_empty_trimmed(body.finding.as_deref()).unwrap_or_default(),
            verdict: body.verdict.0,
            subject_delivery,
            subject_artifacts,
            created,
        };
        self.reviews_by_handle.insert(handle, meta.clone());
        self.review_versions.insert(rowid, meta);
    }

    fn lookup_review_meta(
        &mut self,
        conn: &Connection,
        handle: &str,
    ) -> Option<PackageReviewMeta> {
        if let Some(found) = self.reviews_by_handle.get(handle) {
            return Some(found.clone());
        }
        let (id, rev) = parse_typed_handle(handle, "package_review")?;
        let row = conn
            .prepare_cached(
                "SELECT v.rowid, v.invocation, v.created,
                        CASE WHEN length(o.bytes) <= ?3 THEN o.bytes ELSE NULL END
                 FROM versions v
                 JOIN objects o ON o.digest = v.digest
                 WHERE v.kind = 'package_review' AND v.id = ?1 AND v.revision = ?2",
            )
            .ok()?
            .query_row(params![id, rev, MAX_SUMMARY_OBJECT_BYTES], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<Vec<u8>>>(3)?,
                ))
            })
            .optional()
            .ok()
            .flatten();
        if let Some((rowid, inv, created, Some(raw))) = row {
            self.ingest_review_bytes(conn, rowid, id, rev, inv, created, &raw);
            return self.reviews_by_handle.get(handle).cloned();
        }
        None
    }

    fn load_participations_initial(
        &mut self,
        conn: &Connection,
        limit: usize,
    ) -> rusqlite::Result<()> {
        let total = Self::count_version_kind(conn, "participation")?;
        if total == 0 {
            return Ok(());
        }
        let sql = if total <= limit {
            "SELECT v.rowid, v.id, v.invocation, v.created,
                    i.state, i.updated,
                    CASE WHEN length(po.bytes) <= ?2 THEN po.bytes ELSE NULL END
             FROM versions v
             JOIN objects po ON po.digest = v.digest
             LEFT JOIN invocations i ON i.id = v.invocation
             WHERE v.kind = 'participation'
             LIMIT ?1"
        } else {
            "SELECT v.rowid, v.id, v.invocation, v.created,
                    i.state, i.updated,
                    CASE WHEN length(po.bytes) <= ?2 THEN po.bytes ELSE NULL END
             FROM versions v
             JOIN objects po ON po.digest = v.digest
             LEFT JOIN invocations i ON i.id = v.invocation
             WHERE +v.kind = 'participation'
             ORDER BY v.rowid DESC
             LIMIT ?1"
        };
        let mut stmt = conn.prepare_cached(sql)?;
        let mut rows = stmt.query(params![limit as i64, MAX_SUMMARY_OBJECT_BYTES])?;
        while let Some(row) = rows.next()? {
            self.ingest_participation_row(row)?;
        }
        Ok(())
    }

    fn load_participations_before(
        &mut self,
        conn: &Connection,
        before_rowid: i64,
        limit: usize,
    ) -> rusqlite::Result<bool> {
        let mut stmt = conn.prepare_cached(
            "SELECT v.rowid, v.id, v.invocation, v.created,
                    i.state, i.updated,
                    CASE WHEN length(po.bytes) <= ?3 THEN po.bytes ELSE NULL END
             FROM versions v
             JOIN objects po ON po.digest = v.digest
             LEFT JOIN invocations i ON i.id = v.invocation
             WHERE +v.kind = 'participation' AND v.rowid < ?1
             ORDER BY v.rowid DESC
             LIMIT ?2",
        )?;
        let mut rows = stmt.query(params![before_rowid, limit as i64, MAX_SUMMARY_OBJECT_BYTES])?;
        let mut loaded = false;
        while let Some(row) = rows.next()? {
            if self.ingest_participation_row(row)? {
                loaded = true;
            }
        }
        Ok(loaded)
    }

    fn ingest_participation_row(&mut self, row: &rusqlite::Row<'_>) -> rusqlite::Result<bool> {
        let rowid: i64 = row.get(0)?;
        let part_id: String = row.get(1)?;
        let inv: Option<String> = row.get(2)?;
        let created: i64 = row.get(3)?;
        let inv_state: Option<String> = row.get(4)?;
        let inv_updated: Option<i64> = row.get(5)?;
        let bytes: Option<Vec<u8>> = row.get(6)?;

        self.min_part_rowid = Some(self.min_part_rowid.map_or(rowid, |prev| prev.min(rowid)));

        let Some(invocation_id) = inv.filter(|id| id.starts_with("call-")) else {
            return Ok(false);
        };
        if inv_state.as_deref().is_some_and(|st| st != "accepted") {
            return Ok(false);
        }
        let Some(raw) = bytes else {
            return Ok(false);
        };
        let Ok(body) = serde_json::from_slice::<ParticipationBodyLite>(&raw) else {
            return Ok(false);
        };
        let (fallback_work, fallback_actor) = part_id
            .split_once('/')
            .map(|(w, a)| (w.to_owned(), a.to_owned()))
            .unwrap_or_default();
        let work_id = non_empty_trimmed(body.work.as_deref()).unwrap_or(fallback_work);
        let actor = non_empty_trimmed(body.persona.as_deref()).unwrap_or(fallback_actor);
        if actor.is_empty() {
            return Ok(false);
        }
        let (work_status, work_reason) = match body.last_judgment {
            Some(j) => (
                non_empty_trimmed(j.status.as_deref()).unwrap_or_default(),
                non_empty_trimmed(j.reason.as_deref()).unwrap_or_default(),
            ),
            None => (String::new(), String::new()),
        };
        let (continuation_kind, continuation_detail) = match body.continuation {
            Some(c) => (
                non_empty_trimmed(c.kind.as_deref()).unwrap_or_default(),
                c.detail(),
            ),
            None => (String::new(), String::new()),
        };
        let turn = ParticipationTurn {
            rowid,
            work_id,
            actor,
            invocation_id,
            turn_no: body.turn.unwrap_or(0),
            cursor_seq: body.cursor.unwrap_or(0),
            accepted_at: inv_updated.unwrap_or(created),
            work_status,
            work_reason,
            continuation_kind,
            continuation_detail,
            tools: body.tools,
        };
        let inserted = self.parts_by_rowid.insert(rowid, turn).is_none();
        Ok(inserted)
    }

    fn load_turns_initial(&mut self, conn: &Connection, limit: usize) -> rusqlite::Result<()> {
        let mut stmt = conn.prepare_cached(
            "SELECT i.id, i.actor, i.created, i.updated, i.response,
                    CASE WHEN length(o.bytes) <= ?2 THEN o.bytes ELSE NULL END,
                    COALESCE(i.work, '')
             FROM invocations i
             JOIN objects o ON o.digest = i.response
             WHERE i.state = 'accepted' AND i.id LIKE 'call-%' AND i.response IS NOT NULL
             ORDER BY i.updated DESC
             LIMIT ?1",
        )?;
        let fetch_limit = (limit + 1) as i64;
        let mut rows = stmt.query(params![fetch_limit, MAX_RESPONSE_SUMMARY_BYTES])?;
        let mut count = 0usize;
        while let Some(row) = rows.next()? {
            if count >= limit {
                self.has_older_turns = true;
                break;
            }
            let updated: i64 = row.get(3)?;
            self.min_turn_updated = Some(
                self.min_turn_updated
                    .map_or(updated, |prev| prev.min(updated)),
            );
            self.ingest_turn_row(row)?;
            count += 1;
        }
        Ok(())
    }

    /// Guarantees every persona present in `heads(kind='participation')` has at least its
    /// latest accepted turn loaded on startup even if quiet for thousands of global turns.
    fn load_head_persona_turns(&mut self, conn: &Connection) -> rusqlite::Result<()> {
        let mut stmt = conn.prepare_cached(
            "SELECT i.id, i.actor, i.created, i.updated, i.response,
                    CASE WHEN length(o.bytes) <= ?1 THEN o.bytes ELSE NULL END,
                    COALESCE(i.work, '')
             FROM heads h
             CROSS JOIN versions v ON v.kind = h.kind AND v.id = h.id AND v.revision = h.revision
             CROSS JOIN invocations i ON i.id = v.invocation
             CROSS JOIN objects o ON o.digest = i.response
             WHERE h.kind = 'participation'
               AND i.state = 'accepted'
               AND i.id LIKE 'call-%'
               AND i.response IS NOT NULL",
        )?;
        let mut rows = stmt.query(params![MAX_RESPONSE_SUMMARY_BYTES])?;
        while let Some(row) = rows.next()? {
            let inv_id: String = row.get(0)?;
            if self.turns_by_inv.contains_key(&inv_id) {
                continue;
            }
            self.ingest_turn_row(row)?;
        }
        Ok(())
    }

    fn load_turns_incremental(
        &mut self,
        conn: &Connection,
        since_updated: i64,
    ) -> rusqlite::Result<bool> {
        let mut stmt = conn.prepare_cached(
            "SELECT i.id, i.actor, i.created, i.updated, i.response,
                    CASE WHEN length(o.bytes) <= ?2 THEN o.bytes ELSE NULL END,
                    COALESCE(i.work, '')
             FROM invocations i
             JOIN objects o ON o.digest = i.response
             WHERE i.state = 'accepted' AND i.id LIKE 'call-%'
               AND i.response IS NOT NULL AND i.updated >= ?1
             ORDER BY i.updated ASC",
        )?;
        let mut rows = stmt.query(params![since_updated, MAX_RESPONSE_SUMMARY_BYTES])?;
        let mut changed = false;
        while let Some(row) = rows.next()? {
            let inv_id: String = row.get(0)?;
            if self.turns_by_inv.contains_key(&inv_id) {
                continue;
            }
            if self.ingest_turn_row(row)? {
                changed = true;
            }
        }
        Ok(changed)
    }

    fn load_turns_before(
        &mut self,
        conn: &Connection,
        before_updated: i64,
        limit: usize,
    ) -> rusqlite::Result<bool> {
        let mut stmt = conn.prepare_cached(
            "SELECT i.id, i.actor, i.created, i.updated, i.response,
                    CASE WHEN length(o.bytes) <= ?3 THEN o.bytes ELSE NULL END,
                    COALESCE(i.work, '')
             FROM invocations i
             JOIN objects o ON o.digest = i.response
             WHERE i.state = 'accepted' AND i.id LIKE 'call-%'
               AND i.response IS NOT NULL AND i.updated < ?1
             ORDER BY i.updated DESC
             LIMIT ?2",
        )?;
        let fetch_limit = (limit + 1) as i64;
        let mut rows = stmt.query(params![before_updated, fetch_limit, MAX_RESPONSE_SUMMARY_BYTES])?;
        let mut count = 0usize;
        let mut saw_more = false;
        let mut loaded = false;
        while let Some(row) = rows.next()? {
            if count >= limit {
                saw_more = true;
                break;
            }
            let updated: i64 = row.get(3)?;
            self.min_turn_updated = Some(
                self.min_turn_updated
                    .map_or(updated, |prev| prev.min(updated)),
            );
            if self.ingest_turn_row(row)? {
                loaded = true;
            }
            count += 1;
        }
        self.has_older_turns = saw_more;
        Ok(loaded)
    }

    fn ingest_turn_row(&mut self, row: &rusqlite::Row<'_>) -> rusqlite::Result<bool> {
        let invocation_id: String = row.get(0)?;
        if self.turns_by_inv.contains_key(&invocation_id) {
            return Ok(false);
        }
        let actor: String = row.get(1)?;
        let created: i64 = row.get(2)?;
        let updated: i64 = row.get(3)?;
        let response_digest_raw: String = row.get(4)?;
        let response_digest = strip_object_prefix(&response_digest_raw).to_owned();
        let bytes: Option<Vec<u8>> = row.get(5)?;
        let work_id: String = row.get(6)?;

        let summary = if let Some(raw) = bytes {
            if let Ok(parsed) = serde_json::from_slice::<DecisionSummaryLite>(&raw) {
                let reply = non_empty_trimmed(parsed.reply.as_deref())
                    .map(|r| truncate_chars(&r, WORKING_NOTE_PREVIEW_MAX_CHARS));
                let reply_to = non_empty_trimmed(parsed.reply_to.as_deref());
                let (work_status, work_reason) = match parsed.work {
                    Some(w) => (
                        non_empty_trimmed(w.status.as_deref()).unwrap_or_default(),
                        non_empty_trimmed(w.reason.as_deref()).unwrap_or_default(),
                    ),
                    None => (String::new(), String::new()),
                };
                let (continuation_kind, continuation_detail) = match parsed.continuation {
                    Some(c) => (
                        non_empty_trimmed(c.kind.as_deref()).unwrap_or_default(),
                        c.detail(),
                    ),
                    None => (String::new(), String::new()),
                };
                let maintenance_summary = parsed
                    .maintenance
                    .as_ref()
                    .and_then(DecisionMaintenanceLite::summary);
                let next_model_summary = parsed
                    .next_model
                    .as_ref()
                    .and_then(DecisionNextModelLite::summary);
                let appraisal_choice = parsed
                    .next_context
                    .as_ref()
                    .and_then(|nc| nc.appraisal.as_ref())
                    .and_then(DecisionAppraisalLite::summary);
                let working_note = parsed
                    .next_context
                    .and_then(|nc| non_empty_trimmed(nc.working_note.as_deref()))
                    .map(|n| truncate_chars(&n, WORKING_NOTE_PREVIEW_MAX_CHARS));
                let mut op_tools = Vec::with_capacity(parsed.operations.len());
                for op in parsed.operations {
                    if !op.tool.is_empty() {
                        op_tools.push(op.tool);
                    }
                }
                let headline = derive_headline(
                    reply.as_deref(),
                    &work_reason,
                    &continuation_detail,
                    maintenance_summary.as_deref(),
                    &work_status,
                );
                TurnResponseSummary {
                    invocation_id: invocation_id.clone(),
                    work_id,
                    actor,
                    created,
                    updated,
                    response_digest,
                    headline,
                    reply,
                    work_status,
                    work_reason,
                    continuation_kind,
                    continuation_detail,
                    stance_effect: None,
                    reply_to,
                    maintenance_summary,
                    next_model_summary,
                    appraisal_choice,
                    working_note,
                    op_tools,
                }
            } else {
                self.fallback_turn_summary(
                    invocation_id.clone(),
                    work_id,
                    actor,
                    created,
                    updated,
                    response_digest,
                )
            }
        } else {
            self.fallback_turn_summary(
                invocation_id.clone(),
                work_id,
                actor,
                created,
                updated,
                response_digest,
            )
        };

        self.turns_by_inv.insert(invocation_id, Arc::new(summary));
        Ok(true)
    }

    fn fallback_turn_summary(
        &self,
        invocation_id: String,
        work_id: String,
        actor: String,
        created: i64,
        updated: i64,
        response_digest: String,
    ) -> TurnResponseSummary {
        // Fallback cleanly to lightweight participation metadata if response blob exceeded cap.
        let part = self
            .parts_by_rowid
            .values()
            .find(|p| p.invocation_id == invocation_id);
        let work_id = if work_id.is_empty() {
            part.map(|p| p.work_id.clone()).unwrap_or_default()
        } else {
            work_id
        };
        let (work_status, work_reason, continuation_kind, continuation_detail) = match part {
            Some(p) => (
                p.work_status.clone(),
                p.work_reason.clone(),
                p.continuation_kind.clone(),
                p.continuation_detail.clone(),
            ),
            None => (String::new(), String::new(), String::new(), String::new()),
        };
        let headline = derive_headline(
            None,
            &work_reason,
            &continuation_detail,
            None,
            &work_status,
        );
        TurnResponseSummary {
            invocation_id,
            work_id,
            actor,
            created,
            updated,
            response_digest,
            headline,
            reply: None,
            work_status,
            work_reason,
            continuation_kind,
            continuation_detail,
            stance_effect: None,
            reply_to: None,
            maintenance_summary: None,
            next_model_summary: None,
            appraisal_choice: None,
            working_note: None,
            op_tools: Vec::new(),
        }
    }

    fn load_commands_initial(&mut self, conn: &Connection, limit: usize) -> rusqlite::Result<()> {
        let total = Self::count_version_kind(conn, "command_run")?;
        if total == 0 {
            return Ok(());
        }
        let sql = if total <= limit {
            "SELECT v.rowid, v.id, v.revision, v.digest, v.invocation, v.created,
                    CASE WHEN length(o.bytes) <= ?2 THEN o.bytes ELSE NULL END
             FROM versions v
             JOIN objects o ON o.digest = v.digest
             WHERE v.kind = 'command_run'
             LIMIT ?1"
        } else {
            "SELECT v.rowid, v.id, v.revision, v.digest, v.invocation, v.created,
                    CASE WHEN length(o.bytes) <= ?2 THEN o.bytes ELSE NULL END
             FROM versions v
             JOIN objects o ON o.digest = v.digest
             WHERE +v.kind = 'command_run'
             ORDER BY v.rowid DESC
             LIMIT ?1"
        };
        let mut stmt = conn.prepare_cached(sql)?;
        let fetch_limit = (limit + 1) as i64;
        let mut rows = stmt.query(params![fetch_limit, MAX_SUMMARY_OBJECT_BYTES])?;
        let mut pending = Vec::new();
        while let Some(row) = rows.next()? {
            if pending.len() >= limit {
                self.has_older_cmds = true;
                break;
            }
            pending.push((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, Option<Vec<u8>>>(6)?,
            ));
        }
        drop(rows);
        drop(stmt);

        for (rowid, vid, rev, digest, inv, created, bytes) in pending {
            self.min_cmd_rowid = Some(self.min_cmd_rowid.map_or(rowid, |prev| prev.min(rowid)));
            if let Some(raw) = bytes {
                self.ingest_command_bytes(conn, rowid, &vid, rev, &digest, inv, created, &raw);
            }
        }
        Ok(())
    }

    fn load_commands_before(
        &mut self,
        conn: &Connection,
        before_rowid: i64,
        limit: usize,
    ) -> rusqlite::Result<bool> {
        let mut stmt = conn.prepare_cached(
            "SELECT v.rowid, v.id, v.revision, v.digest, v.invocation, v.created,
                    CASE WHEN length(o.bytes) <= ?3 THEN o.bytes ELSE NULL END
             FROM versions v
             JOIN objects o ON o.digest = v.digest
             WHERE +v.kind = 'command_run' AND v.rowid < ?1
             ORDER BY v.rowid DESC
             LIMIT ?2",
        )?;
        let fetch_limit = (limit + 1) as i64;
        let mut rows = stmt.query(params![before_rowid, fetch_limit, MAX_SUMMARY_OBJECT_BYTES])?;
        let mut pending = Vec::new();
        let mut saw_more = false;
        while let Some(row) = rows.next()? {
            if pending.len() >= limit {
                saw_more = true;
                break;
            }
            pending.push((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, Option<Vec<u8>>>(6)?,
            ));
        }
        drop(rows);
        drop(stmt);

        self.has_older_cmds = saw_more;
        let mut loaded = false;
        for (rowid, vid, rev, digest, inv, created, bytes) in pending {
            self.min_cmd_rowid = Some(self.min_cmd_rowid.map_or(rowid, |prev| prev.min(rowid)));
            if let Some(raw) = bytes {
                if self.ingest_command_bytes(conn, rowid, &vid, rev, &digest, inv, created, &raw) {
                    loaded = true;
                }
            }
        }
        Ok(loaded)
    }

    fn load_versions_incremental(
        &mut self,
        conn: &Connection,
        after_rowid: i64,
    ) -> rusqlite::Result<bool> {
        let mut stmt = conn.prepare_cached(
            "SELECT v.rowid, v.kind, v.id, v.revision, v.digest, v.invocation, v.created,
                    i.state, i.updated, i.actor,
                    CASE WHEN length(o.bytes) <= ?2 THEN o.bytes ELSE NULL END
             FROM versions v
             JOIN objects o ON o.digest = v.digest
             LEFT JOIN invocations i ON i.id = v.invocation
             WHERE v.rowid > ?1
               AND v.kind IN ('command_run','participation','asset','delivery','package_review')
             ORDER BY v.rowid ASC",
        )?;
        let mut rows = stmt.query(params![after_rowid, MAX_SUMMARY_OBJECT_BYTES])?;
        let mut pending = Vec::new();
        while let Some(row) = rows.next()? {
            pending.push((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<i64>>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, Option<Vec<u8>>>(10)?,
            ));
        }
        drop(rows);
        drop(stmt);

        let mut changed = false;
        for (rowid, kind, vid, rev, digest, inv, created, inv_state, inv_upd, inv_actor, bytes) in
            pending
        {
            let Some(raw) = bytes else {
                continue;
            };
            match kind.as_str() {
                "asset" => {
                    self.ingest_asset_bytes(&vid, rev, inv_actor.as_deref(), &raw);
                }
                "delivery" => {
                    self.ingest_delivery_bytes(conn, rowid, &vid, rev, created, &raw);
                    changed = true;
                }
                "package_review" => {
                    self.ingest_review_bytes(conn, rowid, &vid, rev, inv, created, &raw);
                    changed = true;
                }
                "participation" => {
                    if let Some(inv_id) = inv.filter(|id| id.starts_with("call-")) {
                        if inv_state.as_deref().is_none_or(|st| st == "accepted") {
                            if let Ok(body) = serde_json::from_slice::<ParticipationBodyLite>(&raw)
                            {
                                let (fw, fa) = vid
                                    .split_once('/')
                                    .map(|(w, a)| (w.to_owned(), a.to_owned()))
                                    .unwrap_or_default();
                                let work_id =
                                    non_empty_trimmed(body.work.as_deref()).unwrap_or(fw);
                                let actor =
                                    non_empty_trimmed(body.persona.as_deref()).unwrap_or(fa);
                                if !actor.is_empty() {
                                    let (ws, wr) = match body.last_judgment {
                                        Some(j) => (
                                            non_empty_trimmed(j.status.as_deref())
                                                .unwrap_or_default(),
                                            non_empty_trimmed(j.reason.as_deref())
                                                .unwrap_or_default(),
                                        ),
                                        None => (String::new(), String::new()),
                                    };
                                    let (ck, cd) = match body.continuation {
                                        Some(c) => (
                                            non_empty_trimmed(c.kind.as_deref())
                                                .unwrap_or_default(),
                                            c.detail(),
                                        ),
                                        None => (String::new(), String::new()),
                                    };
                                    let pt = ParticipationTurn {
                                        rowid,
                                        work_id,
                                        actor,
                                        invocation_id: inv_id,
                                        turn_no: body.turn.unwrap_or(0),
                                        cursor_seq: body.cursor.unwrap_or(0),
                                        accepted_at: inv_upd.unwrap_or(created),
                                        work_status: ws,
                                        work_reason: wr,
                                        continuation_kind: ck,
                                        continuation_detail: cd,
                                        tools: body.tools,
                                    };
                                    self.parts_by_rowid.insert(rowid, pt);
                                    changed = true;
                                }
                            }
                        }
                    }
                }
                "command_run"
                    if self.ingest_command_bytes(
                        conn, rowid, &vid, rev, &digest, inv, created, &raw,
                    ) =>
                {
                    changed = true;
                }
                _ => {}
            }
        }
        Ok(changed)
    }

    #[allow(clippy::too_many_arguments)]
    fn ingest_command_bytes(
        &mut self,
        conn: &Connection,
        rowid: i64,
        vid: &str,
        rev: i64,
        digest: &str,
        inv: Option<String>,
        created: i64,
        raw: &[u8],
    ) -> bool {
        if self.commands_by_rowid.contains_key(&rowid) {
            return false;
        }
        let Ok(body) = serde_json::from_slice::<CommandRunBodyLite>(raw) else {
            return false;
        };

        let is_portable = body.format.as_deref() == Some("portable-command-run-v1");
        let tool = if is_portable {
            "command.run".to_owned()
        } else {
            "command.local".to_owned()
        };

        // Always prefer argv0 (never `program`, which holds `"object:<wasm>"` on portable runs).
        let program = non_empty_trimmed(body.argv0.as_deref())
            .or_else(|| {
                body.intent
                    .as_ref()
                    .and_then(|i| non_empty_trimmed(i.program.as_deref()))
            })
            .filter(|p| !p.starts_with("object:"))
            .or_else(|| non_empty_trimmed(body.engine.as_deref()))
            .unwrap_or_else(|| tool.clone());

        let command_line =
            format_command_line(&program, &body.arguments, Some(CMD_LINE_PREVIEW_MAX_CHARS));

        let directory_mode = body
            .host
            .as_ref()
            .and_then(|h| non_empty_trimmed(h.directory_mode.as_deref()))
            .or_else(|| {
                body.intent
                    .as_ref()
                    .and_then(|i| non_empty_trimmed(i.directory.as_deref()))
            })
            .or_else(|| {
                if is_portable {
                    non_empty_trimmed(body.engine.as_deref()).or_else(|| Some("portable".to_owned()))
                } else {
                    None
                }
            })
            .unwrap_or_default();

        let working_directory = body
            .host
            .as_ref()
            .and_then(|h| non_empty_trimmed(h.working_directory.as_deref()))
            .unwrap_or_default();

        let actor_raw = non_empty_trimmed(body.actor.as_deref()).unwrap_or_default();
        let actor = actor_raw
            .strip_prefix("operator:")
            .unwrap_or(&actor_raw)
            .trim()
            .to_owned();
        let from_is_operator = body.origin.as_deref() == Some("operator")
            || (inv.is_none() && body.invocation.is_none());
        let work_id = non_empty_trimmed(body.work.as_deref()).unwrap_or_default();
        let invocation_id = inv.or(body.invocation);
        let operation_id = non_empty_trimmed(body.operation.as_deref());

        let process_started = body.process_started.unwrap_or(true);
        let process_succeeded = body
            .process_succeeded
            .unwrap_or_else(|| process_started && body.exit_code == Some(0) && body.error.is_none());
        let success = body
            .success
            .unwrap_or(process_succeeded && body.missing_outputs.is_empty());
        let error = non_empty_trimmed(body.error.as_deref());
        let problem = !success
            || body.timed_out
            || body.cancelled
            || error.is_some()
            || !process_started
            || body.exit_code.is_some_and(|c| c != 0)
            || !body.missing_outputs.is_empty();

        let (stdout_preview, stdout_bytes, stdout_complete, stdout_object) =
            self.extract_stream_preview(conn, body.stdout.as_ref());
        let (stderr_preview, stderr_bytes, stderr_complete, stderr_object) =
            self.extract_stream_preview(conn, body.stderr.as_ref());

        // Record output producers for cross-persona FileHandoff attribution.
        let mut outputs = Vec::with_capacity(body.outputs.len());
        for (path, out_meta) in body.outputs {
            let norm = normalize_path(&path);
            if let Some(obj_ref) = out_meta.object.as_deref() {
                let bare = strip_object_prefix(obj_ref).to_owned();
                if !bare.is_empty() && !actor.is_empty() {
                    self.object_producers.entry(bare).or_insert_with(|| ProducerInfo {
                        author: actor.clone(),
                        path: norm.clone(),
                    });
                }
            }
            let _ = out_meta.bytes;
            outputs.push(norm);
        }

        // Pre-warm asset producer lookups for files_supplied so rebuild_ledger stays zero-SQL.
        let mut files_supplied = Vec::with_capacity(body.files_supplied.len());
        for (staged_path, supplied) in body.files_supplied {
            let norm = normalize_path(&staged_path);
            let ref_clean = non_empty_trimmed(supplied.reference.as_deref());
            let obj_hex = supplied
                .object
                .as_deref()
                .map(|o| strip_object_prefix(o).to_owned())
                .filter(|s| !s.is_empty());
            if let Some(r) = ref_clean.as_deref() {
                if r.starts_with("asset:") {
                    let _ = self.lookup_asset_producer(conn, r);
                }
            }
            files_supplied.push(RawSuppliedFile {
                path: norm,
                reference: ref_clean,
                object_hex: obj_hex,
            });
        }

        let receiving_delivery = body
            .receiving
            .and_then(|r| non_empty_trimmed(r.delivery.as_deref()));
        if let Some(del_ref) = &receiving_delivery {
            let _ = self.lookup_delivery_meta(conn, del_ref);
        }

        let receipt_handle = format!("command_run:{vid}@{rev}");
        let receipt_digest = strip_object_prefix(digest).to_owned();
        let finished = body.finished.unwrap_or(created);
        let elapsed_ms = elapsed_ms_between(body.started, body.finished);

        let raw_cmd = RawCommandRun {
            rowid,
            id: stable_id("cmd", &rowid.to_string()),
            created,
            finished,
            work_id,
            actor,
            from_is_operator,
            invocation_id,
            operation_id,
            receipt_handle,
            receipt_digest,
            tool,
            program,
            command_line,
            directory_mode,
            working_directory,
            exit_code: body.exit_code,
            signal: body.signal,
            timed_out: body.timed_out,
            cancelled: body.cancelled,
            success,
            problem,
            elapsed_ms,
            error,
            stdout_preview,
            stderr_preview,
            stdout_bytes,
            stderr_bytes,
            stdout_complete,
            stderr_complete,
            stdout_object,
            stderr_object,
            outputs,
            missing_outputs: body.missing_outputs,
            receiving_delivery,
            files_supplied,
        };
        self.commands_by_rowid.insert(rowid, raw_cmd);
        true
    }

    fn extract_stream_preview(
        &mut self,
        conn: &Connection,
        stream: Option<&StreamFieldLite>,
    ) -> (String, u64, bool, Option<String>) {
        let Some(st) = stream else {
            return (String::new(), 0, true, None);
        };
        let bytes = st.bytes;
        let obj_hex = st
            .object
            .as_deref()
            .map(|o| strip_object_prefix(o).to_owned())
            .filter(|s| !s.is_empty());

        if let Some(excerpt) = st.excerpt.as_deref() {
            let preview = truncate_chars(excerpt, STREAM_PREVIEW_MAX_CHARS);
            let complete = st
                .excerpt_complete
                .unwrap_or((excerpt.len() as u64) >= bytes);
            return (preview, bytes, complete, obj_hex);
        }

        // Portable command_run omits inline excerpt: point-fetch once when 0 < bytes <= 64 KiB.
        if bytes > 0 && bytes <= MAX_PORTABLE_EXCERPT_BYTES as u64 {
            if let Some(hex) = &obj_hex {
                if let Some((cached, complete)) = self.portable_excerpt_cache.get(hex) {
                    return (cached.clone(), bytes, *complete, obj_hex);
                }
                if let Ok(Some((_, Some(raw)))) =
                    read_object_capped(conn, hex, MAX_PORTABLE_EXCERPT_BYTES)
                {
                    let text = String::from_utf8_lossy(&raw);
                    let preview = truncate_chars(&text, STREAM_PREVIEW_MAX_CHARS);
                    let complete = preview.len() >= raw.len();
                    if self.portable_excerpt_cache.len() >= PORTABLE_EXCERPT_CACHE_MAX_ENTRIES {
                        if let Some(evicted) = self.portable_excerpt_order.pop_front() {
                            self.portable_excerpt_cache.remove(&evicted);
                        }
                    }
                    self.portable_excerpt_order.push_back(hex.clone());
                    self.portable_excerpt_cache
                        .insert(hex.clone(), (preview.clone(), complete));
                    return (preview, bytes, complete, obj_hex);
                }
            }
        }

        (String::new(), bytes, bytes == 0, obj_hex)
    }

    fn load_events_initial(&mut self, conn: &Connection, limit: usize) -> rusqlite::Result<()> {
        let sql = format!(
            "SELECT e.seq, e.work, e.actor, e.target, e.kind, e.digest, e.invocation, e.created,
                    CASE WHEN length(o.bytes) <= ?2 THEN o.bytes ELSE NULL END
             FROM events e
             JOIN objects o ON o.digest = e.digest
             WHERE e.kind IN ({DIRECT_AND_REVIEW_EVENT_SQL_LIST})
             ORDER BY e.seq DESC
             LIMIT ?1"
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let fetch_limit = (limit + 1) as i64;
        let mut rows = stmt.query(params![fetch_limit, MAX_SUMMARY_OBJECT_BYTES])?;
        let mut pending = Vec::new();
        while let Some(row) = rows.next()? {
            if pending.len() >= limit {
                self.has_older_events = true;
                break;
            }
            pending.push((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, Option<Vec<u8>>>(8)?,
            ));
        }
        drop(rows);
        drop(stmt);

        for (seq, work, actor, target, kind, digest, inv, created, bytes) in pending {
            self.min_event_seq = Some(self.min_event_seq.map_or(seq, |prev| prev.min(seq)));
            self.ingest_event_tuple(
                conn, seq, work, actor, target, kind, digest, inv, created, bytes,
            );
        }
        Ok(())
    }

    fn load_events_incremental(
        &mut self,
        conn: &Connection,
        after_seq: i64,
    ) -> rusqlite::Result<bool> {
        let sql = format!(
            "SELECT e.seq, e.work, e.actor, e.target, e.kind, e.digest, e.invocation, e.created,
                    CASE WHEN length(o.bytes) <= ?2 THEN o.bytes ELSE NULL END
             FROM events e
             JOIN objects o ON o.digest = e.digest
             WHERE e.seq > ?1
               AND e.kind IN ({DIRECT_AND_REVIEW_EVENT_SQL_LIST})
             ORDER BY e.seq ASC"
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let mut rows = stmt.query(params![after_seq, MAX_SUMMARY_OBJECT_BYTES])?;
        let mut pending = Vec::new();
        while let Some(row) = rows.next()? {
            pending.push((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, Option<Vec<u8>>>(8)?,
            ));
        }
        drop(rows);
        drop(stmt);

        let mut changed = false;
        for (seq, work, actor, target, kind, digest, inv, created, bytes) in pending {
            if self.ingest_event_tuple(
                conn, seq, work, actor, target, kind, digest, inv, created, bytes,
            ) {
                changed = true;
            }
        }
        Ok(changed)
    }

    fn load_events_before(
        &mut self,
        conn: &Connection,
        before_seq: i64,
        limit: usize,
    ) -> rusqlite::Result<bool> {
        let sql = format!(
            "SELECT e.seq, e.work, e.actor, e.target, e.kind, e.digest, e.invocation, e.created,
                    CASE WHEN length(o.bytes) <= ?3 THEN o.bytes ELSE NULL END
             FROM events e
             JOIN objects o ON o.digest = e.digest
             WHERE e.seq < ?1
               AND e.kind IN ({DIRECT_AND_REVIEW_EVENT_SQL_LIST})
             ORDER BY e.seq DESC
             LIMIT ?2"
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let fetch_limit = (limit + 1) as i64;
        let mut rows = stmt.query(params![before_seq, fetch_limit, MAX_SUMMARY_OBJECT_BYTES])?;
        let mut pending = Vec::new();
        let mut saw_more = false;
        while let Some(row) = rows.next()? {
            if pending.len() >= limit {
                saw_more = true;
                break;
            }
            pending.push((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, Option<Vec<u8>>>(8)?,
            ));
        }
        drop(rows);
        drop(stmt);

        self.has_older_events = saw_more;
        let mut loaded = false;
        for (seq, work, actor, target, kind, digest, inv, created, bytes) in pending {
            self.min_event_seq = Some(self.min_event_seq.map_or(seq, |prev| prev.min(seq)));
            if self.ingest_event_tuple(
                conn, seq, work, actor, target, kind, digest, inv, created, bytes,
            ) {
                loaded = true;
            }
        }
        Ok(loaded)
    }

    #[allow(clippy::too_many_arguments)]
    fn ingest_event_tuple(
        &mut self,
        conn: &Connection,
        seq: i64,
        work_id: String,
        raw_actor: String,
        raw_target: String,
        kind: String,
        digest: String,
        invocation_id: Option<String>,
        created: i64,
        bytes: Option<Vec<u8>>,
    ) -> bool {
        let body = bytes
            .as_deref()
            .and_then(|raw| serde_json::from_slice::<EventBodyLite>(raw).ok())
            .unwrap_or_default();

        // Capture exact tool_result seq for command.local / command.run to link NextTurnReaction.
        if kind == "tool_result" {
            let is_cmd_tool = matches!(
                body.tool.as_deref(),
                Some("command.local" | "command.run")
            );
            if is_cmd_tool {
                if let Some(inv_id) = invocation_id.as_deref() {
                    if let Some(op_id) = non_empty_trimmed(body.operation.as_deref()) {
                        self.cmd_seq_by_inv_op
                            .insert((inv_id.to_owned(), op_id), seq);
                    }
                    self.cmd_seq_by_inv.entry(inv_id.to_owned()).or_insert(seq);
                    return true;
                }
            }
            return false;
        }

        if self.events_by_seq.contains_key(&seq) {
            return false;
        }

        let references = body.collect_references();
        // Pre-warm referenced asset/delivery/package_review lookups so rebuild_ledger is pure in-RAM.
        for r in &references {
            if r.starts_with("asset:") {
                let _ = self.lookup_asset_producer(conn, r);
            } else if r.starts_with("delivery:") {
                let _ = self.lookup_delivery_meta(conn, r);
            } else if r.starts_with("package_review:") {
                let _ = self.lookup_review_meta(conn, r);
            }
        }
        if kind == "package_review" {
            if let Some(r) = non_empty_trimmed(body.reference.as_deref()) {
                let _ = self.lookup_review_meta(conn, &r);
            }
        }

        let mut attachment_paths = Vec::new();
        for att in &body.attachments {
            if let Some(p) = &att.path {
                attachment_paths.push(normalize_path(p));
            }
        }
        if let Some(arts) = &body.artifacts {
            for att in arts {
                if let Some(p) = &att.path {
                    let norm = normalize_path(p);
                    if !norm.is_empty() && !attachment_paths.contains(&norm) {
                        attachment_paths.push(norm);
                    }
                }
            }
        }

        let workcell_task_id = non_empty_trimmed(body.task_id.as_deref())
            .or_else(|| {
                raw_actor
                    .strip_prefix("workcell:")
                    .and_then(|s| non_empty_trimmed(Some(s)))
            })
            .or_else(|| {
                raw_target
                    .strip_prefix("workcell:")
                    .and_then(|s| non_empty_trimmed(Some(s)))
            });
        if matches!(
            kind.as_str(),
            "delegated_task_claimed"
                | "delegated_task_progress"
                | "delegated_task_completed"
                | "delegated_task_cancelled"
                | "delegated_consultation"
        ) {
            if let Some(tid) = workcell_task_id.as_deref() {
                self.lookup_workcell_task(conn, tid);
            }
        }

        let (delivery_title, delivery_scope, delivery_supported_use, delivery_artifacts) =
            match &body.record {
                Some(rec) => {
                    for art in &rec.artifacts {
                        if art.starts_with("asset:") {
                            let _ = self.lookup_asset_producer(conn, art);
                        }
                    }
                    (
                        non_empty_trimmed(rec.title.as_deref()),
                        non_empty_trimmed(rec.scope.as_deref()),
                        non_empty_trimmed(rec.supported_use.as_deref()),
                        rec.artifacts.clone(),
                    )
                }
                None => (
                    non_empty_trimmed(body.title.as_deref()),
                    non_empty_trimmed(body.scope.as_deref()),
                    None,
                    Vec::new(),
                ),
            };

        let (acceptance_delivery, acceptance_rejected) = match &body.decision {
            Some(dec) => {
                if let Some(d) = dec.delivery.as_deref() {
                    let _ = self.lookup_delivery_meta(conn, d);
                }
                let rej = dec
                    .rejected
                    .or_else(|| dec.accepted.map(|a| !a));
                (non_empty_trimmed(dec.delivery.as_deref()), rej)
            }
            None => (None, None),
        };
        let (review_delivery, review_accepted) = match &body.review {
            Some(rev) => {
                if let Some(d) = rev.delivery.as_deref() {
                    let _ = self.lookup_delivery_meta(conn, d);
                }
                (non_empty_trimmed(rev.delivery.as_deref()), rev.accepted)
            }
            None => (None, None),
        };

        let primary_text = truncate_chars(&body.primary_text(), WORKING_NOTE_PREVIEW_MAX_CHARS);
        let verdict = body.verdict.0.or(body.position.0);

        let raw_ev = RawEvent {
            seq,
            work_id,
            raw_actor,
            raw_target,
            kind,
            digest: strip_object_prefix(&digest).to_owned(),
            invocation_id,
            created,
            primary_text,
            title: non_empty_trimmed(body.title.as_deref()),
            commitment: non_empty_trimmed(body.commitment.as_deref()),
            reason: non_empty_trimmed(body.reason.as_deref()),
            criterion: non_empty_trimmed(body.criterion.as_deref()),
            finding: non_empty_trimmed(body.finding.as_deref()),
            verdict,
            state: non_empty_trimmed(body.state.as_deref()),
            accepted: body.accepted.or(body.accept),
            reply_to: non_empty_trimmed(body.reply_to.as_deref()),
            reference: non_empty_trimmed(body.reference.as_deref()),
            references,
            attachment_paths,
            asset_path: non_empty_trimmed(body.path.as_deref()).map(|p| normalize_path(&p)),
            content_author: non_empty_trimmed(body.content_author.as_deref()),
            recipient: non_empty_trimmed(body.recipient.as_deref()),
            recipient_kind: non_empty_trimmed(body.recipient_kind.as_deref()),
            delivery_ref: non_empty_trimmed(body.delivery.as_deref()),
            receipt_ref: non_empty_trimmed(body.receipt.as_deref()),
            program: non_empty_trimmed(body.program.as_deref()),
            purpose: non_empty_trimmed(body.purpose.as_deref()),
            check_success: body.success,
            check_timed_out: body.timed_out,
            check_cancelled: body.cancelled,
            check_error: non_empty_trimmed(body.error.as_deref()),
            handoff_from: non_empty_trimmed(body.from.as_deref()),
            handoff_to: non_empty_trimmed(body.to.as_deref()),
            delivery_title,
            delivery_scope,
            delivery_supported_use,
            delivery_artifacts,
            acceptance_delivery,
            acceptance_rejected,
            review_delivery,
            review_accepted,
            workcell_task_id,
            workcell_surface: non_empty_trimmed(body.surface.as_deref()),
            workcell_effective_model: non_empty_trimmed(body.effective_model.as_deref()),
            workcell_effective_model_name: non_empty_trimmed(body.effective_model_name.as_deref()),
            workcell_status: body.status.0,
            workcell_milestone: non_empty_trimmed(body.milestone.as_deref())
                .map(|m| truncate_chars(&m, WORKING_NOTE_PREVIEW_MAX_CHARS)),
            workcell_summary: non_empty_trimmed(body.summary.as_deref())
                .map(|s| truncate_chars(&s, WORKING_NOTE_PREVIEW_MAX_CHARS)),
            workcell_question: non_empty_trimmed(body.question.as_deref())
                .map(|q| truncate_chars(&q, WORKING_NOTE_PREVIEW_MAX_CHARS)),
        };
        self.events_by_seq.insert(seq, raw_ev);
        true
    }

    fn refresh_workcell_tasks(&mut self, conn: &Connection) -> rusqlite::Result<bool> {
        let (has_table, has_model_cols) = delegated_tasks_schema(conn);
        if !has_table {
            return Ok(false);
        }
        let sql = if has_model_cols {
            "SELECT task_id, surface, effective_model, effective_model_name
             FROM delegated_tasks
             ORDER BY updated DESC
             LIMIT 64"
        } else {
            "SELECT task_id, surface, NULL, NULL
             FROM delegated_tasks
             ORDER BY updated DESC
             LIMIT 64"
        };
        let mut stmt = conn.prepare_cached(sql)?;
        let mut rows = stmt.query([])?;
        let mut fetched: Vec<(String, WorkcellTaskMeta)> = Vec::new();
        while let Some(row) = rows.next()? {
            let task_id: String = row.get(0)?;
            let surface: Option<String> = row.get(1)?;
            let eff_model: Option<String> = row.get(2)?;
            let eff_model_name: Option<String> = row.get(3)?;
            let meta = WorkcellTaskMeta {
                surface: non_empty_trimmed(surface.as_deref()),
                effective_model: non_empty_trimmed(eff_model.as_deref()),
                effective_model_name: non_empty_trimmed(eff_model_name.as_deref()),
            };
            fetched.push((task_id, meta));
        }
        drop(rows);
        drop(stmt);

        let mut changed = false;
        // Iterate oldest -> newest among the top 64 so newest tasks receive the highest clock tick.
        for (task_id, meta) in fetched.into_iter().rev() {
            self.touch_workcell_task(&task_id);
            if self.workcell_tasks.get(&task_id) != Some(&meta) {
                self.workcell_tasks.insert(task_id, meta);
                changed = true;
            }
        }
        Ok(changed)
    }

    fn lookup_workcell_task(&mut self, conn: &Connection, task_id: &str) {
        let tid = task_id.trim();
        if tid.is_empty() {
            return;
        }
        if self.workcell_tasks.contains_key(tid) {
            self.touch_workcell_task(tid);
            return;
        }
        if let Some(meta) = query_workcell_task_meta(conn, tid) {
            self.touch_workcell_task(tid);
            self.workcell_tasks.insert(tid.to_owned(), meta);
        }
    }

    fn lookup_installation_name(&mut self, conn: &Connection, handle: &str) -> String {
        if let Some(name) = self.installation_name_cache.get(handle) {
            return name.clone();
        }
        let resolved = parse_typed_handle(handle, "installation")
            .and_then(|(id, rev)| {
                let bytes: Option<Vec<u8>> = conn
                    .prepare_cached(
                        "SELECT CASE WHEN length(o.bytes) <= ?3 THEN o.bytes ELSE NULL END
                         FROM versions v JOIN objects o ON o.digest = v.digest
                         WHERE v.kind = 'installation' AND v.id = ?1 AND v.revision = ?2",
                    )
                    .ok()?
                    .query_row(params![id, rev, MAX_SUMMARY_OBJECT_BYTES], |r| r.get(0))
                    .optional()
                    .ok()
                    .flatten()
                    .flatten();
                let raw = bytes?;
                let parsed = serde_json::from_slice::<InstallationBodyLite>(&raw).ok()?;
                non_empty_trimmed(parsed.name.as_deref())
                    .or_else(|| non_empty_trimmed(parsed.engine.as_deref()))
            })
            .unwrap_or_else(|| "command.run".to_owned());
        if self.installation_name_cache.len() >= INSTALLATION_NAME_CACHE_MAX_ENTRIES {
            if let Some(evicted) = self.installation_name_order.pop_front() {
                self.installation_name_cache.remove(&evicted);
            }
        }
        self.installation_name_order.push_back(handle.to_owned());
        self.installation_name_cache
            .insert(handle.to_owned(), resolved.clone());
        resolved
    }

    fn refresh_live_outbox(&mut self, conn: &Connection) -> rusqlite::Result<bool> {
        let mut stmt = conn.prepare_cached(
            "SELECT ob.id, ob.invocation, ob.ordinal, ob.work, ob.actor, ob.state,
                    COALESCE(i.updated, i.created, 0),
                    CASE WHEN length(o.bytes) <= ?1 THEN o.bytes ELSE NULL END
             FROM outbox ob
             JOIN objects o ON o.digest = ob.operation
             LEFT JOIN invocations i ON i.id = ob.invocation
             WHERE ob.state IN ('pending', 'dispatched', 'uncertain')
             ORDER BY ob.invocation ASC, ob.ordinal ASC",
        )?;
        let mut rows = stmt.query(params![MAX_SUMMARY_OBJECT_BYTES])?;
        let mut pending = Vec::new();
        while let Some(row) = rows.next()? {
            pending.push((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, Option<Vec<u8>>>(7)?,
            ));
        }
        drop(rows);
        drop(stmt);

        let mut new_sig: Vec<(String, String)> = Vec::new();
        let mut new_live: Vec<(Option<String>, Arc<CommandRunSummary>)> = Vec::new();

        for (ob_id, inv_id, _ordinal, work_id, actor, state, created, bytes) in pending {
            let Some(raw) = bytes else {
                continue;
            };
            let Ok(op) = serde_json::from_slice::<OutboxOpLite>(&raw) else {
                continue;
            };
            let Some(tool) = op.tool.as_deref() else {
                continue;
            };
            if tool != "command.local" && tool != "command.run" {
                continue;
            }
            new_sig.push((ob_id.clone(), state.clone()));

            let inp = op.input.as_ref();
            let args = inp.map(|i| i.arguments.as_slice()).unwrap_or(&[]);
            let program = if tool == "command.local" {
                inp.and_then(|i| non_empty_trimmed(i.program.as_deref()))
                    .unwrap_or_else(|| "local".to_owned())
            } else {
                inp.and_then(|i| non_empty_trimmed(i.installation.as_deref()))
                    .map(|inst| self.lookup_installation_name(conn, &inst))
                    .unwrap_or_else(|| "command.run".to_owned())
            };
            let command_line = format_command_line(&program, args, Some(CMD_LINE_PREVIEW_MAX_CHARS));
            let receiving_delivery = inp
                .and_then(|i| i.receiving.as_ref())
                .and_then(|r| non_empty_trimmed(r.delivery.as_deref()));
            let directory_mode = if tool == "command.run" {
                "portable".to_owned()
            } else if receiving_delivery.is_some() {
                "scratch".to_owned()
            } else {
                inp.and_then(|i| non_empty_trimmed(i.directory.as_deref()))
                    .unwrap_or_else(|| "workspace".to_owned())
            };
            let problem = state == "uncertain";
            let summary = CommandRunSummary {
                id: stable_id("live", &ob_id),
                seq: None,
                created,
                work_id,
                actor,
                invocation_id: Some(inv_id),
                receipt_handle: ob_id,
                receipt_digest: String::new(),
                tool: tool.to_owned(),
                program,
                command_line,
                directory_mode,
                working_directory: String::new(),
                exit_code: None,
                signal: None,
                timed_out: false,
                cancelled: false,
                success: false,
                problem,
                is_live: true,
                live_state: state,
                elapsed_ms: None,
                error: None,
                stdout_preview: String::new(),
                stderr_preview: String::new(),
                stdout_bytes: 0,
                stderr_bytes: 0,
                stdout_complete: false,
                stderr_complete: false,
                stdout_object: None,
                stderr_object: None,
                outputs: Vec::new(),
                missing_outputs: Vec::new(),
                receiving_delivery,
                next_turn: None,
            };
            new_live.push((op.id, Arc::new(summary)));
        }

        let changed = new_sig != self.live_signature;
        self.live_signature = new_sig;
        self.live_commands = new_live;
        Ok(changed)
    }

    // -----------------------------------------------------------------------
    // Pure in-memory FlowLedger synthesis (0 SQL queries, < 0.2 ms)
    // -----------------------------------------------------------------------

    fn publish(&mut self) -> Arc<FlowLedger> {
        self.generation = self.generation.saturating_add(1);

        // 1. Index participation turns per (work_id, actor) in strict acceptance commit order.
        let mut parts_by_key: HashMap<(&str, &str), Vec<&ParticipationTurn>> = HashMap::new();
        let mut turn_by_inv: HashMap<&str, (u64, i64)> = HashMap::new();
        for pt in self.parts_by_rowid.values() {
            parts_by_key
                .entry((pt.work_id.as_str(), pt.actor.as_str()))
                .or_default()
                .push(pt);
            turn_by_inv.insert(pt.invocation_id.as_str(), (pt.turn_no, pt.rowid));
        }
        for list in parts_by_key.values_mut() {
            list.sort_by_key(|p| (p.rowid, p.turn_no));
        }

        // 2. Materialize completed CommandRunSummary values with deterministic NextTurnReaction.
        let mut cmd_arcs_by_rowid: BTreeMap<i64, Arc<CommandRunSummary>> = BTreeMap::new();
        let mut cmd_arcs_by_handle: HashMap<String, Arc<CommandRunSummary>> = HashMap::new();
        let mut completed_inv_ops: HashSet<(String, String)> = HashSet::new();

        for (&rowid, raw) in &self.commands_by_rowid {
            let linked_seq = raw
                .invocation_id
                .as_ref()
                .and_then(|inv| {
                    raw.operation_id
                        .as_ref()
                        .and_then(|op| self.cmd_seq_by_inv_op.get(&(inv.clone(), op.clone())).copied())
                        .or_else(|| self.cmd_seq_by_inv.get(inv).copied())
                });
            if let (Some(inv), Some(op)) = (&raw.invocation_id, &raw.operation_id) {
                completed_inv_ops.insert((inv.clone(), op.clone()));
            }
            let next_turn = self.link_next_turn(
                raw,
                linked_seq,
                &parts_by_key,
                &turn_by_inv,
            );
            let summary = Arc::new(CommandRunSummary {
                id: raw.id,
                seq: linked_seq,
                created: raw.created,
                work_id: raw.work_id.clone(),
                actor: raw.actor.clone(),
                invocation_id: raw.invocation_id.clone(),
                receipt_handle: raw.receipt_handle.clone(),
                receipt_digest: raw.receipt_digest.clone(),
                tool: raw.tool.clone(),
                program: raw.program.clone(),
                command_line: raw.command_line.clone(),
                directory_mode: raw.directory_mode.clone(),
                working_directory: raw.working_directory.clone(),
                exit_code: raw.exit_code,
                signal: raw.signal,
                timed_out: raw.timed_out,
                cancelled: raw.cancelled,
                success: raw.success,
                problem: raw.problem,
                is_live: false,
                live_state: String::new(),
                elapsed_ms: raw.elapsed_ms,
                error: raw.error.clone(),
                stdout_preview: raw.stdout_preview.clone(),
                stderr_preview: raw.stderr_preview.clone(),
                stdout_bytes: raw.stdout_bytes,
                stderr_bytes: raw.stderr_bytes,
                stdout_complete: raw.stdout_complete,
                stderr_complete: raw.stderr_complete,
                stdout_object: raw.stdout_object.clone(),
                stderr_object: raw.stderr_object.clone(),
                outputs: raw.outputs.clone(),
                missing_outputs: raw.missing_outputs.clone(),
                receiving_delivery: raw.receiving_delivery.clone(),
                next_turn,
            });
            cmd_arcs_by_handle.insert(raw.receipt_handle.clone(), Arc::clone(&summary));
            cmd_arcs_by_rowid.insert(rowid, summary);
        }

        // 3. Deduplicate delivery & package_review events across target='*' vs addressed target.
        let mut winning_pub_seq: HashMap<(String, String, String), (i64, bool)> = HashMap::new();
        for ev in self.events_by_seq.values() {
            if ev.kind == "delivery" || ev.kind == "package_review" {
                if let Some(ref_str) = &ev.reference {
                    let is_addressed = ev.raw_target != "*" && !ev.raw_target.is_empty();
                    let key = (ev.kind.clone(), ev.work_id.clone(), ref_str.clone());
                    let replace = match winning_pub_seq.get(&key) {
                        None => true,
                        Some(&(prev_seq, prev_addr)) => {
                            (is_addressed && !prev_addr)
                                || (is_addressed == prev_addr && ev.seq > prev_seq)
                        }
                    };
                    if replace {
                        winning_pub_seq.insert(key, (ev.seq, is_addressed));
                    }
                }
            }
        }

        // 4. Assemble all 4 deduplicated relay channels into sortable entries.
        struct SortableRelay {
            is_live: bool,
            created: i64,
            sort_seq: i64,
            sub_order: u8,
            tie_key: i64,
            is_primary_seq_owner: bool,
            relay: FlowRelay,
        }

        let mut sortable: Vec<SortableRelay> = Vec::new();
        let mut emitted_review_handles: HashSet<String> = HashSet::new();

        // Channel 1 (DirectMessage / Coordination) & Channel 4 (Delivery / Review) from events
        for ev in self.events_by_seq.values() {
            if ev.kind == "delivery" || ev.kind == "package_review" {
                if let Some(ref_str) = &ev.reference {
                    let key = (ev.kind.clone(), ev.work_id.clone(), ref_str.clone());
                    if let Some(&(winner, _)) = winning_pub_seq.get(&key) {
                        if winner != ev.seq {
                            continue;
                        }
                    }
                }
            }
            if let Some(relay) = self.build_event_relay(ev, &cmd_arcs_by_handle) {
                if ev.kind == "package_review" {
                    if let Some(r) = &ev.reference {
                        emitted_review_handles.insert(r.clone());
                    }
                }
                sortable.push(SortableRelay {
                    is_live: false,
                    created: relay.created,
                    sort_seq: ev.seq,
                    sub_order: 1,
                    tie_key: ev.seq,
                    is_primary_seq_owner: true,
                    relay,
                });
            }
        }

        // Channel 2 (CommandFeedback — completed commands) + Channel 3 (files_supplied handoffs)
        for (&rowid, raw) in &self.commands_by_rowid {
            let Some(cmd_arc) = cmd_arcs_by_rowid.get(&rowid) else {
                continue;
            };
            let turn_no = cmd_arc
                .next_turn
                .as_ref()
                .map(|nt| nt.turn_no)
                .or_else(|| {
                    raw.invocation_id
                        .as_deref()
                        .and_then(|inv| turn_by_inv.get(inv).map(|(t, _)| *t))
                })
                .unwrap_or(0);
            let is_receiving = cmd_arc.receiving_delivery.is_some();
            let (to, is_self_loop, kind_badge) = if is_receiving {
                (
                    RelayTarget::Team(raw.work_id.clone()),
                    false,
                    if raw.problem {
                        "Check Fail".to_owned()
                    } else {
                        "Check Run".to_owned()
                    },
                )
            } else {
                (
                    RelayTarget::SelfLoop {
                        turn: turn_no,
                        streak: 1,
                    },
                    true,
                    if raw.problem {
                        "Cmd Fail".to_owned()
                    } else {
                        "Command".to_owned()
                    },
                )
            };

            let body_preview = command_body_preview(cmd_arc);
            let response = raw
                .invocation_id
                .as_deref()
                .and_then(|inv| self.turns_by_inv.get(inv).map(Arc::clone));
            let references = cmd_arc
                .receiving_delivery
                .iter()
                .cloned()
                .chain(std::iter::once(raw.receipt_handle.clone()))
                .collect();

            let relay = FlowRelay {
                id: raw.id,
                seq: cmd_arc.seq,
                created: raw.created,
                work_id: raw.work_id.clone(),
                from_actor: raw.actor.clone(),
                from_is_operator: raw.from_is_operator,
                to,
                kind: FlowRelayKind::Command,
                is_self_loop,
                kind_badge,
                headline: if raw.command_line.trim().is_empty() {
                    meaningful_output_line(&body_preview, HEADLINE_MAX_CHARS)
                } else {
                    format!("$ {}", raw.command_line)
                },
                body_preview,
                full_body: None,
                event_digest: None,
                reply_to: None,
                command: Some(Arc::clone(cmd_arc)),
                response,
                file_paths: raw.outputs.clone(),
                references,
                verdict: raw.exit_code.map(|c| format!("exit {c}")),
                problem: raw.problem,
            };

            sortable.push(SortableRelay {
                is_live: false,
                created: relay.created,
                sort_seq: cmd_arc.seq.unwrap_or(0),
                sub_order: 2,
                tie_key: rowid,
                is_primary_seq_owner: cmd_arc.seq.is_some(),
                relay,
            });

            // Channel 3a: cross-persona FileHandoff from command_run.files_supplied
            let mut by_author: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            let mut refs_by_author: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for supplied in &raw.files_supplied {
                if let Some(prod) = self.resolve_producer(
                    supplied.reference.as_deref(),
                    supplied.object_hex.as_deref(),
                ) {
                    if !prod.author.is_empty() && prod.author != raw.actor {
                        by_author
                            .entry(prod.author.clone())
                            .or_default()
                            .insert(supplied.path.clone());
                        if let Some(r) = &supplied.reference {
                            refs_by_author
                                .entry(prod.author.clone())
                                .or_default()
                                .push(r.clone());
                        }
                    }
                }
            }
            for (author, paths_set) in by_author {
                let paths: Vec<String> = paths_set.into_iter().collect();
                let badge = if is_receiving {
                    "Checked"
                } else {
                    "StagedForRun"
                };
                let verb = if is_receiving {
                    "checked via"
                } else {
                    "staged for"
                };
                let fh_relay = FlowRelay {
                    id: stable_id("fh_cmd", &format!("{rowid}:{author}")),
                    seq: cmd_arc.seq,
                    created: raw.created,
                    work_id: raw.work_id.clone(),
                    from_actor: author.clone(),
                    from_is_operator: false,
                    to: RelayTarget::Peer(raw.actor.clone()),
                    kind: FlowRelayKind::FileHandoff,
                    is_self_loop: false,
                    kind_badge: badge.to_owned(),
                    headline: format!("{} {verb} {}", summarize_paths(&paths), raw.program),
                    body_preview: format!("$ {}", raw.command_line),
                    full_body: None,
                    event_digest: None,
                    reply_to: None,
                    command: Some(Arc::clone(cmd_arc)),
                    response: None,
                    file_paths: paths,
                    references: refs_by_author.remove(&author).unwrap_or_default(),
                    verdict: raw.exit_code.map(|c| format!("exit {c}")),
                    problem: raw.problem,
                };
                sortable.push(SortableRelay {
                    is_live: false,
                    created: fh_relay.created,
                    sort_seq: cmd_arc.seq.unwrap_or(0),
                    sub_order: 3,
                    tie_key: rowid,
                    is_primary_seq_owner: false,
                    relay: fh_relay,
                });
            }
        }

        // Channel 2b: Live running/queued outbox commands
        for (op_id, cmd_arc) in &self.live_commands {
            if let (Some(inv), Some(op)) = (&cmd_arc.invocation_id, op_id) {
                if completed_inv_ops.contains(&(inv.clone(), op.clone())) {
                    continue;
                }
            }
            let is_receiving = cmd_arc.receiving_delivery.is_some();
            let turn_no = cmd_arc
                .invocation_id
                .as_deref()
                .and_then(|inv| turn_by_inv.get(inv).map(|(t, _)| *t))
                .unwrap_or(0);
            let (to, is_self_loop, kind_badge) = if is_receiving {
                (
                    RelayTarget::Team(cmd_arc.work_id.clone()),
                    false,
                    "Live Check".to_owned(),
                )
            } else {
                (
                    RelayTarget::SelfLoop {
                        turn: turn_no,
                        streak: 1,
                    },
                    true,
                    if cmd_arc.live_state == "pending" {
                        "Queued".to_owned()
                    } else if cmd_arc.live_state == "uncertain" {
                        "Uncertain".to_owned()
                    } else {
                        "Running".to_owned()
                    },
                )
            };
            let response = cmd_arc
                .invocation_id
                .as_deref()
                .and_then(|inv| self.turns_by_inv.get(inv).map(Arc::clone));
            let live_relay = FlowRelay {
                id: cmd_arc.id,
                seq: None,
                created: cmd_arc.created,
                work_id: cmd_arc.work_id.clone(),
                from_actor: cmd_arc.actor.clone(),
                from_is_operator: false,
                to,
                kind: FlowRelayKind::Command,
                is_self_loop,
                kind_badge,
                headline: format!("$ {}", cmd_arc.command_line),
                body_preview: command_body_preview(cmd_arc),
                full_body: None,
                event_digest: None,
                reply_to: None,
                command: Some(Arc::clone(cmd_arc)),
                response,
                file_paths: Vec::new(),
                references: cmd_arc.receiving_delivery.iter().cloned().collect(),
                verdict: Some(cmd_arc.live_state.clone()),
                problem: cmd_arc.problem,
            };
            sortable.push(SortableRelay {
                is_live: true,
                created: live_relay.created,
                sort_seq: i64::MAX,
                sub_order: 9,
                tie_key: live_relay.id as i64,
                is_primary_seq_owner: false,
                relay: live_relay,
            });
        }

        // Channel 3b: cross-persona FileHandoff from deliveries packaging another persona's assets
        for (&rowid, del) in &self.delivery_versions {
            if del.owner.is_empty() {
                continue;
            }
            let mut by_author: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for art in &del.artifacts {
                if let Some(prod) = self.resolve_producer(Some(art.as_str()), None) {
                    if !prod.author.is_empty() && prod.author != del.owner {
                        by_author
                            .entry(prod.author.clone())
                            .or_default()
                            .insert(prod.path.clone());
                    }
                }
            }
            for (author, paths_set) in by_author {
                let paths: Vec<String> = paths_set.into_iter().collect();
                let fh_relay = FlowRelay {
                    id: stable_id("fh_del", &format!("{rowid}:{author}")),
                    seq: None,
                    created: del.created,
                    work_id: del.work_id.clone(),
                    from_actor: author,
                    from_is_operator: false,
                    to: RelayTarget::Peer(del.owner.clone()),
                    kind: FlowRelayKind::FileHandoff,
                    is_self_loop: false,
                    kind_badge: "Delivered".to_owned(),
                    headline: format!(
                        "{} packaged in {}",
                        summarize_paths(&paths),
                        collapse_single_line(&del.title, 140)
                    ),
                    body_preview: collapse_single_line(
                        if del.supported_use.is_empty() {
                            &del.scope
                        } else {
                            &del.supported_use
                        },
                        BODY_PREVIEW_MAX_CHARS,
                    ),
                    full_body: None,
                    event_digest: None,
                    reply_to: None,
                    command: None,
                    response: None,
                    file_paths: paths,
                    references: vec![del.handle.clone()],
                    verdict: non_empty_trimmed(Some(&del.scope)),
                    problem: false,
                };
                sortable.push(SortableRelay {
                    is_live: false,
                    created: fh_relay.created,
                    sort_seq: 0,
                    sub_order: 4,
                    tie_key: rowid,
                    is_primary_seq_owner: false,
                    relay: fh_relay,
                });
            }
        }

        // Channel 3c: cross-persona FileHandoff & fallback Review from package_review versions
        for (&rowid, rev) in &self.review_versions {
            let delivery_meta = rev
                .subject_delivery
                .as_deref()
                .and_then(|d| self.deliveries_by_handle.get(d));
            let delivery_owner = delivery_meta
                .map(|d| d.owner.as_str())
                .filter(|s| !s.is_empty());

            // Collect assets reviewed (subject_artifacts + delivery.artifacts)
            let mut reviewed_assets: Vec<&str> = rev
                .subject_artifacts
                .iter()
                .map(String::as_str)
                .collect();
            if let Some(dm) = delivery_meta {
                for art in &dm.artifacts {
                    reviewed_assets.push(art.as_str());
                }
            }

            let mut by_author: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for art in reviewed_assets {
                if let Some(prod) = self.resolve_producer(Some(art), None) {
                    if !prod.author.is_empty() && prod.author != rev.author {
                        by_author
                            .entry(prod.author.clone())
                            .or_default()
                            .insert(prod.path.clone());
                    }
                }
            }

            // Emit Reviewed file handoffs for contributing authors distinct from the reviewer
            // (and if already emitted as a Review targeting delivery_owner, still emit when
            // files were authored by another contributor or when not covered by event window).
            for (author, paths_set) in &by_author {
                if emitted_review_handles.contains(&rev.handle)
                    && delivery_owner == Some(author.as_str())
                {
                    continue;
                }
                let paths: Vec<String> = paths_set.iter().cloned().collect();
                let to = if rev.from_is_operator {
                    RelayTarget::Operator(rev.author.clone())
                } else {
                    RelayTarget::Peer(rev.author.clone())
                };
                let problem = rev.verdict.as_deref().is_some_and(is_problem_verdict);
                let mut refs = vec![rev.handle.clone()];
                if let Some(d) = &rev.subject_delivery {
                    refs.push(d.clone());
                }
                let fh_relay = FlowRelay {
                    id: stable_id("fh_rev", &format!("{rowid}:{author}")),
                    seq: None,
                    created: rev.created,
                    work_id: rev.work_id.clone(),
                    from_actor: author.clone(),
                    from_is_operator: false,
                    to,
                    kind: FlowRelayKind::FileHandoff,
                    is_self_loop: false,
                    kind_badge: "Reviewed".to_owned(),
                    headline: format!(
                        "{} reviewed: {}",
                        summarize_paths(&paths),
                        collapse_single_line(&rev.criterion, 140)
                    ),
                    body_preview: collapse_single_line(&rev.finding, BODY_PREVIEW_MAX_CHARS),
                    full_body: {
                        let finding_trim = rev.finding.trim();
                        let criterion_trim = rev.criterion.trim();
                        if !finding_trim.is_empty() {
                            Some(
                                if !criterion_trim.is_empty() && criterion_trim != finding_trim {
                                    format!("{criterion_trim}\n\n{finding_trim}")
                                } else {
                                    finding_trim.to_owned()
                                },
                            )
                        } else if !criterion_trim.is_empty() {
                            Some(criterion_trim.to_owned())
                        } else {
                            None
                        }
                    },
                    event_digest: None,
                    reply_to: None,
                    command: None,
                    response: None,
                    file_paths: paths,
                    references: refs,
                    verdict: rev.verdict.clone(),
                    problem,
                };
                sortable.push(SortableRelay {
                    is_live: false,
                    created: fh_relay.created,
                    sort_seq: 0,
                    sub_order: 5,
                    tie_key: rowid,
                    is_primary_seq_owner: false,
                    relay: fh_relay,
                });
            }
        }

        // 5. Sort chronologically (oldest -> newest, live commands at the newest tip).
        sortable.sort_by_key(|item| {
            (
                item.is_live,
                item.created,
                item.sort_seq,
                item.sub_order,
                item.tie_key,
                item.relay.id,
            )
        });

        // 6. Post-pass: compute per-persona self-iteration streaks, indexes, PersonaFlowSummary,
        //    HottestHandoff, and counters.
        let mut relays: Vec<FlowRelay> = Vec::with_capacity(sortable.len());
        let mut relay_index_by_seq: HashMap<i64, usize> = HashMap::new();
        let mut relay_indices_by_persona: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut relay_indices_by_work: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut by_persona: BTreeMap<String, PersonaFlowSummary> = BTreeMap::new();
        let mut by_persona_work: HashMap<(String, String), PersonaFlowSummary> = HashMap::new();
        let mut pair_edges: BTreeMap<(String, String), PairFlowEdge> = BTreeMap::new();
        let mut streak_by_persona: HashMap<String, SelfLoopStreakState> = HashMap::new();
        let mut streak_by_persona_work: HashMap<(String, String), SelfLoopStreakState> =
            HashMap::new();

        let mut total_commands = 0usize;

        for mut item in sortable {
            let idx = relays.len();
            let from_is_persona =
                is_persona_actor(&item.relay.from_actor, item.relay.from_is_operator);

            if from_is_persona {
                update_self_loop_streak(&mut streak_by_persona, &mut item.relay);
            }
            let work_streak = if from_is_persona && !item.relay.work_id.is_empty() {
                let key = (item.relay.from_actor.clone(), item.relay.work_id.clone());
                if item.relay.is_self_loop {
                    let turn_key = self_loop_turn_key(&item.relay);
                    Some(
                        streak_by_persona_work
                            .entry(key)
                            .or_default()
                            .record_turn(turn_key),
                    )
                } else {
                    streak_by_persona_work.entry(key).or_default().reset();
                    Some(0)
                }
            } else {
                None
            };

            if item.relay.kind == FlowRelayKind::Command {
                total_commands += 1;
            }

            if let Some(seq) = item.relay.seq {
                if item.is_primary_seq_owner {
                    relay_index_by_seq.insert(seq, idx);
                } else {
                    relay_index_by_seq.entry(seq).or_insert(idx);
                }
            }

            if from_is_persona {
                relay_indices_by_persona
                    .entry(item.relay.from_actor.clone())
                    .or_default()
                    .push(idx);

                let last_passed_snippet = if item.relay.kind == FlowRelayKind::Command {
                    let head = collapse_single_line(&item.relay.headline, 72);
                    let out = meaningful_output_line(&item.relay.body_preview, 100);
                    match (head.is_empty(), out.is_empty()) {
                        (true, true) => None,
                        (false, true) => Some(head),
                        (true, false) => Some(out),
                        (false, false) => {
                            Some(truncate_chars(&format!("{head} \u{00b7} {out}"), 180))
                        }
                    }
                } else {
                    let snippet_src = if item.relay.headline.is_empty() {
                        &item.relay.body_preview
                    } else {
                        &item.relay.headline
                    };
                    non_empty_trimmed(Some(snippet_src)).map(|s| collapse_single_line(&s, 180))
                };

                let summary = by_persona
                    .entry(item.relay.from_actor.clone())
                    .or_default();
                summary.last_passed_to = Some(item.relay.to.clone());
                summary.last_passed_relay_id = Some(item.relay.id);
                summary.last_passed_seq = item.relay.seq;
                summary.last_passed_created = Some(item.relay.created);
                summary.last_passed_snippet = last_passed_snippet.clone();

                if !item.relay.work_id.is_empty() {
                    let work_to = match (&item.relay.to, work_streak) {
                        (RelayTarget::SelfLoop { turn, .. }, Some(streak)) => {
                            RelayTarget::SelfLoop {
                                turn: *turn,
                                streak,
                            }
                        }
                        _ => item.relay.to.clone(),
                    };
                    let work_summary = by_persona_work
                        .entry((item.relay.from_actor.clone(), item.relay.work_id.clone()))
                        .or_default();
                    work_summary.last_passed_to = Some(work_to);
                    work_summary.last_passed_relay_id = Some(item.relay.id);
                    work_summary.last_passed_seq = item.relay.seq;
                    work_summary.last_passed_created = Some(item.relay.created);
                    work_summary.last_passed_snippet = last_passed_snippet;
                }
            }

            if let Some(peer) = item.relay.to.peer_id() {
                if is_persona_actor(peer, false) {
                    if !from_is_persona || peer != item.relay.from_actor {
                        relay_indices_by_persona
                            .entry(peer.to_owned())
                            .or_default()
                            .push(idx);
                    }
                    by_persona.entry(peer.to_owned()).or_default();
                    if !item.relay.work_id.is_empty() {
                        by_persona_work
                            .entry((peer.to_owned(), item.relay.work_id.clone()))
                            .or_default();
                    }
                    if from_is_persona && !item.relay.is_self_loop && peer != item.relay.from_actor
                    {
                        if let Some(sender_sum) = by_persona.get_mut(&item.relay.from_actor) {
                            *sender_sum
                                .sent_by_peer
                                .entry(peer.to_owned())
                                .or_insert(0) += 1;
                        }
                        if let Some(recv_sum) = by_persona.get_mut(peer) {
                            *recv_sum
                                .recv_by_peer
                                .entry(item.relay.from_actor.clone())
                                .or_insert(0) += 1;
                        }
                        if !item.relay.work_id.is_empty() {
                            if let Some(sender_sum) = by_persona_work.get_mut(&(
                                item.relay.from_actor.clone(),
                                item.relay.work_id.clone(),
                            )) {
                                *sender_sum
                                    .sent_by_peer
                                    .entry(peer.to_owned())
                                    .or_insert(0) += 1;
                            }
                            if let Some(recv_sum) = by_persona_work
                                .get_mut(&(peer.to_owned(), item.relay.work_id.clone()))
                            {
                                *recv_sum
                                    .recv_by_peer
                                    .entry(item.relay.from_actor.clone())
                                    .or_insert(0) += 1;
                            }
                        }
                        let pair_key = (item.relay.from_actor.clone(), peer.to_owned());
                        let edge = pair_edges.entry(pair_key).or_insert_with(|| PairFlowEdge {
                            from: item.relay.from_actor.clone(),
                            to: peer.to_owned(),
                            ..Default::default()
                        });
                        edge.total = edge.total.saturating_add(1);
                        match item.relay.kind {
                            FlowRelayKind::Message => {
                                edge.messages = edge.messages.saturating_add(1);
                            }
                            FlowRelayKind::Handoff | FlowRelayKind::FileHandoff => {
                                edge.handoffs = edge.handoffs.saturating_add(1);
                            }
                            FlowRelayKind::Delivery => {
                                edge.deliveries = edge.deliveries.saturating_add(1);
                            }
                            FlowRelayKind::Review => {
                                edge.reviews = edge.reviews.saturating_add(1);
                            }
                            FlowRelayKind::Agreement => {
                                edge.agreements = edge.agreements.saturating_add(1);
                            }
                            FlowRelayKind::Command | FlowRelayKind::Workcell => {}
                        }
                        if item.relay.problem {
                            edge.problem_count = edge.problem_count.saturating_add(1);
                        }
                        edge.file_count = edge
                            .file_count
                            .saturating_add(item.relay.file_paths.len() as u32);
                        if edge.latest_relay_id.is_none() || item.relay.created >= edge.latest_created
                        {
                            edge.latest_relay_id = Some(item.relay.id);
                            edge.latest_created = item.relay.created;
                            edge.latest_kind = Some(item.relay.kind);
                            let headline_src = if !item.relay.headline.trim().is_empty() {
                                item.relay.headline.as_str()
                            } else {
                                item.relay.body_preview.as_str()
                            };
                            edge.latest_headline = non_empty_trimmed(Some(headline_src))
                                .map(|s| collapse_single_line(&s, 140));
                        }
                    }
                }
            }

            if !item.relay.work_id.is_empty() {
                relay_indices_by_work
                    .entry(item.relay.work_id.clone())
                    .or_default()
                    .push(idx);
            }

            relays.push(item.relay);
        }

        // Apply final self_iteration_streak to each persona summary (global and per-work).
        for (actor, state) in streak_by_persona {
            if let Some(summary) = by_persona.get_mut(&actor) {
                summary.self_iteration_streak = state.streak();
            }
        }
        for (key, state) in streak_by_persona_work {
            if let Some(summary) = by_persona_work.get_mut(&key) {
                summary.self_iteration_streak = state.streak();
            }
        }

        // Populate per-persona recent_responses & last_response (newest-first, global & per-work).
        let mut resp_by_persona: HashMap<&str, Vec<Arc<TurnResponseSummary>>> = HashMap::new();
        let mut resp_by_persona_work: HashMap<(&str, &str), Vec<Arc<TurnResponseSummary>>> =
            HashMap::new();
        for resp in self.turns_by_inv.values() {
            if is_persona_actor(&resp.actor, false) {
                resp_by_persona
                    .entry(resp.actor.as_str())
                    .or_default()
                    .push(Arc::clone(resp));
                if !resp.work_id.is_empty() {
                    resp_by_persona_work
                        .entry((resp.actor.as_str(), resp.work_id.as_str()))
                        .or_default()
                        .push(Arc::clone(resp));
                }
            }
        }
        for (actor, mut list) in resp_by_persona {
            list.sort_by(|a, b| {
                b.updated
                    .cmp(&a.updated)
                    .then_with(|| b.created.cmp(&a.created))
                    .then_with(|| b.invocation_id.cmp(&a.invocation_id))
            });
            list.truncate(RECENT_PER_PERSONA_CAP);
            let summary = by_persona.entry(actor.to_owned()).or_default();
            summary.last_response = list.first().cloned();
            summary.recent_responses = list;
        }
        for ((actor, work_id), mut list) in resp_by_persona_work {
            list.sort_by(|a, b| {
                b.updated
                    .cmp(&a.updated)
                    .then_with(|| b.created.cmp(&a.created))
                    .then_with(|| b.invocation_id.cmp(&a.invocation_id))
            });
            list.truncate(RECENT_PER_PERSONA_CAP);
            let summary = by_persona_work
                .entry((actor.to_owned(), work_id.to_owned()))
                .or_default();
            summary.last_response = list.first().cloned();
            summary.recent_responses = list;
        }

        // Populate per-persona recent_commands & last_command (newest-first, completed only).
        type RowCmdList = Vec<(i64, Arc<CommandRunSummary>)>;
        let mut cmds_by_persona: HashMap<&str, RowCmdList> = HashMap::new();
        let mut cmds_by_persona_work: HashMap<(&str, &str), RowCmdList> = HashMap::new();
        for (&rowid, cmd) in &cmd_arcs_by_rowid {
            if is_persona_actor(&cmd.actor, false) {
                cmds_by_persona
                    .entry(cmd.actor.as_str())
                    .or_default()
                    .push((rowid, Arc::clone(cmd)));
                if !cmd.work_id.is_empty() {
                    cmds_by_persona_work
                        .entry((cmd.actor.as_str(), cmd.work_id.as_str()))
                        .or_default()
                        .push((rowid, Arc::clone(cmd)));
                }
            }
        }
        for (actor, mut list) in cmds_by_persona {
            list.sort_by(|(ra, a), (rb, b)| {
                b.created
                    .cmp(&a.created)
                    .then_with(|| b.seq.cmp(&a.seq))
                    .then_with(|| rb.cmp(ra))
            });
            let recent: Vec<Arc<CommandRunSummary>> = list
                .into_iter()
                .take(RECENT_PER_PERSONA_CAP)
                .map(|(_, c)| c)
                .collect();
            let summary = by_persona.entry(actor.to_owned()).or_default();
            summary.last_command = recent.first().cloned();
            summary.recent_commands = recent;
        }
        for ((actor, work_id), mut list) in cmds_by_persona_work {
            list.sort_by(|(ra, a), (rb, b)| {
                b.created
                    .cmp(&a.created)
                    .then_with(|| b.seq.cmp(&a.seq))
                    .then_with(|| rb.cmp(ra))
            });
            let recent: Vec<Arc<CommandRunSummary>> = list
                .into_iter()
                .take(RECENT_PER_PERSONA_CAP)
                .map(|(_, c)| c)
                .collect();
            let summary = by_persona_work
                .entry((actor.to_owned(), work_id.to_owned()))
                .or_default();
            summary.last_command = recent.first().cloned();
            summary.recent_commands = recent;
        }

        // Populate per-persona live_command (global and per-work).
        for (op_id, cmd_arc) in &self.live_commands {
            if let (Some(inv), Some(op)) = (&cmd_arc.invocation_id, op_id) {
                if completed_inv_ops.contains(&(inv.clone(), op.clone())) {
                    continue;
                }
            }
            if is_persona_actor(&cmd_arc.actor, false) {
                let summary = by_persona.entry(cmd_arc.actor.clone()).or_default();
                summary.live_command = Some(Arc::clone(cmd_arc));
                if !cmd_arc.work_id.is_empty() {
                    let work_summary = by_persona_work
                        .entry((cmd_arc.actor.clone(), cmd_arc.work_id.clone()))
                        .or_default();
                    work_summary.live_command = Some(Arc::clone(cmd_arc));
                }
            }
        }

        // Compute hottest_handoff (newest non-self-loop passing relay) and
        // hottest_peer_handoff (strictly persona -> distinct peer persona)
        // globally and per work.
        let mut hottest_handoff: Option<HottestHandoff> = None;
        let mut hottest_handoff_by_work: BTreeMap<String, HottestHandoff> = BTreeMap::new();
        let mut hottest_peer_handoff: Option<HottestHandoff> = None;
        let mut hottest_peer_handoff_by_work: BTreeMap<String, HottestHandoff> = BTreeMap::new();
        for relay in relays.iter().rev() {
            if relay.is_self_loop || relay.kind == FlowRelayKind::Command {
                continue;
            }
            let is_peer_handoff = is_persona_actor(&relay.from_actor, relay.from_is_operator)
                && relay.to.peer_id().is_some_and(|peer| {
                    is_persona_actor(peer, false) && peer != relay.from_actor.as_str()
                });

            let need_any_global = hottest_handoff.is_none();
            let need_any_work =
                !relay.work_id.is_empty() && !hottest_handoff_by_work.contains_key(&relay.work_id);
            let need_peer_global = is_peer_handoff && hottest_peer_handoff.is_none();
            let need_peer_work = is_peer_handoff
                && !relay.work_id.is_empty()
                && !hottest_peer_handoff_by_work.contains_key(&relay.work_id);

            if !(need_any_global || need_any_work || need_peer_global || need_peer_work) {
                continue;
            }

            let snippet_src = if !relay.body_preview.is_empty() {
                &relay.body_preview
            } else {
                &relay.headline
            };
            let hh = HottestHandoff {
                relay_id: relay.id,
                seq: relay.seq,
                created: relay.created,
                work_id: relay.work_id.clone(),
                from: relay.from_actor.clone(),
                to: relay_target_to_hottest_to(&relay.to, &relay.from_actor),
                kind_badge: relay.kind_badge.clone(),
                headline: relay.headline.clone(),
                snippet: collapse_single_line(snippet_src, 180),
                file_path: relay.file_paths.first().cloned(),
            };
            if need_any_global {
                hottest_handoff = Some(hh.clone());
            }
            if need_any_work {
                hottest_handoff_by_work.insert(relay.work_id.clone(), hh.clone());
            }
            if need_peer_global {
                hottest_peer_handoff = Some(hh.clone());
            }
            if need_peer_work {
                hottest_peer_handoff_by_work.insert(relay.work_id.clone(), hh);
            }
        }

        Arc::new(FlowLedger {
            generation: self.generation,
            has_older: self.has_older_cmds || self.has_older_events || self.has_older_turns,
            relays: Arc::new(relays),
            by_persona,
            by_persona_work,
            pair_edges,
            relay_indices_by_persona,
            relay_indices_by_work,
            hottest_handoff,
            hottest_handoff_by_work,
            hottest_peer_handoff,
            hottest_peer_handoff_by_work,
            total_commands,
            relay_index_by_seq: Arc::new(relay_index_by_seq),
        })
    }

    fn link_next_turn(
        &self,
        cmd: &RawCommandRun,
        cmd_seq: Option<i64>,
        parts_by_key: &HashMap<(&str, &str), Vec<&ParticipationTurn>>,
        turn_by_inv: &HashMap<&str, (u64, i64)>,
    ) -> Option<NextTurnReaction> {
        let turns = parts_by_key.get(&(cmd.work_id.as_str(), cmd.actor.as_str()))?;
        let cmd_inv_rowid = cmd
            .invocation_id
            .as_deref()
            .and_then(|inv| turn_by_inv.get(inv).map(|(_, rid)| *rid));

        let matched = if let Some(seq) = cmd_seq {
            let mut prev_cursor = i64::MIN;
            let mut found = None;
            for pt in turns {
                let is_different_inv = cmd.invocation_id.as_deref() != Some(pt.invocation_id.as_str());
                let after_cmd_inv = cmd_inv_rowid.is_none_or(|rid| pt.rowid > rid);
                if is_different_inv && after_cmd_inv && prev_cursor < seq && seq <= pt.cursor_seq {
                    found = Some(*pt);
                    break;
                }
                prev_cursor = pt.cursor_seq;
            }
            found
        } else {
            None
        };

        let pt = matched.or_else(|| {
            turns
                .iter()
                .copied()
                .find(|pt| {
                    if cmd.invocation_id.as_deref() == Some(pt.invocation_id.as_str()) {
                        return false;
                    }
                    if let Some(cmd_rid) = cmd_inv_rowid {
                        pt.rowid > cmd_rid
                    } else {
                        pt.accepted_at >= cmd.finished && pt.rowid > cmd.rowid
                    }
                })
        })?;

        // Enrich from full accepted TurnResponseSummary if loaded; otherwise use participation metadata.
        if let Some(resp) = self.turns_by_inv.get(&pt.invocation_id) {
            Some(NextTurnReaction {
                invocation_id: pt.invocation_id.clone(),
                turn_no: pt.turn_no,
                accepted_at: resp.updated,
                work_status: if resp.work_status.is_empty() {
                    pt.work_status.clone()
                } else {
                    resp.work_status.clone()
                },
                work_reason: if resp.work_reason.is_empty() {
                    pt.work_reason.clone()
                } else {
                    resp.work_reason.clone()
                },
                continuation_kind: if resp.continuation_kind.is_empty() {
                    pt.continuation_kind.clone()
                } else {
                    resp.continuation_kind.clone()
                },
                continuation_detail: if resp.continuation_detail.is_empty() {
                    pt.continuation_detail.clone()
                } else {
                    resp.continuation_detail.clone()
                },
                next_tools: if resp.op_tools.is_empty() {
                    pt.tools.clone()
                } else {
                    resp.op_tools.clone()
                },
            })
        } else {
            Some(NextTurnReaction {
                invocation_id: pt.invocation_id.clone(),
                turn_no: pt.turn_no,
                accepted_at: pt.accepted_at,
                work_status: pt.work_status.clone(),
                work_reason: pt.work_reason.clone(),
                continuation_kind: pt.continuation_kind.clone(),
                continuation_detail: pt.continuation_detail.clone(),
                next_tools: pt.tools.clone(),
            })
        }
    }

    fn resolve_producer(
        &self,
        reference: Option<&str>,
        object_hex: Option<&str>,
    ) -> Option<&ProducerInfo> {
        if let Some(r) = reference {
            if let Some(p) = self.asset_producers.get(r) {
                return Some(p);
            }
            if r.starts_with("asset:") {
                if let Some(p) = self.asset_producers.get(strip_rev_suffix(r)) {
                    return Some(p);
                }
            }
            if r.starts_with("object:") {
                let bare = strip_object_prefix(r);
                if let Some(p) = self.object_producers.get(bare) {
                    return Some(p);
                }
            }
        }
        if let Some(hex) = object_hex {
            if let Some(p) = self.object_producers.get(strip_object_prefix(hex)) {
                return Some(p);
            }
        }
        None
    }

    fn resolve_reference_paths(&self, references: &[String], extra_paths: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut push_path = |p: &str| {
            let norm = normalize_path(p);
            if !norm.is_empty() && seen.insert(norm.clone()) {
                out.push(norm);
            }
        };

        for p in extra_paths {
            push_path(p);
        }
        for r in references {
            if r.starts_with("asset:") || r.starts_with("object:") {
                if let Some(prod) = self.resolve_producer(Some(r.as_str()), None) {
                    push_path(&prod.path);
                }
            } else if r.starts_with("delivery:") {
                if let Some(del) = self.deliveries_by_handle.get(r) {
                    for art in &del.artifacts {
                        if let Some(prod) = self.resolve_producer(Some(art.as_str()), None) {
                            push_path(&prod.path);
                        }
                    }
                }
            }
        }
        out
    }

    fn build_event_relay(
        &self,
        ev: &RawEvent,
        cmd_arcs_by_handle: &HashMap<String, Arc<CommandRunSummary>>,
    ) -> Option<FlowRelay> {
        let from_is_workcell = is_workcell_actor(&ev.raw_actor);
        let from_is_operator = if from_is_workcell || ev.raw_actor == "runtime" {
            false
        } else if ev.kind == "delegated_task_cancelled" {
            ev.raw_actor.eq_ignore_ascii_case("user") || ev.raw_actor.starts_with("operator:")
        } else {
            ev.invocation_id.is_none()
        };

        let wc_task_id = ev
            .workcell_task_id
            .as_deref()
            .or_else(|| {
                ev.raw_actor
                    .strip_prefix("workcell:")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                ev.raw_target
                    .strip_prefix("workcell:")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        let wc_meta = wc_task_id.and_then(|tid| self.workcell_tasks.get(tid));
        let wc_surface = ev
            .workcell_surface
            .as_deref()
            .or_else(|| wc_meta.and_then(|m| m.surface.as_deref()));
        let wc_eff_model_name = ev
            .workcell_effective_model_name
            .as_deref()
            .or_else(|| wc_meta.and_then(|m| m.effective_model_name.as_deref()));
        let wc_eff_model = ev
            .workcell_effective_model
            .as_deref()
            .or_else(|| wc_meta.and_then(|m| m.effective_model.as_deref()));

        let from_actor = if from_is_operator {
            ev.raw_actor
                .strip_prefix("operator:")
                .unwrap_or(&ev.raw_actor)
                .trim()
                .to_owned()
        } else if from_is_workcell {
            match wc_surface.map(str::trim).filter(|s| !s.is_empty()) {
                Some(surf) => format!("workcell:{surf}"),
                None => ev.raw_actor.clone(),
            }
        } else {
            ev.raw_actor.clone()
        };

        let mut to = classify_target(&ev.raw_target, &from_actor, &ev.work_id);
        let kind: FlowRelayKind;
        let kind_badge: String;
        let mut headline: String;
        let body_preview: String;
        let mut full_body: Option<String> = None;
        let mut file_paths = self.resolve_reference_paths(&ev.references, &ev.attachment_paths);
        let mut references = ev.references.clone();
        let mut verdict = ev.verdict.clone();
        let mut problem = false;
        let mut linked_cmd: Option<Arc<CommandRunSummary>> = None;

        match ev.kind.as_str() {
            "message" => {
                let has_file_refs = !file_paths.is_empty()
                    && ev.references.iter().any(|r| {
                        r.starts_with("asset:")
                            || r.starts_with("object:")
                            || r.starts_with("delivery:")
                    });
                if has_file_refs && !matches!(to, RelayTarget::SelfLoop { .. }) {
                    kind = FlowRelayKind::FileHandoff;
                    kind_badge = "SharedInMessage".to_owned();
                } else {
                    kind = FlowRelayKind::Message;
                    kind_badge = if ev.raw_target == "*" {
                        "Broadcast".to_owned()
                    } else {
                        "Message".to_owned()
                    };
                }
                headline = collapse_single_line(&ev.primary_text, HEADLINE_MAX_CHARS);
                if headline.is_empty() && !file_paths.is_empty() {
                    headline = format!("Shared {}", summarize_paths(&file_paths));
                }
                body_preview = collapse_single_line(&ev.primary_text, BODY_PREVIEW_MAX_CHARS);
                if ev.primary_text.chars().count() > BODY_PREVIEW_MAX_CHARS {
                    full_body = Some(ev.primary_text.clone());
                }
            }
            "reply" | "user_message" | "requester_message" | "request_reply"
            | "human_request_progress" => {
                kind = FlowRelayKind::Message;
                kind_badge = match ev.kind.as_str() {
                    "reply" => "Reply",
                    "user_message" => "Human",
                    "requester_message" => "Requester",
                    "request_reply" => "Req Reply",
                    "human_request_progress" => "Human Prog",
                    _ => "Message",
                }
                .to_owned();
                headline = ev
                    .title
                    .as_deref()
                    .filter(|_| ev.kind == "human_request_progress")
                    .map(|t| collapse_single_line(t, HEADLINE_MAX_CHARS))
                    .unwrap_or_else(|| collapse_single_line(&ev.primary_text, HEADLINE_MAX_CHARS));
                body_preview = collapse_single_line(&ev.primary_text, BODY_PREVIEW_MAX_CHARS);
                if ev.primary_text.chars().count() > BODY_PREVIEW_MAX_CHARS {
                    full_body = Some(ev.primary_text.clone());
                }
                if verdict.is_none() {
                    verdict = ev.state.clone();
                }
            }
            "invitation" | "invitation_response" | "contribution_proposal" => {
                kind = FlowRelayKind::Handoff;
                kind_badge = match ev.kind.as_str() {
                    "invitation" => "Invite",
                    "contribution_proposal" => "Proposal",
                    "invitation_response" => {
                        if ev.accepted == Some(false) {
                            problem = true;
                            "Declined"
                        } else {
                            "Joined"
                        }
                    }
                    _ => "Handoff",
                }
                .to_owned();
                if ev.kind == "invitation_response" {
                    match (ev.commitment.as_deref(), ev.reason.as_deref()) {
                        (Some(c), Some(r)) if c != r => {
                            let combined_line = format!("{c} \u{2014} Reason: {r}");
                            headline = collapse_single_line(&combined_line, HEADLINE_MAX_CHARS);
                            body_preview =
                                collapse_single_line(&combined_line, BODY_PREVIEW_MAX_CHARS);
                            full_body = Some(format!("{c}\n\nReason: {r}"));
                        }
                        _ => {
                            headline = collapse_single_line(&ev.primary_text, HEADLINE_MAX_CHARS);
                            body_preview =
                                collapse_single_line(&ev.primary_text, BODY_PREVIEW_MAX_CHARS);
                            if ev.primary_text.chars().count() > BODY_PREVIEW_MAX_CHARS {
                                full_body = Some(ev.primary_text.clone());
                            }
                        }
                    }
                } else {
                    headline = collapse_single_line(&ev.primary_text, HEADLINE_MAX_CHARS);
                    body_preview = collapse_single_line(&ev.primary_text, BODY_PREVIEW_MAX_CHARS);
                    if ev.primary_text.chars().count() > BODY_PREVIEW_MAX_CHARS {
                        full_body = Some(ev.primary_text.clone());
                    }
                }
                if verdict.is_none() && ev.kind == "invitation_response" {
                    verdict = ev
                        .accepted
                        .map(|a| if a { "accepted" } else { "declined" }.to_owned());
                }
            }
            "handoff_offered" | "handoff_resolved" => {
                kind = FlowRelayKind::Handoff;
                if ev.kind == "handoff_resolved" && ev.raw_target == "*" {
                    let other = match (ev.handoff_from.as_deref(), ev.handoff_to.as_deref()) {
                        (Some(f), Some(t)) if f == from_actor => Some(t),
                        (Some(f), Some(_)) => Some(f),
                        _ => None,
                    };
                    if let Some(peer) = other.filter(|p| !p.is_empty() && *p != from_actor) {
                        to = RelayTarget::Peer(peer.to_owned());
                    }
                }
                if ev.kind == "handoff_resolved" {
                    let st = ev.state.as_deref().unwrap_or("");
                    verdict = non_empty_trimmed(Some(st));
                    problem = matches!(st, "declined" | "withdrawn");
                    kind_badge = match st {
                        "accepted" => "Handoff \u{2713}".to_owned(),
                        "declined" | "withdrawn" => "Handoff \u{2717}".to_owned(),
                        _ => "Handoff".to_owned(),
                    };
                } else {
                    kind_badge = "Handoff".to_owned();
                }
                let head_src = ev
                    .reason
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&ev.primary_text);
                headline = collapse_single_line(head_src, HEADLINE_MAX_CHARS);
                body_preview = collapse_single_line(&ev.primary_text, BODY_PREVIEW_MAX_CHARS);
            }
            "agreement_proposed" | "agreement_response" => {
                kind = FlowRelayKind::Agreement;
                kind_badge = if ev.kind == "agreement_proposed" {
                    "Agreement"
                } else {
                    match verdict.as_deref().map(str::trim) {
                        Some(v) if v.eq_ignore_ascii_case("endorse") => "Endorsed",
                        Some(v) if v.eq_ignore_ascii_case("dissent") => "Dissented",
                        Some(v) if v.eq_ignore_ascii_case("withdraw") => "Withdrew",
                        _ => "Position",
                    }
                }
                .to_owned();
                headline = ev
                    .title
                    .as_deref()
                    .map(|t| collapse_single_line(t, HEADLINE_MAX_CHARS))
                    .unwrap_or_else(|| collapse_single_line(&ev.primary_text, HEADLINE_MAX_CHARS));
                body_preview = collapse_single_line(&ev.primary_text, BODY_PREVIEW_MAX_CHARS);
                if let Some(v) = &verdict {
                    problem = is_problem_verdict(v);
                }
            }
            "human_request" | "human_request_packet" | "requirements_amended"
            | "explicit_resume" => {
                kind = FlowRelayKind::Handoff;
                kind_badge = match ev.kind.as_str() {
                    "human_request" => "Human Req",
                    "human_request_packet" => "Req Packet",
                    "requirements_amended" => "Amended",
                    "explicit_resume" => "Resumed",
                    _ => "Handoff",
                }
                .to_owned();
                headline = ev
                    .title
                    .as_deref()
                    .map(|t| collapse_single_line(t, HEADLINE_MAX_CHARS))
                    .unwrap_or_else(|| collapse_single_line(&ev.primary_text, HEADLINE_MAX_CHARS));
                body_preview = collapse_single_line(&ev.primary_text, BODY_PREVIEW_MAX_CHARS);
                if let Some(v) = &verdict {
                    problem = is_problem_verdict(v);
                }
            }
            "asset_feedback" => {
                if let Some(p) = &ev.asset_path {
                    if !file_paths.contains(p) {
                        file_paths.insert(0, p.clone());
                    }
                }
                if let Some(rec) = &ev.recipient {
                    if ev.recipient_kind.as_deref() == Some("operator") {
                        to = RelayTarget::Operator(rec.clone());
                    } else if rec != &from_actor {
                        to = RelayTarget::Peer(rec.clone());
                    }
                }
                let cross_persona = ev
                    .content_author
                    .as_deref()
                    .is_some_and(|ca| !ca.is_empty() && ca != from_actor);
                if cross_persona || !file_paths.is_empty() {
                    kind = FlowRelayKind::FileHandoff;
                    kind_badge = "Commented".to_owned();
                } else {
                    kind = FlowRelayKind::Message;
                    kind_badge = "Feedback".to_owned();
                }
                headline = if !file_paths.is_empty() {
                    format!(
                        "{}: {}",
                        basename_of(&file_paths[0]),
                        collapse_single_line(&ev.primary_text, 180)
                    )
                } else {
                    collapse_single_line(&ev.primary_text, HEADLINE_MAX_CHARS)
                };
                body_preview = collapse_single_line(&ev.primary_text, BODY_PREVIEW_MAX_CHARS);
                if ev.primary_text.chars().count() > BODY_PREVIEW_MAX_CHARS {
                    full_body = Some(ev.primary_text.clone());
                }
            }
            "delivery" => {
                kind = FlowRelayKind::Delivery;
                kind_badge = "Delivery".to_owned();
                let del_meta = ev
                    .reference
                    .as_deref()
                    .and_then(|r| self.deliveries_by_handle.get(r));
                let title = ev
                    .delivery_title
                    .as_deref()
                    .or_else(|| del_meta.map(|d| d.title.as_str()))
                    .or(ev.reference.as_deref())
                    .unwrap_or("Delivery");
                let scope = ev
                    .delivery_scope
                    .as_deref()
                    .or_else(|| del_meta.map(|d| d.scope.as_str()))
                    .unwrap_or("");
                let supported = ev
                    .delivery_supported_use
                    .as_deref()
                    .or_else(|| del_meta.map(|d| d.supported_use.as_str()))
                    .unwrap_or("");
                if file_paths.is_empty() {
                    let arts = if !ev.delivery_artifacts.is_empty() {
                        &ev.delivery_artifacts
                    } else if let Some(dm) = del_meta {
                        &dm.artifacts
                    } else {
                        &ev.delivery_artifacts
                    };
                    file_paths = self.resolve_reference_paths(arts, &[]);
                }
                headline = collapse_single_line(title, HEADLINE_MAX_CHARS);
                body_preview = collapse_single_line(
                    if supported.is_empty() { scope } else { supported },
                    BODY_PREVIEW_MAX_CHARS,
                );
                if verdict.is_none() {
                    verdict = non_empty_trimmed(Some(scope));
                }
            }
            "delivery_check" => {
                kind = FlowRelayKind::Review;
                let ok = ev.check_success.unwrap_or(false)
                    && !ev.check_timed_out
                    && !ev.check_cancelled
                    && ev.check_error.is_none();
                problem = !ok;
                kind_badge = if ok {
                    "Check \u{2713}".to_owned()
                } else {
                    "Check \u{2717}".to_owned()
                };
                let del_meta = ev
                    .delivery_ref
                    .as_deref()
                    .and_then(|r| self.deliveries_by_handle.get(r));
                if let Some(dm) = del_meta {
                    if !dm.owner.is_empty() && dm.owner != from_actor {
                        to = RelayTarget::Peer(dm.owner.clone());
                    } else {
                        to = RelayTarget::Team(ev.work_id.clone());
                    }
                    if file_paths.is_empty() {
                        file_paths = self.resolve_reference_paths(&dm.artifacts, &[]);
                    }
                } else if ev.raw_target == from_actor || ev.raw_target == "*" {
                    to = RelayTarget::Team(ev.work_id.clone());
                }
                if let Some(rcpt) = ev.receipt_ref.as_deref() {
                    if let Some(cmd) = cmd_arcs_by_handle.get(rcpt) {
                        linked_cmd = Some(Arc::clone(cmd));
                    }
                }
                let del_label = del_meta
                    .map(|d| d.title.as_str())
                    .or(ev.delivery_ref.as_deref())
                    .unwrap_or("delivery");
                let prog = ev.program.as_deref().unwrap_or("check");
                headline = collapse_single_line(
                    &format!("Checked {del_label} ({prog})"),
                    HEADLINE_MAX_CHARS,
                );
                let mut preview = ev.purpose.clone().unwrap_or_default();
                if let Some(err) = &ev.check_error {
                    let err_line = meaningful_output_line(err, 220);
                    if !err_line.is_empty() {
                        if !preview.is_empty() {
                            preview.push_str(" — ");
                        }
                        preview.push_str(&err_line);
                    }
                }
                body_preview = if !preview.trim().is_empty() {
                    collapse_single_line(&preview, BODY_PREVIEW_MAX_CHARS)
                } else if let Some(cmd) = linked_cmd.as_ref() {
                    command_body_preview(cmd)
                } else {
                    String::new()
                };
                verdict = Some(if ok { "pass" } else { "fail" }.to_owned());
            }
            "package_review" => {
                kind = FlowRelayKind::Review;
                let rev_meta = ev
                    .reference
                    .as_deref()
                    .and_then(|r| self.reviews_by_handle.get(r));
                let del_ref = rev_meta
                    .and_then(|r| r.subject_delivery.as_deref())
                    .or(ev.delivery_ref.as_deref());
                let del_meta = del_ref.and_then(|d| self.deliveries_by_handle.get(d));

                // Resolve subject.delivery -> delivery.owner so reviewer -> issuer works even when target == '*'!
                if let Some(dm) = del_meta {
                    if !dm.owner.is_empty() && dm.owner != from_actor {
                        to = RelayTarget::Peer(dm.owner.clone());
                    }
                } else if ev.raw_target == "*" {
                    if let Some(rm) = rev_meta {
                        for art in &rm.subject_artifacts {
                            if let Some(prod) = self.resolve_producer(Some(art.as_str()), None) {
                                if !prod.author.is_empty() && prod.author != from_actor {
                                    to = RelayTarget::Peer(prod.author.clone());
                                    break;
                                }
                            }
                        }
                    }
                }

                if let Some(d) = del_ref {
                    if !references.iter().any(|r| r == d) {
                        references.push(d.to_owned());
                    }
                }
                if file_paths.is_empty() {
                    let mut all_arts = Vec::new();
                    if let Some(rm) = rev_meta {
                        all_arts.extend(rm.subject_artifacts.iter().cloned());
                    }
                    if let Some(dm) = del_meta {
                        all_arts.extend(dm.artifacts.iter().cloned());
                    }
                    file_paths = self.resolve_reference_paths(&all_arts, &[]);
                }

                let eff_verdict = rev_meta
                    .and_then(|r| r.verdict.as_deref())
                    .or(verdict.as_deref())
                    .map(str::to_owned);
                let eff_criterion = rev_meta
                    .map(|r| r.criterion.as_str())
                    .filter(|s| !s.is_empty())
                    .or(ev.criterion.as_deref())
                    .unwrap_or("Package review");
                let eff_finding = rev_meta
                    .map(|r| r.finding.as_str())
                    .filter(|s| !s.is_empty())
                    .or(ev.finding.as_deref())
                    .unwrap_or(&ev.primary_text);

                problem = eff_verdict.as_deref().is_some_and(is_problem_verdict);
                let verdict_lower = eff_verdict
                    .as_deref()
                    .map(|v| v.trim().to_ascii_lowercase());
                kind_badge = match verdict_lower.as_deref() {
                    Some("concern" | "concerning") => "Concern !".to_owned(),
                    Some("inconclusive") => "Inconclusive".to_owned(),
                    Some(_) if problem => "Review \u{2717}".to_owned(),
                    Some(v) if !v.is_empty() => "Review \u{2713}".to_owned(),
                    _ => "Review".to_owned(),
                };
                headline = collapse_single_line(eff_criterion, HEADLINE_MAX_CHARS);
                body_preview = collapse_single_line(eff_finding, BODY_PREVIEW_MAX_CHARS);
                let finding_trim = eff_finding.trim();
                let criterion_trim = eff_criterion.trim();
                if !finding_trim.is_empty() {
                    full_body = Some(
                        if !criterion_trim.is_empty()
                            && criterion_trim != "Package review"
                            && criterion_trim != finding_trim
                        {
                            format!("{criterion_trim}\n\n{finding_trim}")
                        } else {
                            finding_trim.to_owned()
                        },
                    );
                } else if !criterion_trim.is_empty() {
                    full_body = Some(criterion_trim.to_owned());
                }
                verdict = eff_verdict;
            }
            "user_acceptance" => {
                kind = FlowRelayKind::Review;
                let rejected = ev.acceptance_rejected.unwrap_or(false);
                problem = rejected;
                kind_badge = if rejected {
                    "Rejected".to_owned()
                } else {
                    "Accepted".to_owned()
                };
                verdict = Some(if rejected { "rejected" } else { "accepted" }.to_owned());
                let del_meta = ev
                    .acceptance_delivery
                    .as_deref()
                    .and_then(|d| self.deliveries_by_handle.get(d));
                if let Some(dm) = del_meta {
                    if !dm.owner.is_empty() && dm.owner != from_actor {
                        to = RelayTarget::Peer(dm.owner.clone());
                    }
                    if file_paths.is_empty() {
                        file_paths = self.resolve_reference_paths(&dm.artifacts, &[]);
                    }
                    headline = collapse_single_line(
                        &format!(
                            "{}: {}",
                            if rejected { "Rejected" } else { "Accepted" },
                            dm.title
                        ),
                        HEADLINE_MAX_CHARS,
                    );
                } else {
                    headline = if rejected {
                        "Delivery rejected".to_owned()
                    } else {
                        "Delivery accepted".to_owned()
                    };
                }
                body_preview = collapse_single_line(&ev.primary_text, BODY_PREVIEW_MAX_CHARS);
            }
            "requester_review" => {
                kind = FlowRelayKind::Review;
                if let Some(acc) = ev.review_accepted {
                    problem = !acc;
                    verdict = Some(if acc { "accepted" } else { "rejected" }.to_owned());
                } else {
                    problem = verdict.as_deref().is_some_and(is_problem_verdict);
                }
                kind_badge = if problem {
                    "Req Review \u{2717}".to_owned()
                } else if ev.review_accepted == Some(true) {
                    "Req Review \u{2713}".to_owned()
                } else {
                    "Req Review".to_owned()
                };
                if let Some(del_ref) = ev.review_delivery.as_deref() {
                    if let Some(dm) = self.deliveries_by_handle.get(del_ref) {
                        if file_paths.is_empty() {
                            file_paths = self.resolve_reference_paths(&dm.artifacts, &[]);
                        }
                    }
                }
                headline = ev
                    .criterion
                    .as_deref()
                    .map(|c| collapse_single_line(c, HEADLINE_MAX_CHARS))
                    .unwrap_or_else(|| collapse_single_line(&ev.primary_text, HEADLINE_MAX_CHARS));
                body_preview = collapse_single_line(&ev.primary_text, BODY_PREVIEW_MAX_CHARS);
                if ev.primary_text.chars().count() > BODY_PREVIEW_MAX_CHARS {
                    full_body = Some(ev.primary_text.clone());
                }
            }
            "delegated_task_claimed" => {
                kind = FlowRelayKind::Workcell;
                let origin = format_workcell_origin(wc_surface, wc_eff_model_name, wc_eff_model);
                let status = ev
                    .workcell_status
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                problem = is_workcell_problem_status(status);
                kind_badge = "Claimed".to_owned();
                if verdict.is_none() {
                    verdict = status
                        .map(str::to_owned)
                        .or_else(|| Some("claimed".to_owned()));
                }
                let status_note = status.filter(|s| {
                    !s.eq_ignore_ascii_case("running") && !s.eq_ignore_ascii_case("claimed")
                });
                headline = match status_note {
                    Some(st) => collapse_single_line(
                        &format!("{origin} claimed task ({st})"),
                        HEADLINE_MAX_CHARS,
                    ),
                    None => collapse_single_line(
                        &format!("{origin} claimed delegated task"),
                        HEADLINE_MAX_CHARS,
                    ),
                };
                let mut parts = vec![origin];
                if let Some(st) = status {
                    parts.push(format!("status: {st}"));
                }
                if let Some(tid) = wc_task_id {
                    parts.push(tid.to_owned());
                }
                body_preview =
                    collapse_single_line(&parts.join(" \u{00b7} "), BODY_PREVIEW_MAX_CHARS);
            }
            "delegated_task_progress" => {
                kind = FlowRelayKind::Workcell;
                let origin = format_workcell_origin(wc_surface, wc_eff_model_name, wc_eff_model);
                let status = ev
                    .workcell_status
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                problem = is_workcell_problem_status(status);
                kind_badge = "Progress".to_owned();
                if verdict.is_none() {
                    verdict = status.map(str::to_owned);
                }
                let milestone = ev
                    .workcell_milestone
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| ev.primary_text.trim());
                headline = if !milestone.is_empty() {
                    collapse_single_line(&format!("{origin}: {milestone}"), HEADLINE_MAX_CHARS)
                } else {
                    collapse_single_line(&format!("{origin} progress update"), HEADLINE_MAX_CHARS)
                };
                body_preview = if !milestone.is_empty() {
                    collapse_single_line(milestone, BODY_PREVIEW_MAX_CHARS)
                } else {
                    collapse_single_line(&origin, BODY_PREVIEW_MAX_CHARS)
                };
                if milestone.chars().count() > BODY_PREVIEW_MAX_CHARS {
                    full_body = Some(milestone.to_owned());
                }
            }
            "delegated_task_completed" => {
                kind = FlowRelayKind::Workcell;
                let origin = format_workcell_origin(wc_surface, wc_eff_model_name, wc_eff_model);
                let status = ev
                    .workcell_status
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let status_lower = status.map(str::to_ascii_lowercase);
                let is_failed = is_workcell_problem_status(status);
                problem = is_failed;
                kind_badge = match status_lower.as_deref() {
                    Some("uncertain") => "Uncertain",
                    Some("cancelled" | "canceled") => "Cancelled",
                    _ if is_failed => "Failed",
                    _ => "Completed",
                }
                .to_owned();
                verdict = status
                    .map(str::to_owned)
                    .or_else(|| Some("completed".to_owned()));
                let summary = ev
                    .workcell_summary
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| ev.primary_text.trim());
                let verb = if is_failed {
                    status.unwrap_or("failed")
                } else {
                    "completed"
                };
                headline = if !summary.is_empty() {
                    collapse_single_line(
                        &format!("{origin} ({verb}): {summary}"),
                        HEADLINE_MAX_CHARS,
                    )
                } else if !file_paths.is_empty() {
                    collapse_single_line(
                        &format!("{origin} {verb} \u{00b7} {}", summarize_paths(&file_paths)),
                        HEADLINE_MAX_CHARS,
                    )
                } else {
                    collapse_single_line(&format!("{origin} {verb}"), HEADLINE_MAX_CHARS)
                };
                body_preview = if !summary.is_empty() {
                    collapse_single_line(summary, BODY_PREVIEW_MAX_CHARS)
                } else if !file_paths.is_empty() {
                    collapse_single_line(
                        &format!("{origin} \u{00b7} artifacts: {}", summarize_paths(&file_paths)),
                        BODY_PREVIEW_MAX_CHARS,
                    )
                } else {
                    collapse_single_line(&origin, BODY_PREVIEW_MAX_CHARS)
                };
                if summary.chars().count() > BODY_PREVIEW_MAX_CHARS {
                    full_body = Some(summary.to_owned());
                }
            }
            "delegated_task_cancelled" => {
                kind = FlowRelayKind::Workcell;
                let origin = format_workcell_origin(wc_surface, wc_eff_model_name, wc_eff_model);
                if let Some(surf) = wc_surface.map(str::trim).filter(|s| !s.is_empty()) {
                    to = RelayTarget::Workcell(workcell_surface_label(surf, false));
                } else if !matches!(to, RelayTarget::Workcell(_)) {
                    to = RelayTarget::Workcell(wc_task_id.unwrap_or("Workcell").to_owned());
                }
                kind_badge = "Cancelled".to_owned();
                problem = true;
                verdict = ev
                    .workcell_status
                    .clone()
                    .or_else(|| Some("cancelled".to_owned()));
                let reason = ev
                    .reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| ev.primary_text.trim());
                headline = if !reason.is_empty() {
                    collapse_single_line(
                        &format!("Cancelled {origin}: {reason}"),
                        HEADLINE_MAX_CHARS,
                    )
                } else {
                    collapse_single_line(&format!("Cancelled {origin}"), HEADLINE_MAX_CHARS)
                };
                body_preview = if !reason.is_empty() {
                    collapse_single_line(reason, BODY_PREVIEW_MAX_CHARS)
                } else {
                    collapse_single_line(&origin, BODY_PREVIEW_MAX_CHARS)
                };
                if reason.chars().count() > BODY_PREVIEW_MAX_CHARS {
                    full_body = Some(reason.to_owned());
                }
            }
            "delegated_consultation" => {
                kind = FlowRelayKind::Workcell;
                let origin = format_workcell_origin(wc_surface, wc_eff_model_name, wc_eff_model);
                kind_badge = "Consult".to_owned();
                if verdict.is_none() {
                    verdict = ev
                        .workcell_status
                        .clone()
                        .or_else(|| Some("consultation".to_owned()));
                }
                let question = ev
                    .workcell_question
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| ev.primary_text.trim());
                headline = if !question.is_empty() {
                    collapse_single_line(&format!("{origin} asks: {question}"), HEADLINE_MAX_CHARS)
                } else {
                    collapse_single_line(
                        &format!("{origin} requested consultation"),
                        HEADLINE_MAX_CHARS,
                    )
                };
                body_preview = if !question.is_empty() {
                    collapse_single_line(question, BODY_PREVIEW_MAX_CHARS)
                } else {
                    collapse_single_line(&origin, BODY_PREVIEW_MAX_CHARS)
                };
                if question.chars().count() > BODY_PREVIEW_MAX_CHARS {
                    full_body = Some(question.to_owned());
                }
            }
            _ => return None,
        }

        let is_self_loop = matches!(to, RelayTarget::SelfLoop { .. });
        let response = ev
            .invocation_id
            .as_deref()
            .and_then(|inv| self.turns_by_inv.get(inv).map(Arc::clone));

        Some(FlowRelay {
            id: stable_id("ev", &ev.seq.to_string()),
            seq: Some(ev.seq),
            created: ev.created,
            work_id: ev.work_id.clone(),
            from_actor,
            from_is_operator,
            to,
            kind,
            is_self_loop,
            kind_badge,
            headline,
            body_preview,
            full_body,
            event_digest: Some(ev.digest.clone()),
            reply_to: ev.reply_to.clone(),
            command: linked_cmd,
            response,
            file_paths,
            references,
            verdict,
            problem,
        })
    }

    // -----------------------------------------------------------------------
    // Lazy on-demand detail loader (< 3 ms, strict <= 1 MiB RAM cap)
    // -----------------------------------------------------------------------

    fn fetch_detail(&mut self, key: &FlowDetailKey) -> FlowDetail {
        if self.ensure_connection().is_none() {
            return empty_detail(key, "Workspace database is not available yet.");
        }
        let conn = match self.conn.take() {
            Some(c) => c,
            None => return empty_detail(key, "Workspace database is not available yet."),
        };

        let result = (|| -> rusqlite::Result<FlowDetail> {
            let tx = ReadTxGuard::begin(&conn)?;
            let detail = match key {
                FlowDetailKey::CommandStreams {
                    receipt_digest,
                    stdout_object,
                    stderr_object,
                } => fetch_command_streams_detail(
                    &conn,
                    receipt_digest,
                    stdout_object.as_deref(),
                    stderr_object.as_deref(),
                )?,
                FlowDetailKey::TurnResponse { response_digest } => {
                    fetch_turn_response_detail(&conn, response_digest)?
                }
                FlowDetailKey::PeerExchange { event_digest } => {
                    fetch_peer_exchange_detail(&conn, event_digest)?
                }
            };
            tx.commit()?;
            Ok(detail)
        })();

        match result {
            Ok(detail) => {
                self.conn = Some(conn);
                self.needs_shrink = true;
                detail
            }
            Err(_) => {
                self.clear_interrupt_handle();
                self.last_data_version = None;
                self.needs_shrink = false;
                empty_detail(key, "Unable to load record from SQLite.")
            }
        }
    }
}

fn delegated_tasks_schema(conn: &Connection) -> (bool, bool) {
    let mut has_table = false;
    let mut has_eff = false;
    let mut has_eff_name = false;
    if let Ok(mut stmt) = conn.prepare("PRAGMA table_info(delegated_tasks)") {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(row)) = rows.next() {
                has_table = true;
                if let Ok(name) = row.get::<_, String>(1) {
                    if name == "effective_model" {
                        has_eff = true;
                    } else if name == "effective_model_name" {
                        has_eff_name = true;
                    }
                }
            }
        }
    }
    (has_table, has_eff && has_eff_name)
}

fn query_workcell_task_meta(conn: &Connection, task_id: &str) -> Option<WorkcellTaskMeta> {
    let tid = task_id.trim();
    if tid.is_empty() {
        return None;
    }
    let (has_table, has_model_cols) = delegated_tasks_schema(conn);
    if !has_table {
        return None;
    }
    let sql = if has_model_cols {
        "SELECT surface, effective_model, effective_model_name
         FROM delegated_tasks
         WHERE task_id = ?1"
    } else {
        "SELECT surface, NULL, NULL
         FROM delegated_tasks
         WHERE task_id = ?1"
    };
    conn.prepare_cached(sql)
        .ok()?
        .query_row(params![tid], |r| {
            let surface: Option<String> = r.get(0)?;
            let eff_model: Option<String> = r.get(1)?;
            let eff_model_name: Option<String> = r.get(2)?;
            Ok(WorkcellTaskMeta {
                surface: non_empty_trimmed(surface.as_deref()),
                effective_model: non_empty_trimmed(eff_model.as_deref()),
                effective_model_name: non_empty_trimmed(eff_model_name.as_deref()),
            })
        })
        .optional()
        .ok()
        .flatten()
}

fn command_body_preview(cmd: &CommandRunSummary) -> String {
    if cmd.is_live {
        let dir = format_directory_label(&cmd.directory_mode, &cmd.working_directory);
        return if dir.is_empty() {
            format!("[{}]", cmd.live_state)
        } else {
            format!("[{}] {dir}", cmd.live_state)
        };
    }
    if let Some(err) = &cmd.error {
        let mut s = meaningful_output_line(err, 220);
        if s.is_empty() {
            s = collapse_single_line(err, 220);
        }
        let stderr_line = meaningful_output_line(&cmd.stderr_preview, 140);
        if !stderr_line.is_empty() {
            s.push_str(" \u{00b7} ");
            s.push_str(&stderr_line);
        }
        return truncate_chars(&s, BODY_PREVIEW_MAX_CHARS);
    }
    if cmd.problem {
        let stderr_line = meaningful_output_line(&cmd.stderr_preview, BODY_PREVIEW_MAX_CHARS);
        if !stderr_line.is_empty() {
            return stderr_line;
        }
    }
    let stdout_line = meaningful_output_line(&cmd.stdout_preview, BODY_PREVIEW_MAX_CHARS);
    if !stdout_line.is_empty() {
        return stdout_line;
    }
    let stderr_line = meaningful_output_line(&cmd.stderr_preview, BODY_PREVIEW_MAX_CHARS);
    if !stderr_line.is_empty() {
        return stderr_line;
    }
    if !cmd.outputs.is_empty() {
        return format!("outputs: {}", summarize_paths(&cmd.outputs));
    }
    match cmd.exit_code {
        Some(code) => format!("exit {code}"),
        None => "completed".to_owned(),
    }
}

fn empty_detail(key: &FlowDetailKey, notice: &str) -> FlowDetail {
    match key {
        FlowDetailKey::CommandStreams { .. } => FlowDetail::CommandStreams {
            full_command_line: String::new(),
            stdout_text: notice.to_owned(),
            stdout_total_bytes: 0,
            stdout_truncated: false,
            stderr_text: String::new(),
            stderr_total_bytes: 0,
            stderr_truncated: false,
            heap_bytes: notice.len() + 64,
        },
        FlowDetailKey::TurnResponse { .. } => FlowDetail::TurnResponse {
            headline: notice.to_owned(),
            work_reason: String::new(),
            continuation_detail: String::new(),
            stance_effect: None,
            reply_to: None,
            maintenance_summary: None,
            next_model_summary: None,
            appraisal_choice: None,
            working_note: None,
            operations: Vec::new(),
            heap_bytes: notice.len() + 64,
        },
        FlowDetailKey::PeerExchange { .. } => FlowDetail::PeerExchange {
            full_text: notice.to_owned(),
            references: Vec::new(),
            reply_to: None,
            heap_bytes: notice.len() + 64,
        },
    }
}

fn fetch_stream_blob(
    conn: &Connection,
    digest_opt: Option<&str>,
    inline: Option<&StreamFieldLite>,
    stream_name: &str,
) -> rusqlite::Result<(String, u64, bool)> {
    let inline_excerpt = inline
        .and_then(|s| s.excerpt.as_deref())
        .unwrap_or("");
    let inline_bytes = inline.map(|s| s.bytes).unwrap_or(0);
    let effective_digest = digest_opt
        .filter(|s| !s.trim().is_empty())
        .or_else(|| inline.and_then(|s| s.object.as_deref()));

    if let Some(dig) = effective_digest {
        if let Some((total_bytes, maybe_bytes)) =
            read_object_capped(conn, dig, MAX_DETAIL_OBJECT_BYTES)?
        {
            if let Some(raw) = maybe_bytes {
                let text = String::from_utf8_lossy(&raw).into_owned();
                return Ok((text, total_bytes, false));
            }
            // Strictly > 1 MiB: never materialize into RAM; present inline excerpt + clear notice.
            let mut text = String::new();
            if !inline_excerpt.is_empty() {
                text.push_str(inline_excerpt);
                text.push_str("\n\n");
            }
            text.push_str(&format!(
                "[Truncated: full {stream_name} is {} \u{2014} exceeds 1 MiB inline viewer limit]",
                format_bytes_iec(total_bytes)
            ));
            return Ok((text, total_bytes, true));
        }
    }

    let complete = inline
        .and_then(|s| s.excerpt_complete)
        .unwrap_or((inline_excerpt.len() as u64) >= inline_bytes);
    Ok((inline_excerpt.to_owned(), inline_bytes, !complete))
}

fn fetch_command_streams_detail(
    conn: &Connection,
    receipt_digest: &str,
    stdout_object: Option<&str>,
    stderr_object: Option<&str>,
) -> rusqlite::Result<FlowDetail> {
    let receipt: Option<CommandRunBodyLite> = if !receipt_digest.trim().is_empty() {
        read_object_capped(conn, receipt_digest, MAX_DETAIL_OBJECT_BYTES)?
            .and_then(|(_, bytes)| bytes)
            .and_then(|raw| serde_json::from_slice::<CommandRunBodyLite>(&raw).ok())
    } else {
        None
    };

    let full_command_line = receipt
        .as_ref()
        .map(|r| {
            let prog = non_empty_trimmed(r.argv0.as_deref())
                .or_else(|| {
                    r.intent
                        .as_ref()
                        .and_then(|i| non_empty_trimmed(i.program.as_deref()))
                })
                .filter(|p| !p.starts_with("object:"))
                .or_else(|| non_empty_trimmed(r.engine.as_deref()))
                .unwrap_or_default();
            format_command_line(&prog, &r.arguments, None)
        })
        .unwrap_or_default();

    let (stdout_text, stdout_total_bytes, stdout_truncated) = fetch_stream_blob(
        conn,
        stdout_object,
        receipt.as_ref().and_then(|r| r.stdout.as_ref()),
        "stdout",
    )?;
    let (stderr_text, stderr_total_bytes, stderr_truncated) = fetch_stream_blob(
        conn,
        stderr_object,
        receipt.as_ref().and_then(|r| r.stderr.as_ref()),
        "stderr",
    )?;

    let heap_bytes = full_command_line.len() + stdout_text.len() + stderr_text.len() + 128;
    Ok(FlowDetail::CommandStreams {
        full_command_line,
        stdout_text,
        stdout_total_bytes,
        stdout_truncated,
        stderr_text,
        stderr_total_bytes,
        stderr_truncated,
        heap_bytes,
    })
}

fn fetch_turn_response_detail(
    conn: &Connection,
    response_digest: &str,
) -> rusqlite::Result<FlowDetail> {
    let Some((total_bytes, maybe_bytes)) =
        read_object_capped(conn, response_digest, MAX_DETAIL_OBJECT_BYTES)?
    else {
        return Ok(empty_detail(
            &FlowDetailKey::TurnResponse {
                response_digest: response_digest.to_owned(),
            },
            "Response object not found.",
        ));
    };

    let Some(raw) = maybe_bytes else {
        let notice = format!(
            "[Truncated: full decision response is {} \u{2014} exceeds 1 MiB inline viewer limit]",
            format_bytes_iec(total_bytes)
        );
        let heap_bytes = notice.len() + 64;
        return Ok(FlowDetail::TurnResponse {
            headline: notice,
            work_reason: String::new(),
            continuation_detail: String::new(),
            stance_effect: None,
            reply_to: None,
            maintenance_summary: None,
            next_model_summary: None,
            appraisal_choice: None,
            working_note: None,
            operations: Vec::new(),
            heap_bytes,
        });
    };

    let Ok(parsed) = serde_json::from_slice::<DecisionDetailLite>(&raw) else {
        return Ok(empty_detail(
            &FlowDetailKey::TurnResponse {
                response_digest: response_digest.to_owned(),
            },
            "Unable to decode decision response JSON.",
        ));
    };

    let reply = non_empty_trimmed(parsed.reply.as_deref());
    let reply_to = non_empty_trimmed(parsed.reply_to.as_deref());
    let (work_status, work_reason) = match parsed.work {
        Some(w) => (
            non_empty_trimmed(w.status.as_deref()).unwrap_or_default(),
            non_empty_trimmed(w.reason.as_deref()).unwrap_or_default(),
        ),
        None => (String::new(), String::new()),
    };
    let continuation_detail = parsed
        .continuation
        .as_ref()
        .map(DecisionContinuationLite::detail)
        .unwrap_or_default();
    let maintenance_summary = parsed
        .maintenance
        .as_ref()
        .and_then(DecisionMaintenanceLite::summary);
    let next_model_summary = parsed
        .next_model
        .as_ref()
        .and_then(DecisionNextModelLite::summary);
    let appraisal_choice = parsed
        .next_context
        .as_ref()
        .and_then(|nc| nc.appraisal.as_ref())
        .and_then(DecisionAppraisalLite::summary);
    let working_note = parsed
        .next_context
        .and_then(|nc| non_empty_trimmed(nc.working_note.as_deref()));
    let headline = derive_headline(
        reply.as_deref(),
        &work_reason,
        &continuation_detail,
        maintenance_summary.as_deref(),
        &work_status,
    );

    let mut ops_bytes = 0usize;
    let operations: Vec<(String, String, String)> = parsed
        .operations
        .into_iter()
        .map(|op| {
            ops_bytes += op.id.len() + op.tool.len() + op.summary.len() + 32;
            (op.id, op.tool, op.summary)
        })
        .collect();

    let heap_bytes = headline.len()
        + work_reason.len()
        + continuation_detail.len()
        + reply_to.as_ref().map_or(0, String::len)
        + maintenance_summary.as_ref().map_or(0, String::len)
        + next_model_summary.as_ref().map_or(0, String::len)
        + appraisal_choice.as_ref().map_or(0, String::len)
        + working_note.as_ref().map_or(0, String::len)
        + ops_bytes
        + 128;

    Ok(FlowDetail::TurnResponse {
        headline,
        work_reason,
        continuation_detail,
        stance_effect: None,
        reply_to,
        maintenance_summary,
        next_model_summary,
        appraisal_choice,
        working_note,
        operations,
        heap_bytes,
    })
}

fn fetch_peer_exchange_detail(
    conn: &Connection,
    event_digest: &str,
) -> rusqlite::Result<FlowDetail> {
    let Some((total_bytes, maybe_bytes)) =
        read_object_capped(conn, event_digest, MAX_DETAIL_OBJECT_BYTES)?
    else {
        return Ok(empty_detail(
            &FlowDetailKey::PeerExchange {
                event_digest: event_digest.to_owned(),
            },
            "Event record not found.",
        ));
    };

    let Some(raw) = maybe_bytes else {
        let notice = format!(
            "[Truncated: full exchange payload is {} \u{2014} exceeds 1 MiB inline viewer limit]",
            format_bytes_iec(total_bytes)
        );
        let heap_bytes = notice.len() + 64;
        return Ok(FlowDetail::PeerExchange {
            full_text: notice,
            references: Vec::new(),
            reply_to: None,
            heap_bytes,
        });
    };

    let Ok(parsed) = serde_json::from_slice::<EventBodyLite>(&raw) else {
        let fallback = String::from_utf8_lossy(&raw).into_owned();
        let heap_bytes = fallback.len() + 64;
        return Ok(FlowDetail::PeerExchange {
            full_text: fallback,
            references: Vec::new(),
            reply_to: None,
            heap_bytes,
        });
    };

    let mut full_text = parsed.primary_text();
    let mut references = parsed.collect_references();
    let reply_to = non_empty_trimmed(parsed.reply_to.as_deref());

    if parsed.task_id.is_some()
        || parsed.surface.is_some()
        || parsed.milestone.is_some()
        || parsed.question.is_some()
    {
        let task_meta = parsed
            .task_id
            .as_deref()
            .and_then(|tid| query_workcell_task_meta(conn, tid));
        let surface = parsed
            .surface
            .as_deref()
            .or_else(|| task_meta.as_ref().and_then(|m| m.surface.as_deref()));
        let eff_model_name = parsed
            .effective_model_name
            .as_deref()
            .or_else(|| task_meta.as_ref().and_then(|m| m.effective_model_name.as_deref()));
        let eff_model = parsed
            .effective_model
            .as_deref()
            .or_else(|| task_meta.as_ref().and_then(|m| m.effective_model.as_deref()));
        let origin = format_workcell_origin(surface, eff_model_name, eff_model);
        let status = parsed
            .status
            .0
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let header = match status {
            Some(st) => format!("{origin} ({st})"),
            None => origin,
        };
        let mut sections = Vec::new();
        if !full_text.trim().is_empty() && full_text.trim() != header.as_str() {
            sections.push(header);
            sections.push(full_text);
        } else {
            sections.push(header);
        }
        if let Some(opts) = parsed.options.as_deref() {
            let clean_opts: Vec<&str> = opts
                .iter()
                .map(|o| o.0.trim())
                .filter(|s| !s.is_empty())
                .collect();
            if !clean_opts.is_empty() {
                let mut block = String::from("Options:");
                for opt in clean_opts {
                    block.push_str("\n- ");
                    block.push_str(opt);
                }
                sections.push(block);
            }
        }
        full_text = sections.join("\n\n");
    }

    // If this event is a package_review notice whose full finding lives in versions(kind='package_review'),
    // pull the complete finding cleanly so clicking a review expands the full finding!
    if let Some(ref_str) = parsed.reference.as_deref() {
        if let Some((id, rev)) = parse_typed_handle(ref_str, "package_review") {
            let rev_bytes: Option<Vec<u8>> = conn
                .prepare_cached(
                    "SELECT CASE WHEN length(o.bytes) <= ?3 THEN o.bytes ELSE NULL END
                     FROM versions v JOIN objects o ON o.digest = v.digest
                     WHERE v.kind = 'package_review' AND v.id = ?1 AND v.revision = ?2",
                )?
                .query_row(params![id, rev, MAX_DETAIL_OBJECT_BYTES], |r| r.get(0))
                .optional()?
                .flatten();
            if let Some(raw_rev) = rev_bytes {
                if let Ok(pr) = serde_json::from_slice::<PackageReviewBodyLite>(&raw_rev) {
                    if let Some(finding) = non_empty_trimmed(pr.finding.as_deref()) {
                        let criterion = non_empty_trimmed(pr.criterion.as_deref());
                        full_text = match criterion {
                            Some(c) if c != finding => format!("{c}\n\n{finding}"),
                            _ => finding,
                        };
                    }
                    if let Some(subj) = pr.subject {
                        if let Some(d) = non_empty_trimmed(subj.delivery.as_deref()) {
                            if !references.contains(&d) {
                                references.push(d);
                            }
                        }
                        for art in subj.artifacts {
                            if !references.contains(&art) {
                                references.push(art);
                            }
                        }
                    }
                }
            }
        }
    }

    let refs_bytes: usize = references.iter().map(|r| r.len() + 24).sum();
    let heap_bytes = full_text.len()
        + refs_bytes
        + reply_to.as_ref().map_or(0, String::len)
        + 96;

    Ok(FlowDetail::PeerExchange {
        full_text,
        references,
        reply_to,
        heap_bytes,
    })
}
