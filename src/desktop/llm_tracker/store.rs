//! Fast incremental SQLite scanner & multi-scope aggregator (Per-Task,
//! Workspace, and Global across all saved studios) with full Account,
//! Purpose, Date/Time, and Flow-Ribbon attribution.
use super::hardware::{format_remote_accelerator, RemoteAcceleratorKind};
use super::pricing::{
    colab_preset_for, compute_token_cost_tiered, infer_billing_mode_for_call, now_unix,
    resolve_market_rate, state_base, utc_billing_month, AccountPlanStore, BillingMode,
    CloudDeployedInstance, CloudHostingConfig, CloudUsageSummary, ColabHostingConfig,
    ColabLiveSnapshot, ColabRuntimeUsage, ColabUsageSummary, CreditBurnAllocation, CreditKind,
    DeployedInstanceUsage, EconomicsConfig, LocalHostingConfig, PricingCatalogCache, RateCard,
    RateSource, ResolvedRate, TokenCostBreakdown,
};
use crate::desktop::providers::{transport_label, OpenRouterKeyQuota};
use crate::desktop::sqlite_ro::{open_readonly_db, ReadTxGuard};
use ai_personas::neural::accounting::normalize_receipt_usage;
use ai_personas::provider::RateLimitDiagnostic;
use rusqlite::{params_from_iter, types::Value as SqlValue, Connection};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::UNIX_EPOCH,
};

fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    let needle = needle_lower.as_bytes();
    if needle.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

// ───────────────────────────── Pure-Rust UTC Date/Time Formatting ─────────────────────────────

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Howard Hinnant's civil-from-days algorithm (UTC). Returns `(year, month 1..=12, day 1..=31)`.
pub fn utc_ymd(unix_secs: u64) -> (i64, u32, u32) {
    let z = (unix_secs / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

pub fn utc_hms(unix_secs: u64) -> (u32, u32, u32) {
    let rem = unix_secs % 86_400;
    ((rem / 3600) as u32, ((rem % 3600) / 60) as u32, (rem % 60) as u32)
}

pub fn fmt_utc_date(unix_secs: u64) -> String {
    if unix_secs == 0 {
        return "—".to_owned();
    }
    let (_y, m, d) = utc_ymd(unix_secs);
    let mon = MONTHS.get(m.saturating_sub(1) as usize).copied().unwrap_or("?");
    format!("{mon} {d}")
}

pub fn fmt_utc_date_year(unix_secs: u64) -> String {
    if unix_secs == 0 {
        return "—".to_owned();
    }
    let (y, m, d) = utc_ymd(unix_secs);
    let mon = MONTHS.get(m.saturating_sub(1) as usize).copied().unwrap_or("?");
    format!("{mon} {d}, {y}")
}

pub fn fmt_utc_datetime(unix_secs: u64) -> String {
    if unix_secs == 0 {
        return "—".to_owned();
    }
    let (h, min, _s) = utc_hms(unix_secs);
    format!("{} · {:02}:{:02} UTC", fmt_utc_date(unix_secs), h, min)
}

pub fn fmt_utc_datetime_sec(unix_secs: u64) -> String {
    if unix_secs == 0 {
        return "—".to_owned();
    }
    let (h, min, s) = utc_hms(unix_secs);
    format!("{} {:02}:{:02}:{:02}", fmt_utc_date(unix_secs), h, min, s)
}

pub fn fmt_span(first_unix: u64, last_unix: u64) -> String {
    if first_unix == 0 && last_unix == 0 {
        return "No activity yet".to_owned();
    }
    let a = first_unix.min(last_unix);
    let b = first_unix.max(last_unix);
    let (ay, am, ad) = utc_ymd(a);
    let (by, bm, bd) = utc_ymd(b);
    let (ah, amin, _) = utc_hms(a);
    let (bh, bmin, _) = utc_hms(b);
    if (ay, am, ad) == (by, bm, bd) {
        if a + 60 >= b {
            format!("{} · {:02}:{:02} UTC", fmt_utc_date(a), ah, amin)
        } else {
            format!(
                "{} · {:02}:{:02}–{:02}:{:02} UTC",
                fmt_utc_date(a),
                ah,
                amin,
                bh,
                bmin
            )
        }
    } else if ay == by {
        format!("{} – {} ({by})", fmt_utc_date(a), fmt_utc_date(b))
    } else {
        format!("{} – {}", fmt_utc_date_year(a), fmt_utc_date_year(b))
    }
}

pub fn fmt_relative_age(unix_secs: u64, now: u64) -> String {
    if unix_secs == 0 {
        return "—".to_owned();
    }
    let diff = now.saturating_sub(unix_secs);
    if diff < 60 {
        "just now".to_owned()
    } else if diff < 3600 {
        format!("{}m ago", diff / 60)
    } else if diff < 86_400 {
        format!("{}h ago", diff / 3600)
    } else {
        format!("{}d ago", diff / 86_400)
    }
}

// ───────────────────────────── SQLite Incremental Scanner ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileStamp {
    pub sqlite_len: u64,
    pub sqlite_mtime: u64,
    pub wal_len: u64,
    pub wal_mtime: u64,
}

fn file_meta_stamp(path: &Path) -> (u64, u64) {
    let Ok(meta) = fs::metadata(path) else {
        return (0, 0);
    };
    let len = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| {
            d.as_secs()
                .wrapping_mul(1_000_000_000)
                .wrapping_add(u64::from(d.subsec_nanos()))
        })
        .unwrap_or(0);
    (len, mtime)
}

pub fn workspace_stamp(workspace_dir: &Path) -> Option<FileStamp> {
    let db = workspace_dir.join("neural.sqlite");
    if !db.is_file() {
        return None;
    }
    let (sqlite_len, sqlite_mtime) = file_meta_stamp(&db);
    let wal = workspace_dir.join("neural.sqlite-wal");
    let (wal_len, wal_mtime) = file_meta_stamp(&wal);
    Some(FileStamp {
        sqlite_len,
        sqlite_mtime,
        wal_len,
        wal_mtime,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallKind {
    Decision,
    BlindTwinRehearsal,
}

impl CallKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Decision => "Decision",
            Self::BlindTwinRehearsal => "Blind Twin",
        }
    }
}

/// Explicit per-call billed cost provenance (never fakes unmeasured/unknown spend as `$0.00`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CostObservation {
    MeasuredUsd(f64),
    EstimatedCatalogUsd { usd: f64, source: &'static str },
    PlanIncluded,
    ComputeUnits,
    LocalPowerOnly,
    Unknown { reason: &'static str },
}

impl CostObservation {
    pub fn measured_usd(self) -> f64 {
        match self {
            Self::MeasuredUsd(usd) => usd,
            _ => 0.0,
        }
    }

    pub fn estimated_usd(self) -> f64 {
        match self {
            Self::EstimatedCatalogUsd { usd, .. } => usd,
            _ => 0.0,
        }
    }

    pub fn is_measured(self) -> bool {
        matches!(self, Self::MeasuredUsd(_))
    }

    pub fn is_unknown(self) -> bool {
        matches!(self, Self::Unknown { .. })
    }
}

/// Optional Google Colab runtime metadata captured in `AttemptReceipt.colab_runtime`.
#[derive(Clone, Debug, PartialEq)]
pub struct ColabRuntimeMeta {
    pub session_name: Option<String>,
    pub endpoint_id: Option<String>,
    pub accelerator: String,
    pub variant: String,
    pub high_mem: bool,
    pub memory_gb: Option<f64>,
    pub system_ram_gb: Option<f64>,
    pub engine: Option<String>,
    pub bridge_kind: Option<String>,
    pub cu_rate_per_hour: Option<f64>,
    pub cu_rate_is_live: bool,
    pub cu_balance_snapshot: Option<f64>,
    pub gpu_name: Option<String>,
    pub started_unix: Option<u64>,
    pub uptime_secs: Option<u64>,
}

/// Non-secret Google Colab CLI route metadata parsed from workspace `config.colab_cli`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ColabRouteInfo {
    pub endpoint_base: String,
    pub accelerator: String,
    pub high_mem: bool,
    pub engine: String,
    pub auth_mode: String,
    pub session_name: Option<String>,
}

fn parse_colab_runtime_meta(val: &Value) -> Option<ColabRuntimeMeta> {
    let obj = val.as_object()?;
    let opt_str = |k: &str| -> Option<String> {
        obj.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    };
    let opt_f64 = |k: &str| -> Option<f64> {
        obj.get(k)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0)
    };
    let raw_variant = opt_str("variant").unwrap_or_default();
    let raw_accel = opt_str("accelerator")
        .or_else(|| opt_str("gpu_name"))
        .unwrap_or_else(|| {
            if raw_variant.is_empty() {
                "Colab".to_owned()
            } else {
                raw_variant.clone()
            }
        });
    let kind = RemoteAcceleratorKind::from_variant_and_name(&raw_variant, &raw_accel);
    let variant = if raw_variant.is_empty() {
        match kind {
            RemoteAcceleratorKind::NvidiaGpu => "GPU".to_owned(),
            RemoteAcceleratorKind::GoogleTpu => "TPU".to_owned(),
            RemoteAcceleratorKind::CloudCpu => "DEFAULT".to_owned(),
        }
    } else {
        raw_variant
    };
    Some(ColabRuntimeMeta {
        session_name: opt_str("session_name"),
        endpoint_id: opt_str("endpoint_id"),
        accelerator: raw_accel,
        variant,
        high_mem: obj
            .get("high_mem")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        memory_gb: opt_f64("memory_gb"),
        system_ram_gb: opt_f64("system_ram_gb"),
        engine: opt_str("engine"),
        bridge_kind: opt_str("bridge_kind"),
        cu_rate_per_hour: opt_f64("cu_rate_per_hour"),
        cu_rate_is_live: obj
            .get("cu_rate_is_live")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        cu_balance_snapshot: opt_f64("cu_balance_snapshot"),
        gpu_name: opt_str("gpu_name"),
        started_unix: obj.get("started_unix").and_then(Value::as_u64),
        uptime_secs: obj.get("uptime_secs").and_then(Value::as_u64),
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct CallRecord {
    pub workspace_dir: PathBuf,
    pub workspace_name: String,
    pub work_id: String,
    pub work_title: String,
    pub actor: String,
    pub actor_label: String,
    pub invocation_id: String,
    pub kind: CallKind,
    pub state: String,
    pub created_unix: u64,
    pub updated_unix: u64,
    pub elapsed_ms: u64,
    pub transport_profile: String,
    pub provider_label: String,
    /// Full cryptographic account binding hash (never a raw secret).
    pub account_sha256: String,
    /// Canonical account key: `<provider_label>::<short_hash>`.
    pub account_key: String,
    pub account_short: String,
    /// Optional loopback host:port extracted from workspace/persona Local LLM config (e.g. `"127.0.0.1:18080"`).
    pub local_endpoint: Option<String>,
    /// Optional Google Colab runtime metadata captured at dispatch/completion time.
    pub colab_runtime: Option<ColabRuntimeMeta>,
    pub model: String,
    pub effort: String,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_write_1h_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub prompt_bytes: u64,
    pub request_bytes: u64,
    pub schema_bytes: u64,
    pub stream_bytes: u64,
    pub tokens_reported: bool,
    pub cache_reported: bool,
    pub measured_decode_tok_s: Option<f64>,
    pub actual_cost_microusd: Option<u64>,
    pub http_status: Option<u16>,
    pub error_message: Option<String>,
    pub is_quota_error: bool,
    pub is_daily_free_limit: bool,
    pub is_rate_limit: bool,
    pub is_local_acp_pacing: bool,
    pub is_local_acp_velocity_pacing: bool,
    pub is_colab_disconnect: bool,
    pub is_live: bool,
    pub is_abandoned: bool,
    pub is_uncertain: bool,
    pub rate_limit: Option<RateLimitDiagnostic>,
}

impl CallRecord {
    pub fn is_in_flight(&self) -> bool {
        self.is_live
    }

    /// True only for dispatched/completed/provider-failed calls that actually executed
    /// against a provider (excludes live/in-flight rows, abandoned/canceled rows,
    /// Lane C uncertain rows, and pre-dispatch local ACP pacing backoff rows).
    pub fn counts_for_inference_timing(&self) -> bool {
        !self.is_live && !self.is_abandoned && !self.is_uncertain && !self.is_local_acp_pacing
    }

    pub fn effective_output_tok_s(&self) -> Option<f64> {
        if self.counts_for_inference_timing() && self.output_tokens > 0 && self.elapsed_ms > 0 {
            Some(self.output_tokens as f64 / (self.elapsed_ms as f64 / 1000.0))
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkMeta {
    pub title: String,
    pub open: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DelegatedTaskTelemetry {
    pub task_id: String,
    pub work_id: String,
    pub actor: String,
    pub surface: String,
    pub execution_surface: Option<String>,
    pub execution_transport: Option<String>,
    pub status: String,
    pub effective_model: Option<String>,
    pub created_unix: u64,
    pub updated_unix: u64,
    pub lease_expires_at: u64,
}

impl DelegatedTaskTelemetry {
    pub fn effective_surface(&self) -> &str {
        self.execution_surface
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.surface.as_str())
    }

    pub fn is_active_at(&self, now_unix: u64) -> bool {
        matches!(
            self.status.as_str(),
            "queued" | "running" | "waiting_consultation"
        ) && self.lease_expires_at > 0
            && now_unix <= self.lease_expires_at
    }
}

#[derive(Clone, Debug)]
pub struct WorkspaceTelemetry {
    pub dir: PathBuf,
    pub name: String,
    pub works: BTreeMap<String, WorkMeta>,
    pub calls: Vec<Arc<CallRecord>>,
    pub delegated_tasks: Vec<DelegatedTaskTelemetry>,
    pub openrouter_key_file: Option<PathBuf>,
    pub codex_route: Option<(PathBuf, PathBuf, PathBuf)>,
    pub colab_route: Option<ColabRouteInfo>,
    pub colab_account_sha256: Option<String>,
    pub is_local_llm_configured: bool,
    pub is_colab_cli_configured: bool,
}

struct CachedWorkspace {
    stamp: FileStamp,
    version: u64,
    telemetry: Arc<WorkspaceTelemetry>,
    actor_labels: HashMap<String, String>,
    actor_models: HashMap<String, String>,
    actor_accounts: HashMap<String, String>,
    default_model: Option<String>,
    last_invocation_rowid: i64,
    last_max_updated: i64,
    in_flight_ids: Vec<String>,
    call_index: HashMap<String, usize>,
    last_delegated_rowid: i64,
    last_delegated_updated: i64,
    delegated_index: HashMap<String, usize>,
}

enum ScanOutcome {
    Unchanged,
    Updated(Box<CachedWorkspace>),
}

#[derive(Default)]
pub struct TelemetryCache {
    entries: HashMap<PathBuf, CachedWorkspace>,
    conns: HashMap<PathBuf, Connection>,
    last_all_dirs: BTreeSet<PathBuf>,
    last_all_versions: HashMap<PathBuf, u64>,
    last_single_versions: HashMap<PathBuf, u64>,
    next_version: u64,
}

impl TelemetryCache {
    /// Prune non-active workspace entries and SQLite connections while the Observatory
    /// console is closed so steady-state background RSS stays bounded to the active studio.
    pub fn retain_only(&mut self, active: Option<&Path>) {
        let Some(root) = active else {
            return;
        };
        let canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        self.entries.retain(|k, _| k == &canon);
        self.conns.retain(|k, _| k == &canon);
        self.last_single_versions.retain(|k, _| k == &canon);
        self.last_all_dirs.clear();
        self.last_all_versions.clear();
    }

    fn refresh_entry(&mut self, canon: &Path, stamp: FileStamp, keep_conn_open: bool) {
        let needs_check = self
            .entries
            .get(canon)
            .is_none_or(|cached| cached.stamp != stamp);
        if !needs_check {
            if !keep_conn_open {
                self.conns.remove(canon);
            }
            return;
        }
        if self.entries.get(canon).is_some_and(|prev| {
            stamp.sqlite_len < prev.stamp.sqlite_len || stamp.sqlite_mtime < prev.stamp.sqlite_mtime
        }) {
            self.conns.remove(canon);
        }
        let mut prev = self.entries.remove(canon);
        let outcome = if keep_conn_open {
            if !self.conns.contains_key(canon) {
                let db_path = canon.join("neural.sqlite");
                let Ok(conn) = open_readonly_db(&db_path) else {
                    if let Some(prev) = prev {
                        self.entries.insert(canon.to_path_buf(), prev);
                    }
                    return;
                };
                let _ = conn.busy_timeout(std::time::Duration::from_secs(3));
                self.conns.insert(canon.to_path_buf(), conn);
            }
            let Some(conn) = self.conns.get(canon) else {
                if let Some(prev) = prev {
                    self.entries.insert(canon.to_path_buf(), prev);
                }
                return;
            };
            let res = scan_workspace_incremental(conn, canon, stamp, prev.as_mut());
            let _ = conn.execute_batch("PRAGMA shrink_memory;");
            res
        } else {
            // Non-active workspace: reuse and close any cached connection, or open a
            // transient read-only handle so idle workspaces do not retain SQLite caches.
            let conn = match self.conns.remove(canon) {
                Some(existing) => existing,
                None => {
                    let db_path = canon.join("neural.sqlite");
                    let Ok(conn) = open_readonly_db(&db_path) else {
                        if let Some(prev) = prev {
                            self.entries.insert(canon.to_path_buf(), prev);
                        }
                        return;
                    };
                    let _ = conn.busy_timeout(std::time::Duration::from_secs(3));
                    conn
                }
            };
            let res = scan_workspace_incremental(&conn, canon, stamp, prev.as_mut());
            let _ = conn.execute_batch("PRAGMA shrink_memory;");
            res
        };
        match outcome {
            Ok(ScanOutcome::Unchanged) => {
                if let Some(mut cached) = prev {
                    cached.stamp = stamp;
                    self.entries.insert(canon.to_path_buf(), cached);
                }
            }
            Ok(ScanOutcome::Updated(mut next)) => {
                self.next_version = self.next_version.wrapping_add(1).max(1);
                next.version = self.next_version;
                self.entries.insert(canon.to_path_buf(), *next);
            }
            Err(_) => {
                if let Some(prev) = prev {
                    self.entries.insert(canon.to_path_buf(), prev);
                }
                self.conns.remove(canon);
            }
        }
    }

    /// Incrementally check and load ONLY the given active workspace.
    /// Returns `None` when nothing changed (unless `force_emit` is set),
    /// avoiding all cloning, rollups, and idle repaints.
    pub fn load_single(
        &mut self,
        root: &Path,
        force_emit: bool,
    ) -> Option<Arc<WorkspaceTelemetry>> {
        let canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let Some(stamp) = workspace_stamp(&canon) else {
            self.entries.remove(&canon);
            self.conns.remove(&canon);
            self.last_single_versions.remove(&canon);
            return None;
        };
        self.refresh_entry(&canon, stamp, true);
        self.conns.retain(|k, _| k == &canon);
        let entry = self.entries.get(&canon)?;
        let changed = force_emit
            || self.last_single_versions.get(&canon).copied() != Some(entry.version);
        if !changed {
            return None;
        }
        self.last_single_versions.insert(canon, entry.version);
        Some(Arc::clone(&entry.telemetry))
    }

    /// Incrementally check and load all discovered workspaces (plus optional `extra_workspace`).
    /// Returns `None` when no workspace stamps/invocations changed and the workspace set
    /// is unchanged since the last emitted snapshot (unless `force_emit` is set).
    pub fn load_all(
        &mut self,
        extra_workspace: Option<&Path>,
        force_emit: bool,
    ) -> Option<Vec<Arc<WorkspaceTelemetry>>> {
        let mut dirs: Vec<PathBuf> = discover_workspace_dirs();
        let active_canon = extra_workspace
            .map(|extra| fs::canonicalize(extra).unwrap_or_else(|_| extra.to_path_buf()));
        if let Some(canon) = active_canon.as_ref() {
            if !dirs.iter().any(|d| d == canon) && canon.join("neural.sqlite").is_file() {
                dirs.push(canon.clone());
            }
        }
        let mut seen = BTreeSet::new();
        let mut valid_dirs = BTreeSet::new();
        for canon in dirs {
            if !seen.insert(canon.clone()) {
                continue;
            }
            let Some(stamp) = workspace_stamp(&canon) else {
                continue;
            };
            let keep_warm = active_canon.as_deref() == Some(canon.as_path());
            self.refresh_entry(&canon, stamp, keep_warm);
            if self.entries.contains_key(&canon) {
                valid_dirs.insert(canon);
            }
        }

        // Prune deleted/removed workspaces and close idle non-active SQLite handles
        // so memory does not grow unboundedly across historical workspaces.
        self.entries.retain(|k, _| valid_dirs.contains(k));
        self.conns.retain(|k, _| {
            valid_dirs.contains(k) && active_canon.as_deref() == Some(k.as_path())
        });
        self.last_single_versions
            .retain(|k, _| valid_dirs.contains(k));

        let mut any_changed = force_emit || valid_dirs != self.last_all_dirs;
        if !any_changed {
            for canon in &valid_dirs {
                if let Some(entry) = self.entries.get(canon) {
                    if self.last_all_versions.get(canon).copied() != Some(entry.version) {
                        any_changed = true;
                        break;
                    }
                }
            }
        }
        if !any_changed {
            return None;
        }

        let mut keyed: Vec<(u64, Arc<WorkspaceTelemetry>)> = Vec::with_capacity(valid_dirs.len());
        let mut next_versions = HashMap::with_capacity(valid_dirs.len());
        for canon in &valid_dirs {
            if let Some(entry) = self.entries.get(canon) {
                next_versions.insert(canon.clone(), entry.version);
                let max_updated = entry
                    .telemetry
                    .calls
                    .iter()
                    .map(|c| c.updated_unix)
                    .max()
                    .unwrap_or(0);
                keyed.push((max_updated, Arc::clone(&entry.telemetry)));
            }
        }
        self.last_all_dirs = valid_dirs;
        self.last_all_versions = next_versions;

        keyed.sort_by(|(a_max, a), (b_max, b)| {
            b_max.cmp(a_max).then_with(|| a.name.cmp(&b.name))
        });
        Some(keyed.into_iter().map(|(_, ws)| ws).collect())
    }
}

pub fn discover_workspace_dirs() -> Vec<PathBuf> {
    let Some(base) = state_base() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push_dir = |p: PathBuf| {
        if p.is_dir() && p.join("neural.sqlite").is_file() {
            let canon = fs::canonicalize(&p).unwrap_or(p);
            if seen.insert(canon.clone()) {
                out.push(canon);
            }
        }
    };

    let editable = base.join("ai-personas/editable-workspaces");
    if let Ok(entries) = fs::read_dir(&editable) {
        for entry in entries.flatten() {
            push_dir(entry.path());
        }
    }

    let recent = base.join("ai-personas/recent-workspaces");
    if let Ok(entries) = fs::read_dir(&recent) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Ok(bytes) = fs::read(&p) {
                    if let Ok(ws_dir) = serde_json::from_slice::<PathBuf>(&bytes) {
                        push_dir(ws_dir);
                    }
                }
            }
        }
    }

    out
}

fn friendly_work_title(body: &Value, id: &str) -> String {
    let raw = body["title"]
        .as_str()
        .or_else(|| body["original_need"].as_str())
        .unwrap_or(id)
        .trim();
    let line = raw.lines().next().unwrap_or(id).trim();
    if line.is_empty() {
        id.to_owned()
    } else if line.chars().count() > 72 {
        let s: String = line.chars().take(72).collect();
        format!("{s}…")
    } else {
        line.to_owned()
    }
}

fn format_local_endpoint_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(u) = url::Url::parse(trimmed) {
        if let Some(host) = u.host_str() {
            return Some(match u.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_owned(),
            });
        }
    }
    let no_scheme = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or(trimmed);
    let host_port = no_scheme.split('/').next().unwrap_or(no_scheme).trim();
    (!host_port.is_empty()).then(|| host_port.to_owned())
}

fn format_network_diagnostic(nd: &Value) -> Option<String> {
    if !nd.is_object() {
        return None;
    }
    let kind = if nd["is_connect"].as_bool() == Some(true) {
        "Connection failed"
    } else if nd["is_timeout"].as_bool() == Some(true) {
        "Request timed out"
    } else if nd["is_body"].as_bool() == Some(true) {
        "Response body error"
    } else if nd["is_decode"].as_bool() == Some(true) {
        "Response decode error"
    } else if nd["is_request"].as_bool() == Some(true) {
        "Network request error"
    } else {
        "Network error"
    };
    let stage = nd["stage"].as_str().unwrap_or("");
    let io_kind = nd["causes"]
        .as_array()
        .and_then(|arr| arr.iter().find_map(|c| c["io_kind"].as_str()));
    let mut msg = kind.to_owned();
    if let Some(io) = io_kind {
        msg.push_str(&format!(" ({io})"));
    }
    if !stage.is_empty() {
        msg.push_str(&format!(" during {}", stage.replace('_', " ")));
    }
    Some(msg)
}

fn format_stream_diagnostic(sd: &Value) -> Option<String> {
    if !sd.is_object() {
        return None;
    }
    let rule = sd["rule"].as_str().map(str::trim).filter(|s| !s.is_empty())?;
    let mut parts = vec![format!("Stream: {rule}")];
    if let Some(code) = sd["remote_error_code"]
        .as_str()
        .or_else(|| sd["remote_error_type"].as_str())
        .or_else(|| sd["incomplete_reason"].as_str())
        .filter(|s| !s.is_empty())
    {
        parts.push(code.to_owned());
    }
    if let Some(field) = sd["field"].as_str().filter(|s| !s.is_empty()) {
        parts.push(format!("field={field}"));
    }
    if let Some(stage) = sd["stage"].as_str().filter(|s| !s.is_empty()) {
        parts.push(format!("stage={stage}"));
    }
    Some(parts.join(" · "))
}

#[derive(Default)]
struct WorkspaceHeads {
    works: BTreeMap<String, WorkMeta>,
    actor_labels: HashMap<String, String>,
    actor_models: HashMap<String, String>,
    actor_profiles: HashMap<String, String>,
    actor_accounts: HashMap<String, String>,
    actor_endpoints: HashMap<String, String>,
    default_model: Option<String>,
    default_profile: Option<String>,
    default_account: Option<String>,
    default_endpoint: Option<String>,
    default_local_endpoint: Option<String>,
    openrouter_key_file: Option<PathBuf>,
    codex_route: Option<(PathBuf, PathBuf, PathBuf)>,
    colab_route: Option<ColabRouteInfo>,
    colab_account_sha256: Option<String>,
    is_local_llm_configured: bool,
    is_colab_cli_configured: bool,
}

fn is_mutable_invocation_state(state: &str) -> bool {
    matches!(
        state,
        "prepared" | "dispatched" | "responded" | "probe_prepared" | "probe_dispatched"
    )
}

fn is_abandoned_invocation_state(state: &str) -> bool {
    matches!(
        state,
        "abandoned_preparation" | "probe_canceled" | "canceled_response" | "interrupted"
    )
}

fn is_uncertain_invocation_state(state: &str) -> bool {
    state == "uncertain"
}

fn default_colab_account_sha256() -> String {
    static CACHED: OnceLock<String> = OnceLock::new();
    CACHED
        .get_or_init(|| {
            let normalized = ai_personas::colab_cli::normalize_colab_endpoint_base(
                "http://127.0.0.1:18081/v1",
            )
            .unwrap_or_else(|_| "http://127.0.0.1:18081/v1".to_owned());
            let binding = ai_personas::provider::colab_cli_binding(&normalized);
            ai_personas::store::sha256_bytes(binding.as_bytes())
        })
        .clone()
}

pub(crate) fn stream_progress_has_velocity_pacing(progress: Option<&Value>) -> bool {
    let Some(progress) = progress else {
        return false;
    };
    let is_vel_tag = |s: &str| {
        let trimmed = s.trim();
        trimmed.eq_ignore_ascii_case("local_velocity_cap")
            || trimmed.eq_ignore_ascii_case("velocity_capped")
            || trimmed.eq_ignore_ascii_case("velocity_budget_exhausted")
    };
    if progress["excluded"].as_array().is_some_and(|arr| {
        arr.iter()
            .any(|item| item["reason"].as_str().is_some_and(is_vel_tag))
    }) {
        return true;
    }
    progress["attempts"].as_array().is_some_and(|arr| {
        arr.iter().any(|item| {
            let status = item["status"].as_str().map(str::trim).unwrap_or("");
            let outcome = item["outcome"].as_str().map(str::trim).unwrap_or("");
            is_vel_tag(status)
                || is_vel_tag(outcome)
                || ((status.eq_ignore_ascii_case("lease_denied")
                    || outcome.eq_ignore_ascii_case("lease_denied"))
                    && item["detail"]
                        .as_str()
                        .is_some_and(|d| contains_ascii_ci(d, "velocity")))
        })
    })
}

fn extract_acp_agent(rec: &Value, model: &str) -> Option<String> {
    if let Some(agent) = rec["stream_progress"]["acp_agent"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
    {
        return Some(agent.to_ascii_lowercase());
    }
    let trimmed_model = model.trim();
    if trimmed_model.len() > 4 && trimmed_model.as_bytes()[..4].eq_ignore_ascii_case(b"acp/") {
        let rest = &trimmed_model[4..];
        let agent = rest.split(':').next().unwrap_or(rest).trim();
        if !agent.is_empty() && !agent.eq_ignore_ascii_case("auto") {
            return Some(agent.to_ascii_lowercase());
        }
    }
    if let Some(agent) = rec["stream_progress"]["attempts"]
        .as_array()
        .and_then(|arr| {
            arr.iter().rev().find_map(|item| {
                let attempt_outcome = item["status"]
                    .as_str()
                    .or_else(|| item["outcome"].as_str())
                    .map(str::trim);
                if attempt_outcome.is_some_and(|s| {
                    s.eq_ignore_ascii_case("skipped_degraded_overflow")
                        || s.eq_ignore_ascii_case("skipped_large_prompt_overflow")
                        || s.eq_ignore_ascii_case("disabled")
                }) {
                    return None;
                }
                item["agent"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
            })
        })
    {
        return Some(agent.to_ascii_lowercase());
    }
    if let Some(arr) = rec["stream_progress"]["excluded"].as_array() {
        let mut unique_agent: Option<String> = None;
        let mut multiple = false;
        for item in arr {
            let reason = item["reason"].as_str().map(str::trim).unwrap_or("");
            if reason.eq_ignore_ascii_case("disabled") {
                continue;
            }
            if let Some(agent) = item["agent"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
                .map(str::to_ascii_lowercase)
            {
                match &unique_agent {
                    None => unique_agent = Some(agent),
                    Some(prev) if prev == &agent => {}
                    Some(_) => {
                        multiple = true;
                        break;
                    }
                }
            }
        }
        if !multiple {
            if let Some(agent) = unique_agent {
                return Some(agent);
            }
        }
    }
    rec["stream_progress"]["requested_agent"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
        .map(str::to_ascii_lowercase)
}

fn acp_agent_provider_label(agent: &str) -> String {
    match agent.trim().to_ascii_lowercase().as_str() {
        "antigravity" | "agy" | "antigravity_acp" => "ACP · Antigravity".to_owned(),
        "gemini_cli" | "gemini-cli" | "gemini_acp" | "gemini-acp" => "ACP · Gemini CLI".to_owned(),
        "opencode" | "opencode_acp" | "opencode-acp" => "ACP · OpenCode".to_owned(),
        "claude" | "claude_code" | "claude_acp" | "claude_subscription" => {
            "ACP · Claude".to_owned()
        }
        "codex" | "codex_acp" | "codex-acp" => "ACP · Codex".to_owned(),
        other => format!("ACP · {other}"),
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_invocation_row(
    dir: &Path,
    ws_name: &str,
    heads: &WorkspaceHeads,
    inv_id: String,
    work_id: String,
    actor: String,
    state: String,
    created: i64,
    updated: i64,
    receipt_bytes: Option<&[u8]>,
) -> CallRecord {
    let rec: Value = receipt_bytes
        .and_then(|b| serde_json::from_slice(b).ok())
        .unwrap_or(Value::Null);

    let transport_profile = rec["audit"]["transport_profile"]
        .as_str()
        .map(ToOwned::to_owned)
        .or_else(|| heads.actor_profiles.get(&actor).cloned())
        .or_else(|| heads.default_profile.clone())
        .or_else(|| {
            heads
                .is_colab_cli_configured
                .then(|| "colab_cli_chat_v1".to_owned())
        })
        .or_else(|| {
            heads
                .is_local_llm_configured
                .then(|| "local_llm_chat_v1".to_owned())
        })
        .unwrap_or_else(|| "unknown".to_owned());

    let model = rec["reported_model"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| rec["requested_model"].as_str().filter(|s| !s.is_empty()))
        .map(ToOwned::to_owned)
        .or_else(|| heads.actor_models.get(&actor).cloned())
        .or_else(|| heads.default_model.clone())
        .unwrap_or_else(|| "unknown".to_owned());

    let lower_tp = transport_profile.to_ascii_lowercase();
    let base_provider_label = transport_label(&transport_profile)
        .unwrap_or_else(|| {
            if lower_tp.contains("colab") {
                "Google Colab CLI"
            } else if lower_tp == "acp_stdio_v1" || lower_tp.starts_with("acp_") {
                "ACP CLI harness"
            } else if lower_tp.contains("local")
                || lower_tp.contains("llama")
                || lower_tp.contains("ollama")
                || lower_tp.contains("vllm")
            {
                "Local LLM"
            } else if lower_tp.contains("openrouter") {
                "OpenRouter API key"
            } else if lower_tp.contains("chatgpt") {
                "ChatGPT OAuth"
            } else if lower_tp.contains("anthropic") {
                "Anthropic API key"
            } else if lower_tp.contains("openai") || lower_tp.contains("platform") {
                "OpenAI API key"
            } else if lower_tp == "unknown" {
                "Unknown provider"
            } else {
                "Custom provider"
            }
        })
        .to_owned();

    let is_acp_call = lower_tp == "acp_stdio_v1"
        || lower_tp.starts_with("acp_")
        || base_provider_label.eq_ignore_ascii_case("acp cli harness")
        || (model.len() > 4 && model.as_bytes()[..4].eq_ignore_ascii_case(b"acp/"));
    let acp_agent = if is_acp_call {
        extract_acp_agent(&rec, &model)
    } else {
        None
    };
    let provider_label = match acp_agent.as_deref() {
        Some(agent) => acp_agent_provider_label(agent),
        None => base_provider_label,
    };

    let is_colab_call =
        lower_tp.contains("colab") || provider_label.to_ascii_lowercase().contains("colab");
    let account_sha256 = heads
        .actor_accounts
        .get(&actor)
        .filter(|_| {
            heads
                .actor_profiles
                .get(&actor)
                .is_some_and(|p| p == &transport_profile)
        })
        .cloned()
        .or_else(|| {
            heads
                .default_account
                .as_ref()
                .filter(|_| heads.default_profile.as_deref() == Some(transport_profile.as_str()))
                .cloned()
        })
        .or_else(|| {
            rec["audit"]["account_sha256"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
        .or_else(|| {
            is_colab_call.then(|| {
                heads
                    .colab_account_sha256
                    .clone()
                    .unwrap_or_else(default_colab_account_sha256)
            })
        })
        .or_else(|| {
            rec["audit"]["configuration_sha256"]
                .as_str()
                .map(ToOwned::to_owned)
        })
        .unwrap_or_default();
    let account_short = if let Some(ref agent) = acp_agent {
        if account_sha256.is_empty() {
            agent.clone()
        } else {
            account_sha256.chars().take(8).collect::<String>()
        }
    } else if account_sha256.is_empty() {
        "default".to_owned()
    } else {
        account_sha256.chars().take(8).collect::<String>()
    };
    let account_key = format!("{provider_label}::{account_short}");

    let is_local_call = !is_colab_call
        && (provider_label.eq_ignore_ascii_case("local llm")
            || lower_tp.contains("local")
            || lower_tp.contains("llama")
            || lower_tp.contains("ollama")
            || lower_tp.contains("vllm"));
    let local_endpoint = if is_local_call {
        heads
            .actor_endpoints
            .get(&actor)
            .filter(|_| {
                heads
                    .actor_profiles
                    .get(&actor)
                    .is_some_and(|p| p == &transport_profile)
            })
            .or_else(|| {
                heads.default_endpoint.as_ref().filter(|_| {
                    heads.default_profile.as_deref() == Some(transport_profile.as_str())
                })
            })
            .or(heads.default_local_endpoint.as_ref())
            .and_then(|raw| format_local_endpoint_host(raw))
    } else {
        None
    };
    let colab_runtime = rec.get("colab_runtime").and_then(parse_colab_runtime_meta);

    let effort = rec["reported_effort"]
        .as_str()
        .unwrap_or("default")
        .to_owned();

    let norm = normalize_receipt_usage(&transport_profile, &rec["usage"]);
    let input_tokens = norm.input_tokens.unwrap_or(0);
    let cached_input_tokens = norm.cached_input_tokens.unwrap_or(0).min(input_tokens);
    let cache_write_1h_tokens = rec["usage"]["cache_write_1h_input_tokens"]
        .as_u64()
        .or(norm.cache_write_12h_input_tokens)
        .unwrap_or(0);
    let cache_write_5m_explicit = rec["usage"]["cache_write_5m_input_tokens"]
        .as_u64()
        .unwrap_or(0);
    let cache_write_tokens = norm
        .effective_cache_write_tokens()
        .max(cache_write_5m_explicit.saturating_add(cache_write_1h_tokens));
    let output_tokens = norm.output_tokens.unwrap_or(0);
    let reasoning_tokens = norm.reasoning_tokens.unwrap_or(0).min(output_tokens);
    let total_tokens = norm
        .total_tokens
        .unwrap_or_else(|| input_tokens.saturating_add(output_tokens));
    let prompt_bytes = rec["audit"]["prompt_bytes"].as_u64().unwrap_or(0);
    let request_bytes = rec["audit"]["request_bytes"].as_u64().unwrap_or(0);
    let schema_bytes = rec["audit"]["schema_bytes"].as_u64().unwrap_or(0);
    let stream_bytes = rec["stream_bytes_observed"]
        .as_u64()
        .or_else(|| rec["stream_progress"]["bytes_received"].as_u64())
        .unwrap_or(0);
    let tokens_reported = norm.tokens_reported();
    let cache_reported = norm.cache_reported()
        || rec["usage"]["cache_write_5m_input_tokens"].is_u64()
        || rec["usage"]["cache_write_1h_input_tokens"].is_u64();
    let measured_decode_tok_s = rec["stream_progress"]["measured_decode_tok_s"]
        .as_f64()
        .filter(|v| v.is_finite() && *v > 0.0);
    let actual_cost_microusd = norm.actual_cost_microusd;

    let http_status = rec["http_status"].as_u64().map(|v| v as u16);
    let http_diag = &rec["http_diagnostic"];
    let stream_err = &rec["stream_error_diagnostic"];
    let error_message = http_diag["message"]
        .as_str()
        .or_else(|| stream_err["message"].as_str())
        .or_else(|| rec["error"].as_str())
        .or_else(|| rec["stream_progress"]["error"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| format_network_diagnostic(&rec["network_diagnostic"]))
        .or_else(|| format_stream_diagnostic(&rec["stream_diagnostic"]));
    let lower_err = error_message
        .as_deref()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let stream_diag_rule = rec["stream_diagnostic"]["rule"]
        .as_str()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    let stream_progress = rec.get("stream_progress").filter(|v| !v.is_null());
    let is_local_acp_pacing =
        ai_personas::provider::acp::is_local_acp_concurrency_pacing_backoff(
            http_status,
            stream_progress,
        );
    let is_local_acp_velocity_pacing =
        is_local_acp_pacing && stream_progress_has_velocity_pacing(stream_progress);

    let is_daily_free_limit = !is_local_acp_pacing
        && http_status == Some(429)
        && (lower_err.contains("free-models-per-day")
            || lower_err.contains("daily limit")
            || lower_err.contains("per-day"));
    let is_colab_cu_exhausted = is_colab_call
        && (lower_err.contains("compute unit")
            || lower_err.contains("usage limit")
            || lower_err.contains("gpu quota")
            || lower_err.contains("tpu quota")
            || lower_err.contains("out of compute")
            || lower_err.contains("cannot connect to gpu backend")
            || lower_err.contains("colab quota"));
    let is_acp_quota_error = !is_local_acp_pacing
        && is_acp_call
        && (lower_err.contains("quota")
            || lower_err.contains("exhausted")
            || lower_err.contains("free-limit")
            || lower_err.contains("free usage limit")
            || lower_err.contains("usage limit")
            || lower_err.contains("resource_exhausted")
            || stream_diag_rule.contains("quota"));
    let is_acp_rate_limit = !is_local_acp_pacing
        && is_acp_call
        && (lower_err.contains("429")
            || lower_err.contains("rate limit")
            || lower_err.contains("rate_limit")
            || lower_err.contains("too many requests")
            || stream_diag_rule.contains("rate_limit"));
    let is_quota_error = !is_local_acp_pacing
        && (is_daily_free_limit
            || is_colab_cu_exhausted
            || is_acp_quota_error
            || http_status == Some(402)
            || http_diag["error_type"] == "insufficient_quota"
            || http_diag["error_code"] == "insufficient_quota"
            || lower_err.contains("insufficient_quota")
            || lower_err.contains("insufficient credits")
            || lower_err.contains("quota exceeded"));
    let is_colab_disconnect = is_colab_call
        && !is_quota_error
        && http_status != Some(429)
        && (http_status == Some(502)
            || http_status == Some(503)
            || lower_err.contains("runtime disconnected")
            || lower_err.contains("bridge disconnected")
            || lower_err.contains("tunnel closed")
            || lower_err.contains("ssh tunnel")
            || lower_err.contains("kernel proxy")
            || lower_err.contains("colab kernel")
            || lower_err.contains("colab bridge")
            || lower_err.contains("connection was lost")
            || lower_err.contains("session expired")
            || lower_err.contains("too many sessions")
            || lower_err.contains("backend unavailable"));
    let is_rate_limit = !(is_local_acp_pacing
        || is_colab_disconnect && http_status != Some(429))
        && (http_status == Some(429)
            || is_acp_rate_limit
            || http_diag["error_type"] == "rate_limit_error"
            || http_diag["error_code"] == "rate_limit_exceeded"
            || lower_err.contains("rate_limit_exceeded")
            || lower_err.contains("rate limit exceeded")
            || lower_err.contains("too many requests"));

    let rate_limit: Option<RateLimitDiagnostic> = rec
        .get("rate_limit")
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::from_value(v.clone()).ok());

    let is_live = is_mutable_invocation_state(&state);
    let is_abandoned = is_abandoned_invocation_state(&state);
    let is_uncertain = is_uncertain_invocation_state(&state);
    let elapsed_ms = if state == "abandoned_preparation" {
        // Never dispatched to any provider: do not treat local preparation/lock wait
        // `(updated - created) * 1000` as inference latency.
        0
    } else {
        rec["elapsed_ms"].as_u64().unwrap_or_else(|| {
            if is_abandoned || is_uncertain {
                0
            } else {
                updated
                    .saturating_sub(created)
                    .max(0)
                    .saturating_mul(1000) as u64
            }
        })
    };

    let kind = if inv_id.starts_with("probe-") || state.starts_with("probe_") {
        CallKind::BlindTwinRehearsal
    } else {
        CallKind::Decision
    };

    let work_title = heads
        .works
        .get(&work_id)
        .map(|w| w.title.clone())
        .unwrap_or_else(|| work_id.clone());
    let actor_label = heads
        .actor_labels
        .get(&actor)
        .cloned()
        .unwrap_or_else(|| actor.clone());

    CallRecord {
        workspace_dir: dir.to_path_buf(),
        workspace_name: ws_name.to_owned(),
        work_id,
        work_title,
        actor,
        actor_label,
        invocation_id: inv_id,
        kind,
        state,
        created_unix: created.max(0) as u64,
        updated_unix: updated.max(0) as u64,
        elapsed_ms,
        transport_profile,
        provider_label,
        account_sha256,
        account_key,
        account_short,
        local_endpoint,
        colab_runtime,
        model,
        effort,
        input_tokens,
        cached_input_tokens,
        cache_write_tokens,
        cache_write_1h_tokens,
        output_tokens,
        reasoning_tokens,
        total_tokens,
        prompt_bytes,
        request_bytes,
        schema_bytes,
        stream_bytes,
        tokens_reported,
        cache_reported,
        measured_decode_tok_s,
        actual_cost_microusd,
        http_status,
        error_message,
        is_quota_error,
        is_daily_free_limit,
        is_rate_limit,
        is_local_acp_pacing,
        is_local_acp_velocity_pacing,
        is_colab_disconnect,
        is_live,
        is_abandoned,
        is_uncertain,
        rate_limit,
    }
}

const ALL_INVOCATION_STATES_SQL: &str = "'prepared','dispatched','responded','accepted','rejected','provider_failed','probe_prepared','probe_dispatched','probe_complete','probe_invalid','probe_canceled','canceled_response','unverified_response','interrupted','abandoned_preparation','uncertain','completed','failed'";

const INCREMENTAL_INVOCATIONS_NO_INFLIGHT_SQL: &str = "WITH changed(rid) AS (
     SELECT rowid FROM invocations WHERE rowid > ?1
     UNION
     SELECT rowid FROM invocations
     WHERE state IN ('prepared','dispatched','responded','accepted','rejected','provider_failed','probe_prepared','probe_dispatched','probe_complete','probe_invalid','probe_canceled','canceled_response','unverified_response','interrupted','abandoned_preparation','uncertain','completed','failed') AND updated >= ?2
 )
 SELECT i.rowid, i.id, i.work, i.actor, i.state, i.created, i.updated, o.bytes
 FROM changed c
 JOIN invocations i ON i.rowid = c.rid
 LEFT JOIN objects o ON o.digest = i.receipt
 ORDER BY i.rowid ASC";

fn scan_workspace_incremental(
    conn: &Connection,
    dir: &Path,
    stamp: FileStamp,
    prev: Option<&mut CachedWorkspace>,
) -> Result<ScanOutcome, String> {
    let tx = ReadTxGuard::begin(conn)
        .map_err(|e| format!("begin {}: {e}", dir.display()))?;
    let outcome = scan_workspace_in_tx(conn, dir, stamp, prev);
    let _ = tx.commit();
    outcome
}

struct ScannedInvocations {
    calls: Vec<Arc<CallRecord>>,
    call_index: HashMap<String, usize>,
    in_flight_ids: Vec<String>,
    last_invocation_rowid: i64,
    last_max_updated: i64,
}

enum IncrementalScan {
    Unchanged,
    Updated(ScannedInvocations),
    FallbackToFull,
}

fn parse_streamed_invocation_row(
    row: &rusqlite::Row<'_>,
    dir: &Path,
    ws_name: &str,
    heads: &WorkspaceHeads,
) -> Result<(i64, i64, CallRecord), String> {
    let rowid = row
        .get::<_, i64>(0)
        .map_err(|e| format!("read invocation rowid: {e}"))?;
    let inv_id = row
        .get::<_, String>(1)
        .map_err(|e| format!("read invocation id: {e}"))?;
    let work_id = row
        .get::<_, String>(2)
        .map_err(|e| format!("read invocation work: {e}"))?;
    let actor = row
        .get::<_, String>(3)
        .map_err(|e| format!("read invocation actor: {e}"))?;
    let state = row
        .get::<_, String>(4)
        .map_err(|e| format!("read invocation state: {e}"))?;
    let created = row
        .get::<_, i64>(5)
        .map_err(|e| format!("read invocation created: {e}"))?;
    let updated = row
        .get::<_, i64>(6)
        .map_err(|e| format!("read invocation updated: {e}"))?;
    let receipt_bytes = row
        .get_ref(7)
        .map_err(|e| format!("read invocation receipt: {e}"))?
        .as_bytes_or_null()
        .map_err(|e| format!("decode invocation receipt bytes: {e}"))?;
    let rec = parse_invocation_row(
        dir,
        ws_name,
        heads,
        inv_id,
        work_id,
        actor,
        state,
        created,
        updated,
        receipt_bytes,
    );
    Ok((rowid, updated, rec))
}

fn apply_persona_head(heads: &mut WorkspaceHeads, id: &str, body: &Value) {
    if let Some(label) = body["label"].as_str().filter(|s| !s.is_empty()) {
        heads.actor_labels.insert(id.to_owned(), label.to_owned());
    }
    if let Some(m) = body["provider"]["model"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        heads.actor_models.insert(id.to_owned(), m.to_owned());
    }
    if let Some(tp) = body["provider"]["evidence"]["transport_profile"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        heads.actor_profiles.insert(id.to_owned(), tp.to_owned());
    }
    if let Some(acct) = body["provider"]["evidence"]["account_sha256"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        heads.actor_accounts.insert(id.to_owned(), acct.to_owned());
    }
    if let Some(ep) = body["provider"]["endpoint_url"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        heads.actor_endpoints.insert(id.to_owned(), ep.to_owned());
    }
}

fn apply_config_head(heads: &mut WorkspaceHeads, body: &Value) {
    if let Some(m) = body["provider"]["model"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        heads.default_model = Some(m.to_owned());
    }
    if let Some(tp) = body["provider"]["evidence"]["transport_profile"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        heads.default_profile = Some(tp.to_owned());
    }
    if let Some(acct) = body["provider"]["evidence"]["account_sha256"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        heads.default_account = Some(acct.to_owned());
    }
    if let Some(ep) = body["local_llm"]["endpoint_base"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        heads.default_local_endpoint = Some(ep.to_owned());
        heads.default_endpoint = Some(ep.to_owned());
    }
    if let Some(ep) = body["provider"]["endpoint_url"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        heads.default_endpoint = Some(ep.to_owned());
    }
    if let Some(or_file) = body["openrouter_key_file"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        heads.openrouter_key_file = Some(PathBuf::from(or_file));
    }
    if let Some(ar) = body.get("auth_route").and_then(Value::as_object) {
        let exe = ar
            .get("codex_executable")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let host = ar
            .get("host_home")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let chome = ar
            .get("codex_home")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let (Some(exe), Some(host), Some(chome)) = (exe, host, chome) {
            heads.codex_route = Some((
                PathBuf::from(exe),
                PathBuf::from(host),
                PathBuf::from(chome),
            ));
        }
    }
    if let Some(cc) = body.get("colab_cli").and_then(Value::as_object) {
        let ep = cc
            .get("endpoint_base")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("http://127.0.0.1:18081/v1")
            .to_owned();
        let accel = cc
            .get("accelerator")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("t4")
            .to_owned();
        let high_mem = cc
            .get("high_mem")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let engine = cc
            .get("engine")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("auto")
            .to_owned();
        let auth_mode = cc
            .get("auth_mode")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("oauth2")
            .to_owned();
        let session_name = cc
            .get("session_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        if let Some(acct) = cc
            .get("account_sha256")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            heads.colab_account_sha256 = Some(acct.to_owned());
        }
        if heads.default_endpoint.is_none() {
            heads.default_endpoint = Some(ep.clone());
        }
        heads.colab_route = Some(ColabRouteInfo {
            endpoint_base: ep,
            accelerator: accel,
            high_mem,
            engine,
            auth_mode,
            session_name,
        });
    }
}

fn scan_workspace_heads(conn: &Connection) -> Result<WorkspaceHeads, String> {
    let mut heads = WorkspaceHeads::default();
    let mut stmt = conn
        .prepare_cached(
            "SELECT h.kind, h.id, o.bytes
             FROM heads h
             JOIN objects o ON o.digest = h.digest
             WHERE h.kind IN ('work', 'persona', 'config')",
        )
        .map_err(|e| format!("prepare heads: {e}"))?;
    let mut rows = stmt
        .query([])
        .map_err(|e| format!("query heads: {e}"))?;
    while let Some(row) = rows
        .next()
        .map_err(|e| format!("read head row: {e}"))?
    {
        let kind = row
            .get::<_, String>(0)
            .map_err(|e| format!("read head kind: {e}"))?;
        let id = row
            .get::<_, String>(1)
            .map_err(|e| format!("read head id: {e}"))?;
        let bytes = row
            .get_ref(2)
            .map_err(|e| format!("read head bytes: {e}"))?
            .as_bytes()
            .map_err(|e| format!("decode head bytes: {e}"))?;
        let Ok(body) = serde_json::from_slice::<Value>(bytes) else {
            continue;
        };
        match kind.as_str() {
            "work" => {
                let title = friendly_work_title(&body, &id);
                let open = body["phase"].as_str() != Some("dissolved");
                heads.works.insert(id, WorkMeta { title, open });
            }
            "persona" => apply_persona_head(&mut heads, &id, &body),
            "config" => apply_config_head(&mut heads, &body),
            _ => {}
        }
    }

    let colab_persona_account = {
        let mut matches: Vec<(&String, &String)> = heads
            .actor_accounts
            .iter()
            .filter(|(actor_id, acct)| {
                !acct.is_empty()
                    && heads
                        .actor_profiles
                        .get(*actor_id)
                        .is_some_and(|tp| contains_ascii_ci(tp, "colab"))
            })
            .collect();
        matches.sort_by(|a, b| a.0.cmp(b.0));
        matches.into_iter().next().map(|(_, acct)| acct.clone())
    };
    let any_persona_colab = heads
        .actor_profiles
        .values()
        .any(|tp| contains_ascii_ci(tp, "colab"));
    heads.is_colab_cli_configured = heads.colab_route.is_some()
        || heads
            .default_profile
            .as_deref()
            .is_some_and(|tp| contains_ascii_ci(tp, "colab"))
        || any_persona_colab;
    heads.colab_account_sha256 = if heads.is_colab_cli_configured {
        heads
            .colab_account_sha256
            .take()
            .or_else(|| {
                heads
                    .default_profile
                    .as_deref()
                    .is_some_and(|tp| contains_ascii_ci(tp, "colab"))
                    .then(|| heads.default_account.clone())
                    .flatten()
            })
            .or(colab_persona_account)
            .or_else(|| {
                heads.colab_route.as_ref().map(|route| {
                    let normalized = ai_personas::colab_cli::normalize_colab_endpoint_base(
                        &route.endpoint_base,
                    )
                    .unwrap_or_else(|_| route.endpoint_base.trim().to_owned());
                    let binding = ai_personas::provider::colab_cli_binding(&normalized);
                    ai_personas::store::sha256_bytes(binding.as_bytes())
                })
            })
            .or_else(|| heads.default_account.clone())
    } else {
        None
    };
    heads.is_local_llm_configured = !heads.is_colab_cli_configured
        && (heads.default_local_endpoint.is_some()
            || heads.default_profile.as_deref().is_some_and(|tp| {
                !contains_ascii_ci(tp, "colab")
                    && (contains_ascii_ci(tp, "local")
                        || contains_ascii_ci(tp, "llama")
                        || contains_ascii_ci(tp, "ollama")
                        || contains_ascii_ci(tp, "vllm"))
            }));

    Ok(heads)
}

fn check_incremental_expected_rows(
    conn: &Connection,
    stamp: FileStamp,
    heads: &WorkspaceHeads,
    prev: &CachedWorkspace,
) -> Result<Option<usize>, String> {
    let stamp_monotonic =
        stamp.sqlite_mtime >= prev.stamp.sqlite_mtime && stamp.sqlite_len >= prev.stamp.sqlite_len;
    let works_monotonic = heads.works.len() >= prev.telemetry.works.len();
    let actor_accounts_unchanged = heads.actor_accounts == prev.actor_accounts;
    if !(stamp_monotonic
        && works_monotonic
        && actor_accounts_unchanged
        && prev.in_flight_ids.len() <= 500)
    {
        return Ok(None);
    }
    let (row_count, max_rowid) = {
        let mut stmt = conn
            .prepare_cached("SELECT COUNT(*), COALESCE(MAX(rowid), 0) FROM invocations")
            .map_err(|e| format!("prepare count invocations: {e}"))?;
        stmt.query_row([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
            .map_err(|e| format!("count invocations: {e}"))?
    };
    if row_count >= 0
        && (row_count as usize) >= prev.telemetry.calls.len()
        && max_rowid >= prev.last_invocation_rowid
    {
        Ok(Some(row_count as usize))
    } else {
        Ok(None)
    }
}

fn refresh_call_labels_for_meta_change(
    calls: &mut [Arc<CallRecord>],
    heads: &WorkspaceHeads,
    actor_labels_changed: bool,
) {
    for c in calls {
        let needs_work_title = heads
            .works
            .get(&c.work_id)
            .is_some_and(|w| c.work_title != w.title);
        let needs_actor_label = actor_labels_changed
            && heads
                .actor_labels
                .get(&c.actor)
                .is_some_and(|lbl| &c.actor_label != lbl);
        if needs_work_title || needs_actor_label {
            let cm = Arc::make_mut(c);
            if let Some(w) = heads.works.get(&cm.work_id) {
                if cm.work_title != w.title {
                    cm.work_title = w.title.clone();
                }
            }
            if let Some(lbl) = heads.actor_labels.get(&cm.actor) {
                if &cm.actor_label != lbl {
                    cm.actor_label = lbl.clone();
                }
            }
        }
    }
}

fn scan_workspace_invocations_incremental(
    conn: &Connection,
    dir: &Path,
    ws_name: &str,
    heads: &WorkspaceHeads,
    prev: &mut CachedWorkspace,
    expected_rows: usize,
) -> Result<IncrementalScan, String> {
    let mut delta: Vec<(i64, i64, CallRecord)> = Vec::new();
    if prev.in_flight_ids.is_empty() {
        let mut stmt = conn
            .prepare_cached(INCREMENTAL_INVOCATIONS_NO_INFLIGHT_SQL)
            .map_err(|e| format!("prepare incremental invocations: {e}"))?;
        let mut rows = stmt
            .query(rusqlite::params![
                prev.last_invocation_rowid,
                prev.last_max_updated
            ])
            .map_err(|e| format!("query incremental invocations: {e}"))?;
        while let Some(row) = rows
            .next()
            .map_err(|e| format!("read incremental invocation row: {e}"))?
        {
            delta.push(parse_streamed_invocation_row(row, dir, ws_name, heads)?);
        }
    } else {
        let mut params: Vec<SqlValue> = Vec::with_capacity(2 + prev.in_flight_ids.len());
        params.push(SqlValue::Integer(prev.last_invocation_rowid));
        params.push(SqlValue::Integer(prev.last_max_updated));
        let mut placeholders = String::with_capacity(prev.in_flight_ids.len() * 4);
        for (idx, id) in prev.in_flight_ids.iter().enumerate() {
            if idx > 0 {
                placeholders.push(',');
            }
            let _ = write!(placeholders, "?{}", idx + 3);
            params.push(SqlValue::Text(id.clone()));
        }
        let sql = format!(
            "WITH changed(rid) AS (
                 SELECT rowid FROM invocations WHERE rowid > ?1
                 UNION
                 SELECT rowid FROM invocations
                 WHERE state IN ({ALL_INVOCATION_STATES_SQL}) AND updated >= ?2
                 UNION
                 SELECT rowid FROM invocations WHERE id IN ({placeholders})
             )
             SELECT i.rowid, i.id, i.work, i.actor, i.state, i.created, i.updated, o.bytes
             FROM changed c
             JOIN invocations i ON i.rowid = c.rid
             LEFT JOIN objects o ON o.digest = i.receipt
             ORDER BY i.rowid ASC"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| format!("prepare incremental invocations: {e}"))?;
        let mut rows = stmt
            .query(params_from_iter(params))
            .map_err(|e| format!("query incremental invocations: {e}"))?;
        while let Some(row) = rows
            .next()
            .map_err(|e| format!("read incremental invocation row: {e}"))?
        {
            delta.push(parse_streamed_invocation_row(row, dir, ws_name, heads)?);
        }
    }

    let actor_labels_changed = heads.actor_labels != prev.actor_labels;
    let actor_models_changed =
        heads.actor_models != prev.actor_models || heads.default_model != prev.default_model;
    let actor_accounts_changed = heads.actor_accounts != prev.actor_accounts;
    let meta_changed = heads.works != prev.telemetry.works
        || actor_labels_changed
        || actor_models_changed
        || actor_accounts_changed
        || heads.openrouter_key_file != prev.telemetry.openrouter_key_file
        || heads.codex_route != prev.telemetry.codex_route
        || heads.colab_route != prev.telemetry.colab_route
        || (heads.colab_account_sha256.is_some()
            && heads.colab_account_sha256 != prev.telemetry.colab_account_sha256)
        || heads.is_local_llm_configured != prev.telemetry.is_local_llm_configured
        || heads.is_colab_cli_configured != prev.telemetry.is_colab_cli_configured;
    let calls_changed = delta.iter().any(|(_, _, rec)| {
        match prev.call_index.get(&rec.invocation_id) {
            Some(&idx) => prev.telemetry.calls.get(idx).map(|a| a.as_ref()) != Some(rec),
            None => true,
        }
    });

    if !meta_changed && !calls_changed && prev.telemetry.calls.len() == expected_rows {
        return Ok(IncrementalScan::Unchanged);
    }

    // Verify projected row count before taking ownership of `prev.call_index` so any
    // fallback or error leaves `prev` intact.
    let mut new_ids: HashSet<&str> = HashSet::new();
    for (_, _, rec) in &delta {
        if !prev.call_index.contains_key(rec.invocation_id.as_str()) {
            new_ids.insert(rec.invocation_id.as_str());
        }
    }
    if prev.telemetry.calls.len() + new_ids.len() != expected_rows {
        return Ok(IncrementalScan::FallbackToFull);
    }

    let mut calls = prev.telemetry.calls.clone();
    let mut call_index = std::mem::take(&mut prev.call_index);
    let mut last_invocation_rowid = prev.last_invocation_rowid;
    let mut last_max_updated = prev.last_max_updated;
    let mut delta_mutable_ids: Vec<String> = Vec::new();
    for (rowid, updated, rec) in delta {
        last_invocation_rowid = last_invocation_rowid.max(rowid);
        last_max_updated = last_max_updated.max(updated);
        let is_mutable = is_mutable_invocation_state(&rec.state);
        if is_mutable {
            delta_mutable_ids.push(rec.invocation_id.clone());
        }
        if let Some(&idx) = call_index.get(&rec.invocation_id) {
            calls[idx] = Arc::new(rec);
        } else {
            let idx = calls.len();
            call_index.insert(rec.invocation_id.clone(), idx);
            calls.push(Arc::new(rec));
        }
    }

    if meta_changed {
        refresh_call_labels_for_meta_change(&mut calls, heads, actor_labels_changed);
    }
    let prev_in_flight = std::mem::take(&mut prev.in_flight_ids);
    let mut in_flight_ids: Vec<String> =
        Vec::with_capacity(prev_in_flight.len() + delta_mutable_ids.len());
    for id in prev_in_flight {
        if let Some(&idx) = call_index.get(&id) {
            if is_mutable_invocation_state(&calls[idx].state) {
                in_flight_ids.push(id);
            }
        }
    }
    for id in delta_mutable_ids {
        if !in_flight_ids.iter().any(|existing| existing == &id) {
            in_flight_ids.push(id);
        }
    }
    Ok(IncrementalScan::Updated(ScannedInvocations {
        calls,
        call_index,
        in_flight_ids,
        last_invocation_rowid,
        last_max_updated,
    }))
}

fn scan_workspace_invocations_full(
    conn: &Connection,
    dir: &Path,
    ws_name: &str,
    heads: &WorkspaceHeads,
) -> Result<ScannedInvocations, String> {
    let mut calls = Vec::new();
    let mut call_index = HashMap::new();
    let mut in_flight_ids = Vec::new();
    let mut last_invocation_rowid = 0_i64;
    let mut last_max_updated = 0_i64;

    let mut stmt = conn
        .prepare_cached(
            "SELECT i.rowid, i.id, i.work, i.actor, i.state, i.created, i.updated, o.bytes
             FROM invocations i
             LEFT JOIN objects o ON o.digest = i.receipt
             ORDER BY i.rowid ASC",
        )
        .map_err(|e| format!("prepare invocations: {e}"))?;
    let mut rows = stmt
        .query([])
        .map_err(|e| format!("query invocations: {e}"))?;
    while let Some(row) = rows
        .next()
        .map_err(|e| format!("read invocation row: {e}"))?
    {
        let (rowid, updated, rec) = parse_streamed_invocation_row(row, dir, ws_name, heads)?;
        last_invocation_rowid = last_invocation_rowid.max(rowid);
        last_max_updated = last_max_updated.max(updated);
        if is_mutable_invocation_state(&rec.state) {
            in_flight_ids.push(rec.invocation_id.clone());
        }
        let idx = calls.len();
        call_index.insert(rec.invocation_id.clone(), idx);
        calls.push(Arc::new(rec));
    }

    Ok(ScannedInvocations {
        calls,
        call_index,
        in_flight_ids,
        last_invocation_rowid,
        last_max_updated,
    })
}

#[derive(Default)]
struct ScannedDelegatedTasks {
    tasks: Vec<DelegatedTaskTelemetry>,
    index: HashMap<String, usize>,
    last_rowid: i64,
    last_updated: i64,
}

fn scan_delegated_tasks_incremental(
    conn: &Connection,
    prev: Option<&CachedWorkspace>,
) -> Result<(bool, ScannedDelegatedTasks), String> {
    let has_table = conn
        .prepare_cached(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='delegated_tasks' LIMIT 1",
        )
        .and_then(|mut s| {
            let mut rows = s.query([])?;
            Ok(rows.next()?.is_some())
        })
        .unwrap_or(false);
    if !has_table {
        let changed = prev.is_some_and(|p| !p.telemetry.delegated_tasks.is_empty());
        return Ok((changed, ScannedDelegatedTasks::default()));
    }

    let (count, max_rowid, max_updated): (i64, i64, i64) = {
        let mut stmt = conn
            .prepare_cached(
                "SELECT COUNT(*), COALESCE(MAX(rowid), 0), COALESCE(MAX(updated), 0) FROM delegated_tasks",
            )
            .map_err(|e| format!("prepare count delegated_tasks: {e}"))?;
        stmt.query_row([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(|e| format!("count delegated_tasks: {e}"))?
    };
    let expected = count.max(0) as usize;

    if let Some(prev) = prev {
        if expected == prev.telemetry.delegated_tasks.len()
            && max_rowid == prev.last_delegated_rowid
            && max_updated == prev.last_delegated_updated
        {
            return Ok((
                false,
                ScannedDelegatedTasks {
                    tasks: prev.telemetry.delegated_tasks.clone(),
                    index: prev.delegated_index.clone(),
                    last_rowid: prev.last_delegated_rowid,
                    last_updated: prev.last_delegated_updated,
                },
            ));
        }
    }

    let mut has_model_col = false;
    let mut has_exec_cols = false;
    if let Ok(mut stmt) = conn.prepare_cached("PRAGMA table_info(delegated_tasks)") {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) {
            for col in rows.flatten() {
                if col == "effective_model" {
                    has_model_col = true;
                } else if col == "execution_surface" {
                    has_exec_cols = true;
                }
            }
        }
    }
    let model_expr = if has_model_col {
        "effective_model"
    } else {
        "NULL"
    };
    let exec_expr = if has_exec_cols {
        "execution_surface, execution_transport"
    } else {
        "NULL, NULL"
    };
    let extract_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<(i64, i64, DelegatedTaskTelemetry)> {
        let rowid: i64 = r.get(0)?;
        let updated: i64 = r.get(8)?;
        let row = DelegatedTaskTelemetry {
            task_id: r.get(1)?,
            work_id: r.get(2)?,
            actor: r.get(3)?,
            surface: r.get(4)?,
            status: r.get(5)?,
            lease_expires_at: r.get::<_, i64>(6)?.max(0) as u64,
            created_unix: r.get::<_, i64>(7)?.max(0) as u64,
            updated_unix: updated.max(0) as u64,
            effective_model: r
                .get::<_, Option<String>>(9)?
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            execution_surface: r
                .get::<_, Option<String>>(10)?
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            execution_transport: r
                .get::<_, Option<String>>(11)?
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
        };
        Ok((rowid, updated, row))
    };

    if let Some(prev) = prev {
        if expected >= prev.telemetry.delegated_tasks.len()
            && max_rowid >= prev.last_delegated_rowid
        {
            let sql = format!(
                "SELECT rowid, task_id, work, actor, surface, status, lease_expires_at, created, updated, {model_expr}, {exec_expr}
                 FROM delegated_tasks
                 WHERE rowid > ?1 OR updated >= ?2
                 ORDER BY rowid ASC"
            );
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| format!("prepare incremental delegated_tasks: {e}"))?;
            let delta = stmt
                .query_map(
                    rusqlite::params![prev.last_delegated_rowid, prev.last_delegated_updated],
                    extract_row,
                )
                .map_err(|e| format!("query incremental delegated_tasks: {e}"))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| format!("read incremental delegated_tasks: {e}"))?;
            let mut tasks = prev.telemetry.delegated_tasks.clone();
            let mut index = prev.delegated_index.clone();
            let mut last_rowid = prev.last_delegated_rowid;
            let mut last_updated = prev.last_delegated_updated;
            let mut changed = false;
            for (rowid, updated, row) in delta {
                last_rowid = last_rowid.max(rowid);
                last_updated = last_updated.max(updated);
                if let Some(&idx) = index.get(&row.task_id) {
                    if tasks.get(idx) != Some(&row) {
                        tasks[idx] = row;
                        changed = true;
                    }
                } else {
                    let idx = tasks.len();
                    index.insert(row.task_id.clone(), idx);
                    tasks.push(row);
                    changed = true;
                }
            }
            if tasks.len() == expected {
                return Ok((
                    changed,
                    ScannedDelegatedTasks {
                        tasks,
                        index,
                        last_rowid: last_rowid.max(max_rowid),
                        last_updated: last_updated.max(max_updated),
                    },
                ));
            }
        }
    }

    let sql = format!(
        "SELECT rowid, task_id, work, actor, surface, status, lease_expires_at, created, updated, {model_expr}, {exec_expr}
         FROM delegated_tasks
         ORDER BY rowid ASC"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("prepare delegated_tasks: {e}"))?;
    let rows = stmt
        .query_map([], extract_row)
        .map_err(|e| format!("query delegated_tasks: {e}"))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| format!("read delegated_tasks: {e}"))?;
    let mut tasks = Vec::with_capacity(rows.len());
    let mut index = HashMap::with_capacity(rows.len());
    let mut last_rowid = 0_i64;
    let mut last_updated = 0_i64;
    for (rowid, updated, row) in rows {
        last_rowid = last_rowid.max(rowid);
        last_updated = last_updated.max(updated);
        let idx = tasks.len();
        index.insert(row.task_id.clone(), idx);
        tasks.push(row);
    }
    let changed = prev.is_none_or(|p| p.telemetry.delegated_tasks != tasks);
    Ok((
        changed,
        ScannedDelegatedTasks {
            tasks,
            index,
            last_rowid: last_rowid.max(max_rowid),
            last_updated: last_updated.max(max_updated),
        },
    ))
}

fn build_cached_workspace(
    dir: &Path,
    ws_name: String,
    stamp: FileStamp,
    heads: WorkspaceHeads,
    inv: ScannedInvocations,
    delegated: ScannedDelegatedTasks,
) -> CachedWorkspace {
    let colab_account_sha256 = heads.colab_account_sha256.or_else(|| {
        inv.calls.iter().rev().find_map(|c| {
            let is_colab = contains_ascii_ci(&c.transport_profile, "colab")
                || contains_ascii_ci(&c.provider_label, "colab");
            (is_colab && !c.account_sha256.is_empty()).then(|| c.account_sha256.clone())
        })
    });
    let telemetry = Arc::new(WorkspaceTelemetry {
        dir: dir.to_path_buf(),
        name: ws_name,
        works: heads.works,
        calls: inv.calls,
        delegated_tasks: delegated.tasks,
        openrouter_key_file: heads.openrouter_key_file,
        codex_route: heads.codex_route,
        colab_route: heads.colab_route,
        colab_account_sha256,
        is_local_llm_configured: heads.is_local_llm_configured,
        is_colab_cli_configured: heads.is_colab_cli_configured,
    });
    CachedWorkspace {
        stamp,
        version: 0,
        telemetry,
        actor_labels: heads.actor_labels,
        actor_models: heads.actor_models,
        actor_accounts: heads.actor_accounts,
        default_model: heads.default_model,
        last_invocation_rowid: inv.last_invocation_rowid,
        last_max_updated: inv.last_max_updated,
        in_flight_ids: inv.in_flight_ids,
        call_index: inv.call_index,
        last_delegated_rowid: delegated.last_rowid,
        last_delegated_updated: delegated.last_updated,
        delegated_index: delegated.index,
    }
}

fn scan_workspace_in_tx(
    conn: &Connection,
    dir: &Path,
    stamp: FileStamp,
    prev: Option<&mut CachedWorkspace>,
) -> Result<ScanOutcome, String> {
    let ws_name = {
        let leaf = dir.file_name().and_then(|s| s.to_str());
        match leaf {
            Some(name) if name.eq_ignore_ascii_case("state") => dir
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(name),
            Some(name) if !name.is_empty() => name,
            _ => "workspace",
        }
        .to_owned()
    };

    let heads = scan_workspace_heads(conn)?;
    let (delegated_changed, delegated) = scan_delegated_tasks_incremental(conn, prev.as_deref())?;

    // Attempt incremental WAL scan when cached workspace has monotonic mtime/length/rowid
    // and actor account bindings did not change.
    if let Some(prev) = prev {
        if let Some(expected_rows) = check_incremental_expected_rows(conn, stamp, &heads, prev)? {
            match scan_workspace_invocations_incremental(
                conn,
                dir,
                &ws_name,
                &heads,
                prev,
                expected_rows,
            )? {
                IncrementalScan::Unchanged => {
                    if !delegated_changed {
                        return Ok(ScanOutcome::Unchanged);
                    }
                    let inv = ScannedInvocations {
                        calls: prev.telemetry.calls.clone(),
                        call_index: std::mem::take(&mut prev.call_index),
                        in_flight_ids: std::mem::take(&mut prev.in_flight_ids),
                        last_invocation_rowid: prev.last_invocation_rowid,
                        last_max_updated: prev.last_max_updated,
                    };
                    return Ok(ScanOutcome::Updated(Box::new(build_cached_workspace(
                        dir, ws_name, stamp, heads, inv, delegated,
                    ))));
                }
                IncrementalScan::Updated(inv) => {
                    return Ok(ScanOutcome::Updated(Box::new(build_cached_workspace(
                        dir, ws_name, stamp, heads, inv, delegated,
                    ))));
                }
                IncrementalScan::FallbackToFull => {}
            }
        }
    }

    // Full scan (first load or fallback after DB compaction/reset/schema or account change).
    let inv = scan_workspace_invocations_full(conn, dir, &ws_name, &heads)?;
    Ok(ScanOutcome::Updated(Box::new(build_cached_workspace(
        dir, ws_name, stamp, heads, inv, delegated,
    ))))
}

// ───────────────────────────── Scopes, Filters & Metrics ─────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackerScope {
    Task { workspace: PathBuf, work_id: String },
    Workspace(PathBuf),
    Global,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeWindow {
    Today,
    Days7,
    Days30,
    AllTime,
}

impl TimeWindow {
    pub const ALL: [Self; 4] = [Self::Today, Self::Days7, Self::Days30, Self::AllTime];

    pub fn cutoff_unix(self, now: u64) -> u64 {
        match self {
            Self::Today => now - (now % 86_400),
            Self::Days7 => now.saturating_sub(7 * 86_400),
            Self::Days30 => now.saturating_sub(30 * 86_400),
            Self::AllTime => 0,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct MetricBucket {
    pub calls: u64,
    pub accepted: u64,
    pub rehearsals: u64,
    pub rejected: u64,
    pub provider_failed: u64,
    pub local_acp_pacing: u64,
    pub abandoned: u64,
    /// Crash-interrupted Lane C invocations (`state == "uncertain"`): dispatched before crash,
    /// remote provider tokens & cost unknown. Kept strictly separate from `abandoned`.
    pub uncertain_calls: u64,
    /// Calls whose cost provenance is `CostObservation::Unknown`.
    pub unreported_cost_calls: u64,
    /// Dispatched/completed/failed/uncertain calls whose provider did not report token counts.
    pub unreported_token_calls: u64,
    /// Calls with an explicit provider-reported `actual_cost_microusd` (`CostObservation::MeasuredUsd`).
    pub measured_cost_calls: u64,
    pub rate_limited_429: u64,
    pub colab_disconnects: u64,
    pub quota_hits: u64,
    pub in_flight: u64,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_reported_input_tokens: u64,
    pub cache_reported_calls: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub prompt_bytes: u64,
    pub request_bytes: u64,
    pub schema_bytes: u64,
    pub stream_bytes: u64,
    /// Provider-reported measured API charges (`actual_cost_microusd`), kept strictly separate from `estimated_billed_usd`.
    pub measured_billed_usd: f64,
    /// Estimated pay-per-token API charges where the provider reported tokens without `actual_cost_microusd`.
    pub estimated_billed_usd: f64,
    /// Total known API spend (`measured_billed_usd + estimated_billed_usd`); excludes `unreported_cost_calls`.
    pub actual_billed_usd: f64,
    pub market_equiv_usd: f64,
    pub uncached_equiv_usd: f64,
    /// Signed net cache savings: always satisfies `uncached_equiv_usd - market_equiv_usd == net_cache_savings_usd`.
    pub net_cache_savings_usd: f64,
    /// Gross dollar savings from cached prompt reads.
    pub gross_cache_read_savings_usd: f64,
    /// Dollar surcharge from cache writes above base input rate.
    pub cache_write_surcharge_usd: f64,
    pub wasted_rejected_tokens: u64,
    pub wasted_rejected_market_usd: f64,
    pub elapsed_ms_total: u64,
    pub latency_samples: u64,
}

impl MetricBucket {
    pub fn cache_hit_ratio(&self) -> Option<f64> {
        (self.cache_reported_calls > 0 && self.cache_reported_input_tokens > 0).then_some(
            (self.cached_input_tokens as f64 / self.cache_reported_input_tokens as f64)
                .clamp(0.0, 1.0),
        )
    }

    pub fn fresh_input_tokens(&self) -> u64 {
        let uncached = self.input_tokens.saturating_sub(self.cached_input_tokens);
        uncached.saturating_sub(self.cache_write_tokens.min(uncached))
    }

    pub fn direct_output_tokens(&self) -> u64 {
        self.output_tokens.saturating_sub(self.reasoning_tokens)
    }

    pub fn saved_vs_market_usd(&self) -> f64 {
        (self.market_equiv_usd - self.actual_billed_usd).max(0.0)
    }

    pub fn has_measured_spend(&self) -> bool {
        self.measured_billed_usd > 1e-9
    }

    pub fn has_estimated_spend(&self) -> bool {
        self.estimated_billed_usd > 1e-9
    }

    pub fn has_unknown_cost(&self) -> bool {
        self.unreported_cost_calls > 0
    }

    pub fn has_unknown_tokens(&self) -> bool {
        self.unreported_token_calls > 0
    }

    pub fn has_raw_bytes(&self) -> bool {
        self.prompt_bytes > 0
            || self.request_bytes > 0
            || self.schema_bytes > 0
            || self.stream_bytes > 0
    }

    pub fn billed_provenance_label(&self) -> &'static str {
        match (
            self.has_measured_spend(),
            self.has_estimated_spend(),
            self.has_unknown_cost(),
        ) {
            (true, true, true) => "Measured + Est. (+ unknown)",
            (true, true, false) => "Measured + Est. API",
            (true, false, true) => "Measured + unknown",
            (true, false, false) => "Measured API billed",
            (false, true, true) => "Est. + unknown",
            (false, true, false) => "Est. API billed",
            (false, false, true) => "Cost unknown",
            (false, false, false) => {
                if self.measured_cost_calls > 0 {
                    "Measured $0.00"
                } else {
                    "Charge unreported"
                }
            }
        }
    }

    pub fn avg_latency_ms(&self) -> Option<u64> {
        (self.latency_samples > 0).then_some(self.elapsed_ms_total / self.latency_samples)
    }

    fn accumulate(
        &mut self,
        c: &CallRecord,
        cost: CostObservation,
        breakdown: TokenCostBreakdown,
    ) {
        self.calls += 1;
        let mut is_in_flight = false;
        let mut is_abandoned = c.is_abandoned;
        let mut is_uncertain = c.is_uncertain;
        match c.state.as_str() {
            "accepted" | "completed" => self.accepted += 1,
            "probe_complete" => self.rehearsals += 1,
            "rejected" | "probe_invalid" | "unverified_response" => {
                self.rejected += 1;
                self.wasted_rejected_tokens =
                    self.wasted_rejected_tokens.saturating_add(c.total_tokens);
                self.wasted_rejected_market_usd += breakdown.market_equiv_usd;
            }
            "provider_failed" | "failed" => {
                if c.is_local_acp_pacing {
                    self.local_acp_pacing += 1;
                } else {
                    self.provider_failed += 1;
                }
            }
            "prepared" | "dispatched" | "responded" | "probe_prepared" | "probe_dispatched" => {
                self.in_flight += 1;
                is_in_flight = true;
            }
            "uncertain" => {
                self.uncertain_calls += 1;
                is_uncertain = true;
            }
            "abandoned_preparation"
            | "probe_canceled"
            | "canceled_response"
            | "interrupted" => {
                self.abandoned += 1;
                is_abandoned = true;
            }
            _ => {
                if c.is_uncertain {
                    self.uncertain_calls += 1;
                } else if c.is_abandoned {
                    self.abandoned += 1;
                } else if c.is_live {
                    self.in_flight += 1;
                    is_in_flight = true;
                }
            }
        }
        if cost.is_measured() {
            self.measured_cost_calls += 1;
        }
        if cost.is_unknown() {
            self.unreported_cost_calls += 1;
        }
        if !c.tokens_reported && c.state != "abandoned_preparation" {
            self.unreported_token_calls += 1;
        }
        if c.is_colab_disconnect {
            self.colab_disconnects += 1;
        } else if !c.is_local_acp_pacing {
            if c.is_rate_limit {
                self.rate_limited_429 += 1;
            }
            if c.is_quota_error {
                self.quota_hits += 1;
            }
        }
        self.input_tokens = self.input_tokens.saturating_add(c.input_tokens);
        self.cached_input_tokens = self
            .cached_input_tokens
            .saturating_add(c.cached_input_tokens);
        self.cache_write_tokens = self.cache_write_tokens.saturating_add(c.cache_write_tokens);
        if c.cache_reported {
            self.cache_reported_calls += 1;
            self.cache_reported_input_tokens = self
                .cache_reported_input_tokens
                .saturating_add(c.input_tokens);
        }
        self.output_tokens = self.output_tokens.saturating_add(c.output_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(c.reasoning_tokens);
        self.total_tokens = self.total_tokens.saturating_add(c.total_tokens);
        self.prompt_bytes = self.prompt_bytes.saturating_add(c.prompt_bytes);
        self.request_bytes = self.request_bytes.saturating_add(c.request_bytes);
        self.schema_bytes = self.schema_bytes.saturating_add(c.schema_bytes);
        self.stream_bytes = self.stream_bytes.saturating_add(c.stream_bytes);
        let measured_usd = cost.measured_usd();
        let estimated_usd = cost.estimated_usd();
        self.measured_billed_usd += measured_usd;
        self.estimated_billed_usd += estimated_usd;
        self.actual_billed_usd += measured_usd + estimated_usd;
        self.market_equiv_usd += breakdown.market_equiv_usd;
        self.uncached_equiv_usd += breakdown.uncached_equiv_usd;
        self.gross_cache_read_savings_usd += breakdown.gross_cache_read_savings_usd;
        self.cache_write_surcharge_usd += breakdown.cache_write_surcharge_usd;
        // Maintain exact aggregate identity: uncached_equiv_usd - market_equiv_usd == net_cache_savings_usd.
        self.net_cache_savings_usd = self.uncached_equiv_usd - self.market_equiv_usd;
        if !is_in_flight
            && !is_abandoned
            && !is_uncertain
            && !c.is_local_acp_pacing
            && c.elapsed_ms > 0
        {
            self.elapsed_ms_total = self.elapsed_ms_total.saturating_add(c.elapsed_ms);
            self.latency_samples += 1;
        }
    }
}

// ───────────────────────────── Attribution Rows & Flow Graph ─────────────────────────────

#[derive(Clone, Debug)]
pub struct AccountPurposeRow {
    pub workspace_dir: PathBuf,
    pub workspace_name: String,
    pub work_id: String,
    pub work_title: String,
    pub first_unix: u64,
    pub last_unix: u64,
    pub metrics: MetricBucket,
}

#[derive(Clone, Debug)]
pub struct AccountRow {
    pub account_key: String,
    pub account_sha256: String,
    pub display_name: String,
    pub short_hash: String,
    pub safe_key_label: Option<String>,
    pub provider_label: String,
    pub billing_mode: BillingMode,
    pub metrics: MetricBucket,
    pub first_used_unix: u64,
    pub last_used_unix: u64,
    pub quota_blocked_now: bool,
    pub last_error: Option<String>,
    pub models: Vec<String>,
    pub purposes: Vec<AccountPurposeRow>,
    /// Live-retrieved actual plan metadata (never fabricated or hardcoded).
    pub verified_plan_label: Option<String>,
    pub verified_monthly_usd: Option<f64>,
    pub verified_included_cu: Option<f64>,
    pub verified_remaining_cu: Option<f64>,
    pub verified_source: Option<String>,
    pub verified_at_unix: Option<u64>,
    pub verified_month_matches_usage: bool,
    pub plan_history: Vec<(String, String, Option<f64>)>,
    /// Distinct remote Google Colab hardware labels observed for this account (e.g. `"NVIDIA A100 High-RAM (80 GB VRAM)"`).
    pub colab_accelerators: Vec<String>,
    /// Estimated Google Colab Compute Units burned by this specific account in the active scope/window.
    pub colab_estimated_cu_burned: f64,
    /// Estimated USD cost for this account's Google Colab CU burn (`$0.00` on Colab Free).
    pub colab_estimated_cu_cost_usd: f64,
}

#[derive(Clone, Debug)]
pub struct DayBucket {
    pub day_start_unix: u64,
    pub day_label: String,
    pub first_unix: u64,
    pub last_unix: u64,
    pub calls: u64,
    pub tokens: u64,
    pub cached_tokens: u64,
    pub actual_usd: f64,
    pub unreported_cost_calls: u64,
    pub unreported_token_calls: u64,
    pub market_usd: f64,
    pub rate_limited: u64,
    pub colab_disconnects: u64,
    pub accounts: Vec<String>,
    pub primary_purpose: String,
    pub purposes_count: usize,
}

#[derive(Clone, Debug)]
pub struct FlowNode {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub billing_mode: Option<BillingMode>,
    pub tokens: u64,
    pub input_tokens: u64,
    pub cache_reported_input_tokens: u64,
    pub cached_tokens: u64,
    pub market_usd: f64,
    pub actual_usd: f64,
    pub unreported_cost_calls: u64,
    pub unreported_token_calls: u64,
    pub calls: u64,
    pub span_label: String,
    pub quota_blocked: bool,
    pub workspace_dir: Option<PathBuf>,
    pub work_id: Option<String>,
    pub actor_key: Option<String>,
    pub actor_label: Option<String>,
}

#[derive(Clone, Debug)]
pub struct FlowLink {
    pub from_idx: usize,
    pub to_idx: usize,
    pub tokens: u64,
    pub input_tokens: u64,
    pub cache_reported_input_tokens: u64,
    pub cached_tokens: u64,
    pub calls: u64,
    pub failed_calls: u64,
}

#[derive(Clone, Debug, Default)]
pub struct FlowGraph {
    pub accounts: Vec<FlowNode>,
    pub models: Vec<FlowNode>,
    pub purposes: Vec<FlowNode>,
    pub acct_to_model: Vec<FlowLink>,
    pub model_to_purpose: Vec<FlowLink>,
    /// Observed `(account_idx, model_idx, purpose_idx)` paths for exact hover attribution.
    pub triples: Vec<(usize, usize, usize)>,
}

#[derive(Clone, Debug)]
pub struct ProviderRow {
    pub provider_label: String,
    pub billing_mode: BillingMode,
    pub metrics: MetricBucket,
    pub last_status: Option<u16>,
    pub last_error: Option<String>,
    pub quota_blocked_now: bool,
    pub last_call_unix: u64,
}

#[derive(Clone, Debug)]
pub struct ModelRow {
    pub model: String,
    pub provider_label: String,
    pub billing_mode: BillingMode,
    pub rate: RateCard,
    pub rate_source: RateSource,
    pub matched_id: String,
    pub metrics: MetricBucket,
    pub first_unix: u64,
    pub last_unix: u64,
}

#[derive(Clone, Debug)]
pub struct TaskRow {
    pub workspace_dir: PathBuf,
    pub workspace_name: String,
    pub work_id: String,
    pub work_title: String,
    pub open: bool,
    pub metrics: MetricBucket,
    pub first_call_unix: u64,
    pub last_call_unix: u64,
    pub accounts_used: Vec<String>,
    pub quota_blocked_now: bool,
    pub delegated_tasks: u64,
    pub delegated_tasks_active: u64,
}

#[derive(Clone, Debug)]
pub struct PersonaRow {
    pub workspace_name: String,
    pub actor: String,
    pub actor_label: String,
    pub primary_model: String,
    pub account_display: String,
    pub account_key: String,
    pub first_unix: u64,
    pub last_unix: u64,
    pub metrics: MetricBucket,
}

#[derive(Clone, Debug)]
pub struct WorkspaceRow {
    pub dir: PathBuf,
    pub name: String,
    pub work_count: usize,
    pub metrics: MetricBucket,
    pub first_call_unix: u64,
    pub last_call_unix: u64,
    pub accounts_used: Vec<String>,
    pub quota_blocked_now: bool,
    pub delegated_tasks: u64,
}

#[derive(Clone, Debug)]
pub struct SeriesPoint {
    pub start_unix: u64,
    pub axis_label: String,
    pub span_label: String,
    pub input_fresh: u64,
    pub input_cached: u64,
    pub output_tokens: u64,
    pub cache_ratio: Option<f32>,
    pub actual_usd: f64,
    pub unreported_cost_calls: u64,
    pub unreported_token_calls: u64,
    pub market_usd: f64,
    pub calls: u64,
    pub rate_limited: u64,
    pub colab_disconnects: u64,
    pub accounts_summary: String,
    pub purposes_summary: String,
}

/// Precomputed call latency & decode throughput distributions for the Observatory histogram instrument.
#[derive(Clone, Debug, Default)]
pub struct LatencyHistogram {
    pub sample_count: usize,
    pub p50_ms: u64,
    pub p90_ms: u64,
    pub p99_ms: u64,
    pub max_ms: u64,
    /// `(lo_ms, hi_ms, count, is_outlier_above_p90)`
    pub bins: Vec<(u64, u64, u32, bool)>,
    pub decode_sample_count: usize,
    pub decode_p50_tok_s: Option<f64>,
    pub decode_p90_tok_s: Option<f64>,
    /// `(lo_tok_s, hi_tok_s, count)`
    pub decode_bins: Vec<(f64, f64, u32)>,
}

#[derive(Clone, Debug)]
pub struct QuotaAlert {
    pub account_display: String,
    pub model: String,
    pub models_count: usize,
    pub work_title: String,
    pub http_status: u16,
    pub is_openrouter: bool,
    pub is_daily_free_limit: bool,
    pub is_quota_exhausted: bool,
    pub is_colab_disconnect: bool,
    pub is_circuit_breaker: bool,
    pub is_cooldown: bool,
    pub active_now: bool,
    pub total_hits: u64,
    pub message: String,
    pub last_seen_unix: u64,
    pub rate_limit: Option<RateLimitDiagnostic>,
}

#[derive(Clone, Debug)]
pub struct SubscriptionRoiRow {
    pub account_display: String,
    pub plan_label: String,
    pub monthly_usd: f64,
    pub market_equiv_usd: f64,
    pub value_multiplier: Option<f64>,
}

/// Summary of an enrolled subscription surface persisted in machine-wide `fabric.sqlite`.
#[derive(Clone, Debug)]
pub struct EnrolledSubscriptionSummary {
    pub surface: ai_personas::fabric::PoolSurfaceKind,
    pub surface_slug: String,
    pub vendor: String,
    pub label: String,
    pub account_hint: String,
    pub plan_slug: Option<String>,
    /// Strictly declared/verified monthly list price from `fabric.sqlite` (`None` when unverified).
    pub monthly_list_usd: Option<f64>,
    pub included_units: Option<f64>,
    pub default_model: Option<String>,
    pub enabled: bool,
}

/// Consolidated live Fabric safety, Browser ACP budget, routing strategy, and enrolled
/// subscription pool snapshot loaded on `fabric.sqlite` stamp or bridge generation change.
#[derive(Clone, Debug, Default)]
pub struct FabricSafetySyncSnapshot {
    pub surfaces: Vec<ai_personas::fabric::SurfaceSafetySnapshot>,
    pub browser_bridge: Option<ai_personas::neural::mcp_gateway::BrowserBridgeStatus>,
    pub browser_budget: Option<ai_personas::fabric::BrowserBudgetSnapshot>,
    pub routing_strategy: Option<String>,
    pub browser_plan_tier: Option<String>,
    pub browser_budget_preset: Option<String>,
    pub enrolled_subscriptions: Vec<EnrolledSubscriptionSummary>,
}

/// Aggregate multi-plan subscription portfolio summary (sums strictly verified/declared prices).
#[derive(Clone, Debug, Default)]
pub struct SubscriptionPortfolioSummary {
    pub active_subscription_surfaces: usize,
    pub verified_monthly_usd: f64,
    pub portfolio_market_equiv_usd: f64,
    pub portfolio_value_multiplier: Option<f64>,
}

#[derive(Clone, Debug, Default)]
pub struct LocalModelUsage {
    pub model: String,
    pub calls: u64,
    pub total_tokens: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub cache_reported_input_tokens: u64,
    pub cache_reported_calls: u64,
    pub output_tokens: u64,
    pub elapsed_ms_total: u64,
    pub avg_measured_decode_tok_s: Option<f64>,
    pub effective_output_tok_s: Option<f64>,
    pub hypothetical_api_usd: f64,
}

impl LocalModelUsage {
    pub fn cache_hit_ratio(&self) -> Option<f64> {
        (self.cache_reported_calls > 0 && self.cache_reported_input_tokens > 0).then_some(
            (self.cached_tokens as f64 / self.cache_reported_input_tokens as f64).clamp(0.0, 1.0),
        )
    }
}

#[derive(Clone, Debug, Default)]
pub struct LocalUsageSummary {
    pub calls: u64,
    pub total_tokens: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub cache_reported_input_tokens: u64,
    pub cache_reported_calls: u64,
    pub output_tokens: u64,
    pub elapsed_ms_total: u64,
    pub avg_measured_decode_tok_s: Option<f64>,
    pub effective_output_tok_s: Option<f64>,
    pub active_hours: f64,
    pub billed_hours: f64,
    pub actual_power_usd: f64,
    pub hypothetical_api_usd: f64,
    pub net_cache_savings_usd: f64,
    pub savings_vs_api_usd: f64,
    pub effective_usd_per_m_tokens: Option<f64>,
    pub models: Vec<LocalModelUsage>,
}

impl LocalUsageSummary {
    pub fn cache_hit_ratio(&self) -> Option<f64> {
        (self.cache_reported_calls > 0 && self.cache_reported_input_tokens > 0).then_some(
            (self.cached_tokens as f64 / self.cache_reported_input_tokens as f64).clamp(0.0, 1.0),
        )
    }
}

/// Lightweight hint populated by all-time Workspace/Global rollups so `paint_topbar_pill`
/// can distinguish local-only traffic (and local-configured 0-call workspaces) without
/// changing `TopBarSummary`'s external API.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TopBarLocalHint {
    pub calls: u64,
    pub total_tokens: u64,
    pub local_only: bool,
    pub local_configured_empty: bool,
    pub local_power_usd: f64,
    pub local_tok_s: Option<f64>,
}

static TOPBAR_LOCAL_HINTS: OnceLock<Mutex<(Option<TopBarLocalHint>, Option<TopBarLocalHint>)>> =
    OnceLock::new();

fn record_topbar_local_hint(global: bool, hint: TopBarLocalHint) {
    let lock = TOPBAR_LOCAL_HINTS.get_or_init(|| Mutex::new((None, None)));
    if let Ok(mut guard) = lock.lock() {
        if global {
            guard.0 = Some(hint);
        } else {
            guard.1 = Some(hint);
        }
    }
}

pub(crate) fn topbar_local_hint(
    global: bool,
    calls: u64,
    total_tokens: u64,
) -> Option<TopBarLocalHint> {
    let lock = TOPBAR_LOCAL_HINTS.get()?;
    let guard = lock.lock().ok()?;
    let slot = if global { guard.0 } else { guard.1 }?;
    (slot.calls == calls && slot.total_tokens == total_tokens).then_some(slot)
}

/// Companion hint populated by all-time Workspace/Global rollups so `paint_topbar_pill`
/// can distinguish Google Colab CLI workspaces without breaking `TopBarSummary`'s API.
#[derive(Clone, Debug, Default)]
pub(crate) struct TopBarColabHint {
    pub calls: u64,
    pub total_tokens: u64,
    pub colab_only: bool,
    pub colab_configured_empty: bool,
    pub accelerator_label: Option<String>,
    pub live_balance_cu: Option<f64>,
    pub live_consumption_rate_hourly: Option<f64>,
    pub colab_tok_s: Option<f64>,
}

static TOPBAR_COLAB_HINTS: OnceLock<Mutex<(Option<TopBarColabHint>, Option<TopBarColabHint>)>> =
    OnceLock::new();

fn record_topbar_colab_hint(global: bool, hint: TopBarColabHint) {
    let lock = TOPBAR_COLAB_HINTS.get_or_init(|| Mutex::new((None, None)));
    if let Ok(mut guard) = lock.lock() {
        if global {
            guard.0 = Some(hint);
        } else {
            guard.1 = Some(hint);
        }
    }
}

pub(crate) fn topbar_colab_hint(
    global: bool,
    calls: u64,
    total_tokens: u64,
) -> Option<TopBarColabHint> {
    let lock = TOPBAR_COLAB_HINTS.get()?;
    let guard = lock.lock().ok()?;
    let slot = if global {
        guard.0.as_ref()
    } else {
        guard.1.as_ref()
    }?;
    (slot.calls == calls && slot.total_tokens == total_tokens).then(|| slot.clone())
}

#[derive(Clone, Debug)]
pub struct EnrichedCall {
    pub raw: Arc<CallRecord>,
    pub account_display: String,
    pub billing_mode: BillingMode,
    pub cost_observation: CostObservation,
    pub actual_usd: f64,
    pub market_equiv_usd: f64,
    pub net_cache_savings_usd: f64,
    pub gross_cache_read_savings_usd: f64,
    pub cache_write_surcharge_usd: f64,
    pub rate_source: RateSource,
}

#[derive(Clone, Debug)]
pub struct OpenRouterFreeQuotaStatus {
    pub requests_today_utc: u64,
    pub daily_cap: u64,
    pub daily_limit_hit_today: bool,
    pub key_quota: Option<OpenRouterKeyQuota>,
    pub all_key_quotas: Vec<OpenRouterKeyQuota>,
}

#[derive(Clone, Debug)]
pub struct TrackerRollup {
    pub scope: TrackerScope,
    pub total: MetricBucket,
    pub first_call_unix: u64,
    pub last_call_unix: u64,
    pub active_runtime_hours: f64,
    pub by_billing: BTreeMap<BillingMode, MetricBucket>,
    pub accounts: Vec<AccountRow>,
    pub daily: Vec<DayBucket>,
    pub flow: FlowGraph,
    pub flow_by_persona: FlowGraph,
    pub providers: Vec<ProviderRow>,
    pub models: Vec<ModelRow>,
    pub tasks: Vec<TaskRow>,
    pub personas: Vec<PersonaRow>,
    pub workspaces: Vec<WorkspaceRow>,
    pub series: Vec<SeriesPoint>,
    pub latency_hist: LatencyHistogram,
    pub quota_alerts: Vec<QuotaAlert>,
    pub openrouter_free: Option<OpenRouterFreeQuotaStatus>,
    pub subscription_roi: Vec<SubscriptionRoiRow>,
    pub cloud_summary: CloudUsageSummary,
    pub colab_summary: ColabUsageSummary,
    pub local_summary: LocalUsageSummary,
    pub recent_calls: Vec<EnrichedCall>,
    pub delegated_tasks_total: u64,
    pub delegated_tasks_active: u64,
    /// Map of canonical surface slug -> `(total_delegated_tasks, active_delegated_tasks)` in scope.
    pub delegated_by_surface: BTreeMap<String, (u64, u64)>,
    pub fabric_surfaces: Vec<ai_personas::fabric::SurfaceSafetySnapshot>,
    pub fabric_routing_strategy: Option<String>,
    pub browser_plan_tier: Option<String>,
    pub browser_budget_preset: Option<String>,
    pub browser_budget: Option<ai_personas::fabric::BrowserBudgetSnapshot>,
    pub enrolled_subscriptions: Vec<EnrolledSubscriptionSummary>,
    pub subscription_portfolio: SubscriptionPortfolioSummary,
}

fn provider_kind_for_call(c: &CallRecord) -> Option<&'static str> {
    let p = c.transport_profile.to_ascii_lowercase();
    let lbl = c.provider_label.to_ascii_lowercase();
    if p.contains("colab") || lbl.contains("colab") {
        Some("google_colab")
    } else if p.contains("chatgpt") || p.contains("siwc") || p.contains("oauth") || lbl.contains("chatgpt") {
        Some("chatgpt_oauth")
    } else if p.contains("openrouter") || lbl.contains("openrouter") {
        Some("openrouter")
    } else {
        None
    }
}

fn match_openrouter_quota<'a>(
    account_sha256: &str,
    quotas: &'a [OpenRouterKeyQuota],
) -> Option<&'a OpenRouterKeyQuota> {
    if account_sha256.is_empty() {
        return None;
    }
    quotas
        .iter()
        .find(|q| q.matched_account_hashes.iter().any(|h| h == account_sha256))
}

#[derive(Clone, Debug, Default)]
struct ColabSessionHint {
    email: Option<String>,
    session_label: Option<String>,
}

/// Read non-secret metadata (`name`, `accelerator`, optional `email`) from
/// `colab-sessions.json` with `(len, mtime)` memoization so repeated rollups do
/// zero disk I/O and never access or store session auth tokens.
type ColabSessionCache = Mutex<Option<(u64, u64, Option<ColabSessionHint>)>>;

fn load_colab_session_hint() -> Option<ColabSessionHint> {
    static CACHE: OnceLock<ColabSessionCache> = OnceLock::new();
    let path = state_base()?.join("ai-personas/colab-cli/colab-sessions.json");
    let (len, mtime) = file_meta_stamp(&path);
    if len == 0 && mtime == 0 {
        return None;
    }
    let lock = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = lock.lock() {
        if let Some((prev_len, prev_mtime, ref cached)) = *guard {
            if prev_len == len && prev_mtime == mtime {
                return cached.clone();
            }
        }
    }
    let parsed = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|val| {
            let map = val.as_object()?;
            let mut email: Option<String> = None;
            let mut session_label: Option<String> = None;
            for (key, entry) in map {
                let Some(obj) = entry.as_object() else {
                    continue;
                };
                if email.is_none() {
                    email = obj
                        .get("email")
                        .or_else(|| obj.get("account_email"))
                        .or_else(|| obj.get("account"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned);
                }
                if session_label.is_none() {
                    let name = obj
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(key.as_str());
                    let accel = obj
                        .get("accelerator")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    session_label = Some(match accel {
                        Some(a) => format!("{name} · {a}"),
                        None => name.to_owned(),
                    });
                }
                if email.is_some() && session_label.is_some() {
                    break;
                }
            }
            (email.is_some() || session_label.is_some()).then_some(ColabSessionHint {
                email,
                session_label,
            })
        });
    if let Ok(mut guard) = lock.lock() {
        *guard = Some((len, mtime, parsed.clone()));
    }
    parsed
}

fn resolve_colab_email(
    account_sha256: &str,
    plan_store: &AccountPlanStore,
    colab_live: Option<&ColabLiveSnapshot>,
    colab_session_hint: Option<&ColabSessionHint>,
) -> Option<String> {
    let live_email = colab_live
        .filter(|s| {
            s.connected
                || account_sha256.is_empty()
                || s.account_hashes.is_empty()
                || s.account_hashes.iter().any(|h| h == account_sha256)
        })
        .and_then(|s| s.email.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    if live_email.is_some() {
        return live_email;
    }

    plan_store
        .latest_for_account(account_sha256, "google_colab")
        .and_then(|s| s.account_identity.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            plan_store
                .latest
                .values()
                .filter(|s| {
                    s.provider_kind == "google_colab"
                        && s.account_identity
                            .as_deref()
                            .is_some_and(|id| !id.trim().is_empty())
                })
                .max_by_key(|s| s.retrieved_unix)
                .and_then(|s| s.account_identity.as_deref())
                .map(str::trim)
                .map(ToOwned::to_owned)
        })
        .or_else(|| {
            plan_store
                .monthly
                .values()
                .filter(|s| {
                    s.provider_kind == "google_colab"
                        && s.account_identity
                            .as_deref()
                            .is_some_and(|id| !id.trim().is_empty())
                })
                .max_by_key(|s| s.retrieved_unix)
                .and_then(|s| s.account_identity.as_deref())
                .map(str::trim)
                .map(ToOwned::to_owned)
        })
        .or_else(|| colab_session_hint.and_then(|h| h.email.clone()))
}

fn resolve_account_display(
    c: &CallRecord,
    config: &EconomicsConfig,
    plan_store: &AccountPlanStore,
    openrouter_quotas: &[OpenRouterKeyQuota],
    colab_live: Option<&ColabLiveSnapshot>,
    colab_session_hint: Option<&ColabSessionHint>,
) -> (String, Option<String>) {
    let pkind = provider_kind_for_call(c);
    let matched_or_label = (pkind == Some("openrouter"))
        .then(|| {
            match_openrouter_quota(&c.account_sha256, openrouter_quotas)
                .and_then(|q| q.label.clone())
                .or_else(|| {
                    plan_store
                        .latest_for_account(&c.account_sha256, "openrouter")
                        .and_then(|s| s.account_identity.clone())
                })
        })
        .flatten();

    let matched_chatgpt_email = (pkind == Some("chatgpt_oauth"))
        .then(|| {
            plan_store
                .latest_for_account(&c.account_sha256, "chatgpt_oauth")
                .and_then(|s| s.account_identity.clone())
        })
        .flatten();

    let matched_colab_email = (pkind == Some("google_colab"))
        .then(|| {
            resolve_colab_email(
                &c.account_sha256,
                plan_store,
                colab_live,
                colab_session_hint,
            )
        })
        .flatten();
    let matched_colab_session = (pkind == Some("google_colab") && matched_colab_email.is_none())
        .then(|| {
            c.colab_runtime
                .as_ref()
                .and_then(|rt| rt.session_name.clone())
                .or_else(|| colab_session_hint.and_then(|h| h.session_label.clone()))
        })
        .flatten();

    if let Some(nick) = config
        .account_nicknames
        .get(&c.account_key)
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return (
            nick.to_owned(),
            matched_or_label
                .or(matched_chatgpt_email)
                .or(matched_colab_email)
                .or(matched_colab_session)
                .or_else(|| c.local_endpoint.clone()),
        );
    }
    if let Some(lbl) = &matched_or_label {
        return (format!("OpenRouter ({lbl})"), Some(lbl.clone()));
    }
    if let Some(email) = &matched_chatgpt_email {
        return (format!("ChatGPT ({email})"), Some(email.clone()));
    }
    if let Some(email) = &matched_colab_email {
        return (format!("Google Colab ({email})"), Some(email.clone()));
    }
    if let Some(sess) = &matched_colab_session {
        return (format!("Google Colab ({sess})"), Some(sess.clone()));
    }
    if let Some(ep) = &c.local_endpoint {
        return (format!("{} ({ep})", c.provider_label), Some(ep.clone()));
    }
    (
        format!("{} · #{}", c.provider_label, c.account_short),
        None,
    )
}

fn estimate_local_inference_hours(calls: &[&CallRecord]) -> f64 {
    let mut intervals: Vec<(u64, u64)> = calls
        .iter()
        .filter(|c| c.counts_for_inference_timing() && c.elapsed_ms > 0)
        .map(|c| {
            let start_ms = c.created_unix.saturating_mul(1000);
            let end_ms = start_ms.saturating_add(c.elapsed_ms);
            (start_ms, end_ms)
        })
        .collect();
    if intervals.is_empty() {
        return 0.0;
    }
    intervals.sort_by_key(|&(s, _)| s);
    let mut total_ms: u64 = 0;
    let mut cur_s = intervals[0].0;
    let mut cur_e = intervals[0].1;
    for &(s, e) in &intervals[1..] {
        if s <= cur_e {
            cur_e = cur_e.max(e);
        } else {
            total_ms = total_ms.saturating_add(cur_e.saturating_sub(cur_s));
            cur_s = s;
            cur_e = e;
        }
    }
    total_ms = total_ms.saturating_add(cur_e.saturating_sub(cur_s));
    (total_ms as f64) / 3_600_000.0
}

fn estimate_active_hours(calls: &[&CallRecord]) -> f64 {
    let mut intervals: Vec<(u64, u64)> = calls
        .iter()
        .filter(|c| c.counts_for_inference_timing() && c.created_unix > 0)
        .map(|c| {
            let start = c.created_unix;
            let dur_s = (c.elapsed_ms / 1000).max(1);
            let end = c.updated_unix.max(start + dur_s);
            (start, end)
        })
        .collect();
    if intervals.is_empty() {
        return 0.0;
    }
    intervals.sort_by_key(|&(s, _)| s);
    let mut total_secs: u64 = 0;
    let mut cur_s = intervals[0].0;
    let mut cur_e = intervals[0].1;
    const MAX_GAP_SECS: u64 = 600;
    for &(s, e) in &intervals[1..] {
        if s <= cur_e.saturating_add(MAX_GAP_SECS) {
            cur_e = cur_e.max(e);
        } else {
            total_secs = total_secs.saturating_add(cur_e.saturating_sub(cur_s).max(1));
            cur_s = s;
            cur_e = e;
        }
    }
    total_secs = total_secs.saturating_add(cur_e.saturating_sub(cur_s).max(1));
    (total_secs as f64) / 3600.0
}

struct PrecomputedCall<'a> {
    call: &'a Arc<CallRecord>,
    billing: BillingMode,
    rate_idx: usize,
    breakdown: TokenCostBreakdown,
    cost_observation: CostObservation,
    effective_actual: f64,
    acct_idx: usize,
}

type BillingCache<'a> = HashMap<(&'a str, &'a str, &'a str, bool), BillingMode>;
#[derive(Default)]
struct FlowLinkAcc {
    tokens: u64,
    input_tokens: u64,
    cache_reported_input_tokens: u64,
    cached_tokens: u64,
    calls: u64,
    failed_calls: u64,
}
type FlowAcctModelMap = BTreeMap<(String, (String, String)), FlowLinkAcc>;
type FlowModelPurposeMap = BTreeMap<((String, String), (PathBuf, String)), FlowLinkAcc>;
type FlowTripleSet = BTreeSet<(String, (String, String), (PathBuf, String))>;
type FlowModelPersonaMap = BTreeMap<((String, String), (String, String)), FlowLinkAcc>;
type FlowPersonaTripleSet = BTreeSet<(String, (String, String), (String, String))>;
type QuotaTrailEntry<'a> = (u64, u64, BTreeSet<String>, Option<(&'a CallRecord, String)>);
type QuotaTrailMap<'a> = BTreeMap<(String, bool), QuotaTrailEntry<'a>>;

struct PersonaAcc {
    row: PersonaRow,
    /// `(model, account_key) -> (total_tokens, calls, account_display)`
    routes: BTreeMap<(String, String), (u64, u64, String)>,
}

struct RollupContext<'a> {
    all_workspaces: &'a [Arc<WorkspaceTelemetry>],
    scope: &'a TrackerScope,
    window: TimeWindow,
    filter_account: Option<&'a str>,
    filter_day_utc: Option<u64>,
    catalog: &'a PricingCatalogCache,
    config: &'a EconomicsConfig,
    plan_store: &'a AccountPlanStore,
    openrouter_quotas: &'a [OpenRouterKeyQuota],
    colab_live: Option<&'a ColabLiveSnapshot>,
    colab_session_hint: Option<ColabSessionHint>,
    now: u64,
}

struct AcctAcc {
    account_sha256: String,
    row: AccountRow,
    models: BTreeSet<String>,
    colab_accelerators: BTreeSet<String>,
    purposes: BTreeMap<(PathBuf, String), AccountPurposeRow>,
}

struct DimensionAggregates {
    total: MetricBucket,
    by_billing: BTreeMap<BillingMode, MetricBucket>,
    accounts: Vec<AccountRow>,
    providers: Vec<ProviderRow>,
    models: Vec<ModelRow>,
    tasks: Vec<TaskRow>,
    personas: Vec<PersonaRow>,
    workspaces: Vec<WorkspaceRow>,
    flow: FlowGraph,
    flow_by_persona: FlowGraph,
    quota_alerts: Vec<QuotaAlert>,
    enriched_calls: Vec<EnrichedCall>,
    delegated_tasks_total: u64,
    delegated_tasks_active: u64,
    delegated_by_surface: BTreeMap<String, (u64, u64)>,
}

#[allow(clippy::too_many_arguments)]
pub fn compute_rollup(
    all_workspaces: &[Arc<WorkspaceTelemetry>],
    scope: &TrackerScope,
    window: TimeWindow,
    filter_account: Option<&str>,
    filter_day_utc: Option<u64>,
    catalog: &PricingCatalogCache,
    config: &EconomicsConfig,
    plan_store: &AccountPlanStore,
    openrouter_quotas: &[OpenRouterKeyQuota],
    colab_live: Option<&ColabLiveSnapshot>,
) -> TrackerRollup {
    let now = now_unix();
    let colab_session_hint = load_colab_session_hint();
    let ctx = RollupContext {
        all_workspaces,
        scope,
        window,
        filter_account,
        filter_day_utc,
        catalog,
        config,
        plan_store,
        openrouter_quotas,
        colab_live,
        colab_session_hint,
        now,
    };
    let cutoff = ctx.window.cutoff_unix(ctx.now);
    let today_utc_start = ctx.now - (ctx.now % 86_400);

    let mut billing_cache: BillingCache<'_> = HashMap::new();
    let (or_free_today, or_daily_hit_today, saw_openrouter) =
        scan_openrouter_free_today(&ctx, today_utc_start, &mut billing_cache);
    let (scope_calls, scope_or_hashes, work_open_map) = collect_scope_calls(&ctx, cutoff);
    let openrouter_free = build_openrouter_free_status(
        saw_openrouter,
        or_free_today,
        or_daily_hit_today,
        &scope_or_hashes,
        ctx.openrouter_quotas,
    );

    let (precomputed, rate_list, acct_list) =
        precompute_scope_calls(&ctx, &scope_calls, &mut billing_cache);

    // Build daily buckets across scope_calls (so user can click any day to filter/unfilter!).
    let daily = aggregate_daily_series(&precomputed, &acct_list);

    // Apply optional day filter.
    let matched = filter_precomputed_by_day(precomputed, ctx.filter_day_utc);

    let mut dims = aggregate_accounts_and_dimensions(
        &ctx,
        &matched,
        &rate_list,
        &acct_list,
        &work_open_map,
    );

    // Strictly ACTUAL deployed Cloud GPU usage & per-account credit burn (ZERO leakage from OAuth/Free/Colab APIs!)
    let cloud_summary = allocate_cloud_credits(&ctx.config.cloud_hosting, &dims.enriched_calls);

    // Strictly ACTUAL Google Colab CLI usage & live CU balance (ONLY `BillingMode::ColabCompute` calls!)
    let colab_summary = compute_actual_colab_usage(
        &ctx.config.colab_hosting,
        &dims.enriched_calls,
        ctx.all_workspaces,
        ctx.scope,
        ctx.filter_account,
        ctx.filter_day_utc,
        ctx.plan_store,
        ctx.colab_live,
        ctx.colab_session_hint.as_ref(),
    );
    populate_per_account_colab_cu(
        &mut dims.accounts,
        &dims.enriched_calls,
        ctx.all_workspaces,
        &ctx.config.colab_hosting,
        &colab_summary,
        ctx.colab_live,
    );

    // Strictly ACTUAL Local Hardware usage (ONLY `BillingMode::LocalSelfHosted` calls — ZERO leakage!)
    let local_summary = aggregate_local_hosting(&ctx.config.local_hosting, &dims.enriched_calls);

    finalize_rollup_totals(
        &ctx,
        &matched,
        daily,
        openrouter_free,
        dims,
        cloud_summary,
        colab_summary,
        local_summary,
    )
}

/// Lightweight closed-console rollup computing ONLY the aggregates required by
/// `TopBarSummary`, Colab CU normalization, Fabric safety alerts, and top-bar hints.
/// Skips daily buckets, Sankey flow graphs, time series, latency histograms,
/// breakdown tables, cloud credits, subscription ROI, and non-Colab `recent_calls`.
#[allow(clippy::too_many_arguments)]
pub fn compute_summary_rollup(
    all_workspaces: &[Arc<WorkspaceTelemetry>],
    scope: &TrackerScope,
    catalog: &PricingCatalogCache,
    config: &EconomicsConfig,
    plan_store: &AccountPlanStore,
    openrouter_quotas: &[OpenRouterKeyQuota],
    colab_live: Option<&ColabLiveSnapshot>,
) -> TrackerRollup {
    let now = now_unix();
    let colab_session_hint = load_colab_session_hint();
    let ctx = RollupContext {
        all_workspaces,
        scope,
        window: TimeWindow::AllTime,
        filter_account: None,
        filter_day_utc: None,
        catalog,
        config,
        plan_store,
        openrouter_quotas,
        colab_live,
        colab_session_hint,
        now,
    };
    let today_utc_start = ctx.now - (ctx.now % 86_400);

    let mut billing_cache: BillingCache<'_> = HashMap::new();
    let (or_free_today, or_daily_hit_today, saw_openrouter) =
        scan_openrouter_free_today(&ctx, today_utc_start, &mut billing_cache);
    let (scope_calls, scope_or_hashes, _work_open_map) = collect_scope_calls(&ctx, 0);
    let openrouter_free = build_openrouter_free_status(
        saw_openrouter,
        or_free_today,
        or_daily_hit_today,
        &scope_or_hashes,
        ctx.openrouter_quotas,
    );

    let (precomputed, rate_list, acct_list) =
        precompute_scope_calls(&ctx, &scope_calls, &mut billing_cache);

    let mut total = MetricBucket::default();
    let mut by_billing: BTreeMap<BillingMode, MetricBucket> = BTreeMap::new();
    let mut account_map: BTreeMap<String, AcctAcc> = BTreeMap::new();
    let mut trail_state: QuotaTrailMap<'_> = BTreeMap::new();
    let mut colab_enriched: Vec<EnrichedCall> = Vec::new();
    let mut local_enriched: Vec<EnrichedCall> = Vec::new();
    let mut normalized_unk_tokens = 0_u64;
    let mut normalized_unk_cost = 0_u64;

    for pc in &precomputed {
        let c: &CallRecord = pc.call.as_ref();
        let resolved = &rate_list[pc.rate_idx];
        let (acct_display, safe_key_lbl) = &acct_list[pc.acct_idx];
        let c_end = c.updated_unix.max(c.created_unix);

        total.accumulate(c, pc.cost_observation, pc.breakdown);
        by_billing
            .entry(pc.billing)
            .or_default()
            .accumulate(c, pc.cost_observation, pc.breakdown);

        let completed_for_usage = !c.is_live
            && !c.is_abandoned
            && !c.is_uncertain
            && matches!(
                c.state.as_str(),
                "accepted"
                    | "completed"
                    | "probe_complete"
                    | "rejected"
                    | "probe_invalid"
                    | "unverified_response"
            );
        if completed_for_usage {
            if !c.tokens_reported {
                normalized_unk_tokens += 1;
            }
            if pc.cost_observation.is_unknown() && matches!(pc.billing, BillingMode::PayPerToken) {
                normalized_unk_cost += 1;
            }
        }

        let quota_recent = is_quota_failure_recent(c, ctx.now, ctx.colab_live);
        accumulate_account_row(
            &mut account_map,
            pc,
            acct_display,
            safe_key_lbl.as_deref(),
            c_end,
            quota_recent,
        );
        update_quota_trail(&mut trail_state, c, acct_display);

        if matches!(
            pc.billing,
            BillingMode::ColabCompute | BillingMode::LocalSelfHosted
        ) {
            let ec = EnrichedCall {
                raw: Arc::clone(pc.call),
                account_display: acct_display.clone(),
                billing_mode: pc.billing,
                cost_observation: pc.cost_observation,
                actual_usd: pc.effective_actual,
                market_equiv_usd: pc.breakdown.market_equiv_usd,
                net_cache_savings_usd: pc.breakdown.net_cache_savings_usd,
                gross_cache_read_savings_usd: pc.breakdown.gross_cache_read_savings_usd,
                cache_write_surcharge_usd: pc.breakdown.cache_write_surcharge_usd,
                rate_source: resolved.source,
            };
            if pc.billing == BillingMode::ColabCompute {
                colab_enriched.push(ec);
            } else {
                local_enriched.push(ec);
            }
        }
    }

    total.unreported_token_calls = normalized_unk_tokens;
    total.unreported_cost_calls = normalized_unk_cost;

    let mut accounts = finalize_account_rows(account_map, &ctx);
    let quota_alerts = build_quota_alerts(trail_state, ctx.now, ctx.colab_live);

    let colab_summary = compute_actual_colab_usage(
        &ctx.config.colab_hosting,
        &colab_enriched,
        ctx.all_workspaces,
        ctx.scope,
        ctx.filter_account,
        ctx.filter_day_utc,
        ctx.plan_store,
        ctx.colab_live,
        ctx.colab_session_hint.as_ref(),
    );
    populate_per_account_colab_cu(
        &mut accounts,
        &colab_enriched,
        ctx.all_workspaces,
        &ctx.config.colab_hosting,
        &colab_summary,
        ctx.colab_live,
    );
    let local_summary = aggregate_local_hosting(&ctx.config.local_hosting, &local_enriched);
    record_topbar_hints_if_applicable(&ctx, &total, &local_summary, &colab_summary);
    colab_enriched.reverse();

    TrackerRollup {
        scope: ctx.scope.clone(),
        total,
        first_call_unix: 0,
        last_call_unix: 0,
        active_runtime_hours: 0.0,
        by_billing,
        accounts,
        daily: Vec::new(),
        flow: FlowGraph::default(),
        flow_by_persona: FlowGraph::default(),
        providers: Vec::new(),
        models: Vec::new(),
        tasks: Vec::new(),
        personas: Vec::new(),
        workspaces: Vec::new(),
        series: Vec::new(),
        latency_hist: LatencyHistogram::default(),
        quota_alerts,
        openrouter_free,
        subscription_roi: Vec::new(),
        cloud_summary: CloudUsageSummary::default(),
        colab_summary,
        local_summary,
        recent_calls: colab_enriched,
        delegated_tasks_total: 0,
        delegated_tasks_active: 0,
        delegated_by_surface: BTreeMap::new(),
        fabric_surfaces: Vec::new(),
        fabric_routing_strategy: None,
        browser_plan_tier: None,
        browser_budget_preset: None,
        browser_budget: None,
        enrolled_subscriptions: Vec::new(),
        subscription_portfolio: SubscriptionPortfolioSummary::default(),
    }
}

/// Count global OpenRouter free-tier requests today UTC regardless of scope.
fn scan_openrouter_free_today<'a>(
    ctx: &RollupContext<'a>,
    today_utc_start: u64,
    billing_cache: &mut BillingCache<'a>,
) -> (u64, bool, bool) {
    let mut or_free_today: u64 = 0;
    let mut or_daily_hit_today = false;
    let mut saw_openrouter = !ctx.openrouter_quotas.is_empty();
    for ws in ctx.all_workspaces {
        for c in &ws.calls {
            if c.transport_profile.contains("openrouter") {
                saw_openrouter = true;
                let has_pos_cost = c.actual_cost_microusd.is_some_and(|m| m > 0);
                let billing = *billing_cache
                    .entry((
                        c.transport_profile.as_str(),
                        c.provider_label.as_str(),
                        c.model.as_str(),
                        has_pos_cost,
                    ))
                    .or_insert_with(|| {
                        infer_billing_mode_for_call(
                            &c.transport_profile,
                            &c.provider_label,
                            &c.model,
                            c.actual_cost_microusd,
                            ctx.catalog,
                            ctx.config,
                        )
                    });
                if billing == BillingMode::FreeApi && c.created_unix >= today_utc_start {
                    if c.is_daily_free_limit {
                        or_daily_hit_today = true;
                    } else if c.state != "provider_failed" {
                        or_free_today += 1;
                    }
                }
            }
        }
    }
    (or_free_today, or_daily_hit_today, saw_openrouter)
}

type ScopeCallsResult<'a> = (
    Vec<&'a Arc<CallRecord>>,
    BTreeSet<String>,
    HashMap<(PathBuf, String), bool>,
);

/// Collect scope-matched calls (before day filter so the daily strip stays visible for selection).
fn collect_scope_calls<'a>(ctx: &RollupContext<'a>, cutoff: u64) -> ScopeCallsResult<'a> {
    let mut scope_calls: Vec<&'a Arc<CallRecord>> = Vec::new();
    let mut scope_or_hashes: BTreeSet<String> = BTreeSet::new();
    let mut work_open_map: HashMap<(PathBuf, String), bool> = HashMap::new();
    for ws in ctx.all_workspaces {
        let ws_matches = match ctx.scope {
            TrackerScope::Global => true,
            TrackerScope::Workspace(p) => &ws.dir == p,
            TrackerScope::Task { workspace, .. } => &ws.dir == workspace,
        };
        if !ws_matches {
            continue;
        }
        for (wid, meta) in &ws.works {
            work_open_map.insert((ws.dir.clone(), wid.clone()), meta.open);
        }
        for c in &ws.calls {
            if c.created_unix < cutoff {
                continue;
            }
            if let TrackerScope::Task { work_id, .. } = ctx.scope {
                if &c.work_id != work_id {
                    continue;
                }
            }
            if let Some(fa) = ctx.filter_account {
                if c.account_key != fa {
                    continue;
                }
            }
            if provider_kind_for_call(c) == Some("openrouter") && !c.account_sha256.is_empty() {
                scope_or_hashes.insert(c.account_sha256.clone());
            }
            scope_calls.push(c);
        }
    }
    scope_calls.sort_by_key(|c| (c.created_unix, c.updated_unix));
    (scope_calls, scope_or_hashes, work_open_map)
}

fn build_openrouter_free_status(
    saw_openrouter: bool,
    or_free_today: u64,
    or_daily_hit_today: bool,
    scope_or_hashes: &BTreeSet<String>,
    openrouter_quotas: &[OpenRouterKeyQuota],
) -> Option<OpenRouterFreeQuotaStatus> {
    let matched_or_quota: Option<&OpenRouterKeyQuota> = scope_or_hashes
        .iter()
        .find_map(|h| match_openrouter_quota(h, openrouter_quotas))
        .or_else(|| openrouter_quotas.iter().find(|q| q.is_free_tier))
        .or_else(|| openrouter_quotas.first());

    saw_openrouter.then(|| {
        let cap = matched_or_quota
            .and_then(|q| q.free_daily_cap)
            .unwrap_or(50);
        OpenRouterFreeQuotaStatus {
            requests_today_utc: or_free_today,
            daily_cap: cap,
            daily_limit_hit_today: or_daily_hit_today,
            key_quota: matched_or_quota.cloned(),
            all_key_quotas: openrouter_quotas.to_vec(),
        }
    })
}

type PrecomputedScope<'a> = (
    Vec<PrecomputedCall<'a>>,
    Vec<ResolvedRate>,
    Vec<(String, Option<String>)>,
);

type AcctDisplayKey<'a> = (
    &'a str,
    &'a str,
    &'a str,
    &'a str,
    &'a str,
    Option<&'a str>,
    Option<&'a str>,
);

/// Resolve billing mode, market rate, token cost, and account display ONCE per call
/// (with per-model and per-account memoization) and share between daily buckets & rollup.
fn precompute_scope_calls<'a>(
    ctx: &RollupContext<'a>,
    scope_calls: &[&'a Arc<CallRecord>],
    billing_cache: &mut BillingCache<'a>,
) -> PrecomputedScope<'a> {
    let mut rate_list: Vec<ResolvedRate> = Vec::new();
    let mut rate_map: HashMap<&'a str, usize> = HashMap::new();
    let mut acct_list: Vec<(String, Option<String>)> = Vec::new();
    let mut acct_map: HashMap<AcctDisplayKey<'a>, usize> = HashMap::new();
    let mut precomputed: Vec<PrecomputedCall<'a>> = Vec::with_capacity(scope_calls.len());

    for &c in scope_calls {
        let has_pos_cost = c.actual_cost_microusd.is_some_and(|m| m > 0);
        let billing = *billing_cache
            .entry((
                c.transport_profile.as_str(),
                c.provider_label.as_str(),
                c.model.as_str(),
                has_pos_cost,
            ))
            .or_insert_with(|| {
                infer_billing_mode_for_call(
                    &c.transport_profile,
                    &c.provider_label,
                    &c.model,
                    c.actual_cost_microusd,
                    ctx.catalog,
                    ctx.config,
                )
            });
        let rate_idx = *rate_map.entry(c.model.as_str()).or_insert_with(|| {
            let idx = rate_list.len();
            rate_list.push(resolve_market_rate(&c.model, ctx.catalog, ctx.config));
            idx
        });
        let cache_write_5m = c.cache_write_tokens.saturating_sub(c.cache_write_1h_tokens);
        let breakdown = compute_token_cost_tiered(
            c.input_tokens,
            c.cached_input_tokens,
            cache_write_5m,
            c.cache_write_1h_tokens,
            c.output_tokens,
            &rate_list[rate_idx].rate,
        );
        let cost_observation = if let Some(micro) = c.actual_cost_microusd {
            CostObservation::MeasuredUsd(micro as f64 / 1_000_000.0)
        } else if c.is_uncertain {
            CostObservation::Unknown {
                reason: "Dispatched before crash — remote provider tokens & cost unknown",
            }
        } else if c.is_live {
            CostObservation::Unknown {
                reason: "In-flight call — provider cost not yet reported",
            }
        } else if c.is_abandoned {
            CostObservation::Unknown {
                reason: "Abandoned or canceled — provider charge unreported",
            }
        } else if !c.tokens_reported {
            CostObservation::Unknown {
                reason: "Provider did not report cost or token usage",
            }
        } else {
            match billing {
                BillingMode::FreeApi
                | BillingMode::SubscriptionOAuth
                | BillingMode::CloudSelfHosted => CostObservation::PlanIncluded,
                BillingMode::ColabCompute => CostObservation::ComputeUnits,
                BillingMode::LocalSelfHosted => CostObservation::LocalPowerOnly,
                BillingMode::PayPerToken => CostObservation::EstimatedCatalogUsd {
                    usd: breakdown.market_equiv_usd,
                    source: rate_list[rate_idx].source.label(),
                },
            }
        };
        let effective_actual = cost_observation.measured_usd() + cost_observation.estimated_usd();
        let acct_idx = *acct_map
            .entry((
                c.account_key.as_str(),
                c.account_sha256.as_str(),
                c.transport_profile.as_str(),
                c.provider_label.as_str(),
                c.account_short.as_str(),
                c.local_endpoint.as_deref(),
                c.colab_runtime
                    .as_ref()
                    .and_then(|rt| rt.session_name.as_deref()),
            ))
            .or_insert_with(|| {
                let idx = acct_list.len();
                acct_list.push(resolve_account_display(
                    c,
                    ctx.config,
                    ctx.plan_store,
                    ctx.openrouter_quotas,
                    ctx.colab_live,
                    ctx.colab_session_hint.as_ref(),
                ));
                idx
            });
        precomputed.push(PrecomputedCall {
            call: c,
            billing,
            rate_idx,
            breakdown,
            cost_observation,
            effective_actual,
            acct_idx,
        });
    }

    (precomputed, rate_list, acct_list)
}

fn filter_precomputed_by_day<'a>(
    precomputed: Vec<PrecomputedCall<'a>>,
    filter_day_utc: Option<u64>,
) -> Vec<PrecomputedCall<'a>> {
    match filter_day_utc {
        Some(day_start) => {
            let day_end = day_start.saturating_add(86_400);
            precomputed
                .into_iter()
                .filter(|pc| pc.call.created_unix >= day_start && pc.call.created_unix < day_end)
                .collect()
        }
        None => precomputed,
    }
}

/// Maximum age for a trailing unresolved HTTP 429 / Colab 502 error to still be
/// treated as an active lockout/cooldown rather than a historical incident.
const RATE_LIMIT_ACTIVE_WINDOW_SECS: u64 = 30 * 60;
const COLAB_DISCONNECT_ACTIVE_WINDOW_SECS: u64 = 30 * 60;
const QUOTA_EXHAUSTED_ACTIVE_WINDOW_SECS: u64 = 24 * 3600;

fn is_quota_failure_recent(
    c: &CallRecord,
    now: u64,
    colab_live: Option<&ColabLiveSnapshot>,
) -> bool {
    if c.is_local_acp_pacing {
        return false;
    }
    let last_ts = c.updated_unix.max(c.created_unix);
    if last_ts == 0 || now == 0 {
        return false;
    }
    let age = now.saturating_sub(last_ts);
    let is_dc = c.is_colab_disconnect && c.http_status != Some(429);
    if is_dc {
        return age <= COLAB_DISCONNECT_ACTIVE_WINDOW_SECS;
    }
    if c.is_daily_free_limit {
        // Daily UTC free caps reset at 00:00 UTC.
        return utc_ymd(last_ts) == utc_ymd(now);
    }
    if c.is_quota_error {
        let is_colab = provider_kind_for_call(c) == Some("google_colab");
        if is_colab
            && colab_live.is_some_and(|s| {
                s.connected
                    && s.balance_compute_units
                        .is_some_and(|b| b.is_finite() && b > 0.5)
            })
        {
            return false;
        }
        return age <= QUOTA_EXHAUSTED_ACTIVE_WINDOW_SECS;
    }
    let retry_window = c
        .rate_limit
        .as_ref()
        .and_then(|rl| rl.retry_after.as_deref())
        .and_then(|s| s.trim().trim_end_matches('s').parse::<u64>().ok())
        .unwrap_or(0)
        .min(24 * 3600);
    age <= RATE_LIMIT_ACTIVE_WINDOW_SECS.max(retry_window)
}

fn accumulate_account_row(
    account_map: &mut BTreeMap<String, AcctAcc>,
    pc: &PrecomputedCall<'_>,
    acct_display: &str,
    safe_key_lbl: Option<&str>,
    c_end: u64,
    quota_recent: bool,
) {
    let c = pc.call.as_ref();
    let billing = pc.billing;
    let acct_entry = account_map
        .entry(c.account_key.clone())
        .or_insert_with(|| AcctAcc {
            account_sha256: c.account_sha256.clone(),
            row: AccountRow {
                account_key: c.account_key.clone(),
                account_sha256: c.account_sha256.clone(),
                display_name: acct_display.to_owned(),
                short_hash: c.account_short.clone(),
                safe_key_label: safe_key_lbl.map(ToOwned::to_owned),
                provider_label: c.provider_label.clone(),
                billing_mode: billing,
                metrics: MetricBucket::default(),
                first_used_unix: c.created_unix,
                last_used_unix: c_end,
                quota_blocked_now: false,
                last_error: None,
                models: Vec::new(),
                purposes: Vec::new(),
                verified_plan_label: None,
                verified_monthly_usd: None,
                verified_included_cu: None,
                verified_remaining_cu: None,
                verified_source: None,
                verified_at_unix: None,
                verified_month_matches_usage: false,
                plan_history: Vec::new(),
                colab_accelerators: Vec::new(),
                colab_estimated_cu_burned: 0.0,
                colab_estimated_cu_cost_usd: 0.0,
            },
            models: BTreeSet::new(),
            colab_accelerators: BTreeSet::new(),
            purposes: BTreeMap::new(),
        });
    acct_entry
        .row
        .metrics
        .accumulate(c, pc.cost_observation, pc.breakdown);
    acct_entry.models.insert(c.model.clone());
    if let Some(rt) = &c.colab_runtime {
        let preset = colab_preset_for(&rt.accelerator, rt.high_mem);
        let kind = RemoteAcceleratorKind::from_variant_and_name(&rt.variant, &rt.accelerator);
        let code = preset.map(|p| p.code).unwrap_or(rt.accelerator.as_str());
        let mem = rt.memory_gb.or_else(|| preset.map(|p| p.memory_gb));
        acct_entry
            .colab_accelerators
            .insert(format_remote_accelerator(kind, code, rt.high_mem, mem));
    }
    if c.created_unix > 0 && c.created_unix < acct_entry.row.first_used_unix {
        acct_entry.row.first_used_unix = c.created_unix;
    }
    if c_end >= acct_entry.row.last_used_unix {
        acct_entry.row.last_used_unix = c_end;
        acct_entry.row.billing_mode = billing;
        if matches!(c.state.as_str(), "provider_failed" | "failed") {
            if !c.is_local_acp_pacing {
                acct_entry.row.quota_blocked_now =
                    (c.is_quota_error || c.is_rate_limit) && !c.is_colab_disconnect && quota_recent;
                acct_entry.row.last_error = c.error_message.clone();
            }
        } else if matches!(
            c.state.as_str(),
            "accepted" | "completed" | "probe_complete" | "rejected"
        ) {
            acct_entry.row.quota_blocked_now = false;
            acct_entry.row.last_error = None;
        }
    }
    let ap = acct_entry
        .purposes
        .entry((c.workspace_dir.clone(), c.work_id.clone()))
        .or_insert_with(|| AccountPurposeRow {
            workspace_dir: c.workspace_dir.clone(),
            workspace_name: c.workspace_name.clone(),
            work_id: c.work_id.clone(),
            work_title: c.work_title.clone(),
            first_unix: c.created_unix,
            last_unix: c_end,
            metrics: MetricBucket::default(),
        });
    ap.first_unix = ap.first_unix.min(c.created_unix);
    ap.last_unix = ap.last_unix.max(c_end);
    ap.metrics
        .accumulate(c, pc.cost_observation, pc.breakdown);
}

fn accumulate_flow_links(
    flow_acct_model: &mut FlowAcctModelMap,
    flow_model_purpose: &mut FlowModelPurposeMap,
    flow_triples: &mut FlowTripleSet,
    flow_model_persona: &mut FlowModelPersonaMap,
    flow_persona_triples: &mut FlowPersonaTripleSet,
    c: &CallRecord,
) {
    let mkey = (c.model.clone(), c.provider_label.clone());
    let tkey = (c.workspace_dir.clone(), c.work_id.clone());
    let pkey = (c.workspace_name.clone(), c.actor.clone());
    let is_failed =
        matches!(c.state.as_str(), "provider_failed" | "failed") && !c.is_local_acp_pacing;

    let am = flow_acct_model
        .entry((c.account_key.clone(), mkey.clone()))
        .or_default();
    am.tokens = am.tokens.saturating_add(c.total_tokens);
    am.input_tokens = am.input_tokens.saturating_add(c.input_tokens);
    if c.cache_reported {
        am.cache_reported_input_tokens =
            am.cache_reported_input_tokens.saturating_add(c.input_tokens);
    }
    am.cached_tokens = am.cached_tokens.saturating_add(c.cached_input_tokens);
    am.calls = am.calls.saturating_add(1);
    if is_failed {
        am.failed_calls = am.failed_calls.saturating_add(1);
    }

    let mp = flow_model_purpose
        .entry((mkey.clone(), tkey.clone()))
        .or_default();
    mp.tokens = mp.tokens.saturating_add(c.total_tokens);
    mp.input_tokens = mp.input_tokens.saturating_add(c.input_tokens);
    if c.cache_reported {
        mp.cache_reported_input_tokens =
            mp.cache_reported_input_tokens.saturating_add(c.input_tokens);
    }
    mp.cached_tokens = mp.cached_tokens.saturating_add(c.cached_input_tokens);
    mp.calls = mp.calls.saturating_add(1);
    if is_failed {
        mp.failed_calls = mp.failed_calls.saturating_add(1);
    }

    let mper = flow_model_persona
        .entry((mkey.clone(), pkey.clone()))
        .or_default();
    mper.tokens = mper.tokens.saturating_add(c.total_tokens);
    mper.input_tokens = mper.input_tokens.saturating_add(c.input_tokens);
    if c.cache_reported {
        mper.cache_reported_input_tokens =
            mper.cache_reported_input_tokens.saturating_add(c.input_tokens);
    }
    mper.cached_tokens = mper.cached_tokens.saturating_add(c.cached_input_tokens);
    mper.calls = mper.calls.saturating_add(1);
    if is_failed {
        mper.failed_calls = mper.failed_calls.saturating_add(1);
    }

    flow_triples.insert((c.account_key.clone(), mkey.clone(), tkey));
    flow_persona_triples.insert((c.account_key.clone(), mkey, pkey));
}

fn accumulate_provider_row(
    provider_map: &mut BTreeMap<String, ProviderRow>,
    pc: &PrecomputedCall<'_>,
    c_end: u64,
    quota_recent: bool,
) {
    let c = pc.call.as_ref();
    let billing = pc.billing;
    let prow = provider_map
        .entry(c.provider_label.clone())
        .or_insert_with(|| ProviderRow {
            provider_label: c.provider_label.clone(),
            billing_mode: billing,
            metrics: MetricBucket::default(),
            last_status: None,
            last_error: None,
            quota_blocked_now: false,
            last_call_unix: 0,
        });
    prow.metrics
        .accumulate(c, pc.cost_observation, pc.breakdown);
    if c_end >= prow.last_call_unix {
        prow.last_call_unix = c_end;
        prow.billing_mode = billing;
        if c.http_status.is_some() && !c.is_local_acp_pacing {
            prow.last_status = c.http_status;
        }
        if matches!(c.state.as_str(), "provider_failed" | "failed") {
            if !c.is_local_acp_pacing {
                prow.last_error = c.error_message.clone();
                prow.quota_blocked_now =
                    (c.is_quota_error || c.is_rate_limit) && !c.is_colab_disconnect && quota_recent;
            }
        } else if matches!(
            c.state.as_str(),
            "accepted" | "completed" | "probe_complete" | "rejected"
        ) {
            prow.quota_blocked_now = false;
            prow.last_error = None;
        }
    }
}

fn accumulate_model_row(
    model_map: &mut BTreeMap<(String, String), ModelRow>,
    pc: &PrecomputedCall<'_>,
    resolved: &ResolvedRate,
    c_end: u64,
) {
    let c = pc.call.as_ref();
    let mrow = model_map
        .entry((c.model.clone(), c.provider_label.clone()))
        .or_insert_with(|| ModelRow {
            model: c.model.clone(),
            provider_label: c.provider_label.clone(),
            billing_mode: pc.billing,
            rate: resolved.rate.clone(),
            rate_source: resolved.source,
            matched_id: resolved.matched_id.clone(),
            metrics: MetricBucket::default(),
            first_unix: c.created_unix,
            last_unix: c_end,
        });
    mrow.first_unix = mrow.first_unix.min(c.created_unix);
    mrow.last_unix = mrow.last_unix.max(c_end);
    mrow.metrics
        .accumulate(c, pc.cost_observation, pc.breakdown);
}

fn accumulate_task_row(
    task_map: &mut BTreeMap<(PathBuf, String), TaskRow>,
    task_acct_sets: &mut HashMap<(PathBuf, String), BTreeSet<String>>,
    work_open_map: &HashMap<(PathBuf, String), bool>,
    pc: &PrecomputedCall<'_>,
    acct_display: &str,
    c_end: u64,
    quota_recent: bool,
) {
    let c = pc.call.as_ref();
    let tkey = (c.workspace_dir.clone(), c.work_id.clone());
    let is_open = *work_open_map.get(&tkey).unwrap_or(&true);
    task_acct_sets
        .entry(tkey.clone())
        .or_default()
        .insert(acct_display.to_owned());
    let trow = task_map.entry(tkey).or_insert_with(|| TaskRow {
        workspace_dir: c.workspace_dir.clone(),
        workspace_name: c.workspace_name.clone(),
        work_id: c.work_id.clone(),
        work_title: c.work_title.clone(),
        open: is_open,
        metrics: MetricBucket::default(),
        first_call_unix: c.created_unix,
        last_call_unix: c_end,
        accounts_used: Vec::new(),
        quota_blocked_now: false,
        delegated_tasks: 0,
        delegated_tasks_active: 0,
    });
    trow.first_call_unix = trow.first_call_unix.min(c.created_unix);
    trow.metrics
        .accumulate(c, pc.cost_observation, pc.breakdown);
    if c_end >= trow.last_call_unix {
        trow.last_call_unix = c_end;
        if matches!(c.state.as_str(), "provider_failed" | "failed") {
            if !c.is_local_acp_pacing {
                trow.quota_blocked_now =
                    (c.is_quota_error || c.is_rate_limit) && !c.is_colab_disconnect && quota_recent;
            }
        } else if matches!(c.state.as_str(), "accepted" | "completed" | "probe_complete") {
            trow.quota_blocked_now = false;
        }
    }
}

fn accumulate_persona_row(
    persona_map: &mut BTreeMap<(String, String), PersonaAcc>,
    pc: &PrecomputedCall<'_>,
    acct_display: &str,
    c_end: u64,
) {
    let c = pc.call.as_ref();
    let pkey = (c.workspace_name.clone(), c.actor.clone());
    let acc = persona_map.entry(pkey).or_insert_with(|| PersonaAcc {
        row: PersonaRow {
            workspace_name: c.workspace_name.clone(),
            actor: c.actor.clone(),
            actor_label: c.actor_label.clone(),
            primary_model: c.model.clone(),
            account_display: acct_display.to_owned(),
            account_key: c.account_key.clone(),
            first_unix: c.created_unix,
            last_unix: c_end,
            metrics: MetricBucket::default(),
        },
        routes: BTreeMap::new(),
    });
    let route = acc
        .routes
        .entry((c.model.clone(), c.account_key.clone()))
        .or_insert_with(|| (0, 0, acct_display.to_owned()));
    route.0 = route.0.saturating_add(c.total_tokens);
    route.1 = route.1.saturating_add(1);
    route.2 = acct_display.to_owned();
    acc.row.first_unix = acc.row.first_unix.min(c.created_unix);
    acc.row.last_unix = acc.row.last_unix.max(c_end);
    acc.row
        .metrics
        .accumulate(c, pc.cost_observation, pc.breakdown);
}

fn accumulate_workspace_row(
    ws_map: &mut BTreeMap<PathBuf, WorkspaceRow>,
    ws_acct_sets: &mut HashMap<PathBuf, BTreeSet<String>>,
    all_workspaces: &[Arc<WorkspaceTelemetry>],
    pc: &PrecomputedCall<'_>,
    acct_display: &str,
    c_end: u64,
    quota_recent: bool,
) {
    let c = pc.call.as_ref();
    ws_acct_sets
        .entry(c.workspace_dir.clone())
        .or_default()
        .insert(acct_display.to_owned());
    let wrow = ws_map
        .entry(c.workspace_dir.clone())
        .or_insert_with(|| WorkspaceRow {
            dir: c.workspace_dir.clone(),
            name: c.workspace_name.clone(),
            work_count: all_workspaces
                .iter()
                .find(|w| w.dir == c.workspace_dir)
                .map(|w| w.works.len())
                .unwrap_or(1),
            metrics: MetricBucket::default(),
            first_call_unix: c.created_unix,
            last_call_unix: c_end,
            accounts_used: Vec::new(),
            quota_blocked_now: false,
            delegated_tasks: 0,
        });
    if wrow.first_call_unix == 0 || c.created_unix < wrow.first_call_unix {
        wrow.first_call_unix = c.created_unix;
    }
    wrow.metrics
        .accumulate(c, pc.cost_observation, pc.breakdown);
    if c_end >= wrow.last_call_unix {
        wrow.last_call_unix = c_end;
        if matches!(c.state.as_str(), "provider_failed" | "failed") {
            if !c.is_local_acp_pacing {
                wrow.quota_blocked_now =
                    (c.is_quota_error || c.is_rate_limit) && !c.is_colab_disconnect && quota_recent;
            }
        } else if matches!(c.state.as_str(), "accepted" | "completed" | "probe_complete") {
            wrow.quota_blocked_now = false;
        }
    }
}

fn update_quota_trail<'a>(
    trail_state: &mut QuotaTrailMap<'a>,
    c: &'a CallRecord,
    acct_display: &str,
) {
    if c.is_local_acp_pacing {
        return;
    }
    if matches!(c.state.as_str(), "provider_failed" | "failed") {
        let is_dc = c.is_colab_disconnect;
        if is_dc || c.is_quota_error || c.is_rate_limit {
            let entry = trail_state
                .entry((c.account_key.clone(), is_dc))
                .or_insert_with(|| (0, 0, BTreeSet::new(), None));
            entry.0 += 1;
            entry.1 += 1;
            entry.2.insert(c.model.clone());
            entry.3 = Some((c, acct_display.to_owned()));
        }
    } else if matches!(c.state.as_str(), "accepted" | "completed" | "probe_complete") {
        if let Some(entry) = trail_state.get_mut(&(c.account_key.clone(), false)) {
            entry.0 = 0;
        }
        if let Some(entry) = trail_state.get_mut(&(c.account_key.clone(), true)) {
            entry.0 = 0;
        }
    }
}

/// Finalize AccountRows and attach live-retrieved verified plan snapshots (never hardcoded!).
fn finalize_account_rows(
    account_map: BTreeMap<String, AcctAcc>,
    ctx: &RollupContext<'_>,
) -> Vec<AccountRow> {
    let plan_store = ctx.plan_store;
    let config = ctx.config;
    let colab_live = ctx.colab_live;
    let now = ctx.now;
    let mut accounts: Vec<AccountRow> = account_map
        .into_values()
        .map(|mut acc| {
            acc.row.models = acc.models.into_iter().collect();
            acc.row.colab_accelerators = acc.colab_accelerators.into_iter().collect();
            let mut ps: Vec<AccountPurposeRow> = acc.purposes.into_values().collect();
            ps.sort_by_key(|a| std::cmp::Reverse(a.metrics.total_tokens));
            acc.row.purposes = ps;

            let pkind = if acc.row.billing_mode == BillingMode::ColabCompute
                || contains_ascii_ci(&acc.row.provider_label, "colab")
            {
                Some("google_colab")
            } else if acc.row.billing_mode == BillingMode::SubscriptionOAuth
                || contains_ascii_ci(&acc.row.provider_label, "chatgpt")
            {
                Some("chatgpt_oauth")
            } else if contains_ascii_ci(&acc.row.provider_label, "openrouter") {
                Some("openrouter")
            } else {
                None
            };
            if let Some(pk) = pkind {
                let usage_month = if acc.row.last_used_unix > 0 {
                    utc_billing_month(acc.row.last_used_unix)
                } else {
                    utc_billing_month(now)
                };
                let month_snap = plan_store
                    .for_account_month(&acc.account_sha256, pk, &usage_month)
                    .or_else(|| {
                        (pk == "google_colab")
                            .then(|| {
                                plan_store
                                    .monthly
                                    .values()
                                    .filter(|s| {
                                        s.provider_kind == "google_colab"
                                            && s.billing_month == usage_month
                                    })
                                    .max_by_key(|s| s.retrieved_unix)
                            })
                            .flatten()
                    });
                let latest_snap = plan_store
                    .latest_for_account(&acc.account_sha256, pk)
                    .or_else(|| {
                        (pk == "google_colab")
                            .then(|| {
                                plan_store
                                    .latest
                                    .values()
                                    .filter(|s| s.provider_kind == "google_colab")
                                    .max_by_key(|s| s.retrieved_unix)
                            })
                            .flatten()
                    });
                if let Some(snap) = month_snap {
                    acc.row.verified_plan_label = Some(snap.plan_label.clone());
                    acc.row.verified_monthly_usd = snap.list_monthly_usd;
                    acc.row.verified_included_cu = snap.included_monthly_cu;
                    acc.row.verified_remaining_cu =
                        snap.remaining_cu.or(snap.payg_remaining_cu);
                    acc.row.verified_source = Some(snap.source.clone());
                    acc.row.verified_at_unix = Some(snap.retrieved_unix);
                    acc.row.verified_month_matches_usage = true;
                } else if let Some(snap) = latest_snap {
                    acc.row.verified_plan_label = Some(snap.plan_label.clone());
                    acc.row.verified_monthly_usd = snap.list_monthly_usd;
                    acc.row.verified_included_cu = snap.included_monthly_cu;
                    acc.row.verified_remaining_cu =
                        snap.remaining_cu.or(snap.payg_remaining_cu);
                    acc.row.verified_source = Some(snap.source.clone());
                    acc.row.verified_at_unix = Some(snap.retrieved_unix);
                    acc.row.verified_month_matches_usage = false;
                }
                let hist = plan_store.history_for_account(&acc.account_sha256, pk);
                acc.row.plan_history = hist
                    .into_iter()
                    .map(|s| {
                        (
                            s.billing_month.clone(),
                            s.plan_label.clone(),
                            s.list_monthly_usd,
                        )
                    })
                    .collect();
                if pk == "google_colab" {
                    let colab_cfg = &config.colab_hosting;
                    if colab_cfg.has_explicit_plan() {
                        let (cfg_label, cfg_monthly, cfg_included_cu) =
                            colab_cfg.effective_plan_details();
                        acc.row.verified_plan_label = Some(cfg_label);
                        acc.row.verified_monthly_usd = cfg_monthly;
                        acc.row.verified_included_cu = cfg_included_cu;
                        acc.row.verified_month_matches_usage = true;
                    } else {
                        // Reverting to "Auto / Live" must immediately clear any plan price / CU tier
                        // (including stale entries written by older versions to `plan_store`).
                        if acc.row.verified_plan_label.is_some() {
                            acc.row.verified_plan_label = Some("Google Colab CLI".to_owned());
                        }
                        acc.row.verified_monthly_usd = None;
                        acc.row.verified_included_cu = None;
                    }
                    if let Some(live) = colab_live.filter(|s| s.connected) {
                        if acc.row.verified_plan_label.is_none() {
                            acc.row.verified_plan_label = Some("Google Colab CLI".to_owned());
                        }
                        if acc.row.verified_source.is_none() {
                            acc.row.verified_source =
                                Some("Google Colab CLI (whoami + usage)".to_owned());
                        }
                        if acc.row.verified_at_unix.is_none() {
                            acc.row.verified_at_unix = Some(live.retrieved_unix);
                        }
                        if live.balance_compute_units.is_some() {
                            acc.row.verified_remaining_cu = live.balance_compute_units;
                        }
                    } else if colab_live.is_some_and(|s| !s.connected) {
                        acc.row.verified_remaining_cu = None;
                    }
                }
            }
            acc.row
        })
        .collect();
    accounts.sort_by_key(|a| std::cmp::Reverse(a.metrics.total_tokens));
    accounts
}

/// Build quota & Colab disconnect alerts (grouped per account and alert kind so
/// Colab 502 disconnects are never conflated with true HTTP 429 / quota lockouts,
/// and stale historical 429s never permanently alarm as `active_now`).
fn build_quota_alerts(
    trail_state: QuotaTrailMap<'_>,
    now: u64,
    colab_live: Option<&ColabLiveSnapshot>,
) -> Vec<QuotaAlert> {
    let mut quota_alerts: Vec<QuotaAlert> = Vec::new();
    for ((_acct, is_dc_trail), (consec, total_hits, models_hit, maybe_call)) in trail_state {
        if let Some((c, acct_display)) = maybe_call {
            let is_colab = provider_kind_for_call(c) == Some("google_colab");
            let is_colab_disconnect =
                is_dc_trail || (c.is_colab_disconnect && c.http_status != Some(429));
            let active_now = consec > 0 && is_quota_failure_recent(c, now, colab_live);
            let msg = c.error_message.clone().unwrap_or_else(|| {
                if c.is_daily_free_limit {
                    "Daily free-model request quota reached (HTTP 429)".to_owned()
                } else if is_colab && c.is_quota_error {
                    "Google Colab Compute Units or accelerator quota exhausted".to_owned()
                } else if is_colab_disconnect || is_colab {
                    "Google Colab runtime session or bridge disconnected".to_owned()
                } else if c.is_quota_error {
                    "Provider quota or credit balance exhausted".to_owned()
                } else {
                    format!(
                        "Provider rate limit encountered (HTTP {})",
                        c.http_status.unwrap_or(429)
                    )
                }
            });
            let is_openrouter = provider_kind_for_call(c) == Some("openrouter")
                || contains_ascii_ci(&acct_display, "openrouter");
            quota_alerts.push(QuotaAlert {
                account_display: acct_display,
                model: c.model.clone(),
                models_count: models_hit.len().max(1),
                work_title: c.work_title.clone(),
                http_status: if is_colab_disconnect || is_colab {
                    c.http_status.unwrap_or(0)
                } else {
                    c.http_status.unwrap_or(429)
                },
                is_openrouter,
                is_daily_free_limit: !is_colab_disconnect && c.is_daily_free_limit,
                is_quota_exhausted: !is_colab_disconnect && c.is_quota_error,
                is_colab_disconnect,
                is_circuit_breaker: false,
                is_cooldown: false,
                active_now,
                total_hits: total_hits.max(consec).max(1),
                message: msg,
                last_seen_unix: c.updated_unix.max(c.created_unix),
                rate_limit: (!is_colab_disconnect).then(|| c.rate_limit.clone()).flatten(),
            });
        }
    }
    quota_alerts.sort_by(|a, b| {
        b.active_now
            .cmp(&a.active_now)
            .then_with(|| a.is_colab_disconnect.cmp(&b.is_colab_disconnect))
            .then_with(|| b.last_seen_unix.cmp(&a.last_seen_unix))
    });
    quota_alerts
}

fn aggregate_accounts_and_dimensions(
    ctx: &RollupContext<'_>,
    matched: &[PrecomputedCall<'_>],
    rate_list: &[ResolvedRate],
    acct_list: &[(String, Option<String>)],
    work_open_map: &HashMap<(PathBuf, String), bool>,
) -> DimensionAggregates {
    let mut total = MetricBucket::default();
    let mut by_billing: BTreeMap<BillingMode, MetricBucket> = BTreeMap::new();
    let mut provider_map: BTreeMap<String, ProviderRow> = BTreeMap::new();
    let mut model_map: BTreeMap<(String, String), ModelRow> = BTreeMap::new();
    let mut task_map: BTreeMap<(PathBuf, String), TaskRow> = BTreeMap::new();
    let mut task_acct_sets: HashMap<(PathBuf, String), BTreeSet<String>> = HashMap::new();
    let mut persona_map: BTreeMap<(String, String), PersonaAcc> = BTreeMap::new();
    let mut ws_map: BTreeMap<PathBuf, WorkspaceRow> = BTreeMap::new();
    let mut ws_acct_sets: HashMap<PathBuf, BTreeSet<String>> = HashMap::new();
    let mut account_map: BTreeMap<String, AcctAcc> = BTreeMap::new();
    let mut flow_acct_model: FlowAcctModelMap = BTreeMap::new();
    let mut flow_model_purpose: FlowModelPurposeMap = BTreeMap::new();
    let mut flow_triples: FlowTripleSet = BTreeSet::new();
    let mut flow_model_persona: FlowModelPersonaMap = BTreeMap::new();
    let mut flow_persona_triples: FlowPersonaTripleSet = BTreeSet::new();
    let mut trail_state: QuotaTrailMap<'_> = BTreeMap::new();
    let mut enriched_calls: Vec<EnrichedCall> = Vec::with_capacity(matched.len());

    if matches!(ctx.scope, TrackerScope::Global)
        && ctx.filter_account.is_none()
        && ctx.filter_day_utc.is_none()
    {
        for ws in ctx.all_workspaces {
            ws_map.entry(ws.dir.clone()).or_insert_with(|| WorkspaceRow {
                dir: ws.dir.clone(),
                name: ws.name.clone(),
                work_count: ws.works.len(),
                metrics: MetricBucket::default(),
                first_call_unix: 0,
                last_call_unix: 0,
                accounts_used: Vec::new(),
                quota_blocked_now: false,
                delegated_tasks: 0,
            });
        }
    }

    for pc in matched {
        let c: &CallRecord = pc.call.as_ref();
        let resolved = &rate_list[pc.rate_idx];
        let (acct_display, safe_key_lbl) = &acct_list[pc.acct_idx];
        let c_end = c.updated_unix.max(c.created_unix);

        total.accumulate(c, pc.cost_observation, pc.breakdown);
        by_billing
            .entry(pc.billing)
            .or_default()
            .accumulate(c, pc.cost_observation, pc.breakdown);

        let quota_recent = is_quota_failure_recent(c, ctx.now, ctx.colab_live);

        accumulate_account_row(
            &mut account_map,
            pc,
            acct_display,
            safe_key_lbl.as_deref(),
            c_end,
            quota_recent,
        );
        accumulate_flow_links(
            &mut flow_acct_model,
            &mut flow_model_purpose,
            &mut flow_triples,
            &mut flow_model_persona,
            &mut flow_persona_triples,
            c,
        );
        accumulate_provider_row(&mut provider_map, pc, c_end, quota_recent);
        accumulate_model_row(&mut model_map, pc, resolved, c_end);
        accumulate_task_row(
            &mut task_map,
            &mut task_acct_sets,
            work_open_map,
            pc,
            acct_display,
            c_end,
            quota_recent,
        );
        accumulate_persona_row(&mut persona_map, pc, acct_display, c_end);
        accumulate_workspace_row(
            &mut ws_map,
            &mut ws_acct_sets,
            ctx.all_workspaces,
            pc,
            acct_display,
            c_end,
            quota_recent,
        );
        update_quota_trail(&mut trail_state, c, acct_display);

        enriched_calls.push(EnrichedCall {
            raw: Arc::clone(pc.call),
            account_display: acct_display.clone(),
            billing_mode: pc.billing,
            cost_observation: pc.cost_observation,
            actual_usd: pc.effective_actual,
            market_equiv_usd: pc.breakdown.market_equiv_usd,
            net_cache_savings_usd: pc.breakdown.net_cache_savings_usd,
            gross_cache_read_savings_usd: pc.breakdown.gross_cache_read_savings_usd,
            cache_write_surcharge_usd: pc.breakdown.cache_write_surcharge_usd,
            rate_source: resolved.source,
        });
    }

    let mut delegated_tasks_total = 0_u64;
    let mut delegated_tasks_active = 0_u64;
    let mut delegated_by_surface: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let cutoff = ctx.window.cutoff_unix(ctx.now);
    for ws in ctx.all_workspaces {
        let ws_matches = match ctx.scope {
            TrackerScope::Global => true,
            TrackerScope::Workspace(p) => &ws.dir == p,
            TrackerScope::Task { workspace, .. } => &ws.dir == workspace,
        };
        if !ws_matches {
            continue;
        }
        for dt in &ws.delegated_tasks {
            let dt_ts = dt.updated_unix.max(dt.created_unix);
            if dt_ts < cutoff {
                continue;
            }
            if let TrackerScope::Task { work_id, .. } = ctx.scope {
                if &dt.work_id != work_id {
                    continue;
                }
            }
            if let Some(day_start) = ctx.filter_day_utc {
                let ts = if dt.created_unix > 0 {
                    dt.created_unix
                } else {
                    dt.updated_unix
                };
                if ts == 0 || ts - (ts % 86_400) != day_start {
                    continue;
                }
            }
            let is_active = dt.is_active_at(ctx.now);
            delegated_tasks_total = delegated_tasks_total.saturating_add(1);
            if is_active {
                delegated_tasks_active = delegated_tasks_active.saturating_add(1);
            }
            let surf_slug = ai_personas::fabric::PoolSurfaceKind::canonical_preference_slug(
                dt.effective_surface(),
            );
            let entry = delegated_by_surface.entry(surf_slug).or_default();
            entry.0 = entry.0.saturating_add(1);
            if is_active {
                entry.1 = entry.1.saturating_add(1);
            }

            let tkey = (ws.dir.clone(), dt.work_id.clone());
            let trow = task_map.entry(tkey.clone()).or_insert_with(|| {
                let meta = ws.works.get(&dt.work_id);
                TaskRow {
                    workspace_dir: ws.dir.clone(),
                    workspace_name: ws.name.clone(),
                    work_id: dt.work_id.clone(),
                    work_title: meta
                        .map(|m| m.title.clone())
                        .unwrap_or_else(|| dt.work_id.clone()),
                    open: *work_open_map.get(&tkey).unwrap_or(&true),
                    metrics: MetricBucket::default(),
                    first_call_unix: dt.created_unix,
                    last_call_unix: dt_ts,
                    accounts_used: Vec::new(),
                    quota_blocked_now: false,
                    delegated_tasks: 0,
                    delegated_tasks_active: 0,
                }
            });
            trow.delegated_tasks = trow.delegated_tasks.saturating_add(1);
            if is_active {
                trow.delegated_tasks_active = trow.delegated_tasks_active.saturating_add(1);
            }
            if trow.first_call_unix == 0
                || (dt.created_unix > 0 && dt.created_unix < trow.first_call_unix)
            {
                trow.first_call_unix = dt.created_unix;
            }
            trow.last_call_unix = trow.last_call_unix.max(dt_ts);

            let wrow = ws_map.entry(ws.dir.clone()).or_insert_with(|| WorkspaceRow {
                dir: ws.dir.clone(),
                name: ws.name.clone(),
                work_count: ws.works.len(),
                metrics: MetricBucket::default(),
                first_call_unix: dt.created_unix,
                last_call_unix: dt_ts,
                accounts_used: Vec::new(),
                quota_blocked_now: false,
                delegated_tasks: 0,
            });
            wrow.delegated_tasks = wrow.delegated_tasks.saturating_add(1);
            if wrow.first_call_unix == 0
                || (dt.created_unix > 0 && dt.created_unix < wrow.first_call_unix)
            {
                wrow.first_call_unix = dt.created_unix;
            }
            wrow.last_call_unix = wrow.last_call_unix.max(dt_ts);
        }
    }

    let accounts = finalize_account_rows(account_map, ctx);

    for (k, trow) in &mut task_map {
        if let Some(s) = task_acct_sets.remove(k) {
            trow.accounts_used = s.into_iter().collect();
        }
    }
    for (k, wrow) in &mut ws_map {
        if let Some(s) = ws_acct_sets.remove(k) {
            wrow.accounts_used = s.into_iter().collect();
        }
    }

    let mut providers: Vec<_> = provider_map.into_values().collect();
    providers.sort_by_key(|a| std::cmp::Reverse(a.metrics.total_tokens));

    let mut models: Vec<_> = model_map.into_values().collect();
    models.sort_by_key(|a| std::cmp::Reverse(a.metrics.total_tokens));

    let mut tasks: Vec<_> = task_map.into_values().collect();
    tasks.sort_by_key(|a| std::cmp::Reverse(a.last_call_unix));

    let mut personas: Vec<PersonaRow> = persona_map
        .into_values()
        .map(|mut acc| {
            if let Some(((model, account_key), (_, _, account_display))) = acc
                .routes
                .into_iter()
                .max_by_key(|(_, (toks, calls, _))| (*toks, *calls))
            {
                acc.row.primary_model = model;
                acc.row.account_key = account_key;
                acc.row.account_display = account_display;
            }
            acc.row
        })
        .collect();
    personas.sort_by_key(|a| std::cmp::Reverse(a.metrics.total_tokens));

    let mut workspaces: Vec<_> = ws_map.into_values().collect();
    workspaces.sort_by_key(|a| std::cmp::Reverse(a.metrics.total_tokens));

    // Build 3-column FlowGraphs (Account -> Model -> Purpose and Account -> Model -> Persona)
    let flow = build_flow_graph(
        &accounts,
        &models,
        &tasks,
        &flow_acct_model,
        &flow_model_purpose,
        &flow_triples,
    );
    let flow_by_persona = build_persona_flow_graph(
        &flow,
        &accounts,
        &models,
        &personas,
        &flow_model_persona,
        &flow_persona_triples,
    );
    let quota_alerts = build_quota_alerts(trail_state, ctx.now, ctx.colab_live);

    DimensionAggregates {
        total,
        by_billing,
        accounts,
        providers,
        models,
        tasks,
        personas,
        workspaces,
        flow,
        flow_by_persona,
        quota_alerts,
        enriched_calls,
        delegated_tasks_total,
        delegated_tasks_active,
        delegated_by_surface,
    }
}

/// Subscription OAuth ROI — STRICTLY from verified live paid plans (NEVER fabricated $20 defaults!).
fn compute_subscription_roi(accounts: &[AccountRow]) -> Vec<SubscriptionRoiRow> {
    let mut subscription_roi = Vec::new();
    for acct in accounts {
        if acct.billing_mode == BillingMode::SubscriptionOAuth && acct.verified_month_matches_usage
        {
            if let Some(monthly_usd) = acct.verified_monthly_usd.filter(|&m| m > 0.0) {
                let mult = Some(acct.metrics.market_equiv_usd / monthly_usd);
                subscription_roi.push(SubscriptionRoiRow {
                    account_display: acct.display_name.clone(),
                    plan_label: acct
                        .verified_plan_label
                        .clone()
                        .unwrap_or_else(|| acct.provider_label.clone()),
                    monthly_usd,
                    market_equiv_usd: acct.metrics.market_equiv_usd,
                    value_multiplier: mult,
                });
            }
        }
    }
    subscription_roi
}

fn record_topbar_hints_if_applicable(
    ctx: &RollupContext<'_>,
    total: &MetricBucket,
    local_summary: &LocalUsageSummary,
    colab_summary: &ColabUsageSummary,
) {
    if ctx.window != TimeWindow::AllTime
        || ctx.filter_account.is_some()
        || ctx.filter_day_utc.is_some()
    {
        return;
    }
    let local_only = local_summary.calls > 0 && local_summary.calls == total.calls;
    let local_tok_s = local_summary
        .avg_measured_decode_tok_s
        .or(local_summary.effective_output_tok_s);
    let colab_only = colab_summary.calls > 0 && colab_summary.calls == total.calls;
    let colab_tok_s = colab_summary
        .avg_measured_decode_tok_s
        .or(colab_summary.effective_output_tok_s);
    let runtime_accel_label = colab_summary.runtimes.first().map(|rt| {
        let kind = RemoteAcceleratorKind::from_variant_and_name(&rt.variant, &rt.accelerator);
        format_remote_accelerator(kind, &rt.accelerator, rt.high_mem, rt.memory_gb)
    });
    let format_route_accel = |r: &ColabRouteInfo| -> String {
        let preset = colab_preset_for(&r.accelerator, r.high_mem);
        let code = preset.map(|p| p.code).unwrap_or(r.accelerator.as_str());
        let matched_rt = colab_summary
            .runtimes
            .iter()
            .find(|rt| rt.high_mem == r.high_mem && rt.accelerator.eq_ignore_ascii_case(code));
        let variant = matched_rt
            .map(|rt| rt.variant.as_str())
            .or_else(|| preset.map(|p| p.variant))
            .unwrap_or("");
        let kind = RemoteAcceleratorKind::from_variant_and_name(variant, code);
        let mem = matched_rt
            .and_then(|rt| rt.memory_gb)
            .or_else(|| preset.map(|p| p.memory_gb));
        format_remote_accelerator(kind, code, r.high_mem, mem)
    };
    let colab_actively_disconnected = ctx.colab_live.is_some_and(|s| !s.connected);
    let colab_confirmed_idle = ctx.colab_live.is_some_and(|s| {
        s.connected
            && (s.active_assignments == Some(0)
                || s.consumption_rate_hourly.is_some_and(|r| r <= 0.0))
    });
    let resolve_live_cu_rate = |route: Option<&ColabRouteInfo>| -> Option<f64> {
        if colab_actively_disconnected {
            return None;
        }
        colab_summary
            .live_consumption_rate_hourly
            .filter(|r| r.is_finite() && *r > 0.0)
            .or_else(|| {
                if colab_confirmed_idle {
                    return None;
                }
                if let Some(r) = route {
                    let code = colab_preset_for(&r.accelerator, r.high_mem)
                        .map(|p| p.code)
                        .unwrap_or(r.accelerator.as_str());
                    colab_summary
                        .runtimes
                        .iter()
                        .find(|rt| {
                            rt.cu_rate_is_live
                                && rt.high_mem == r.high_mem
                                && rt.accelerator.eq_ignore_ascii_case(code)
                                && rt.cu_rate_per_hour.is_finite()
                                && rt.cu_rate_per_hour > 0.0
                        })
                        .map(|rt| rt.cu_rate_per_hour)
                } else {
                    colab_summary
                        .runtimes
                        .iter()
                        .find(|rt| {
                            rt.cu_rate_is_live
                                && rt.cu_rate_per_hour.is_finite()
                                && rt.cu_rate_per_hour > 0.0
                        })
                        .map(|rt| rt.cu_rate_per_hour)
                }
            })
    };
    match ctx.scope {
        TrackerScope::Global => {
            let local_configured_empty = total.calls == 0
                && !ctx.all_workspaces.is_empty()
                && ctx.all_workspaces.iter().all(|w| w.is_local_llm_configured);
            record_topbar_local_hint(
                true,
                TopBarLocalHint {
                    calls: total.calls,
                    total_tokens: total.total_tokens,
                    local_only,
                    local_configured_empty,
                    local_power_usd: local_summary.actual_power_usd,
                    local_tok_s,
                },
            );
            let colab_configured_empty = total.calls == 0
                && !ctx.all_workspaces.is_empty()
                && ctx.all_workspaces.iter().all(|w| w.is_colab_cli_configured);
            let active_route = ctx
                .all_workspaces
                .iter()
                .find_map(|w| w.colab_route.as_ref());
            let accel_label = active_route
                .map(&format_route_accel)
                .or(runtime_accel_label);
            let live_consumption_rate_hourly = resolve_live_cu_rate(active_route);
            record_topbar_colab_hint(
                true,
                TopBarColabHint {
                    calls: total.calls,
                    total_tokens: total.total_tokens,
                    colab_only,
                    colab_configured_empty,
                    accelerator_label: accel_label,
                    live_balance_cu: colab_summary.live_balance_cu,
                    live_consumption_rate_hourly,
                    colab_tok_s,
                },
            );
        }
        TrackerScope::Workspace(ws_dir) => {
            let ws_opt = ctx.all_workspaces.iter().find(|w| &w.dir == ws_dir);
            let local_configured_empty =
                total.calls == 0 && ws_opt.is_some_and(|w| w.is_local_llm_configured);
            record_topbar_local_hint(
                false,
                TopBarLocalHint {
                    calls: total.calls,
                    total_tokens: total.total_tokens,
                    local_only,
                    local_configured_empty,
                    local_power_usd: local_summary.actual_power_usd,
                    local_tok_s,
                },
            );
            let colab_configured_empty =
                total.calls == 0 && ws_opt.is_some_and(|w| w.is_colab_cli_configured);
            let active_route = ws_opt.and_then(|w| w.colab_route.as_ref());
            let accel_label = active_route
                .map(&format_route_accel)
                .or(runtime_accel_label);
            let live_consumption_rate_hourly = resolve_live_cu_rate(active_route);
            record_topbar_colab_hint(
                false,
                TopBarColabHint {
                    calls: total.calls,
                    total_tokens: total.total_tokens,
                    colab_only,
                    colab_configured_empty,
                    accelerator_label: accel_label,
                    live_balance_cu: colab_summary.live_balance_cu,
                    live_consumption_rate_hourly,
                    colab_tok_s,
                },
            );
        }
        TrackerScope::Task { .. } => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_rollup_totals(
    ctx: &RollupContext<'_>,
    matched: &[PrecomputedCall<'_>],
    daily: Vec<DayBucket>,
    openrouter_free: Option<OpenRouterFreeQuotaStatus>,
    mut dims: DimensionAggregates,
    cloud_summary: CloudUsageSummary,
    colab_summary: ColabUsageSummary,
    local_summary: LocalUsageSummary,
) -> TrackerRollup {
    let matched_refs: Vec<&CallRecord> = matched.iter().map(|pc| pc.call.as_ref()).collect();
    let active_runtime_hours = estimate_active_hours(&matched_refs);
    let latency_hist = build_latency_histogram(&matched_refs);
    let first_call_unix = matched.first().map(|pc| pc.call.created_unix).unwrap_or(0);
    let last_call_unix = matched
        .iter()
        .map(|pc| pc.call.updated_unix.max(pc.call.created_unix))
        .max()
        .unwrap_or(0);

    // Chronological series with real dates, accounts, and purposes!
    let series = build_series(&dims.enriched_calls);
    let subscription_roi = compute_subscription_roi(&dims.accounts);
    record_topbar_hints_if_applicable(ctx, &dims.total, &local_summary, &colab_summary);

    dims.enriched_calls.reverse();

    TrackerRollup {
        scope: ctx.scope.clone(),
        total: dims.total,
        first_call_unix,
        last_call_unix,
        active_runtime_hours,
        by_billing: dims.by_billing,
        accounts: dims.accounts,
        daily,
        flow: dims.flow,
        flow_by_persona: dims.flow_by_persona,
        providers: dims.providers,
        models: dims.models,
        tasks: dims.tasks,
        personas: dims.personas,
        workspaces: dims.workspaces,
        series,
        latency_hist,
        quota_alerts: dims.quota_alerts,
        openrouter_free,
        subscription_roi,
        cloud_summary,
        colab_summary,
        local_summary,
        recent_calls: dims.enriched_calls,
        delegated_tasks_total: dims.delegated_tasks_total,
        delegated_tasks_active: dims.delegated_tasks_active,
        delegated_by_surface: dims.delegated_by_surface,
        fabric_surfaces: Vec::new(),
        fabric_routing_strategy: None,
        browser_plan_tier: None,
        browser_budget_preset: None,
        browser_budget: None,
        enrolled_subscriptions: Vec::new(),
        subscription_portfolio: SubscriptionPortfolioSummary::default(),
    }
}

pub fn is_subscription_surface(surface: ai_personas::fabric::PoolSurfaceKind) -> bool {
    use ai_personas::fabric::PoolSurfaceKind;
    matches!(
        surface,
        PoolSurfaceKind::GeminiWebTasks
            | PoolSurfaceKind::Antigravity
            | PoolSurfaceKind::GeminiCli
            | PoolSurfaceKind::OpenCode
            | PoolSurfaceKind::ClaudeSubscription
            | PoolSurfaceKind::CodexAcp
            | PoolSurfaceKind::ChatgptCodexResponses
            | PoolSurfaceKind::ColabCu
    )
}

pub fn fabric_surface_display_name(surface: ai_personas::fabric::PoolSurfaceKind) -> &'static str {
    use ai_personas::fabric::PoolSurfaceKind;
    match surface {
        PoolSurfaceKind::GeminiWebTasks => "Gemini Browser",
        PoolSurfaceKind::Antigravity => "Antigravity ACP",
        PoolSurfaceKind::GeminiCli => "Gemini CLI",
        PoolSurfaceKind::OpenCode => "OpenCode",
        PoolSurfaceKind::ClaudeSubscription => "Claude ACP",
        PoolSurfaceKind::CodexAcp => "Codex ACP",
        PoolSurfaceKind::ChatgptCodexResponses => "ChatGPT OAuth",
        PoolSurfaceKind::OpenRouterApi => "OpenRouter",
        PoolSurfaceKind::AnthropicApiKey => "Anthropic API",
        PoolSurfaceKind::GeminiApiCredits => "Google Gemini API",
        PoolSurfaceKind::PlatformApi => "OpenAI API",
        PoolSurfaceKind::ColabCu => "Google Colab",
        PoolSurfaceKind::LocalLlm => "Local LLM",
        PoolSurfaceKind::RemoteEndpoint => "Remote GPU",
    }
}

pub fn fmt_fabric_remaining(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

/// Attach `fabric.sqlite` safety snapshots, Browser ACP budget, routing strategy, and enrolled
/// subscriptions to a computed rollup, merging any active circuit breakers or pacing cooldowns
/// into `rollup.quota_alerts` and computing aggregate verified subscription portfolio value.
pub fn merge_fabric_safety_into_rollup(
    rollup: &mut TrackerRollup,
    sync: &FabricSafetySyncSnapshot,
    now: u64,
) {
    use ai_personas::fabric::{PoolHealthState, PoolSurfaceKind, SurfaceCircuitBreakerState};

    let mut surfaces = sync.surfaces.clone();

    // Fold live Chrome ACP browser bridge circuit breaker into the GeminiWebTasks snapshot
    // if the bridge currently reports a longer active cooldown than fabric.sqlite.
    if let Some(br) = sync.browser_bridge.as_ref() {
        let br_until = br.circuit_breaker_until_unix.max(0) as u64;
        if br_until > now {
            let reason = br
                .circuit_breaker_reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Chrome ACP browser bridge cooldown active")
                .to_owned();
            if let Some(gem) = surfaces
                .iter_mut()
                .find(|s| s.surface == PoolSurfaceKind::GeminiWebTasks)
            {
                let cur_until = gem
                    .circuit_breaker
                    .as_ref()
                    .map(|cb| cb.reset_at_unix)
                    .or(gem.reset_at_unix)
                    .unwrap_or(0);
                if br_until > cur_until {
                    gem.reset_at_unix = Some(br_until);
                    if gem.circuit_breaker.is_none() {
                        gem.circuit_breaker = Some(SurfaceCircuitBreakerState {
                            surface: gem.surface_slug.clone(),
                            pool_id: None,
                            tripped_unix: now,
                            reset_at_unix: br_until,
                            trip_count: 1,
                            requires_manual_reset: true,
                            reason: reason.clone(),
                            last_signal: "browser_bridge_breaker".to_owned(),
                        });
                    }
                    gem.health = PoolHealthState::CircuitOpen {
                        tripped_unix: now,
                        reset_at_unix: br_until,
                        trip_count: gem
                            .circuit_breaker
                            .as_ref()
                            .map_or(1, |cb| cb.trip_count.max(1)),
                        requires_manual_reset: true,
                        reason,
                    };
                }
            }
        }
    }

    // Keep GeminiWebTasks snapshot aligned with the authoritative plan-aware BrowserBudgetSnapshot.
    if let Some(budget) = sync.browser_budget.as_ref() {
        if let Some(gem) = surfaces
            .iter_mut()
            .find(|s| s.surface == PoolSurfaceKind::GeminiWebTasks)
        {
            gem.used_last_hour = gem.used_last_hour.max(budget.hourly_used);
            gem.used_last_day = gem.used_last_day.max(budget.daily_used);
            if budget.hourly_cap > 0 {
                gem.envelope.max_requests_per_hour = Some(budget.hourly_cap);
            }
            if budget.daily_cap > 0 {
                gem.envelope.max_requests_per_day = Some(budget.daily_cap);
            }
            let spacing_ms = budget.min_spacing_secs.saturating_mul(1000);
            if spacing_ms > 0 {
                gem.envelope.min_launch_spacing_ms = spacing_ms;
            }
            if let Some(br_until) = budget.breaker_until_unix.filter(|&ts| ts > now) {
                let cur_until = gem
                    .circuit_breaker
                    .as_ref()
                    .map(|cb| cb.reset_at_unix)
                    .or(gem.reset_at_unix)
                    .unwrap_or(0);
                if br_until > cur_until {
                    let reason = budget
                        .breaker_reason
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Browser ACP circuit breaker active")
                        .to_owned();
                    gem.reset_at_unix = Some(br_until);
                    if gem.circuit_breaker.is_none() {
                        gem.circuit_breaker = Some(SurfaceCircuitBreakerState {
                            surface: gem.surface_slug.clone(),
                            pool_id: None,
                            tripped_unix: now,
                            reset_at_unix: br_until,
                            trip_count: 1,
                            requires_manual_reset: true,
                            reason: reason.clone(),
                            last_signal: "browser_budget_breaker".to_owned(),
                        });
                    }
                    gem.health = PoolHealthState::CircuitOpen {
                        tripped_unix: now,
                        reset_at_unix: br_until,
                        trip_count: gem
                            .circuit_breaker
                            .as_ref()
                            .map_or(1, |cb| cb.trip_count.max(1)),
                        requires_manual_reset: true,
                        reason,
                    };
                }
            }
        }
    }

    for snap in &surfaces {
        let label = fabric_surface_display_name(snap.surface);
        let active_breaker = snap
            .circuit_breaker
            .as_ref()
            .filter(|cb| cb.requires_manual_reset || cb.reset_at_unix > now);

        let alert_spec: Option<(bool, bool, bool, u16, u64, u64, String)> =
            if let Some(cb) = active_breaker {
                let rem = (cb.reset_at_unix > now)
                    .then(|| fmt_fabric_remaining(cb.reset_at_unix.saturating_sub(now)));
                let mut msg = if cb.reason.trim().is_empty() {
                    format!("Circuit breaker tripped ({}×)", cb.trip_count.max(1))
                } else {
                    format!(
                        "Circuit breaker tripped ({}×): {}",
                        cb.trip_count.max(1),
                        cb.reason.trim()
                    )
                };
                if let Some(r) = rem {
                    msg.push_str(&format!(" · {r} left"));
                }
                if cb.requires_manual_reset {
                    msg.push_str(" · manual reset required");
                }
                Some((
                    true,
                    false,
                    false,
                    429,
                    cb.trip_count.max(1) as u64,
                    cb.tripped_unix.max(now),
                    msg,
                ))
            } else {
                match &snap.health {
                    PoolHealthState::CircuitOpen {
                        tripped_unix,
                        reset_at_unix,
                        trip_count,
                        requires_manual_reset,
                        reason,
                    } if *requires_manual_reset || *reset_at_unix > now => {
                        let rem = (*reset_at_unix > now)
                            .then(|| fmt_fabric_remaining(reset_at_unix.saturating_sub(now)));
                        let mut msg = if reason.trim().is_empty() {
                            format!("Circuit breaker open ({}×)", (*trip_count).max(1))
                        } else {
                            format!("Circuit breaker open: {}", reason.trim())
                        };
                        if let Some(r) = rem {
                            msg.push_str(&format!(" · {r} left"));
                        }
                        if *requires_manual_reset {
                            msg.push_str(" · manual reset required");
                        }
                        Some((
                            true,
                            false,
                            false,
                            429,
                            (*trip_count).max(1) as u64,
                            (*tripped_unix).max(now),
                            msg,
                        ))
                    }
                    PoolHealthState::Cooldown {
                        reset_at_unix,
                        reason,
                    } if *reset_at_unix > now => {
                        if is_local_pacing_cooldown_reason(reason) {
                            None
                        } else {
                            let r = fmt_fabric_remaining(reset_at_unix.saturating_sub(now));
                            let msg = format!("Surface cooldown ({r} remaining): {}", reason.trim());
                            Some((false, true, false, 429, 1, now, msg))
                        }
                    }
                    PoolHealthState::RateLimited { retry_after_unix }
                        if *retry_after_unix > now =>
                    {
                        let r = fmt_fabric_remaining(retry_after_unix.saturating_sub(now));
                        let msg = format!("Rate-limited in fabric.sqlite ({r} cooldown remaining)");
                        Some((false, true, false, 429, 1, now, msg))
                    }
                    PoolHealthState::Exhausted { reset_at_unix } if *reset_at_unix > now => {
                        let r = fmt_fabric_remaining(reset_at_unix.saturating_sub(now));
                        let msg = format!("Quota window exhausted ({r} until reset)");
                        Some((false, false, true, 429, 1, now, msg))
                    }
                    _ => None,
                }
            };

        if let Some((is_breaker, is_cooldown, is_exhausted, http_status, hits, ts, msg)) =
            alert_spec
        {
            let existing = rollup.quota_alerts.iter_mut().find(|a| {
                a.active_now
                    && (a.account_display.eq_ignore_ascii_case(label)
                        || contains_ascii_ci(&a.account_display, label)
                        || a.model.eq_ignore_ascii_case(&snap.surface_slug)
                        || contains_ascii_ci(&a.account_display, &snap.surface_slug)
                        || alert_inferred_surface(a) == Some(snap.surface))
            });
            if let Some(alert) = existing {
                if snap.surface == PoolSurfaceKind::OpenRouterApi {
                    alert.is_openrouter = true;
                }
                if is_breaker && !alert.is_circuit_breaker {
                    alert.is_circuit_breaker = true;
                    alert.is_cooldown = false;
                    alert.message = msg;
                } else if is_exhausted && !alert.is_quota_exhausted {
                    alert.is_quota_exhausted = true;
                    alert.is_cooldown = false;
                    alert.message = msg;
                }
            } else {
                rollup.quota_alerts.push(QuotaAlert {
                    account_display: label.to_owned(),
                    model: snap.surface_slug.clone(),
                    models_count: 1,
                    work_title: if snap.surface == PoolSurfaceKind::GeminiWebTasks {
                        "Chrome ACP Safety Envelope".to_owned()
                    } else {
                        "Fabric Safety Envelope".to_owned()
                    },
                    http_status,
                    is_openrouter: snap.surface == PoolSurfaceKind::OpenRouterApi,
                    is_daily_free_limit: false,
                    is_quota_exhausted: is_exhausted,
                    is_colab_disconnect: false,
                    is_circuit_breaker: is_breaker,
                    is_cooldown,
                    active_now: true,
                    total_hits: hits,
                    message: msg,
                    last_seen_unix: ts,
                    rate_limit: None,
                });
            }
        }
    }

    rollup.quota_alerts.sort_by(|a, b| {
        b.active_now
            .cmp(&a.active_now)
            .then_with(|| b.is_circuit_breaker.cmp(&a.is_circuit_breaker))
            .then_with(|| b.is_quota_exhausted.cmp(&a.is_quota_exhausted))
            .then_with(|| a.is_cooldown.cmp(&b.is_cooldown))
            .then_with(|| a.is_colab_disconnect.cmp(&b.is_colab_disconnect))
            .then_with(|| b.last_seen_unix.cmp(&a.last_seen_unix))
    });
    rollup.subscription_portfolio =
        compute_subscription_portfolio(rollup, &surfaces, &sync.enrolled_subscriptions);
    rollup.fabric_surfaces = surfaces;
    rollup.fabric_routing_strategy = sync.routing_strategy.clone();
    rollup.browser_plan_tier = sync.browser_plan_tier.clone();
    rollup.browser_budget_preset = sync.browser_budget_preset.clone();
    rollup.browser_budget = sync.browser_budget.clone();
    rollup.enrolled_subscriptions = sync.enrolled_subscriptions.clone();
}

pub(crate) fn is_local_pacing_cooldown_reason(reason: &str) -> bool {
    let trimmed = reason.trim();
    trimmed.is_empty()
        || contains_ascii_ci(trimmed, "pacing")
        || contains_ascii_ci(trimmed, "velocity")
}

fn alert_inferred_surface(alert: &QuotaAlert) -> Option<ai_personas::fabric::PoolSurfaceKind> {
    use ai_personas::fabric::PoolSurfaceKind;
    let disp = alert.account_display.trim().to_ascii_lowercase();
    let model = alert.model.trim().to_ascii_lowercase();
    let has = |needle: &str| disp.contains(needle) || model.contains(needle);
    if has("antigravity")
        || disp.contains("agy")
        || model == "agy"
        || model.starts_with("acp/agy")
    {
        Some(PoolSurfaceKind::Antigravity)
    } else if has("gemini cli") || has("gemini_cli") || has("gemini-cli") {
        Some(PoolSurfaceKind::GeminiCli)
    } else if has("gemini browser")
        || has("gemini_web")
        || has("browser_acp")
        || has("browser acp")
    {
        Some(PoolSurfaceKind::GeminiWebTasks)
    } else if has("opencode") {
        Some(PoolSurfaceKind::OpenCode)
    } else if (has("acp") && has("claude"))
        || has("claude_subscription")
        || has("claude_acp")
    {
        Some(PoolSurfaceKind::ClaudeSubscription)
    } else if (has("acp") && has("codex")) || has("codex_acp") || has("codex-acp") {
        Some(PoolSurfaceKind::CodexAcp)
    } else if has("chatgpt") || has("openai oauth") || has("chatgpt_codex_responses") {
        Some(PoolSurfaceKind::ChatgptCodexResponses)
    } else if alert.is_openrouter || has("openrouter") {
        Some(PoolSurfaceKind::OpenRouterApi)
    } else if has("colab") {
        Some(PoolSurfaceKind::ColabCu)
    } else if has("anthropic") {
        Some(PoolSurfaceKind::AnthropicApiKey)
    } else if has("gemini api") || has("gemini_api") {
        Some(PoolSurfaceKind::GeminiApiCredits)
    } else if has("openai api") || has("platform_api") {
        Some(PoolSurfaceKind::PlatformApi)
    } else if has("local llm") || has("local_llm") {
        Some(PoolSurfaceKind::LocalLlm)
    } else if has("remote gpu") || has("remote_endpoint") {
        Some(PoolSurfaceKind::RemoteEndpoint)
    } else {
        None
    }
}

fn is_generic_fabric_plan_slug(slug: &str) -> bool {
    matches!(
        slug.trim().to_ascii_lowercase().as_str(),
        "" | "consumer_plan"
            | "paid_api_zero_retention"
            | "self_hosted_private"
            | "unknown"
            | "auto"
            | "colab_cli"
    )
}

fn infer_account_subscription_surface(
    acct: &AccountRow,
) -> Option<ai_personas::fabric::PoolSurfaceKind> {
    use ai_personas::fabric::PoolSurfaceKind;
    let low = acct.provider_label.trim().to_ascii_lowercase();
    if low.contains("antigravity") || low.contains("agy") {
        Some(PoolSurfaceKind::Antigravity)
    } else if low.contains("gemini cli")
        || low.contains("gemini_cli")
        || low.contains("gemini-cli")
    {
        Some(PoolSurfaceKind::GeminiCli)
    } else if low.contains("gemini browser")
        || low.contains("gemini_web")
        || low.contains("browser_acp")
        || low.contains("browser acp")
    {
        Some(PoolSurfaceKind::GeminiWebTasks)
    } else if low.contains("opencode") {
        Some(PoolSurfaceKind::OpenCode)
    } else if low.contains("acp") && low.contains("claude") {
        Some(PoolSurfaceKind::ClaudeSubscription)
    } else if low.contains("acp") && low.contains("codex") {
        Some(PoolSurfaceKind::CodexAcp)
    } else if low.contains("chatgpt") || low.contains("openai oauth") {
        Some(PoolSurfaceKind::ChatgptCodexResponses)
    } else if low.contains("colab") || acct.billing_mode == BillingMode::ColabCompute {
        Some(PoolSurfaceKind::ColabCu)
    } else {
        None
    }
}

/// Compute aggregate subscription portfolio value strictly from verified/declared monthly
/// prices (NEVER fabricating default prices for unpriced plans).
fn compute_subscription_portfolio(
    rollup: &TrackerRollup,
    surfaces: &[ai_personas::fabric::SurfaceSafetySnapshot],
    enrolled: &[EnrolledSubscriptionSummary],
) -> SubscriptionPortfolioSummary {
    use ai_personas::fabric::PoolSurfaceKind;

    let mut active_surfaces: BTreeSet<String> = BTreeSet::new();
    let mut covered_account_surfaces: BTreeSet<PoolSurfaceKind> = BTreeSet::new();
    let mut verified_monthly_usd = 0.0_f64;
    let mut colab_paid_in_portfolio = false;
    let mut has_paid_google_bundle = false;

    for acct in &rollup.accounts {
        let is_sub_acct = matches!(
            acct.billing_mode,
            BillingMode::SubscriptionOAuth | BillingMode::ColabCompute
        );
        if is_sub_acct {
            let key = infer_account_subscription_surface(acct)
                .map(|k| k.surface_slug().to_owned())
                .unwrap_or_else(|| acct.account_key.clone());
            active_surfaces.insert(key);
        }
        if acct.billing_mode == BillingMode::SubscriptionOAuth && acct.verified_month_matches_usage
        {
            if let Some(m) = acct.verified_monthly_usd.filter(|v| v.is_finite() && *v > 0.0) {
                verified_monthly_usd += m;
                if let Some(kind) = infer_account_subscription_surface(acct) {
                    covered_account_surfaces.insert(kind);
                    if kind.vendor_slug() == "google" {
                        has_paid_google_bundle = true;
                    }
                }
            }
        }
    }

    if let Some(m) = rollup
        .colab_summary
        .plan_monthly_usd
        .filter(|v| v.is_finite() && *v > 0.0)
    {
        verified_monthly_usd += m;
        covered_account_surfaces.insert(PoolSurfaceKind::ColabCu);
        active_surfaces.insert(PoolSurfaceKind::ColabCu.surface_slug().to_owned());
        colab_paid_in_portfolio = true;
    }

    let mut extra_bundles: BTreeMap<(String, String, String), f64> = BTreeMap::new();
    for sub in enrolled {
        if !sub.enabled || !is_subscription_surface(sub.surface) {
            continue;
        }
        active_surfaces.insert(sub.surface_slug.clone());
        let Some(m) = sub.monthly_list_usd.filter(|v| v.is_finite() && *v > 0.0) else {
            continue;
        };
        if covered_account_surfaces.contains(&sub.surface) {
            continue;
        }
        if sub.surface == PoolSurfaceKind::CodexAcp
            && covered_account_surfaces.contains(&PoolSurfaceKind::ChatgptCodexResponses)
        {
            continue;
        }
        let vendor_key = if sub.vendor.trim().is_empty() {
            sub.surface.vendor_slug().to_owned()
        } else {
            sub.vendor.trim().to_ascii_lowercase()
        };
        if vendor_key == "google" {
            has_paid_google_bundle = true;
        }
        if sub.surface == PoolSurfaceKind::ColabCu {
            colab_paid_in_portfolio = true;
        }
        let acct_key = sub.account_hint.trim().to_ascii_lowercase();
        let plan_key = sub
            .plan_slug
            .as_deref()
            .map(str::trim)
            .filter(|s| !is_generic_fabric_plan_slug(s))
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let slot = extra_bundles
            .entry((vendor_key, acct_key, plan_key))
            .or_insert(0.0);
        if m > *slot {
            *slot = m;
        }
    }
    for m in extra_bundles.values() {
        verified_monthly_usd += *m;
    }

    for snap in surfaces {
        if !snap.explicitly_disabled
            && is_subscription_surface(snap.surface)
            && (snap.active_inflight > 0
                || snap.used_last_hour > 0
                || snap.used_last_day > 0
                || snap.headroom.is_some()
                || snap.remaining_units.is_some())
        {
            active_surfaces.insert(snap.surface_slug.clone());
        }
    }
    for (slug, &(total, _)) in &rollup.delegated_by_surface {
        if total > 0 {
            if let Some(kind) = PoolSurfaceKind::from_slug(slug) {
                if is_subscription_surface(kind) {
                    active_surfaces.insert(kind.surface_slug().to_owned());
                }
            }
        }
    }

    let mut portfolio_market_equiv_usd = rollup
        .by_billing
        .get(&BillingMode::SubscriptionOAuth)
        .map_or(0.0, |b| b.market_equiv_usd);
    if colab_paid_in_portfolio || has_paid_google_bundle {
        portfolio_market_equiv_usd += rollup
            .by_billing
            .get(&BillingMode::ColabCompute)
            .map_or(0.0, |b| b.market_equiv_usd);
    }

    let portfolio_value_multiplier = (verified_monthly_usd > 0.0
        && portfolio_market_equiv_usd > 1e-9)
        .then_some(portfolio_market_equiv_usd / verified_monthly_usd);

    SubscriptionPortfolioSummary {
        active_subscription_surfaces: active_surfaces.len(),
        verified_monthly_usd,
        portfolio_market_equiv_usd,
        portfolio_value_multiplier,
    }
}

struct CreditLedgerItem {
    id: String,
    account_lower: String,
    kind: CreditKind,
    original_usd: f64,
    used_usd: f64,
}

/// Prepare mutable per-source remaining credit ledger, ordered ClaimedFree first then PurchasedPrepaid.
fn build_cloud_credit_ledger(cfg: &CloudHostingConfig) -> Vec<CreditLedgerItem> {
    let mut ledger: Vec<CreditLedgerItem> = Vec::new();
    for pass_kind in [CreditKind::ClaimedFree, CreditKind::PurchasedPrepaid] {
        for s in &cfg.credit_sources {
            if s.enabled && s.kind == pass_kind {
                ledger.push(CreditLedgerItem {
                    id: s.id.clone(),
                    account_lower: s.account_name.trim().to_ascii_lowercase(),
                    kind: s.kind,
                    original_usd: s.amount_usd.max(0.0),
                    used_usd: 0.0,
                });
            }
        }
    }
    ledger
}

fn match_instance_usage(
    inst: &CloudDeployedInstance,
    enriched_calls: &[EnrichedCall],
    ledger: &mut [CreditLedgerItem],
) -> DeployedInstanceUsage {
    let needle = inst.match_model_or_account.trim().to_ascii_lowercase();
    let mut matched_raw: Vec<&CallRecord> = Vec::new();
    let mut calls = 0_u64;
    let mut total_tok = 0_u64;
    let mut inp_tok = 0_u64;
    let mut cac_tok = 0_u64;
    let mut cac_rep_inp = 0_u64;
    let mut cac_rep_calls = 0_u64;
    let mut out_tok = 0_u64;
    let mut api_usd = 0.0_f64;
    let mut mods = BTreeSet::new();

    for ec in enriched_calls {
        let matches = if needle.is_empty() {
            // Blank matcher binds ONLY `CloudSelfHosted`, never `ColabCompute` / `LocalSelfHosted`.
            ec.billing_mode == BillingMode::CloudSelfHosted
        } else if matches!(
            ec.billing_mode,
            BillingMode::ColabCompute | BillingMode::LocalSelfHosted
        ) {
            // Never double-count Colab or Local self-hosted calls inside manual Cloud deployments.
            false
        } else {
            contains_ascii_ci(&ec.raw.model, &needle)
                || contains_ascii_ci(&ec.raw.account_key, &needle)
                || contains_ascii_ci(&ec.account_display, &needle)
                || contains_ascii_ci(&ec.raw.provider_label, &needle)
        };
        if matches {
            matched_raw.push(ec.raw.as_ref());
            calls += 1;
            total_tok = total_tok.saturating_add(ec.raw.total_tokens);
            inp_tok = inp_tok.saturating_add(ec.raw.input_tokens);
            cac_tok = cac_tok.saturating_add(ec.raw.cached_input_tokens);
            if ec.raw.cache_reported {
                cac_rep_calls += 1;
                cac_rep_inp = cac_rep_inp.saturating_add(ec.raw.input_tokens);
            }
            out_tok = out_tok.saturating_add(ec.raw.output_tokens);
            api_usd += ec.market_equiv_usd;
            mods.insert(ec.raw.model.clone());
        }
    }

    let active_call_hours = estimate_active_hours(&matched_raw);
    let billed_hours = if inst.use_manual_hours {
        inst.manual_uptime_hours.max(0.0)
    } else {
        active_call_hours
    };
    let instance_cost = billed_hours * inst.hourly_usd.max(0.0);

    // Burn instance cost STRICTLY against credit sources belonging to THIS instance's cloud account!
    let acct_l = inst.cloud_account.trim().to_ascii_lowercase();
    let mut rem_bill = instance_cost;
    let mut covered_credits = 0.0_f64;
    for src in ledger {
        if rem_bill <= 0.0 {
            break;
        }
        if src.account_lower != acct_l {
            continue;
        }
        let avail = (src.original_usd - src.used_usd).max(0.0);
        let burn = rem_bill.min(avail);
        src.used_usd += burn;
        rem_bill = (rem_bill - burn).max(0.0);
        covered_credits += burn;
    }
    let net_cash = rem_bill.max(0.0);
    let eff_per_m = (total_tok > 0).then_some(instance_cost * 1_000_000.0 / total_tok as f64);

    DeployedInstanceUsage {
        instance_id: inst.id.clone(),
        hourly_usd: inst.hourly_usd,
        active_call_hours,
        billed_hours,
        instance_cost_usd: instance_cost,
        covered_by_credits_usd: covered_credits,
        net_cash_usd: net_cash,
        calls,
        total_tokens: total_tok,
        input_tokens: inp_tok,
        cached_tokens: cac_tok,
        cache_reported_input_tokens: cac_rep_inp,
        cache_reported_calls: cac_rep_calls,
        output_tokens: out_tok,
        hypothetical_api_usd: api_usd,
        effective_usd_per_m_tokens: eff_per_m,
        savings_vs_api_usd: api_usd - instance_cost,
        models_observed: mods.into_iter().collect(),
    }
}

fn allocate_cloud_credits(
    cfg: &CloudHostingConfig,
    enriched_calls: &[EnrichedCall],
) -> CloudUsageSummary {
    let mut ledger = build_cloud_credit_ledger(cfg);
    let mut instances = Vec::new();
    let mut total_instance_cost = 0.0_f64;
    let mut total_net_cash = 0.0_f64;
    let mut total_deployed_calls = 0_u64;
    let mut total_deployed_tokens = 0_u64;
    let mut total_deployed_api = 0.0_f64;

    for inst in &cfg.deployed_instances {
        if !inst.enabled {
            continue;
        }
        let usage = match_instance_usage(inst, enriched_calls, &mut ledger);
        total_instance_cost += usage.instance_cost_usd;
        total_net_cash += usage.net_cash_usd;
        total_deployed_calls += usage.calls;
        total_deployed_tokens = total_deployed_tokens.saturating_add(usage.total_tokens);
        total_deployed_api += usage.hypothetical_api_usd;
        instances.push(usage);
    }

    let mut total_credit_pool = 0.0_f64;
    let mut total_credits_used = 0.0_f64;
    let mut claimed_used = 0.0_f64;
    let mut claimed_rem = 0.0_f64;
    let mut purchased_used = 0.0_f64;
    let mut purchased_rem = 0.0_f64;
    let mut allocations = Vec::with_capacity(ledger.len());
    for item in ledger {
        let rem = (item.original_usd - item.used_usd).max(0.0);
        total_credit_pool += item.original_usd;
        total_credits_used += item.used_usd;
        match item.kind {
            CreditKind::ClaimedFree => {
                claimed_used += item.used_usd;
                claimed_rem += rem;
            }
            CreditKind::PurchasedPrepaid => {
                purchased_used += item.used_usd;
                purchased_rem += rem;
            }
        }
        allocations.push(CreditBurnAllocation {
            source_id: item.id,
            original_usd: item.original_usd,
            used_usd: item.used_usd,
            remaining_usd: rem,
        });
    }

    CloudUsageSummary {
        total_credit_pool_usd: total_credit_pool,
        total_credits_used_usd: total_credits_used,
        total_credits_remaining_usd: (total_credit_pool - total_credits_used).max(0.0),
        claimed_used_usd: claimed_used,
        claimed_remaining_usd: claimed_rem,
        purchased_used_usd: purchased_used,
        purchased_remaining_usd: purchased_rem,
        total_instance_cost_usd: total_instance_cost,
        total_net_cash_usd: total_net_cash,
        total_deployed_calls,
        total_deployed_tokens,
        total_deployed_api_equiv_usd: total_deployed_api,
        allocations,
        instances,
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_actual_colab_usage(
    cfg: &ColabHostingConfig,
    enriched_calls: &[EnrichedCall],
    all_workspaces: &[Arc<WorkspaceTelemetry>],
    scope: &TrackerScope,
    filter_account: Option<&str>,
    filter_day_utc: Option<u64>,
    plan_store: &AccountPlanStore,
    colab_live: Option<&ColabLiveSnapshot>,
    colab_session_hint: Option<&ColabSessionHint>,
) -> ColabUsageSummary {
    struct ColabRtAcc<'a> {
        usage: ColabRuntimeUsage,
        raw_refs: Vec<&'a CallRecord>,
        sessions: BTreeSet<String>,
        models: BTreeSet<String>,
        live_cu_rate_sum: f64,
        live_cu_rate_count: u64,
        receipt_ref_cu_rate_sum: f64,
        receipt_ref_cu_rate_count: u64,
        measured_tok_s_sum: f64,
        measured_tok_s_count: u64,
        eff_output_tokens: u64,
        eff_elapsed_ms: u64,
    }

    let ws_routes: HashMap<&Path, &ColabRouteInfo> = all_workspaces
        .iter()
        .filter_map(|w| w.colab_route.as_ref().map(|r| (w.dir.as_path(), r)))
        .collect();

    let mut raw_refs: Vec<&CallRecord> = Vec::new();
    let mut calls = 0_u64;
    let mut total_tokens = 0_u64;
    let mut input_tokens = 0_u64;
    let mut cached_tokens = 0_u64;
    let mut cache_reported_input_tokens = 0_u64;
    let mut cache_reported_calls = 0_u64;
    let mut output_tokens = 0_u64;
    let mut elapsed_ms_total = 0_u64;
    let mut measured_tok_s_sum = 0.0_f64;
    let mut measured_tok_s_count = 0_u64;
    let mut eff_output_tokens = 0_u64;
    let mut eff_elapsed_ms = 0_u64;
    let mut hypothetical_api_usd = 0.0_f64;
    let mut net_cache_savings_usd = 0.0_f64;
    let mut latest_receipt_balance: Option<(u64, f64)> = None;
    let mut earliest_receipt_balance: Option<(u64, f64)> = None;
    let mut by_runtime: BTreeMap<String, ColabRtAcc<'_>> = BTreeMap::new();

    for ec in enriched_calls {
        if ec.billing_mode != BillingMode::ColabCompute {
            continue;
        }
        let c = ec.raw.as_ref();
        raw_refs.push(c);
        calls += 1;
        total_tokens = total_tokens.saturating_add(c.total_tokens);
        input_tokens = input_tokens.saturating_add(c.input_tokens);
        cached_tokens = cached_tokens.saturating_add(c.cached_input_tokens);
        if c.cache_reported {
            cache_reported_calls += 1;
            cache_reported_input_tokens =
                cache_reported_input_tokens.saturating_add(c.input_tokens);
        }
        output_tokens = output_tokens.saturating_add(c.output_tokens);
        if c.counts_for_inference_timing() {
            elapsed_ms_total = elapsed_ms_total.saturating_add(c.elapsed_ms);
            if c.output_tokens > 0 && c.elapsed_ms > 0 {
                eff_output_tokens = eff_output_tokens.saturating_add(c.output_tokens);
                eff_elapsed_ms = eff_elapsed_ms.saturating_add(c.elapsed_ms);
            }
            if let Some(tps) = c.measured_decode_tok_s {
                measured_tok_s_sum += tps;
                measured_tok_s_count += 1;
            }
        }
        hypothetical_api_usd += ec.market_equiv_usd;
        net_cache_savings_usd += ec.net_cache_savings_usd;

        let fallback_route = ws_routes.get(c.workspace_dir.as_path()).copied();
        let (
            accel,
            variant,
            high_mem,
            mem_gb,
            ram_gb,
            gpu_name,
            engine,
            bridge,
            session,
            cu_rate,
            cu_rate_is_live,
        ) = if let Some(rt) = &c.colab_runtime {
            let preset = colab_preset_for(&rt.accelerator, rt.high_mem);
            (
                preset
                    .map(|p| p.code.to_owned())
                    .unwrap_or_else(|| rt.accelerator.clone()),
                rt.variant.clone(),
                rt.high_mem,
                rt.memory_gb.or_else(|| preset.map(|p| p.memory_gb)),
                rt.system_ram_gb.or_else(|| preset.map(|p| p.system_ram_gb)),
                rt.gpu_name.clone(),
                rt.engine.clone().unwrap_or_else(|| "auto".to_owned()),
                rt.bridge_kind.clone(),
                rt.session_name.clone(),
                rt.cu_rate_per_hour,
                rt.cu_rate_is_live,
            )
        } else if let Some(route) = fallback_route {
            let preset = colab_preset_for(&route.accelerator, route.high_mem);
            let kind = RemoteAcceleratorKind::from_variant_and_name("", &route.accelerator);
            let var = match kind {
                RemoteAcceleratorKind::NvidiaGpu => "GPU",
                RemoteAcceleratorKind::GoogleTpu => "TPU",
                RemoteAcceleratorKind::CloudCpu => "CPU",
            };
            (
                preset
                    .map(|p| p.code.to_owned())
                    .unwrap_or_else(|| route.accelerator.to_ascii_uppercase()),
                var.to_owned(),
                route.high_mem,
                preset.map(|p| p.memory_gb),
                preset.map(|p| p.system_ram_gb),
                None,
                route.engine.clone(),
                None,
                route.session_name.clone(),
                None,
                false,
            )
        } else {
            (
                "GPU".to_owned(),
                "GPU".to_owned(),
                false,
                None,
                None,
                None,
                "auto".to_owned(),
                None,
                None,
                None,
                false,
            )
        };

        if let Some(bal) = c
            .colab_runtime
            .as_ref()
            .and_then(|rt| rt.cu_balance_snapshot)
        {
            let ts = c.updated_unix.max(c.created_unix);
            if latest_receipt_balance.is_none_or(|(prev_ts, _)| ts >= prev_ts) {
                latest_receipt_balance = Some((ts, bal));
            }
            if earliest_receipt_balance.is_none_or(|(prev_ts, _)| ts < prev_ts) {
                earliest_receipt_balance = Some((ts, bal));
            }
        }

        let rt_key = format!(
            "{}::{}::{}",
            accel.to_ascii_uppercase(),
            if high_mem { "high_mem" } else { "std" },
            engine.to_ascii_lowercase()
        );
        let entry = by_runtime.entry(rt_key).or_insert_with(|| ColabRtAcc {
            usage: ColabRuntimeUsage {
                accelerator: accel.clone(),
                variant: variant.clone(),
                high_mem,
                memory_gb: mem_gb,
                system_ram_gb: ram_gb,
                gpu_name: gpu_name.clone(),
                engine: engine.clone(),
                bridge_kind: bridge.clone(),
                ..Default::default()
            },
            raw_refs: Vec::new(),
            sessions: BTreeSet::new(),
            models: BTreeSet::new(),
            live_cu_rate_sum: 0.0,
            live_cu_rate_count: 0,
            receipt_ref_cu_rate_sum: 0.0,
            receipt_ref_cu_rate_count: 0,
            measured_tok_s_sum: 0.0,
            measured_tok_s_count: 0,
            eff_output_tokens: 0,
            eff_elapsed_ms: 0,
        });
        entry.raw_refs.push(c);
        if entry.usage.gpu_name.is_none() && gpu_name.is_some() {
            entry.usage.gpu_name = gpu_name;
        }
        if entry.usage.bridge_kind.is_none() && bridge.is_some() {
            entry.usage.bridge_kind = bridge;
        }
        if let Some(s) = session {
            entry.sessions.insert(s);
        }
        entry.models.insert(c.model.clone());
        entry.usage.calls += 1;
        entry.usage.total_tokens = entry.usage.total_tokens.saturating_add(c.total_tokens);
        entry.usage.input_tokens = entry.usage.input_tokens.saturating_add(c.input_tokens);
        entry.usage.cached_tokens = entry
            .usage
            .cached_tokens
            .saturating_add(c.cached_input_tokens);
        if c.cache_reported {
            entry.usage.cache_reported_calls += 1;
            entry.usage.cache_reported_input_tokens = entry
                .usage
                .cache_reported_input_tokens
                .saturating_add(c.input_tokens);
        }
        entry.usage.output_tokens = entry.usage.output_tokens.saturating_add(c.output_tokens);
        if c.counts_for_inference_timing() {
            entry.usage.elapsed_ms_total =
                entry.usage.elapsed_ms_total.saturating_add(c.elapsed_ms);
            if c.output_tokens > 0 && c.elapsed_ms > 0 {
                entry.eff_output_tokens = entry.eff_output_tokens.saturating_add(c.output_tokens);
                entry.eff_elapsed_ms = entry.eff_elapsed_ms.saturating_add(c.elapsed_ms);
            }
            if let Some(tps) = c.measured_decode_tok_s {
                entry.measured_tok_s_sum += tps;
                entry.measured_tok_s_count += 1;
            }
        }
        if let Some(rate) = cu_rate.filter(|r| r.is_finite() && *r > 0.0) {
            if cu_rate_is_live {
                entry.live_cu_rate_sum += rate;
                entry.live_cu_rate_count += 1;
            } else {
                entry.receipt_ref_cu_rate_sum += rate;
                entry.receipt_ref_cu_rate_count += 1;
            }
        }
        entry.usage.hypothetical_api_usd += ec.market_equiv_usd;
    }

    let persisted_snap = plan_store
        .latest
        .values()
        .filter(|s| s.provider_kind == "google_colab")
        .max_by_key(|s| s.retrieved_unix)
        .or_else(|| {
            plan_store
                .monthly
                .values()
                .filter(|s| s.provider_kind == "google_colab")
                .max_by_key(|s| s.retrieved_unix)
        });

    let actively_disconnected = colab_live.is_some_and(|s| !s.connected);
    let actively_signed_out = colab_live.is_some_and(|s| {
        !s.connected && s.status_summary.to_ascii_lowercase().contains("signed out")
    });
    let live_connected = colab_live.filter(|s| s.connected);
    let live_account_email = if actively_signed_out {
        colab_live.and_then(|s| s.email.clone())
    } else {
        live_connected
            .and_then(|s| s.email.clone())
            .or_else(|| colab_live.and_then(|s| s.email.clone()))
            .or_else(|| persisted_snap.and_then(|s| s.account_identity.clone()))
            .or_else(|| colab_session_hint.and_then(|h| h.email.clone()))
    };
    let live_balance_cu = if actively_disconnected {
        None
    } else {
        live_connected
            .and_then(|s| s.balance_compute_units)
            .or_else(|| persisted_snap.and_then(|s| s.remaining_cu.or(s.payg_remaining_cu)))
            .or_else(|| latest_receipt_balance.map(|(_, b)| b))
    };
    let live_consumption_rate_hourly = live_connected.and_then(|s| s.consumption_rate_hourly);
    let live_active_assignments = live_connected.and_then(|s| s.active_assignments);
    let live_probed_unix = if actively_disconnected {
        colab_live.map(|s| s.retrieved_unix)
    } else {
        live_connected
            .map(|s| s.retrieved_unix)
            .or_else(|| persisted_snap.map(|s| s.retrieved_unix))
    };

    let has_user_plan = cfg.has_explicit_plan();
    let (cfg_label, cfg_monthly, cfg_included_cu) = cfg.effective_plan_details();
    let plan_label = if has_user_plan {
        Some(cfg_label)
    } else if live_connected.is_some() || (!actively_disconnected && persisted_snap.is_some()) {
        Some("Google Colab CLI".to_owned())
    } else {
        None
    };
    let plan_monthly_usd = if has_user_plan { cfg_monthly } else { None };
    let included_monthly_cu = if has_user_plan { cfg_included_cu } else { None };
    let is_free_plan = plan_monthly_usd.is_some_and(|m| m <= 0.0);

    let usd_per_cu = cfg.effective_usd_per_cu();
    let rt_count = by_runtime.len();
    let live_rate_opt = live_connected
        .and_then(|s| s.consumption_rate_hourly)
        .filter(|r| r.is_finite() && *r > 0.0);

    let mut runtimes: Vec<ColabRuntimeUsage> = by_runtime
        .into_values()
        .map(|mut acc| {
            acc.usage.session_names = acc.sessions.into_iter().collect();
            acc.usage.models_observed = acc.models.into_iter().collect();
            acc.usage.active_hours = estimate_active_hours(&acc.raw_refs);
            if acc.live_cu_rate_count > 0 {
                acc.usage.cu_rate_per_hour =
                    acc.live_cu_rate_sum / acc.live_cu_rate_count as f64;
                acc.usage.cu_rate_is_live = true;
            } else if rt_count == 1 && live_rate_opt.is_some() {
                acc.usage.cu_rate_per_hour = live_rate_opt.unwrap_or(0.0);
                acc.usage.cu_rate_is_live = true;
            } else if acc.receipt_ref_cu_rate_count > 0 {
                acc.usage.cu_rate_per_hour =
                    acc.receipt_ref_cu_rate_sum / acc.receipt_ref_cu_rate_count as f64;
                acc.usage.cu_rate_is_live = false;
            } else {
                acc.usage.cu_rate_per_hour =
                    colab_preset_for(&acc.usage.accelerator, acc.usage.high_mem)
                        .map(|p| p.ref_cu_per_hour)
                        .unwrap_or(0.0);
                acc.usage.cu_rate_is_live = false;
            }
            acc.usage.estimated_cu_burned = acc.usage.active_hours * acc.usage.cu_rate_per_hour;
            acc.usage.estimated_cu_cost_usd = if is_free_plan {
                0.0
            } else {
                acc.usage.estimated_cu_burned * usd_per_cu
            };
            acc.usage.avg_measured_decode_tok_s = (acc.measured_tok_s_count > 0)
                .then_some(acc.measured_tok_s_sum / acc.measured_tok_s_count as f64);
            acc.usage.effective_output_tok_s =
                (acc.eff_output_tokens > 0 && acc.eff_elapsed_ms > 0)
                    .then_some(acc.eff_output_tokens as f64 / (acc.eff_elapsed_ms as f64 / 1000.0));
            acc.usage
        })
        .collect();
    runtimes.sort_by_key(|a| std::cmp::Reverse(a.total_tokens));

    let scope_has_colab_workspace = all_workspaces.iter().any(|w| {
        w.is_colab_cli_configured
            && match scope {
                TrackerScope::Global => true,
                TrackerScope::Workspace(p) => &w.dir == p,
                TrackerScope::Task { workspace, .. } => &w.dir == workspace,
            }
    });
    let allow_manual_hours = calls > 0
        || (scope_has_colab_workspace
            && filter_account.is_none()
            && filter_day_utc.is_none());
    let manual_hours = if cfg.manual_runtime_hours.is_finite() {
        cfg.manual_runtime_hours.max(0.0)
    } else {
        0.0
    };
    let use_manual = cfg.use_manual_hours && allow_manual_hours;

    let active_hours = estimate_active_hours(&raw_refs);
    let billed_hours = if use_manual {
        manual_hours
    } else {
        active_hours
    };
    let raw_cu_burned: f64 = runtimes
        .iter()
        .map(|rt| rt.estimated_cu_burned)
        .fold(0.0_f64, |acc, v| acc + v);
    let mut estimated_cu_burned = if use_manual {
        if active_hours > 1e-6 && raw_cu_burned > 0.0 {
            raw_cu_burned * (billed_hours / active_hours)
        } else if billed_hours > 0.0 {
            let fallback_rate = runtimes
                .first()
                .map(|rt| rt.cu_rate_per_hour)
                .filter(|r| *r > 0.0)
                .or(live_rate_opt)
                .or_else(|| {
                    all_workspaces
                        .iter()
                        .filter(|w| match scope {
                            TrackerScope::Global => true,
                            TrackerScope::Workspace(p) => &w.dir == p,
                            TrackerScope::Task { workspace, .. } => &w.dir == workspace,
                        })
                        .find_map(|w| w.colab_route.as_ref())
                        .and_then(|r| colab_preset_for(&r.accelerator, r.high_mem))
                        .map(|p| p.ref_cu_per_hour)
                })
                .unwrap_or(1.96);
            billed_hours * fallback_rate
        } else {
            0.0
        }
    } else {
        raw_cu_burned
    };
    if !estimated_cu_burned.is_finite() || estimated_cu_burned.abs() < 1e-9 {
        estimated_cu_burned = 0.0;
    }
    let estimated_cu_cost_usd = if is_free_plan {
        0.0
    } else {
        estimated_cu_burned * usd_per_cu
    };
    let effective_usd_per_m_tokens = (total_tokens > 0)
        .then_some(estimated_cu_cost_usd * 1_000_000.0 / total_tokens as f64);
    let avg_measured_decode_tok_s =
        (measured_tok_s_count > 0).then_some(measured_tok_s_sum / measured_tok_s_count as f64);
    let effective_output_tok_s = (eff_output_tokens > 0 && eff_elapsed_ms > 0)
        .then_some(eff_output_tokens as f64 / (eff_elapsed_ms as f64 / 1000.0));
    let cu_balance_first = earliest_receipt_balance.map(|(_, b)| b);
    let cu_balance_last = latest_receipt_balance.map(|(_, b)| b);
    // Balance drop across distinct receipt snapshots (ignores top-ups that raise the balance).
    let observed_cu_delta = match (earliest_receipt_balance, latest_receipt_balance) {
        (Some((t0, first)), Some((t1, last))) if t1 > t0 && first >= last => Some(first - last),
        _ => None,
    };

    ColabUsageSummary {
        calls,
        total_tokens,
        input_tokens,
        cached_tokens,
        cache_reported_input_tokens,
        cache_reported_calls,
        output_tokens,
        elapsed_ms_total,
        active_hours,
        billed_hours,
        estimated_cu_burned,
        estimated_cu_cost_usd,
        hypothetical_api_usd,
        net_cache_savings_usd,
        savings_vs_api_usd: hypothetical_api_usd - estimated_cu_cost_usd,
        effective_usd_per_m_tokens,
        avg_measured_decode_tok_s,
        effective_output_tok_s,
        live_account_email,
        live_balance_cu,
        live_consumption_rate_hourly,
        live_active_assignments,
        live_probed_unix,
        cu_balance_first,
        cu_balance_last,
        observed_cu_delta,
        included_monthly_cu,
        plan_label,
        plan_monthly_usd,
        runtimes,
    }
}

fn populate_per_account_colab_cu(
    accounts: &mut [AccountRow],
    enriched_calls: &[EnrichedCall],
    all_workspaces: &[Arc<WorkspaceTelemetry>],
    cfg: &ColabHostingConfig,
    colab_summary: &ColabUsageSummary,
    colab_live: Option<&ColabLiveSnapshot>,
) {
    let colab_indices: Vec<usize> = accounts
        .iter()
        .enumerate()
        .filter_map(|(idx, a)| (a.billing_mode == BillingMode::ColabCompute).then_some(idx))
        .collect();
    if colab_indices.is_empty() {
        return;
    }
    if colab_indices.len() == 1 {
        let acct = &mut accounts[colab_indices[0]];
        acct.colab_estimated_cu_burned = colab_summary.estimated_cu_burned;
        acct.colab_estimated_cu_cost_usd = colab_summary.estimated_cu_cost_usd;
        return;
    }

    let ws_routes: HashMap<&Path, &ColabRouteInfo> = all_workspaces
        .iter()
        .filter_map(|w| w.colab_route.as_ref().map(|r| (w.dir.as_path(), r)))
        .collect();
    let live_rate_opt = colab_live
        .filter(|s| s.connected)
        .and_then(|s| s.consumption_rate_hourly)
        .filter(|r| r.is_finite() && *r > 0.0);

    struct AcctRtAcc<'a> {
        accelerator: String,
        high_mem: bool,
        raw_refs: Vec<&'a CallRecord>,
        live_rate_sum: f64,
        live_rate_count: u64,
        ref_rate_sum: f64,
        ref_rate_count: u64,
    }

    let mut per_acct_rts: HashMap<&str, BTreeMap<String, AcctRtAcc<'_>>> = HashMap::new();
    for ec in enriched_calls {
        if ec.billing_mode != BillingMode::ColabCompute {
            continue;
        }
        let c = ec.raw.as_ref();
        let fallback_route = ws_routes.get(c.workspace_dir.as_path()).copied();
        let (accel, high_mem, engine, cu_rate, cu_rate_is_live) =
            if let Some(rt) = &c.colab_runtime {
                let preset = colab_preset_for(&rt.accelerator, rt.high_mem);
                (
                    preset
                        .map(|p| p.code.to_owned())
                        .unwrap_or_else(|| rt.accelerator.clone()),
                    rt.high_mem,
                    rt.engine.clone().unwrap_or_else(|| "auto".to_owned()),
                    rt.cu_rate_per_hour,
                    rt.cu_rate_is_live,
                )
            } else if let Some(route) = fallback_route {
                let preset = colab_preset_for(&route.accelerator, route.high_mem);
                (
                    preset
                        .map(|p| p.code.to_owned())
                        .unwrap_or_else(|| route.accelerator.to_ascii_uppercase()),
                    route.high_mem,
                    route.engine.clone(),
                    None,
                    false,
                )
            } else {
                ("GPU".to_owned(), false, "auto".to_owned(), None, false)
            };
        let rt_key = format!(
            "{}::{}::{}",
            accel.to_ascii_uppercase(),
            if high_mem { "high_mem" } else { "std" },
            engine.to_ascii_lowercase()
        );
        let rt_map = per_acct_rts.entry(c.account_key.as_str()).or_default();
        let entry = rt_map.entry(rt_key).or_insert_with(|| AcctRtAcc {
            accelerator: accel,
            high_mem,
            raw_refs: Vec::new(),
            live_rate_sum: 0.0,
            live_rate_count: 0,
            ref_rate_sum: 0.0,
            ref_rate_count: 0,
        });
        entry.raw_refs.push(c);
        if let Some(rate) = cu_rate.filter(|r| r.is_finite() && *r > 0.0) {
            if cu_rate_is_live {
                entry.live_rate_sum += rate;
                entry.live_rate_count += 1;
            } else {
                entry.ref_rate_sum += rate;
                entry.ref_rate_count += 1;
            }
        }
    }

    let mut raw_cu_by_idx: Vec<(usize, f64)> = Vec::with_capacity(colab_indices.len());
    let mut sum_raw_cu = 0.0_f64;
    for &idx in &colab_indices {
        let key = accounts[idx].account_key.as_str();
        let cu = if let Some(rt_map) = per_acct_rts.get(key) {
            rt_map
                .values()
                .map(|acc| {
                    let hrs = estimate_active_hours(&acc.raw_refs);
                    let rate = if acc.live_rate_count > 0 {
                        acc.live_rate_sum / acc.live_rate_count as f64
                    } else if colab_summary.runtimes.len() == 1 && live_rate_opt.is_some() {
                        live_rate_opt.unwrap_or(0.0)
                    } else if acc.ref_rate_count > 0 {
                        acc.ref_rate_sum / acc.ref_rate_count as f64
                    } else {
                        colab_preset_for(&acc.accelerator, acc.high_mem)
                            .map(|p| p.ref_cu_per_hour)
                            .unwrap_or(0.0)
                    };
                    hrs * rate
                })
                .sum::<f64>()
        } else {
            0.0
        };
        sum_raw_cu += cu;
        raw_cu_by_idx.push((idx, cu));
    }

    let is_free_plan = colab_summary.plan_monthly_usd.is_some_and(|m| m <= 0.0);
    let usd_per_cu = cfg.effective_usd_per_cu();
    let total_elapsed: u64 = colab_indices
        .iter()
        .map(|&i| accounts[i].metrics.elapsed_ms_total)
        .sum();
    let total_calls: u64 = colab_indices
        .iter()
        .map(|&i| accounts[i].metrics.calls)
        .sum();
    let use_manual_scale = cfg.use_manual_hours && colab_summary.estimated_cu_burned > 0.0;

    for (idx, raw_cu) in raw_cu_by_idx {
        let acct_cu = if use_manual_scale {
            if sum_raw_cu > 1e-9 {
                colab_summary.estimated_cu_burned * (raw_cu / sum_raw_cu)
            } else if total_elapsed > 0 {
                colab_summary.estimated_cu_burned
                    * (accounts[idx].metrics.elapsed_ms_total as f64 / total_elapsed as f64)
            } else if total_calls > 0 {
                colab_summary.estimated_cu_burned
                    * (accounts[idx].metrics.calls as f64 / total_calls as f64)
            } else {
                colab_summary.estimated_cu_burned / colab_indices.len() as f64
            }
        } else {
            raw_cu
        };
        accounts[idx].colab_estimated_cu_burned = acct_cu;
        accounts[idx].colab_estimated_cu_cost_usd = if is_free_plan {
            0.0
        } else {
            acct_cu * usd_per_cu
        };
    }
}

struct LocalModelAcc {
    usage: LocalModelUsage,
    measured_tok_s_sum: f64,
    measured_tok_s_count: u64,
    eff_output_tokens: u64,
    eff_elapsed_ms: u64,
}

fn accumulate_local_model_call(entry: &mut LocalModelAcc, c: &CallRecord, market_equiv_usd: f64) {
    entry.usage.calls += 1;
    entry.usage.total_tokens = entry.usage.total_tokens.saturating_add(c.total_tokens);
    entry.usage.input_tokens = entry.usage.input_tokens.saturating_add(c.input_tokens);
    entry.usage.cached_tokens = entry
        .usage
        .cached_tokens
        .saturating_add(c.cached_input_tokens);
    if c.cache_reported {
        entry.usage.cache_reported_calls += 1;
        entry.usage.cache_reported_input_tokens = entry
            .usage
            .cache_reported_input_tokens
            .saturating_add(c.input_tokens);
    }
    entry.usage.output_tokens = entry.usage.output_tokens.saturating_add(c.output_tokens);
    if c.counts_for_inference_timing() {
        entry.usage.elapsed_ms_total = entry.usage.elapsed_ms_total.saturating_add(c.elapsed_ms);
        if c.output_tokens > 0 && c.elapsed_ms > 0 {
            entry.eff_output_tokens = entry.eff_output_tokens.saturating_add(c.output_tokens);
            entry.eff_elapsed_ms = entry.eff_elapsed_ms.saturating_add(c.elapsed_ms);
        }
        if let Some(tps) = c.measured_decode_tok_s {
            entry.measured_tok_s_sum += tps;
            entry.measured_tok_s_count += 1;
        }
    }
    entry.usage.hypothetical_api_usd += market_equiv_usd;
}

fn aggregate_local_hosting(
    cfg: &LocalHostingConfig,
    enriched_calls: &[EnrichedCall],
) -> LocalUsageSummary {
    let mut raw_refs: Vec<&CallRecord> = Vec::new();
    let mut calls = 0_u64;
    let mut total_tokens = 0_u64;
    let mut input_tokens = 0_u64;
    let mut cached_tokens = 0_u64;
    let mut cache_reported_input_tokens = 0_u64;
    let mut cache_reported_calls = 0_u64;
    let mut output_tokens = 0_u64;
    let mut elapsed_ms_total = 0_u64;
    let mut measured_tok_s_sum = 0.0_f64;
    let mut measured_tok_s_count = 0_u64;
    let mut eff_output_tokens = 0_u64;
    let mut eff_elapsed_ms = 0_u64;
    let mut hypothetical_api_usd = 0.0_f64;
    let mut net_cache_savings_usd = 0.0_f64;
    let mut by_model: BTreeMap<String, LocalModelAcc> = BTreeMap::new();

    for ec in enriched_calls {
        if ec.billing_mode != BillingMode::LocalSelfHosted {
            continue;
        }
        let c = ec.raw.as_ref();
        raw_refs.push(c);
        calls += 1;
        total_tokens = total_tokens.saturating_add(c.total_tokens);
        input_tokens = input_tokens.saturating_add(c.input_tokens);
        cached_tokens = cached_tokens.saturating_add(c.cached_input_tokens);
        if c.cache_reported {
            cache_reported_calls += 1;
            cache_reported_input_tokens =
                cache_reported_input_tokens.saturating_add(c.input_tokens);
        }
        output_tokens = output_tokens.saturating_add(c.output_tokens);
        if c.counts_for_inference_timing() {
            elapsed_ms_total = elapsed_ms_total.saturating_add(c.elapsed_ms);
            if c.output_tokens > 0 && c.elapsed_ms > 0 {
                eff_output_tokens = eff_output_tokens.saturating_add(c.output_tokens);
                eff_elapsed_ms = eff_elapsed_ms.saturating_add(c.elapsed_ms);
            }
            if let Some(tps) = c.measured_decode_tok_s {
                measured_tok_s_sum += tps;
                measured_tok_s_count += 1;
            }
        }
        hypothetical_api_usd += ec.market_equiv_usd;
        net_cache_savings_usd += ec.net_cache_savings_usd;

        let entry = by_model
            .entry(c.model.clone())
            .or_insert_with(|| LocalModelAcc {
                usage: LocalModelUsage {
                    model: c.model.clone(),
                    ..Default::default()
                },
                measured_tok_s_sum: 0.0,
                measured_tok_s_count: 0,
                eff_output_tokens: 0,
                eff_elapsed_ms: 0,
            });
        accumulate_local_model_call(entry, c, ec.market_equiv_usd);
    }

    let active_hours = estimate_local_inference_hours(&raw_refs);
    let billed_hours = if cfg.use_manual_hours {
        cfg.manual_hours.max(0.0)
    } else {
        active_hours
    };
    let actual_power_usd = billed_hours * cfg.hourly_power_usd();
    let effective_usd_per_m_tokens =
        (total_tokens > 0).then_some(actual_power_usd * 1_000_000.0 / total_tokens as f64);
    let avg_measured_decode_tok_s =
        (measured_tok_s_count > 0).then_some(measured_tok_s_sum / measured_tok_s_count as f64);
    let effective_output_tok_s = (eff_output_tokens > 0 && eff_elapsed_ms > 0)
        .then_some(eff_output_tokens as f64 / (eff_elapsed_ms as f64 / 1000.0));
    let mut models: Vec<LocalModelUsage> = by_model
        .into_values()
        .map(|mut acc| {
            acc.usage.avg_measured_decode_tok_s = (acc.measured_tok_s_count > 0)
                .then_some(acc.measured_tok_s_sum / acc.measured_tok_s_count as f64);
            acc.usage.effective_output_tok_s = (acc.eff_output_tokens > 0 && acc.eff_elapsed_ms > 0)
                .then_some(acc.eff_output_tokens as f64 / (acc.eff_elapsed_ms as f64 / 1000.0));
            acc.usage
        })
        .collect();
    models.sort_by_key(|a| std::cmp::Reverse(a.total_tokens));

    LocalUsageSummary {
        calls,
        total_tokens,
        input_tokens,
        cached_tokens,
        cache_reported_input_tokens,
        cache_reported_calls,
        output_tokens,
        elapsed_ms_total,
        avg_measured_decode_tok_s,
        effective_output_tok_s,
        active_hours,
        billed_hours,
        actual_power_usd,
        hypothetical_api_usd,
        net_cache_savings_usd,
        savings_vs_api_usd: hypothetical_api_usd - actual_power_usd,
        effective_usd_per_m_tokens,
        models,
    }
}

fn aggregate_daily_series(
    calls: &[PrecomputedCall<'_>],
    acct_list: &[(String, Option<String>)],
) -> Vec<DayBucket> {
    struct DayAcc {
        day_start: u64,
        first: u64,
        last: u64,
        calls: u64,
        tokens: u64,
        cached: u64,
        actual_usd: f64,
        unreported_cost_calls: u64,
        unreported_token_calls: u64,
        market_usd: f64,
        rl: u64,
        colab_dc: u64,
        accounts: BTreeSet<String>,
        purpose_tokens: BTreeMap<String, u64>,
    }
    let mut map: BTreeMap<u64, DayAcc> = BTreeMap::new();
    for pc in calls {
        let c = pc.call;
        if c.created_unix == 0 {
            continue;
        }
        let day_start = c.created_unix - (c.created_unix % 86_400);
        let acct_disp = &acct_list[pc.acct_idx].0;
        let c_end = c.updated_unix.max(c.created_unix);
        let acc = map.entry(day_start).or_insert_with(|| DayAcc {
            day_start,
            first: c.created_unix,
            last: c_end,
            calls: 0,
            tokens: 0,
            cached: 0,
            actual_usd: 0.0,
            unreported_cost_calls: 0,
            unreported_token_calls: 0,
            market_usd: 0.0,
            rl: 0,
            colab_dc: 0,
            accounts: BTreeSet::new(),
            purpose_tokens: BTreeMap::new(),
        });
        acc.first = acc.first.min(c.created_unix);
        acc.last = acc.last.max(c_end);
        acc.calls += 1;
        acc.tokens = acc.tokens.saturating_add(c.total_tokens);
        acc.cached = acc.cached.saturating_add(c.cached_input_tokens);
        acc.actual_usd += pc.effective_actual;
        if pc.cost_observation.is_unknown() {
            acc.unreported_cost_calls += 1;
        }
        if !c.tokens_reported && c.state != "abandoned_preparation" {
            acc.unreported_token_calls += 1;
        }
        acc.market_usd += pc.breakdown.market_equiv_usd;
        if c.is_colab_disconnect {
            acc.colab_dc += 1;
        } else if !c.is_local_acp_pacing && (c.is_rate_limit || c.is_quota_error) {
            acc.rl += 1;
        }
        acc.accounts.insert(acct_disp.clone());
        *acc.purpose_tokens.entry(c.work_title.clone()).or_insert(0) += c.total_tokens.max(1);
    }

    map.into_values()
        .map(|d| {
            let purposes_count = d.purpose_tokens.len();
            let primary_purpose = d
                .purpose_tokens
                .into_iter()
                .max_by_key(|(_, v)| *v)
                .map(|(k, _)| k)
                .unwrap_or_else(|| "General work".to_owned());
            DayBucket {
                day_start_unix: d.day_start,
                day_label: fmt_utc_date(d.day_start),
                first_unix: d.first,
                last_unix: d.last,
                calls: d.calls,
                tokens: d.tokens,
                cached_tokens: d.cached,
                actual_usd: d.actual_usd,
                unreported_cost_calls: d.unreported_cost_calls,
                unreported_token_calls: d.unreported_token_calls,
                market_usd: d.market_usd,
                rate_limited: d.rl,
                colab_disconnects: d.colab_dc,
                accounts: d.accounts.into_iter().collect(),
                primary_purpose,
                purposes_count,
            }
        })
        .collect()
}

fn build_flow_graph(
    accounts: &[AccountRow],
    models: &[ModelRow],
    tasks: &[TaskRow],
    acct_model: &FlowAcctModelMap,
    model_purpose: &FlowModelPurposeMap,
    flow_triples: &FlowTripleSet,
) -> FlowGraph {
    let top_accounts: Vec<&AccountRow> = accounts.iter().take(6).collect();
    let top_models: Vec<&ModelRow> = models.iter().take(6).collect();
    // Sort tasks by token volume for the ribbon visual so the biggest spend drivers sit on top!
    let mut tasks_by_vol: Vec<&TaskRow> = tasks.iter().collect();
    tasks_by_vol.sort_by_key(|a| std::cmp::Reverse(a.metrics.total_tokens));
    let top_tasks: Vec<&TaskRow> = tasks_by_vol.into_iter().take(6).collect();

    // Detect colliding purpose titles (normalized first 24 chars) so separate runs are disambiguated cleanly!
    let mut prefix_counts: HashMap<String, usize> = HashMap::new();
    for t in &top_tasks {
        let key: String = t
            .work_title
            .to_ascii_lowercase()
            .chars()
            .take(24)
            .collect();
        *prefix_counts.entry(key).or_insert(0) += 1;
    }

    let mut acct_idx: HashMap<&str, usize> = HashMap::new();
    let flow_accounts: Vec<FlowNode> = top_accounts
        .iter()
        .enumerate()
        .map(|(i, a)| {
            acct_idx.insert(a.account_key.as_str(), i);
            FlowNode {
                id: a.account_key.clone(),
                title: a.display_name.clone(),
                subtitle: format!("{} · {}", a.billing_mode.short_badge(), a.short_hash),
                billing_mode: Some(a.billing_mode),
                tokens: a.metrics.total_tokens,
                input_tokens: a.metrics.input_tokens,
                cache_reported_input_tokens: a.metrics.cache_reported_input_tokens,
                cached_tokens: a.metrics.cached_input_tokens,
                market_usd: a.metrics.market_equiv_usd,
                actual_usd: a.metrics.actual_billed_usd,
                unreported_cost_calls: a.metrics.unreported_cost_calls,
                unreported_token_calls: a.metrics.unreported_token_calls,
                calls: a.metrics.calls,
                span_label: fmt_span(a.first_used_unix, a.last_used_unix),
                quota_blocked: a.quota_blocked_now,
                workspace_dir: None,
                work_id: None,
                actor_key: None,
                actor_label: None,
            }
        })
        .collect();

    let mut model_name_counts: HashMap<&str, usize> = HashMap::new();
    for m in &top_models {
        *model_name_counts.entry(m.model.as_str()).or_insert(0) += 1;
    }

    let mut model_idx: HashMap<(String, String), usize> = HashMap::new();
    let flow_models: Vec<FlowNode> = top_models
        .iter()
        .enumerate()
        .map(|(i, m)| {
            model_idx.insert((m.model.clone(), m.provider_label.clone()), i);
            let dup_model = model_name_counts.get(m.model.as_str()).copied().unwrap_or(0) > 1;
            let title = if dup_model {
                format!("{} · {}", m.model, m.provider_label)
            } else {
                m.model.clone()
            };
            let subtitle = if dup_model {
                format!("{} · {}", m.provider_label, m.rate_source.label())
            } else {
                m.rate_source.label().to_owned()
            };
            FlowNode {
                id: format!("{}::{}", m.provider_label, m.model),
                title,
                subtitle,
                billing_mode: Some(m.billing_mode),
                tokens: m.metrics.total_tokens,
                input_tokens: m.metrics.input_tokens,
                cache_reported_input_tokens: m.metrics.cache_reported_input_tokens,
                cached_tokens: m.metrics.cached_input_tokens,
                market_usd: m.metrics.market_equiv_usd,
                actual_usd: m.metrics.actual_billed_usd,
                unreported_cost_calls: m.metrics.unreported_cost_calls,
                unreported_token_calls: m.metrics.unreported_token_calls,
                calls: m.metrics.calls,
                span_label: fmt_span(m.first_unix, m.last_unix),
                quota_blocked: false,
                workspace_dir: None,
                work_id: None,
                actor_key: None,
                actor_label: None,
            }
        })
        .collect();

    let mut task_idx: HashMap<(PathBuf, String), usize> = HashMap::new();
    let flow_purposes: Vec<FlowNode> = top_tasks
        .iter()
        .enumerate()
        .map(|(i, t)| {
            task_idx.insert((t.workspace_dir.clone(), t.work_id.clone()), i);
            let pkey: String = t
                .work_title
                .to_ascii_lowercase()
                .chars()
                .take(24)
                .collect();
            let title = if prefix_counts.get(&pkey).copied().unwrap_or(0) > 1 {
                let parts: Vec<&str> = t.workspace_name.split('-').collect();
                let raw_tail = match parts.as_slice() {
                    [.., prev, last] if last.len() <= 2 => format!("{prev}-{last}"),
                    [.., last] => (*last).to_owned(),
                    [] => t.workspace_name.clone(),
                };
                let tail: String = raw_tail
                    .chars()
                    .rev()
                    .take(10)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                let max_head = 34usize.saturating_sub(tail.len() + 4);
                let short_t: String = t.work_title.chars().take(max_head).collect();
                if t.work_title.chars().count() > max_head {
                    format!("{short_t}… [{tail}]")
                } else {
                    format!("{} [{tail}]", t.work_title)
                }
            } else {
                t.work_title.clone()
            };
            FlowNode {
                id: t.work_id.clone(),
                title,
                subtitle: t.workspace_name.clone(),
                billing_mode: None,
                tokens: t.metrics.total_tokens,
                input_tokens: t.metrics.input_tokens,
                cache_reported_input_tokens: t.metrics.cache_reported_input_tokens,
                cached_tokens: t.metrics.cached_input_tokens,
                market_usd: t.metrics.market_equiv_usd,
                actual_usd: t.metrics.actual_billed_usd,
                unreported_cost_calls: t.metrics.unreported_cost_calls,
                unreported_token_calls: t.metrics.unreported_token_calls,
                calls: t.metrics.calls,
                span_label: fmt_span(t.first_call_unix, t.last_call_unix),
                quota_blocked: t.quota_blocked_now,
                workspace_dir: Some(t.workspace_dir.clone()),
                work_id: Some(t.work_id.clone()),
                actor_key: None,
                actor_label: None,
            }
        })
        .collect();

    let mut acct_to_model = Vec::new();
    for ((ak, mkey), acc) in acct_model {
        if let (Some(&fi), Some(&ti)) = (acct_idx.get(ak.as_str()), model_idx.get(mkey)) {
            acct_to_model.push(FlowLink {
                from_idx: fi,
                to_idx: ti,
                tokens: acc.tokens,
                input_tokens: acc.input_tokens,
                cache_reported_input_tokens: acc.cache_reported_input_tokens,
                cached_tokens: acc.cached_tokens,
                calls: acc.calls,
                failed_calls: acc.failed_calls,
            });
        }
    }

    let mut model_to_purpose = Vec::new();
    for ((mkey, tkey), acc) in model_purpose {
        if let (Some(&fi), Some(&ti)) = (model_idx.get(mkey), task_idx.get(tkey)) {
            model_to_purpose.push(FlowLink {
                from_idx: fi,
                to_idx: ti,
                tokens: acc.tokens,
                input_tokens: acc.input_tokens,
                cache_reported_input_tokens: acc.cache_reported_input_tokens,
                cached_tokens: acc.cached_tokens,
                calls: acc.calls,
                failed_calls: acc.failed_calls,
            });
        }
    }

    let mut triples = Vec::new();
    for (ak, mkey, tkey) in flow_triples {
        if let (Some(&ai), Some(&mi), Some(&pi)) = (
            acct_idx.get(ak.as_str()),
            model_idx.get(mkey),
            task_idx.get(tkey),
        ) {
            triples.push((ai, mi, pi));
        }
    }

    FlowGraph {
        accounts: flow_accounts,
        models: flow_models,
        purposes: flow_purposes,
        acct_to_model,
        model_to_purpose,
        triples,
    }
}

fn build_persona_flow_graph(
    base: &FlowGraph,
    accounts: &[AccountRow],
    models: &[ModelRow],
    personas: &[PersonaRow],
    model_persona: &FlowModelPersonaMap,
    persona_triples: &FlowPersonaTripleSet,
) -> FlowGraph {
    let acct_idx: HashMap<&str, usize> = accounts
        .iter()
        .take(6)
        .enumerate()
        .map(|(i, a)| (a.account_key.as_str(), i))
        .collect();
    let acct_quota_blocked: BTreeSet<&str> = accounts
        .iter()
        .filter(|a| a.quota_blocked_now)
        .map(|a| a.account_key.as_str())
        .collect();
    let model_idx: HashMap<(String, String), usize> = models
        .iter()
        .take(6)
        .enumerate()
        .map(|(i, m)| ((m.model.clone(), m.provider_label.clone()), i))
        .collect();

    let mut per_idx: HashMap<(String, String), usize> = HashMap::new();
    let flow_personas: Vec<FlowNode> = personas
        .iter()
        .take(6)
        .enumerate()
        .map(|(i, per)| {
            per_idx.insert((per.workspace_name.clone(), per.actor.clone()), i);
            let blocked_now = acct_quota_blocked.contains(per.account_key.as_str())
                && (per.metrics.rate_limited_429 > 0 || per.metrics.quota_hits > 0);
            FlowNode {
                id: format!("{}::{}", per.workspace_name, per.actor),
                title: per.actor_label.clone(),
                subtitle: per.workspace_name.clone(),
                billing_mode: None,
                tokens: per.metrics.total_tokens,
                input_tokens: per.metrics.input_tokens,
                cache_reported_input_tokens: per.metrics.cache_reported_input_tokens,
                cached_tokens: per.metrics.cached_input_tokens,
                market_usd: per.metrics.market_equiv_usd,
                actual_usd: per.metrics.actual_billed_usd,
                unreported_cost_calls: per.metrics.unreported_cost_calls,
                unreported_token_calls: per.metrics.unreported_token_calls,
                calls: per.metrics.calls,
                span_label: fmt_span(per.first_unix, per.last_unix),
                quota_blocked: blocked_now,
                workspace_dir: None,
                work_id: None,
                actor_key: Some(per.actor.clone()),
                actor_label: Some(per.actor_label.clone()),
            }
        })
        .collect();

    let mut model_to_purpose = Vec::new();
    for ((mkey, pkey), acc) in model_persona {
        if let (Some(&fi), Some(&ti)) = (model_idx.get(mkey), per_idx.get(pkey)) {
            model_to_purpose.push(FlowLink {
                from_idx: fi,
                to_idx: ti,
                tokens: acc.tokens,
                input_tokens: acc.input_tokens,
                cache_reported_input_tokens: acc.cache_reported_input_tokens,
                cached_tokens: acc.cached_tokens,
                calls: acc.calls,
                failed_calls: acc.failed_calls,
            });
        }
    }

    let mut triples = Vec::new();
    for (ak, mkey, pkey) in persona_triples {
        if let (Some(&ai), Some(&mi), Some(&pi)) = (
            acct_idx.get(ak.as_str()),
            model_idx.get(mkey),
            per_idx.get(pkey),
        ) {
            triples.push((ai, mi, pi));
        }
    }

    FlowGraph {
        accounts: base.accounts.clone(),
        models: base.models.clone(),
        purposes: flow_personas,
        acct_to_model: base.acct_to_model.clone(),
        model_to_purpose,
        triples,
    }
}

fn build_series(calls: &[EnrichedCall]) -> Vec<SeriesPoint> {
    if calls.is_empty() {
        return Vec::new();
    }
    let bins = calls.len().min(32);
    let multi_day = calls
        .first()
        .zip(calls.last())
        .is_some_and(|(a, b)| utc_ymd(a.raw.created_unix) != utc_ymd(b.raw.created_unix));
    let mut out = Vec::with_capacity(bins);
    for b in 0..bins {
        let lo = (b * calls.len()) / bins;
        let hi = (((b + 1) * calls.len()) / bins).max(lo + 1).min(calls.len());
        let slice = &calls[lo..hi];
        let start_unix = slice.first().map(|x| x.raw.created_unix).unwrap_or(0);
        let end_unix = slice
            .last()
            .map(|x| x.raw.updated_unix.max(x.raw.created_unix))
            .unwrap_or(start_unix);
        let mut inp_total = 0_u64;
        let mut inp_cache_reported = 0_u64;
        let mut inp_cached = 0_u64;
        let mut out_tok = 0_u64;
        let mut actual_usd = 0.0_f64;
        let mut unreported_cost_calls = 0_u64;
        let mut unreported_token_calls = 0_u64;
        let mut usd = 0.0_f64;
        let mut rl = 0_u64;
        let mut colab_dc = 0_u64;
        let mut accts = BTreeSet::new();
        let mut purposes = BTreeSet::new();
        for item in slice {
            inp_total = inp_total.saturating_add(item.raw.input_tokens);
            if item.raw.cache_reported {
                inp_cache_reported = inp_cache_reported.saturating_add(item.raw.input_tokens);
            }
            inp_cached = inp_cached.saturating_add(item.raw.cached_input_tokens);
            out_tok = out_tok.saturating_add(item.raw.output_tokens);
            actual_usd += item.actual_usd;
            if item.cost_observation.is_unknown() {
                unreported_cost_calls += 1;
            }
            if !item.raw.tokens_reported && item.raw.state != "abandoned_preparation" {
                unreported_token_calls += 1;
            }
            usd += item.market_equiv_usd;
            if item.raw.is_colab_disconnect {
                colab_dc += 1;
            } else if !item.raw.is_local_acp_pacing
                && (item.raw.is_rate_limit || item.raw.is_quota_error)
            {
                rl += 1;
            }
            accts.insert(item.account_display.clone());
            purposes.insert(item.raw.work_title.clone());
        }
        let fresh = inp_total.saturating_sub(inp_cached);
        let cache_ratio = (inp_cache_reported > 0)
            .then(|| (inp_cached as f32 / inp_cache_reported as f32).clamp(0.0, 1.0));
        let (h, m, _) = utc_hms(start_unix);
        let axis_label = if multi_day {
            format!("{} {:02}:{:02}", fmt_utc_date(start_unix), h, m)
        } else {
            format!("{:02}:{:02}", h, m)
        };
        let accounts_summary = accts.into_iter().take(2).collect::<Vec<_>>().join(", ");
        let purposes_summary = purposes
            .into_iter()
            .take(2)
            .map(|s| {
                if s.chars().count() > 44 {
                    let head: String = s.chars().take(43).collect();
                    format!("{head}…")
                } else {
                    s
                }
            })
            .collect::<Vec<_>>()
            .join(" / ");
        out.push(SeriesPoint {
            start_unix,
            axis_label,
            span_label: fmt_span(start_unix, end_unix),
            input_fresh: fresh,
            input_cached: inp_cached,
            output_tokens: out_tok,
            cache_ratio,
            actual_usd,
            unreported_cost_calls,
            unreported_token_calls,
            market_usd: usd,
            calls: slice.len() as u64,
            rate_limited: rl,
            colab_disconnects: colab_dc,
            accounts_summary,
            purposes_summary,
        });
    }
    out
}

fn build_latency_histogram(calls: &[&CallRecord]) -> LatencyHistogram {
    let mut latencies: Vec<u64> = calls
        .iter()
        .filter(|c| c.counts_for_inference_timing() && c.elapsed_ms > 0)
        .map(|c| c.elapsed_ms)
        .collect();
    latencies.sort_unstable();

    let mut decode_speeds: Vec<f64> = calls
        .iter()
        .filter(|c| c.counts_for_inference_timing())
        .filter_map(|c| c.measured_decode_tok_s.or_else(|| c.effective_output_tok_s()))
        .filter(|v| v.is_finite() && *v > 0.0)
        .collect();
    decode_speeds.sort_by(|a, b| a.total_cmp(b));

    let sample_count = latencies.len();
    let (p50_ms, p90_ms, p99_ms, max_ms, bins) = if sample_count == 0 {
        (0, 0, 0, 0, Vec::new())
    } else {
        let pct = |p: usize| -> u64 {
            let idx = ((sample_count - 1) * p) / 100;
            latencies[idx]
        };
        let p50 = pct(50);
        let p90 = pct(90);
        let p99 = pct(99);
        let max_v = latencies[sample_count - 1];

        // Clean log-spaced latency buckets: <1s, 1–3s, 3–10s, 10–30s, 30–90s, 90s+
        // so extreme multi-minute outliers never compress typical call latencies.
        const BUCKET_BOUNDS: [(u64, u64); 6] = [
            (0, 1_000),
            (1_000, 3_000),
            (3_000, 10_000),
            (10_000, 30_000),
            (30_000, 90_000),
            (90_000, u64::MAX),
        ];
        let mut counts = [0_u32; 6];
        for &v in &latencies {
            let idx = if v < 1_000 {
                0
            } else if v < 3_000 {
                1
            } else if v < 10_000 {
                2
            } else if v < 30_000 {
                3
            } else if v < 90_000 {
                4
            } else {
                5
            };
            counts[idx] += 1;
        }
        let out_bins: Vec<(u64, u64, u32, bool)> = BUCKET_BOUNDS
            .iter()
            .enumerate()
            .map(|(i, &(lo, hi))| {
                let hi_eff = if i == 5 { max_v.max(90_001) } else { hi };
                let cnt = counts[i];
                let is_outlier = p90 > 0 && (lo >= p90 || (i == 5 && cnt > 0 && max_v > p90));
                (lo, hi_eff, cnt, is_outlier)
            })
            .collect();
        (p50, p90, p99, max_v, out_bins)
    };

    let decode_sample_count = decode_speeds.len();
    let (decode_p50_tok_s, decode_p90_tok_s, decode_bins) = if decode_sample_count == 0 {
        (None, None, Vec::new())
    } else {
        let p50 = decode_speeds[((decode_sample_count - 1) * 50) / 100];
        let p90 = decode_speeds[((decode_sample_count - 1) * 90) / 100];
        let min_d = decode_speeds[0];
        let max_d = decode_speeds[decode_sample_count - 1];
        let d_bins = if (max_d - min_d).abs() < 1e-6 {
            vec![(min_d, max_d + 1.0, decode_sample_count as u32)]
        } else {
            let n = 12usize;
            let mut cnts = vec![0_u32; n];
            let span = (max_d - min_d).max(1e-6);
            for &s in &decode_speeds {
                let idx = (((s - min_d) / span) * n as f64).floor() as usize;
                cnts[idx.min(n - 1)] += 1;
            }
            (0..n)
                .map(|b| {
                    let lo = min_d + span * (b as f64 / n as f64);
                    let hi = min_d + span * ((b + 1) as f64 / n as f64);
                    (lo, hi, cnts[b])
                })
                .collect()
        };
        (Some(p50), Some(p90), d_bins)
    };

    LatencyHistogram {
        sample_count,
        p50_ms,
        p90_ms,
        p99_ms,
        max_ms,
        bins,
        decode_sample_count,
        decode_p50_tok_s,
        decode_p90_tok_s,
        decode_bins,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse_test_call(inv_id: &str, state: &str, ts: i64, receipt: Value) -> CallRecord {
        let bytes = serde_json::to_vec(&receipt).expect("serialize test receipt");
        parse_invocation_row(
            Path::new("/tmp/test-ws"),
            "test-ws",
            &WorkspaceHeads::default(),
            inv_id.to_owned(),
            "work-1".to_owned(),
            "ada".to_owned(),
            state.to_owned(),
            ts,
            ts,
            Some(&bytes),
        )
    }

    fn rollup_for_calls(calls: Vec<CallRecord>) -> TrackerRollup {
        let ws = Arc::new(WorkspaceTelemetry {
            dir: PathBuf::from("/tmp/test-ws"),
            name: "test-ws".to_owned(),
            works: BTreeMap::from([(
                "work-1".to_owned(),
                WorkMeta {
                    title: "Test Task".to_owned(),
                    open: true,
                },
            )]),
            calls: calls.into_iter().map(Arc::new).collect(),
            delegated_tasks: Vec::new(),
            openrouter_key_file: None,
            codex_route: None,
            colab_route: None,
            colab_account_sha256: None,
            is_local_llm_configured: false,
            is_colab_cli_configured: false,
        });
        compute_rollup(
            std::slice::from_ref(&ws),
            &TrackerScope::Workspace(PathBuf::from("/tmp/test-ws")),
            TimeWindow::AllTime,
            None,
            None,
            &PricingCatalogCache::default(),
            &EconomicsConfig::default(),
            &AccountPlanStore::default(),
            &[],
            None,
        )
    }

    #[test]
    fn extract_acp_agent_skips_overflow_and_disabled_attempts() {
        let rec_status = json!({
            "stream_progress": {
                "wire": "acp_stdio",
                "attempts": [
                    { "agent": "gemini_cli", "status": "rate_limited" },
                    { "agent": "opencode", "status": "skipped_degraded_overflow" },
                    { "agent": "codex", "status": "skipped_large_prompt_overflow" },
                    { "agent": "claude", "status": "disabled" }
                ]
            }
        });
        assert_eq!(
            extract_acp_agent(&rec_status, "acp/auto").as_deref(),
            Some("gemini_cli")
        );

        let rec_outcome = json!({
            "stream_progress": {
                "wire": "acp_stdio",
                "attempts": [
                    { "agent": "antigravity", "outcome": "concurrency_full" },
                    { "agent": "opencode", "outcome": "skipped_degraded_overflow" }
                ]
            }
        });
        assert_eq!(
            extract_acp_agent(&rec_outcome, "acp/auto").as_deref(),
            Some("antigravity")
        );
    }

    #[test]
    fn synthetic_acp_concurrency_pacing_429_is_not_rate_limit_or_quota_alert() {
        let now = now_unix() as i64;
        let receipt = json!({
            "audit": {
                "transport_profile": "acp_stdio_v1",
                "account_sha256": "acp-acct-hash-1111"
            },
            "requested_model": "acp/auto",
            "http_status": 429,
            "stream_progress": {
                "wire": "acp_stdio",
                "error": "ACP surface `antigravity` concurrency full (2/2)",
                "attempts": [
                    {
                        "agent": "antigravity",
                        "status": "concurrency_full",
                        "outcome": "concurrency_full",
                        "active": 2,
                        "max": 2
                    },
                    {
                        "agent": "opencode",
                        "status": "skipped_degraded_overflow",
                        "outcome": "skipped_degraded_overflow"
                    }
                ]
            }
        });

        let call = parse_test_call("inv-pacing-1", "provider_failed", now, receipt);
        assert!(call.is_local_acp_pacing);
        assert!(!call.is_rate_limit);
        assert!(!call.is_quota_error);
        assert!(!call.is_daily_free_limit);
        assert_eq!(call.provider_label, "ACP · Antigravity");

        let rollup = rollup_for_calls(vec![call]);
        assert!(rollup.quota_alerts.is_empty());
        assert_eq!(rollup.total.rate_limited_429, 0);
        assert_eq!(rollup.total.quota_hits, 0);
        assert_eq!(rollup.accounts.len(), 1);
        assert!(!rollup.accounts[0].quota_blocked_now);
        assert_eq!(rollup.accounts[0].metrics.rate_limited_429, 0);
        assert_eq!(rollup.accounts[0].metrics.quota_hits, 0);
        assert_eq!(rollup.providers.len(), 1);
        assert!(!rollup.providers[0].quota_blocked_now);
        assert_eq!(rollup.providers[0].metrics.rate_limited_429, 0);
        assert_eq!(rollup.providers[0].metrics.quota_hits, 0);
    }

    #[test]
    fn genuine_acp_429_triggers_non_openrouter_quota_alert() {
        let now = now_unix() as i64;
        let cooldown_receipt = json!({
            "audit": {
                "transport_profile": "acp_stdio_v1",
                "account_sha256": "acp-acct-hash-2222"
            },
            "requested_model": "acp/auto",
            "http_status": 429,
            "stream_progress": {
                "wire": "acp_stdio",
                "error": "surface 'gemini_cli' in cooldown until 1800000000: upstream HTTP 429",
                "attempts": [
                    {
                        "agent": "gemini_cli",
                        "status": "lease_denied",
                        "outcome": "lease_denied",
                        "detail": "surface 'gemini_cli' in cooldown until 1800000000: upstream HTTP 429"
                    },
                    {
                        "agent": "opencode",
                        "status": "skipped_degraded_overflow",
                        "outcome": "skipped_degraded_overflow"
                    }
                ]
            }
        });
        let call = parse_test_call("inv-acp-cooldown", "provider_failed", now, cooldown_receipt);
        assert!(!call.is_local_acp_pacing);
        assert!(call.is_rate_limit);
        assert_eq!(call.provider_label, "ACP · Gemini CLI");

        let rollup = rollup_for_calls(vec![call]);
        assert_eq!(rollup.quota_alerts.len(), 1);
        assert!(rollup.quota_alerts[0].active_now);
        assert!(!rollup.quota_alerts[0].is_openrouter);
        assert_eq!(rollup.total.rate_limited_429, 1);

        let upstream_receipt = json!({
            "audit": {
                "transport_profile": "acp_stdio_v1",
                "account_sha256": "acp-acct-hash-3333"
            },
            "requested_model": "acp/auto",
            "http_status": 429,
            "stream_progress": {
                "wire": "acp_stdio",
                "error": "upstream HTTP 429 rate limited",
                "attempts": [
                    {
                        "agent": "gemini_cli",
                        "status": "rate_limited",
                        "outcome": "rate_limited",
                        "http_status": 429
                    }
                ]
            }
        });
        let upstream_call =
            parse_test_call("inv-acp-upstream", "provider_failed", now, upstream_receipt);
        assert!(!upstream_call.is_local_acp_pacing);
        assert!(upstream_call.is_rate_limit);
        let upstream_rollup = rollup_for_calls(vec![upstream_call]);
        assert_eq!(upstream_rollup.quota_alerts.len(), 1);
        assert!(upstream_rollup.quota_alerts[0].active_now);
        assert!(!upstream_rollup.quota_alerts[0].is_openrouter);
    }

    #[test]
    fn openrouter_429_and_402_alerts_mark_is_openrouter_true() {
        let now = now_unix() as i64;
        let or_429 = parse_test_call(
            "inv-or-429",
            "provider_failed",
            now,
            json!({
                "audit": {
                    "transport_profile": "openrouter_chat_v1",
                    "account_sha256": "or-acct-hash-1111"
                },
                "requested_model": "qwen/qwen3-coder:free",
                "http_status": 429,
                "http_diagnostic": {
                    "message": "Rate limit exceeded: free-models-per-day."
                }
            }),
        );
        let rollup_429 = rollup_for_calls(vec![or_429]);
        assert_eq!(rollup_429.quota_alerts.len(), 1);
        assert!(rollup_429.quota_alerts[0].active_now);
        assert!(rollup_429.quota_alerts[0].is_openrouter);
        assert!(rollup_429.quota_alerts[0].is_daily_free_limit);

        let or_402 = parse_test_call(
            "inv-or-402",
            "provider_failed",
            now,
            json!({
                "audit": {
                    "transport_profile": "openrouter_chat_v1",
                    "account_sha256": "or-acct-hash-2222"
                },
                "requested_model": "anthropic/claude-sonnet-4",
                "http_status": 402,
                "http_diagnostic": {
                    "message": "Insufficient credits on OpenRouter account."
                }
            }),
        );
        let rollup_402 = rollup_for_calls(vec![or_402]);
        assert_eq!(rollup_402.quota_alerts.len(), 1);
        assert!(rollup_402.quota_alerts[0].active_now);
        assert!(rollup_402.quota_alerts[0].is_openrouter);
        assert!(rollup_402.quota_alerts[0].is_quota_exhausted);
    }

    #[test]
    fn velocity_cap_pacing_is_excluded_from_provider_failed_quota_alerts_and_latency_hist() {
        let now = now_unix() as i64;
        let receipt = json!({
            "audit": {
                "transport_profile": "acp_stdio_v1",
                "account_sha256": "acp-vel-hash-1111"
            },
            "requested_model": "acp/auto",
            "http_status": 429,
            "elapsed_ms": 1,
            "stream_progress": {
                "wire": "acp_stdio",
                "requested_agent": "auto",
                "retry_after_seconds": 120,
                "error": "All installed ACP harnesses are cooling down or at velocity capacity; retrying after 120s.",
                "excluded": [
                    { "agent": "opencode", "reason": "disabled" },
                    { "agent": "antigravity", "reason": "velocity_capped", "retry_after_unix": now + 120 }
                ]
            }
        });

        let call = parse_test_call("inv-vel-pacing", "provider_failed", now, receipt);
        assert!(call.is_local_acp_pacing);
        assert!(call.is_local_acp_velocity_pacing);
        assert!(!call.counts_for_inference_timing());
        assert!(!call.is_rate_limit);
        assert!(!call.is_quota_error);
        assert_eq!(call.provider_label, "ACP · Antigravity");

        let rollup = rollup_for_calls(vec![call]);
        assert_eq!(rollup.total.calls, 1);
        assert_eq!(rollup.total.provider_failed, 0);
        assert_eq!(rollup.total.local_acp_pacing, 1);
        assert_eq!(rollup.total.rate_limited_429, 0);
        assert_eq!(rollup.total.quota_hits, 0);
        assert_eq!(rollup.total.latency_samples, 0);
        assert_eq!(rollup.total.elapsed_ms_total, 0);
        assert_eq!(rollup.latency_hist.sample_count, 0);
        assert!(rollup.quota_alerts.is_empty());
        assert!(rollup.flow.acct_to_model.iter().all(|l| l.failed_calls == 0));
        assert!(rollup.flow.model_to_purpose.iter().all(|l| l.failed_calls == 0));

        // Also verify attempts-based lease_denied velocity budget detection vs concurrency-only.
        let lease_vel = json!({
            "wire": "acp_stdio",
            "attempts": [
                {
                    "agent": "antigravity",
                    "status": "lease_denied",
                    "detail": "surface 'antigravity' velocity budget exhausted (10/10h)"
                }
            ]
        });
        assert!(stream_progress_has_velocity_pacing(Some(&lease_vel)));

        let concurrency_only = json!({
            "wire": "acp_stdio",
            "attempts": [
                { "agent": "antigravity", "status": "concurrency_full" }
            ]
        });
        assert!(!stream_progress_has_velocity_pacing(Some(&concurrency_only)));
    }

    #[test]
    fn merge_fabric_safety_skips_local_pacing_cooldowns_and_dedups_ranks_gemini_cli_exhaustion() {
        use ai_personas::fabric::{
            PoolHealthState, PoolSurfaceKind, SurfaceSafetyEnvelope, SurfaceSafetySnapshot,
        };

        let now = now_unix();
        // Seed an existing receipt-derived Gemini CLI 429 alert.
        let receipt = json!({
            "audit": {
                "transport_profile": "acp_stdio_v1",
                "account_sha256": "acp-gem-hash-9999"
            },
            "requested_model": "acp/auto",
            "http_status": 429,
            "stream_progress": {
                "wire": "acp_stdio",
                "error": "upstream HTTP 429 rate limited",
                "attempts": [
                    {
                        "agent": "gemini_cli",
                        "status": "rate_limited",
                        "http_status": 429
                    }
                ]
            }
        });
        let call = parse_test_call("inv-gem-429", "provider_failed", now as i64 - 60, receipt);
        let mut rollup = rollup_for_calls(vec![call]);
        assert_eq!(rollup.quota_alerts.len(), 1);
        assert!(!rollup.quota_alerts[0].is_quota_exhausted);

        let mk_snap = |surface: PoolSurfaceKind, health: PoolHealthState| SurfaceSafetySnapshot {
            surface,
            surface_slug: surface.surface_slug().to_owned(),
            envelope: SurfaceSafetyEnvelope::default_for(surface),
            active_inflight: 0,
            used_last_minute: 0,
            used_last_hour: 0,
            used_last_day: 0,
            last_launch_unix_ms: None,
            spacing_wait_ms: 0,
            health,
            headroom: None,
            remaining_units: None,
            total_units: None,
            reset_at_unix: Some(now + 1800),
            circuit_breaker: None,
            explicitly_disabled: false,
            next_velocity_slot_unix_ms: None,
            velocity_capped_window: None,
        };

        let sync = FabricSafetySyncSnapshot {
            surfaces: vec![
                // Local pacing cooldown (should be skipped completely).
                mk_snap(
                    PoolSurfaceKind::Antigravity,
                    PoolHealthState::Cooldown {
                        reset_at_unix: now + 300,
                        reason: "local velocity cap reached".to_owned(),
                    },
                ),
                // Empty-reason pacing cooldown (should also be skipped).
                mk_snap(
                    PoolSurfaceKind::CodexAcp,
                    PoolHealthState::Cooldown {
                        reset_at_unix: now + 300,
                        reason: "   ".to_owned(),
                    },
                ),
                // Genuine upstream cooldown on OpenCode (kept, but ranked below exhaustion).
                mk_snap(
                    PoolSurfaceKind::OpenCode,
                    PoolHealthState::Cooldown {
                        reset_at_unix: now + 900,
                        reason: "upstream 429 throttle".to_owned(),
                    },
                ),
                // Genuine Gemini CLI exhaustion (should dedup & upgrade existing receipt alert and rank #1!).
                mk_snap(
                    PoolSurfaceKind::GeminiCli,
                    PoolHealthState::Exhausted {
                        reset_at_unix: now + 3600,
                    },
                ),
            ],
            ..Default::default()
        };

        merge_fabric_safety_into_rollup(&mut rollup, &sync, now);

        // Expect exactly 2 alerts: upgraded Gemini CLI exhaustion (#0) + OpenCode cooldown (#1).
        assert_eq!(rollup.quota_alerts.len(), 2);
        let first = &rollup.quota_alerts[0];
        assert!(first.account_display.contains("Gemini CLI"));
        assert!(first.is_quota_exhausted);
        assert!(!first.is_cooldown);
        assert!(first.message.contains("Quota window exhausted"));

        let second = &rollup.quota_alerts[1];
        assert_eq!(second.account_display, "OpenCode");
        assert!(second.is_cooldown);
        assert!(!second.is_quota_exhausted);
    }

    #[test]
    fn telemetry_cache_streams_incremental_updates_in_place_and_retains_active_only() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let ws_a = tmp.path().join("ws-a");
        let ws_b = tmp.path().join("ws-b");

        let seed_db = |dir: &Path, rows: &[(&str, &str, i64, Value)]| {
            fs::create_dir_all(dir).expect("mkdir");
            let conn = Connection::open(dir.join("neural.sqlite")).expect("open sqlite");
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS objects (digest TEXT PRIMARY KEY, bytes BLOB NOT NULL);
                 CREATE TABLE IF NOT EXISTS heads (kind TEXT NOT NULL, id TEXT NOT NULL, digest TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS invocations (
                     id TEXT PRIMARY KEY,
                     work TEXT NOT NULL,
                     actor TEXT NOT NULL,
                     state TEXT NOT NULL,
                     created INTEGER NOT NULL,
                     updated INTEGER NOT NULL,
                     receipt TEXT
                 );",
            )
            .expect("create schema");
            for (inv_id, state, ts, receipt) in rows {
                let digest = format!("dig-{inv_id}-{ts}");
                let bytes = serde_json::to_vec(receipt).expect("serialize receipt");
                conn.execute(
                    "INSERT OR REPLACE INTO objects (digest, bytes) VALUES (?1, ?2)",
                    rusqlite::params![digest, bytes],
                )
                .expect("insert object");
                conn.execute(
                    "INSERT OR REPLACE INTO invocations (id, work, actor, state, created, updated, receipt)
                     VALUES (?1, 'work-1', 'ada', ?2, ?3, ?3, ?4)",
                    rusqlite::params![inv_id, state, ts, digest],
                )
                .expect("insert invocation");
            }
        };

        let ts0 = 1_770_000_000_i64;
        seed_db(
            &ws_a,
            &[
                (
                    "inv-1",
                    "accepted",
                    ts0,
                    json!({
                        "audit": { "transport_profile": "openai_responses_v1", "account_sha256": "acct-a" },
                        "reported_model": "gpt-5.4-mini",
                        "http_status": 200,
                        "usage": { "input_tokens": 400, "output_tokens": 100 }
                    }),
                ),
                (
                    "inv-live",
                    "dispatched",
                    ts0 + 5,
                    json!({
                        "audit": { "transport_profile": "openai_responses_v1", "account_sha256": "acct-a" },
                        "reported_model": "gpt-5.4-mini"
                    }),
                ),
            ],
        );
        seed_db(
            &ws_b,
            &[(
                "inv-b-1",
                "accepted",
                ts0,
                json!({
                    "audit": { "transport_profile": "openai_responses_v1", "account_sha256": "acct-b" },
                    "reported_model": "gpt-5.4-mini",
                    "http_status": 200,
                    "usage": { "input_tokens": 200, "output_tokens": 50 }
                }),
            )],
        );

        let mut cache = TelemetryCache::default();
        let first_a = cache.load_single(&ws_a, true).expect("initial load ws-a");
        assert_eq!(first_a.calls.len(), 2);
        let first_b = cache.load_single(&ws_b, true).expect("initial load ws-b");
        assert_eq!(first_b.calls.len(), 1);
        assert_eq!(cache.entries.len(), 2);

        // Complete the in-flight invocation and append a third row, advancing file length.
        {
            let conn = Connection::open(ws_a.join("neural.sqlite")).expect("reopen ws-a");
            let done_rec = serde_json::to_vec(&json!({
                "audit": { "transport_profile": "openai_responses_v1", "account_sha256": "acct-a" },
                "reported_model": "gpt-5.4-mini",
                "http_status": 200,
                "usage": { "input_tokens": 500, "output_tokens": 200 }
            }))
            .expect("serialize done");
            conn.execute(
                "INSERT INTO objects (digest, bytes) VALUES ('dig-live-done', ?1)",
                rusqlite::params![done_rec],
            )
            .expect("insert done obj");
            conn.execute(
                "UPDATE invocations SET state = 'accepted', updated = ?1, receipt = 'dig-live-done' WHERE id = 'inv-live'",
                rusqlite::params![ts0 + 15],
            )
            .expect("update inv-live");
            let third_rec = serde_json::to_vec(&json!({
                "audit": { "transport_profile": "openai_responses_v1", "account_sha256": "acct-a" },
                "reported_model": "gpt-5.4-mini",
                "http_status": 200,
                "usage": { "input_tokens": 900, "output_tokens": 300 }
            }))
            .expect("serialize third");
            conn.execute(
                "INSERT INTO objects (digest, bytes) VALUES ('dig-inv-3', ?1)",
                rusqlite::params![third_rec],
            )
            .expect("insert third obj");
            conn.execute(
                "INSERT INTO invocations (id, work, actor, state, created, updated, receipt)
                 VALUES ('inv-3', 'work-1', 'ada', 'accepted', ?1, ?1, 'dig-inv-3')",
                rusqlite::params![ts0 + 25],
            )
            .expect("insert inv-3");
        }

        let updated_a = cache
            .load_single(&ws_a, true)
            .expect("incremental update ws-a");
        let mut fresh_cache = TelemetryCache::default();
        let fresh_a = fresh_cache
            .load_single(&ws_a, true)
            .expect("fresh full scan ws-a");
        assert_eq!(updated_a.calls.len(), 3);
        assert_eq!(updated_a.calls, fresh_a.calls);

        // Pruning to ws-a drops ws-b while retaining ws-a.
        cache.retain_only(Some(&ws_a));
        let canon_a = fs::canonicalize(&ws_a).unwrap_or_else(|_| ws_a.clone());
        assert_eq!(cache.entries.len(), 1);
        assert!(cache.entries.contains_key(&canon_a));
        assert!(cache.conns.len() <= 1);
    }
}
