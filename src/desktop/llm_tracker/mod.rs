//! Live LLM API Tracker & Multi-Billing Economics Engine for Persona Studio.
//!
//! Tracks real token volumes, prompt cache hit rates & savings, exact account
//! & purpose attribution, calendar/time provenance, HTTP 429 / provider quota
//! diagnostics, actual spend, and transparent hypothetical market-equivalent
//! economics across Pay-per-token, Free API, OAuth Subscription, Local LLM,
//! Cloud GPU self-hosted instances (hourly rate + claimed/purchased credits),
//! and Google Colab CLI Compute Units (GPU/TPU).
pub mod hardware;
pub mod pricing;
pub mod store;
pub mod ui;

pub use pricing::ColabLiveSnapshot;

use crate::desktop::providers::{
    fetch_openrouter_key_quota, fetch_openrouter_market_pricing, locate_openrouter_keys,
    OpenRouterKeyQuota,
};
use eframe::egui;
use pricing::{
    chatgpt_plan_details, now_unix, utc_billing_month, AccountPlanSnapshot, AccountPlanStore,
    CodexAccountInfo, EconomicsConfig, PricingCatalogCache,
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        mpsc::{self, Receiver, Sender, TryRecvError},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use store::{
    compute_rollup, TelemetryCache, TimeWindow, TrackerRollup, TrackerScope, WorkspaceTelemetry,
};

const POLL_INTERVAL_ACTIVE: Duration = Duration::from_millis(1800);
const POLL_INTERVAL_IDLE: Duration = Duration::from_secs(5);
const POLL_INTERVAL_LIBRARY_IDLE: Duration = Duration::from_secs(10);
const QUOTA_REFRESH_TTL: Duration = Duration::from_secs(90);
const VITALS_POLL_INTERVAL: Duration = Duration::from_secs(2);
const VITALS_INITIAL_DELTA_INTERVAL: Duration = Duration::from_millis(450);
const LIVE_VITALS_MAX_SAMPLES: usize = 60;

static SHARED_REPAINT_CTX: OnceLock<Mutex<Option<egui::Context>>> = OnceLock::new();

/// Register the active desktop `egui::Context` once per window so background
/// tracker workers can request a repaint strictly when fresh telemetry arrives.
pub(crate) fn register_repaint_ctx(ctx: &egui::Context) {
    let reg_id = egui::Id::new("llm-tracker/repaint-ctx-registered");
    if ctx.data(|d| d.get_temp::<bool>(reg_id)).unwrap_or(false) {
        return;
    }
    let lock = SHARED_REPAINT_CTX.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = Some(ctx.clone());
    }
    ctx.data_mut(|d| d.insert_temp(reg_id, true));
}

fn request_tracker_repaint(local_ctx: &Arc<Mutex<Option<egui::Context>>>) {
    let ctx = local_ctx
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .or_else(|| {
            SHARED_REPAINT_CTX
                .get()
                .and_then(|lock| lock.lock().ok())
                .and_then(|guard| guard.clone())
        });
    if let Some(ctx) = ctx {
        crate::desktop::design::request_data_repaint(&ctx);
    }
}

fn pricing_backoff_duration(failure_streak: u32) -> Duration {
    match failure_streak {
        0 => Duration::ZERO,
        1 => Duration::from_secs(60),
        2 => Duration::from_secs(5 * 60),
        _ => Duration::from_secs(30 * 60),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TrackerTab {
    #[default]
    Overview,
    Accounts,
    Breakdown,
    Economics,
    Calls,
    Audit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum EconomicsSubTab {
    #[default]
    Overview,
    CloudCredits,
    LocalRig,
    MarketRates,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum BreakdownKind {
    #[default]
    Tasks,
    Models,
    Personas,
    Workspaces,
    Providers,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CallFilter {
    #[default]
    All,
    QuotaAnd429,
    Failed,
    Rejected,
    Cached,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SankeyMode {
    #[default]
    ByPurpose,
    ByPersona,
}

/// Memoized filter results for the Calls & Quotas tab so steady-state frames do O(1) work.
#[derive(Default)]
pub struct CallFilterCache {
    pub rollup_seq: u64,
    pub filter: CallFilter,
    pub query_lower: String,
    pub indices: Vec<usize>,
    pub width_bucket: i32,
    pub heights: Vec<f32>,
    pub prefix_y: Vec<f32>,
    pub prefix_dirty: bool,
}

/// `(persona_idx, settled_offset, orig_offset, radius, color, cache_opt, cost_per_call)`
pub type ConstellationNode = (
    usize,
    egui::Vec2,
    egui::Vec2,
    f32,
    egui::Color32,
    Option<f64>,
    f64,
);

/// Memoized settled geometry for the Persona Cost & Efficiency Constellation
/// so idle, hover, and scroll frames skip the 28-iteration overlap-separation pass.
#[derive(Default)]
pub struct ConstellationLayoutCache {
    pub rollup_seq: u64,
    pub persona_count: usize,
    pub size_bits: [u32; 2],
    pub y_max: f64,
    /// `(persona_idx, settled_offset, orig_offset, radius, color, cache_opt, cost_per_call)`
    pub nodes: Vec<ConstellationNode>,
}

/// Actions emitted by the LLM API Tracker UI for its host (Stage or Library) to execute.
#[derive(Clone, Debug)]
pub enum TrackerAction {
    OpenConnectionSettings,
    OpenWorkspace(PathBuf),
}

/// Compact summary rendered in the always-visible Stage or Library top bar pill.
#[derive(Clone, Debug, Default)]
pub struct TopBarSummary {
    pub has_data: bool,
    pub total_tokens: u64,
    pub open_weight_tokens: u64,
    pub cache_hit_pct: Option<f64>,
    pub actual_usd: f64,
    pub measured_usd: f64,
    pub estimated_usd: f64,
    pub unreported_cost_calls: u64,
    pub unreported_token_calls: u64,
    pub uncertain_calls: u64,
    pub measured_cost_calls: u64,
    pub prompt_bytes: u64,
    pub request_bytes: u64,
    pub schema_bytes: u64,
    pub stream_bytes: u64,
    pub market_equiv_usd: f64,
    pub active_quota_alert: Option<String>,
    pub active_quota_provider: Option<String>,
    /// True only when `active_quota_alert` originates from a paid/billed API account
    /// (never open-weight Local/Colab runs or $0 free-tier caps).
    pub quota_alert_is_paid_api: bool,
    /// True only when the active top-bar quota alert originates from OpenRouter
    /// free-tier / quota handling (never ACP, Codex, Anthropic, Google, or Colab).
    pub active_quota_is_openrouter_free: bool,
    /// True when live Google Colab Compute Units balance is genuinely critically low (`< 10 CU`).
    pub colab_low_cu_alert: bool,
    /// Merged non-overlapping wall-clock estimate of Google Colab CU burned in scope.
    pub colab_estimated_cu_burned: f64,
    /// Observed Google Colab CU balance drop across live receipt snapshots in contiguous sessions.
    pub colab_observed_cu_delta: Option<f64>,
    /// Live Google Colab CU balance if known.
    pub colab_live_balance_cu: Option<f64>,
    pub free_reqs_today: Option<(u64, u64, bool)>,
    pub calls: u64,
    /// Active `fabric.sqlite` circuit-breaker & cooldown counts for hover tooltip attribution.
    pub fabric_breaker_count: usize,
    pub fabric_cooldown_count: usize,
    pub fabric_alert_surfaces: Vec<String>,
}

impl TopBarSummary {
    /// True when usage is $0 direct-billed API and predominantly open-weight (Local LLM / Colab).
    pub fn is_open_weight_zero_billed(&self) -> bool {
        self.has_data
            && self.actual_usd <= 0.0005
            && self.unreported_cost_calls == 0
            && self.open_weight_tokens > 0
            && self.open_weight_tokens.saturating_mul(2) >= self.total_tokens
    }

    /// Whether the topbar should render an urgent red quota alert badge/banner.
    /// Open-weight ($0 billed) Local/Colab runs only alert when Colab CU balance is critically low (< 10 CU).
    pub fn has_actionable_quota_alert(&self, global: bool) -> bool {
        if self.colab_low_cu_alert {
            return true;
        }
        if self.active_quota_alert.is_some() {
            if self.quota_alert_is_paid_api {
                return true;
            }
            if !global && !self.is_open_weight_zero_billed() {
                return true;
            }
        }
        false
    }
}

struct ComputeRollupRequest {
    gen: u64,
    console_open: bool,
    current_workspace: Option<PathBuf>,
    current_work: Option<String>,
    scope: TrackerScope,
    window: TimeWindow,
    filter_account: Option<String>,
    filter_day_utc: Option<u64>,
    workspaces: Vec<Arc<WorkspaceTelemetry>>,
    catalog: Arc<PricingCatalogCache>,
    config: EconomicsConfig,
    plan_store: AccountPlanStore,
    openrouter_quotas: Vec<OpenRouterKeyQuota>,
    colab_live: Option<ColabLiveSnapshot>,
    fabric_sync: store::FabricSafetySyncSnapshot,
}

enum LocalCmd {
    DetectHardware,
    Scan {
        full: bool,
        force_emit: bool,
        extra_workspace: Option<PathBuf>,
    },
    ComputeRollup(Box<ComputeRollupRequest>),
    PruneClosed {
        active_workspace: Option<PathBuf>,
    },
    SaveConfig(Box<EconomicsConfig>),
    SavePlanStore(AccountPlanStore),
    SampleVitals {
        hw: Option<Box<hardware::LocalHardwareProfile>>,
    },
}

enum NetCmd {
    Pricing,
    Quotas {
        extra_files: Vec<PathBuf>,
    },
    CodexAccounts {
        seen_routes: BTreeSet<(PathBuf, PathBuf, PathBuf)>,
    },
    ColabAccounts {
        auth_mode: String,
        account_hashes: Vec<String>,
    },
    AgyUsage,
}

enum WorkerEvent {
    HardwareDetected(hardware::LocalHardwareProfile),
    WorkspacesLoaded(Vec<Arc<WorkspaceTelemetry>>),
    SingleWorkspaceLoaded(Arc<WorkspaceTelemetry>),
    FabricSafetyLoaded(store::FabricSafetySyncSnapshot),
    ScanUnchanged { full: bool },
    RollupComputed {
        gen: u64,
        rollup: Option<Arc<TrackerRollup>>,
        workspace_summary: Option<TopBarSummary>,
        global_summary: Option<TopBarSummary>,
        resolved_scope: Option<TrackerScope>,
    },
    ConfigSaved(Result<(), String>),
    PricingLoaded(Option<Arc<PricingCatalogCache>>),
    QuotaLoaded(Vec<OpenRouterKeyQuota>),
    CodexAccountLoaded(Vec<CodexAccountInfo>),
    ColabAccountLoaded(Option<ColabLiveSnapshot>),
    AgyUsageLoaded {
        installed: bool,
        updated: bool,
    },
    VitalsSampled(hardware::LiveVitalsSnapshot),
}

fn fabric_sqlite_stamp() -> Option<(PathBuf, u64, u64, u64, u64)> {
    let db = ai_personas::fabric::default_fabric_registry_path()?;
    if !db.is_file() {
        return None;
    }
    let meta_stamp = |p: &Path| -> (u64, u64) {
        let Ok(m) = std::fs::metadata(p) else {
            return (0, 0);
        };
        let len = m.len();
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| {
                d.as_secs()
                    .wrapping_mul(1_000_000_000)
                    .wrapping_add(u64::from(d.subsec_nanos()))
            })
            .unwrap_or(0);
        (len, mtime)
    };
    let (db_len, db_mtime) = meta_stamp(&db);
    let mut wal_os = db.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal = PathBuf::from(wal_os);
    let (wal_len, wal_mtime) = meta_stamp(&wal);
    Some((db, db_len, db_mtime, wal_len, wal_mtime))
}

/// Stamp-check `~/.local/share/ai-personas/fabric.sqlite` (+ `-wal`) and the in-memory
/// browser bridge generation so unchanged polls remain strictly 0 Hz idle.
fn poll_fabric_safety_snapshot(
    last_fabric_stamp: &mut Option<(u64, u64, u64, u64)>,
    last_bridge_gen: &mut u64,
    force_emit: bool,
) -> Option<store::FabricSafetySyncSnapshot> {
    let cur_bridge_gen = ai_personas::neural::mcp_gateway::browser_bridge_generation();
    let fabric_info = fabric_sqlite_stamp();
    let cur_fabric_stamp = fabric_info.as_ref().map(|&(_, a, b, c, d)| (a, b, c, d));
    let fabric_changed = force_emit
        || cur_fabric_stamp != *last_fabric_stamp
        || cur_bridge_gen != *last_bridge_gen;
    if !fabric_changed {
        return None;
    }
    *last_fabric_stamp = cur_fabric_stamp;
    *last_bridge_gen = cur_bridge_gen;

    let mut snap = store::FabricSafetySyncSnapshot::default();
    if let Some((path, ..)) = fabric_info.as_ref() {
        if let Ok(reg) = ai_personas::fabric::FabricRegistry::open(path) {
            let now_ms = ai_personas::fabric::now_unix_ms();
            let now_s = now_unix();
            snap.surfaces = reg.list_surface_safety(now_ms).unwrap_or_default();
            snap.routing_strategy = reg
                .get_routing_strategy()
                .ok()
                .map(|s| s.as_str().trim().to_owned())
                .filter(|s| !s.is_empty());
            let detected_plan = reg
                .get_detected_browser_plan()
                .ok()
                .flatten()
                .map(|tier| tier.as_str().trim().to_owned())
                .filter(|s| !s.is_empty());
            let configured_preset = reg
                .get_browser_budget_preset()
                .ok()
                .map(|preset| preset.as_str().trim().to_owned())
                .filter(|s| !s.is_empty());
            let browser_budget = reg.browser_budget_snapshot(now_s).ok();
            let budget_json = browser_budget
                .as_ref()
                .and_then(|b| serde_json::to_value(b).ok());
            snap.browser_plan_tier = detected_plan.or_else(|| {
                budget_json
                    .as_ref()
                    .and_then(|v| v.get("plan_tier"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            });
            let effective_preset = budget_json
                .as_ref()
                .and_then(|v| v.get("effective_preset"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            snap.browser_budget_preset = match (configured_preset, effective_preset) {
                (Some(cfg), Some(eff))
                    if cfg.eq_ignore_ascii_case("auto") && !eff.eq_ignore_ascii_case("auto") =>
                {
                    Some(eff)
                }
                (Some(cfg), _) => Some(cfg),
                (None, eff) => eff,
            };
            snap.browser_budget = browser_budget;
            snap.enrolled_subscriptions = reg
                .list_pools()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|pool| {
                    let surface = ai_personas::fabric::PoolSurfaceKind::from_slug(&pool.surface)?;
                    if !store::is_subscription_surface(surface) {
                        return None;
                    }
                    let label = if pool.label.trim().is_empty() {
                        store::fabric_surface_display_name(surface).to_owned()
                    } else {
                        pool.label.trim().to_owned()
                    };
                    Some(store::EnrolledSubscriptionSummary {
                        surface,
                        surface_slug: surface.surface_slug().to_owned(),
                        vendor: pool.vendor,
                        label,
                        account_hint: pool.account_hint,
                        plan_slug: pool.plan_slug,
                        monthly_list_usd: pool
                            .monthly_list_usd
                            .filter(|v| v.is_finite() && *v > 0.0),
                        included_units: pool
                            .included_units
                            .filter(|v| v.is_finite() && *v > 0.0),
                        default_model: pool.default_model,
                        enabled: pool.enabled,
                    })
                })
                .collect();
        }
    }
    let bridge = ai_personas::neural::mcp_gateway::any_browser_bridge_status();
    snap.browser_bridge = (bridge.connected || bridge.circuit_breaker_until_unix > 0)
        .then_some(bridge);
    Some(snap)
}

fn sync_openrouter_quotas_to_fabric(quotas: &[OpenRouterKeyQuota]) {
    if quotas.is_empty() {
        return;
    }
    let Ok(reg) = ai_personas::fabric::FabricRegistry::open_default() else {
        return;
    };
    let now_u = now_unix();
    for q in quotas {
        let acct_sha = q.matched_account_hashes.first().map(String::as_str);
        let (headroom, remaining_units, total_units, is_hard_quota) = if q.is_free_tier {
            (
                Some(1.0),
                q.free_daily_cap.map(|c| c as f64),
                q.free_daily_cap.map(|c| c as f64),
                false,
            )
        } else if let (Some(rem), Some(lim)) = (q.limit_remaining_usd, q.limit_usd) {
            let h = if lim > 0.0 {
                (rem / lim).clamp(0.0, 1.0)
            } else {
                1.0
            };
            (
                Some(h),
                Some(rem.max(0.0)),
                Some(lim.max(0.0)),
                rem <= 0.0 && lim > 0.0,
            )
        } else {
            (Some(1.0), q.limit_remaining_usd, q.limit_usd, false)
        };
        if !is_hard_quota {
            // Never let a passive OpenRouter key/balance probe clear an active
            // live 402/429 exhaustion, cooldown, or circuit breaker persisted in
            // `fabric.sqlite` (e.g. free-tier key with 50 free reqs/day but $0
            // balance for paid models). Only a real successful inference turn or
            // explicit operator reset / window expiry clears active limits.
            let now_ms = now_u.saturating_mul(1000);
            if let Ok(snap) = reg.surface_safety_snapshot(
                ai_personas::fabric::PoolSurfaceKind::OpenRouterApi,
                None,
                now_ms,
            ) {
                if !snap.health.is_routable_at(now_u) || snap.circuit_breaker.is_some() {
                    continue;
                }
            }
        }
        let obs = ai_personas::fabric::LiveQuotaObservation {
            http_status: Some(200),
            headroom,
            remaining_units,
            total_units,
            is_hard_quota,
            ..Default::default()
        };
        let _ = reg.apply_live_quota_observation(
            ai_personas::fabric::PoolSurfaceKind::OpenRouterApi,
            None,
            acct_sha,
            &obs,
            now_u,
        );
    }
}

fn spawn_local_worker(
    cmd_rx: Receiver<LocalCmd>,
    ev_tx: Sender<WorkerEvent>,
    repaint_ctx: Arc<Mutex<Option<egui::Context>>>,
) {
    let _ = std::thread::Builder::new()
        .name("llm-tracker-local".into())
        .spawn(move || {
            let mut scan_cache = TelemetryCache::default();
            let mut prev_cpu: Option<(u64, u64)> = None;
            let mut last_fabric_stamp: Option<(u64, u64, u64, u64)> = None;
            let mut last_bridge_gen: u64 = u64::MAX;
            let mut queue: VecDeque<LocalCmd> = VecDeque::new();

            loop {
                if queue.is_empty() {
                    match cmd_rx.recv() {
                        Ok(cmd) => queue.push_back(cmd),
                        Err(_) => break,
                    }
                }
                loop {
                    match cmd_rx.try_recv() {
                        Ok(cmd) => queue.push_back(cmd),
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            if queue.is_empty() {
                                return;
                            }
                            break;
                        }
                    }
                }

                // Coalesce bursty duplicate commands (e.g. slider drags or rapid tab clicks),
                // and prioritize interactive `ComputeRollup` AHEAD of slow full-library scans
                // so opening the API Tracker renders the active workspace immediately.
                if queue.len() > 1 {
                    let mut coalesced: VecDeque<LocalCmd> = VecDeque::with_capacity(queue.len());
                    let mut latest_full_scan: Option<(bool, Option<PathBuf>)> = None;
                    let mut latest_prune: Option<LocalCmd> = None;
                    let mut latest_rollup: Option<LocalCmd> = None;
                    let mut latest_save_cfg: Option<LocalCmd> = None;
                    let mut latest_save_plan: Option<LocalCmd> = None;
                    let mut latest_vitals: Option<LocalCmd> = None;
                    while let Some(item) = queue.pop_front() {
                        match item {
                            LocalCmd::ComputeRollup(_) => latest_rollup = Some(item),
                            LocalCmd::PruneClosed { .. } => latest_prune = Some(item),
                            LocalCmd::SaveConfig(_) => latest_save_cfg = Some(item),
                            LocalCmd::SavePlanStore(_) => latest_save_plan = Some(item),
                            LocalCmd::SampleVitals { .. } => latest_vitals = Some(item),
                            LocalCmd::Scan {
                                full: true,
                                force_emit,
                                extra_workspace,
                            } => {
                                let prev_force = latest_full_scan
                                    .as_ref()
                                    .is_some_and(|(prev, _)| *prev);
                                latest_full_scan =
                                    Some((prev_force || force_emit, extra_workspace));
                            }
                            other => coalesced.push_back(other),
                        }
                    }
                    if let Some(c) = latest_save_cfg {
                        coalesced.push_back(c);
                    }
                    if let Some(c) = latest_save_plan {
                        coalesced.push_back(c);
                    }
                    if let Some(c) = latest_prune {
                        coalesced.push_back(c);
                    }
                    if let Some(c) = latest_rollup {
                        coalesced.push_back(c);
                    }
                    if let Some(c) = latest_vitals {
                        coalesced.push_back(c);
                    }
                    if let Some((force_emit, extra_workspace)) = latest_full_scan {
                        coalesced.push_back(LocalCmd::Scan {
                            full: true,
                            force_emit,
                            extra_workspace,
                        });
                    }
                    queue = coalesced;
                }

                let Some(cmd) = queue.pop_front() else {
                    continue;
                };

                match cmd {
                    LocalCmd::DetectHardware => {
                        let hw = hardware::LocalHardwareProfile::detect_cached();
                        if ev_tx.send(WorkerEvent::HardwareDetected(hw)).is_ok() {
                            request_tracker_repaint(&repaint_ctx);
                        }
                    }
                    LocalCmd::Scan {
                        full,
                        force_emit,
                        extra_workspace,
                    } => {
                        if let Some(sync) = poll_fabric_safety_snapshot(
                            &mut last_fabric_stamp,
                            &mut last_bridge_gen,
                            force_emit,
                        ) {
                            if ev_tx.send(WorkerEvent::FabricSafetyLoaded(sync)).is_ok() {
                                request_tracker_repaint(&repaint_ctx);
                            }
                        }

                        if !full {
                            if let Some(active) = extra_workspace.as_deref() {
                                match scan_cache.load_single(active, force_emit) {
                                    Some(ws) => {
                                        if ev_tx
                                            .send(WorkerEvent::SingleWorkspaceLoaded(ws))
                                            .is_ok()
                                        {
                                            request_tracker_repaint(&repaint_ctx);
                                        }
                                    }
                                    None => {
                                        // Do NOT wake UI when nothing changed (strict 0 Hz idle).
                                        let _ = ev_tx.send(WorkerEvent::ScanUnchanged {
                                            full: false,
                                        });
                                    }
                                }
                                continue;
                            }
                        }
                        match scan_cache.load_all(extra_workspace.as_deref(), force_emit) {
                            Some(list) => {
                                if ev_tx.send(WorkerEvent::WorkspacesLoaded(list)).is_ok() {
                                    request_tracker_repaint(&repaint_ctx);
                                }
                            }
                            None => {
                                // Do NOT wake UI when nothing changed (strict 0 Hz idle).
                                let _ = ev_tx.send(WorkerEvent::ScanUnchanged { full: true });
                            }
                        }
                    }
                    LocalCmd::PruneClosed { active_workspace } => {
                        scan_cache.retain_only(active_workspace.as_deref());
                    }
                    LocalCmd::ComputeRollup(req) => {
                        let ComputeRollupRequest {
                            gen,
                            console_open,
                            current_workspace,
                            current_work,
                            mut scope,
                            window,
                            filter_account,
                            filter_day_utc,
                            workspaces,
                            catalog,
                            config,
                            plan_store,
                            openrouter_quotas,
                            colab_live,
                            fabric_sync,
                        } = *req;
                        let mut resolved_scope = None;
                        if !console_open {
                            let (rollup, workspace_summary, global_summary) =
                                compute_closed_console_summary(
                                    &workspaces,
                                    current_workspace.as_ref(),
                                    &catalog,
                                    &config,
                                    &plan_store,
                                    &openrouter_quotas,
                                    colab_live.as_ref(),
                                    &fabric_sync,
                                );
                            if ev_tx
                                .send(WorkerEvent::RollupComputed {
                                    gen,
                                    rollup,
                                    workspace_summary,
                                    global_summary,
                                    resolved_scope,
                                })
                                .is_ok()
                            {
                                request_tracker_repaint(&repaint_ctx);
                            }
                            continue;
                        }

                        if let TrackerScope::Task {
                            ref workspace,
                            ref mut work_id,
                        } = scope
                        {
                            if let Some(ws) = workspaces.iter().find(|w| &w.dir == workspace) {
                                if !ws.works.contains_key(work_id) {
                                    if let Some(cw) = current_work
                                        .as_ref()
                                        .filter(|id| ws.works.contains_key(*id))
                                    {
                                        *work_id = cw.clone();
                                        resolved_scope = Some(scope.clone());
                                    } else if let Some(first) = ws.works.keys().next() {
                                        *work_id = first.clone();
                                        resolved_scope = Some(scope.clone());
                                    }
                                }
                            }
                        }

                        let rollup = Arc::new(compute_rollup_normalized(
                            &workspaces,
                            &scope,
                            window,
                            filter_account.as_deref(),
                            filter_day_utc,
                            &catalog,
                            &config,
                            &plan_store,
                            &openrouter_quotas,
                            colab_live.as_ref(),
                            &fabric_sync,
                        ));

                        let mut workspace_summary = None;
                        let mut global_summary = None;
                        if let Some(ws) = &current_workspace {
                            if scope == TrackerScope::Workspace(ws.clone())
                                && window == TimeWindow::AllTime
                                && filter_account.is_none()
                                && filter_day_utc.is_none()
                            {
                                workspace_summary = Some(summary_from_rollup(&rollup));
                            } else {
                                workspace_summary = Some(compute_summary_rollup_normalized(
                                    &workspaces,
                                    &TrackerScope::Workspace(ws.clone()),
                                    &catalog,
                                    &config,
                                    &plan_store,
                                    &openrouter_quotas,
                                    colab_live.as_ref(),
                                    &fabric_sync,
                                ));
                            }
                            if scope == TrackerScope::Global
                                && window == TimeWindow::AllTime
                                && filter_account.is_none()
                                && filter_day_utc.is_none()
                            {
                                global_summary = Some(summary_from_rollup(&rollup));
                            }
                        } else if scope == TrackerScope::Global
                            && window == TimeWindow::AllTime
                            && filter_account.is_none()
                            && filter_day_utc.is_none()
                        {
                            global_summary = Some(summary_from_rollup(&rollup));
                        } else {
                            global_summary = Some(compute_summary_rollup_normalized(
                                &workspaces,
                                &TrackerScope::Global,
                                &catalog,
                                &config,
                                &plan_store,
                                &openrouter_quotas,
                                colab_live.as_ref(),
                                &fabric_sync,
                            ));
                        }

                        if ev_tx
                            .send(WorkerEvent::RollupComputed {
                                gen,
                                rollup: Some(rollup),
                                workspace_summary,
                                global_summary,
                                resolved_scope,
                            })
                            .is_ok()
                        {
                            request_tracker_repaint(&repaint_ctx);
                        }
                    }
                    LocalCmd::SaveConfig(cfg) => {
                        let res = cfg.save();
                        if ev_tx.send(WorkerEvent::ConfigSaved(res)).is_ok() {
                            request_tracker_repaint(&repaint_ctx);
                        }
                    }
                    LocalCmd::SavePlanStore(store) => {
                        store.save();
                    }
                    LocalCmd::SampleVitals { hw } => {
                        let snap = hardware::sample_live_vitals(&mut prev_cpu, hw.as_deref());
                        if ev_tx.send(WorkerEvent::VitalsSampled(snap)).is_ok() {
                            request_tracker_repaint(&repaint_ctx);
                        }
                    }
                }
            }
        });
}

fn spawn_net_worker(
    cmd_rx: Receiver<NetCmd>,
    ev_tx: Sender<WorkerEvent>,
    repaint_ctx: Arc<Mutex<Option<egui::Context>>>,
) {
    let _ = std::thread::Builder::new()
        .name("llm-tracker-net".into())
        .spawn(move || {
            type ColabProbeState = (
                bool,
                bool,
                Option<String>,
                Option<u64>,
                Option<u64>,
                Option<u32>,
                String,
            );
            let mut last_colab_state: Option<ColabProbeState> = None;
            let mut last_colab_usage: Option<(
                ai_personas::colab_cli::accelerators::ColabAuthMode,
                ai_personas::colab_cli::cli_bridge::ColabUsageInfo,
            )> = None;
            let mut colab_usage_error_streak: u32 = 0;
            let mut agy_installed_cached: Option<bool> = None;
            let mut last_agy_state: Option<(Option<u64>, Option<u64>)> = None;
            while let Ok(cmd) = cmd_rx.recv() {
                match cmd {
                    NetCmd::Pricing => {
                        if let Ok(models) = fetch_openrouter_market_pricing() {
                            let cache = PricingCatalogCache {
                                fetched_at_unix: pricing::now_unix(),
                                models,
                            };
                            cache.save();
                            if ev_tx
                                .send(WorkerEvent::PricingLoaded(Some(Arc::new(cache))))
                                .is_ok()
                            {
                                request_tracker_repaint(&repaint_ctx);
                            }
                        } else {
                            // Do NOT call request_repaint on failed/offline fetch (strict 0 Hz idle).
                            let _ = ev_tx.send(WorkerEvent::PricingLoaded(None));
                        }
                    }
                    NetCmd::Quotas { extra_files } => {
                        let keys = locate_openrouter_keys(&extra_files);
                        let mut out = Vec::new();
                        for key in keys {
                            if let Ok(q) = fetch_openrouter_key_quota(&key) {
                                out.push(q);
                            }
                        }
                        sync_openrouter_quotas_to_fabric(&out);
                        let has_fresh = !out.is_empty();
                        if ev_tx.send(WorkerEvent::QuotaLoaded(out)).is_ok() && has_fresh {
                            request_tracker_repaint(&repaint_ctx);
                        }
                    }
                    NetCmd::CodexAccounts { mut seen_routes } => {
                        if let Some(c) = crate::desktop::helpers::codex(None) {
                            seen_routes.insert((
                                PathBuf::from(c.executable),
                                PathBuf::from(c.host_home),
                                PathBuf::from(c.codex_home),
                            ));
                        }
                        let mut out = Vec::new();
                        for (exe, host_home, codex_home) in seen_routes {
                            if let Ok(val) = ai_personas::auth::codex_account_snapshot(
                                &exe,
                                &host_home,
                                &codex_home,
                                ai_personas::provider::Cancellation::default(),
                            ) {
                                out.push(CodexAccountInfo {
                                    connected: val["connected"].as_bool().unwrap_or(false),
                                    account_sha256: val["account_sha256"]
                                        .as_str()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .map(ToOwned::to_owned),
                                    email: val["email"]
                                        .as_str()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .map(ToOwned::to_owned),
                                    plan_slug: val["plan"]
                                        .as_str()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .map(ToOwned::to_owned),
                                    retrieved_unix: now_unix(),
                                });
                            }
                        }
                        let has_fresh = out.iter().any(|i| i.connected);
                        if ev_tx.send(WorkerEvent::CodexAccountLoaded(out)).is_ok() && has_fresh {
                            request_tracker_repaint(&repaint_ctx);
                        }
                    }
                    NetCmd::ColabAccounts {
                        auth_mode,
                        account_hashes,
                    } => {
                        let parsed_mode =
                            ai_personas::colab_cli::accelerators::ColabAuthMode::parse(&auth_mode)
                                .unwrap_or_default();
                        // Never execute a `colab_binary` path read out of workspace SQLite in
                        // passive background telemetry; resolve strictly from host-trusted locations.
                        let auth =
                            ai_personas::colab_cli::cli_bridge::probe_auth(None, parsed_mode);
                        let ts = now_unix();
                        let snap = match &auth {
                            ai_personas::colab_cli::cli_bridge::ColabAuthStatus::CliMissing {
                                ..
                            } => {
                                last_colab_usage = None;
                                colab_usage_error_streak = 0;
                                Some(ColabLiveSnapshot {
                                    connected: false,
                                    cli_available: false,
                                    auth_mode: parsed_mode.cli_value().to_owned(),
                                    cli_version: None,
                                    email: None,
                                    status_summary: auth.summary(),
                                    balance_compute_units: None,
                                    consumption_rate_hourly: None,
                                    active_assignments: None,
                                    account_hashes,
                                    retrieved_unix: ts,
                                })
                            }
                            ai_personas::colab_cli::cli_bridge::ColabAuthStatus::SignedIn {
                                cli_version,
                                email,
                                ..
                            } => {
                                const FRESH_COLAB_USAGE_TTL_SECS: u64 = 1800;
                                let usage =
                                    match ai_personas::colab_cli::cli_bridge::probe_usage(
                                        None,
                                        parsed_mode,
                                    ) {
                                        Ok(u) => {
                                            ai_personas::colab_cli::record_live_usage_snapshot(
                                                Some(u.balance_compute_units),
                                                Some(u.consumption_rate_hourly),
                                                Some(u.active_assignments),
                                            );
                                            colab_usage_error_streak = 0;
                                            last_colab_usage = Some((parsed_mode, u.clone()));
                                            Some(u)
                                        }
                                        Err(_) => {
                                            colab_usage_error_streak =
                                                colab_usage_error_streak.saturating_add(1);
                                            if colab_usage_error_streak == 1 {
                                                last_colab_usage
                                                    .as_ref()
                                                    .filter(|(m, u)| {
                                                        *m == parsed_mode
                                                            && u.balance_compute_units.is_finite()
                                                            && u.probed_unix > 0
                                                            && ts.saturating_sub(u.probed_unix)
                                                                <= FRESH_COLAB_USAGE_TTL_SECS
                                                    })
                                                    .map(|(_, u)| u.clone())
                                            } else {
                                                None
                                            }
                                        }
                                    };
                                Some(ColabLiveSnapshot {
                                    connected: true,
                                    cli_available: true,
                                    auth_mode: parsed_mode.cli_value().to_owned(),
                                    cli_version: cli_version.clone(),
                                    email: email.clone(),
                                    status_summary: auth.summary(),
                                    balance_compute_units: usage
                                        .as_ref()
                                        .map(|u| u.balance_compute_units),
                                    consumption_rate_hourly: usage
                                        .as_ref()
                                        .map(|u| u.consumption_rate_hourly),
                                    active_assignments: usage
                                        .as_ref()
                                        .map(|u| u.active_assignments),
                                    account_hashes,
                                    retrieved_unix: usage
                                        .as_ref()
                                        .map(|u| u.probed_unix)
                                        .unwrap_or(ts),
                                })
                            }
                            ai_personas::colab_cli::cli_bridge::ColabAuthStatus::SignedOut {
                                cli_version,
                                ..
                            }
                            | ai_personas::colab_cli::cli_bridge::ColabAuthStatus::ScopeIncomplete {
                                cli_version,
                                ..
                            } => {
                                last_colab_usage = None;
                                colab_usage_error_streak = 0;
                                Some(ColabLiveSnapshot {
                                    connected: false,
                                    cli_available: true,
                                    auth_mode: parsed_mode.cli_value().to_owned(),
                                    cli_version: cli_version.clone(),
                                    email: auth.email().map(ToOwned::to_owned),
                                    status_summary: auth.summary(),
                                    balance_compute_units: None,
                                    consumption_rate_hourly: None,
                                    active_assignments: None,
                                    account_hashes,
                                    retrieved_unix: ts,
                                })
                            }
                            ai_personas::colab_cli::cli_bridge::ColabAuthStatus::Error {
                                cli_version,
                                ..
                            } => Some(ColabLiveSnapshot {
                                connected: false,
                                cli_available: true,
                                auth_mode: parsed_mode.cli_value().to_owned(),
                                cli_version: cli_version.clone(),
                                email: auth.email().map(ToOwned::to_owned),
                                status_summary: auth.summary(),
                                balance_compute_units: None,
                                consumption_rate_hourly: None,
                                active_assignments: None,
                                account_hashes,
                                retrieved_unix: ts,
                            }),
                        };
                        let norm_bits = |v: f64| -> u64 {
                            if v == 0.0 {
                                0.0_f64.to_bits()
                            } else {
                                v.to_bits()
                            }
                        };
                        let next_state = snap.as_ref().map(|s| {
                            (
                                s.connected,
                                s.cli_available,
                                s.email.clone(),
                                s.balance_compute_units.map(norm_bits),
                                s.consumption_rate_hourly.map(norm_bits),
                                s.active_assignments,
                                s.status_summary.clone(),
                            )
                        });
                        let state_changed = next_state != last_colab_state;
                        if state_changed {
                            last_colab_state = next_state;
                        }
                        if let Some(ref s) = snap {
                            if s.connected {
                                if let Some(bal) = s
                                    .balance_compute_units
                                    .filter(|b| b.is_finite() && *b >= 0.0)
                                {
                                    let acct = s.email.as_deref().unwrap_or("default");
                                    let _ = ai_personas::fabric::sync_colab_cu_to_fabric_registry(
                                        acct,
                                        bal,
                                        s.consumption_rate_hourly,
                                        true,
                                    );
                                }
                            }
                        }
                        let has_fresh = snap.as_ref().is_some_and(|s| s.connected);
                        if ev_tx.send(WorkerEvent::ColabAccountLoaded(snap)).is_ok()
                            && (has_fresh || state_changed)
                        {
                            request_tracker_repaint(&repaint_ctx);
                        }
                    }
                    NetCmd::AgyUsage => {
                        let installed = *agy_installed_cached.get_or_insert_with(|| {
                            ai_personas::protocol::acp::scan_installed_acp_agents()
                                .into_iter()
                                .any(|a| a.id == "antigravity" && a.installed)
                        });
                        if !installed {
                            let _ = ev_tx.send(WorkerEvent::AgyUsageLoaded {
                                installed: false,
                                updated: false,
                            });
                            continue;
                        }
                        match ai_personas::protocol::acp::probe_antigravity_usage_zero_token() {
                            Ok(snap) => {
                                let headroom = snap
                                    .remaining_fraction
                                    .filter(|f| f.is_finite())
                                    .map(|f| f.clamp(0.0, 1.0));
                                let next_agy = (
                                    headroom.map(|h| (h * 10_000.0).round() as u64),
                                    snap.reset_at_unix,
                                );
                                let updated = last_agy_state != Some(next_agy);
                                last_agy_state = Some(next_agy);
                                if let Ok(reg) =
                                    ai_personas::fabric::FabricRegistry::open_default()
                                {
                                    let agy_hard_quota = headroom.is_some_and(|h| h <= 0.0);
                                    let now_u = now_unix();
                                    let preserve_active_limit = !agy_hard_quota
                                        && reg
                                            .surface_safety_snapshot(
                                                ai_personas::fabric::PoolSurfaceKind::Antigravity,
                                                None,
                                                now_u.saturating_mul(1000),
                                            )
                                            .ok()
                                            .is_some_and(|s| {
                                                !s.health.is_routable_at(now_u)
                                                    || s.circuit_breaker.is_some()
                                            });
                                    if !preserve_active_limit {
                                        let obs = ai_personas::fabric::LiveQuotaObservation {
                                            http_status: Some(200),
                                            headroom,
                                            remaining_units: headroom.map(|h| h * 100.0),
                                            total_units: headroom.map(|_| 100.0),
                                            reset_at_unix: snap.reset_at_unix,
                                            is_hard_quota: agy_hard_quota,
                                            ..Default::default()
                                        };
                                        let _ = reg.apply_live_quota_observation(
                                            ai_personas::fabric::PoolSurfaceKind::Antigravity,
                                            None,
                                            None,
                                            &obs,
                                            now_u,
                                        );
                                    }
                                }
                                if ev_tx
                                    .send(WorkerEvent::AgyUsageLoaded {
                                        installed: true,
                                        updated,
                                    })
                                    .is_ok()
                                    && updated
                                {
                                    request_tracker_repaint(&repaint_ctx);
                                }
                            }
                            Err(_) => {
                                let _ = ev_tx.send(WorkerEvent::AgyUsageLoaded {
                                    installed: true,
                                    updated: false,
                                });
                            }
                        }
                    }
                }
            }
        });
}

pub struct TrackerController {
    pub scope: TrackerScope,
    pub window: TimeWindow,
    pub tab: TrackerTab,
    pub econ_tab: EconomicsSubTab,
    pub breakdown: BreakdownKind,
    pub sankey_mode: SankeyMode,
    pub call_filter: CallFilter,
    pub call_search: String,
    pub call_filter_cache: CallFilterCache,
    pub constellation_cache: ConstellationLayoutCache,
    pub model_search: String,
    /// Interactive cross-filter set by clicking an Account node in the Flow Ribbon or Accounts tab.
    pub filter_account: Option<String>,
    /// Interactive day filter (UTC midnight unix) set by clicking a Day cell in the Activity Strip.
    pub filter_day_utc: Option<u64>,
    pub config: EconomicsConfig,
    pub catalog: Arc<PricingCatalogCache>,
    /// Persisted store of live-retrieved account plan snapshots per provider & billing month (`YYYY-MM`).
    pub plan_store: AccountPlanStore,
    /// All live-fetched OpenRouter key quotas (matched to accounts via `account_sha256`).
    pub openrouter_quotas: Vec<OpenRouterKeyQuota>,
    /// Live Google Colab CLI auth & Compute Units snapshot (probed ONLY when a scanned workspace uses Colab CLI).
    pub colab_live: Option<ColabLiveSnapshot>,
    /// Consolidated live `fabric.sqlite` safety, Browser ACP budget, routing strategy, and enrolled
    /// subscription pool snapshot (loaded strictly on stamp / bridge generation change).
    pub fabric_sync: store::FabricSafetySyncSnapshot,
    pub workspaces: Vec<Arc<WorkspaceTelemetry>>,
    pub rollup: Option<Arc<TrackerRollup>>,
    /// Monotonic sequence bumped whenever `rollup` changes (keys `CallFilterCache`).
    pub rollup_seq: u64,
    pub workspace_summary: TopBarSummary,
    pub global_summary: TopBarSummary,
    pub status_notice: Option<String>,
    pub editing_model: Option<String>,
    pub edit_in_str: String,
    pub edit_cached_str: String,
    pub edit_write_str: String,
    pub edit_write_1h: Option<f64>,
    pub edit_out_str: String,
    pub renaming_account: Option<String>,
    pub rename_account_buf: String,
    /// Detected local workstation CPU / RAM / GPU specs used to drive realistic Local Rig economics.
    pub local_hw: hardware::LocalHardwareProfile,
    pub local_hw_ready: bool,
    /// Bounded 60-sample ring buffer of live host vitals (polled at 0.5 Hz ONLY while Local Rig is open).
    pub live_vitals: VecDeque<hardware::LiveVitalsSnapshot>,
    /// Inline "Add Cloud Credit Source" form state inside Economics & Hosting.
    pub adding_credit_source: bool,
    pub new_credit_account: String,
    pub new_credit_label: String,
    pub new_credit_kind: pricing::CreditKind,
    pub new_credit_amount_str: String,
    /// Inline "Register Deployed Cloud LLM Instance" form state.
    pub adding_cloud_instance: bool,
    pub new_inst_name: String,
    pub new_inst_gpu: String,
    pub new_inst_account: String,
    pub new_inst_hourly_str: String,
    pub new_inst_hours_str: String,
    pub new_inst_match_model: String,

    current_workspace: Option<PathBuf>,
    last_raw_workspace: Option<PathBuf>,
    current_work: Option<String>,
    local_cmd_tx: Sender<LocalCmd>,
    net_cmd_tx: Sender<NetCmd>,
    ev_rx: Receiver<WorkerEvent>,
    repaint_ctx: Arc<Mutex<Option<egui::Context>>>,
    scan_in_flight: bool,
    rollup_in_flight: bool,
    pricing_in_flight: bool,
    quota_in_flight: bool,
    codex_account_in_flight: bool,
    colab_account_in_flight: bool,
    agy_usage_in_flight: bool,
    agy_available: bool,
    colab_probe_started: Option<Instant>,
    vitals_in_flight: bool,
    last_scan: Option<Instant>,
    last_pricing_attempt: Option<Instant>,
    pricing_failure_streak: u32,
    last_quota_fetch: Option<Instant>,
    last_codex_fetch: Option<Instant>,
    last_colab_fetch: Option<Instant>,
    last_agy_fetch: Option<Instant>,
    last_vitals_sample: Option<Instant>,
    quota_attempted_once: bool,
    codex_attempted_once: bool,
    colab_attempted_once: bool,
    was_console_open: bool,
    was_on_audit: bool,
    has_active_scan: bool,
    has_full_scan: bool,
    needs_full_scan: bool,
    force_emit_next_scan: bool,
    seen_or_key_files: BTreeSet<PathBuf>,
    seen_codex_routes: BTreeSet<(PathBuf, PathBuf, PathBuf)>,
    seen_colab_routes: BTreeSet<store::ColabRouteInfo>,
    seen_colab_account_hashes: BTreeSet<String>,
    seen_colab_calls: bool,
    dirty_rollup: bool,
    rollup_gen: u64,
    rollup_gen_applied: u64,
}

impl Default for TrackerController {
    fn default() -> Self {
        Self::new(None, None)
    }
}

impl TrackerController {
    pub fn new(current_workspace: Option<PathBuf>, current_work: Option<String>) -> Self {
        let (ev_tx, ev_rx) = mpsc::channel();
        let (local_cmd_tx, local_cmd_rx) = mpsc::channel();
        let (net_cmd_tx, net_cmd_rx) = mpsc::channel();
        let repaint_ctx = Arc::new(Mutex::new(None));

        spawn_local_worker(local_cmd_rx, ev_tx.clone(), Arc::clone(&repaint_ctx));
        spawn_net_worker(net_cmd_rx, ev_tx, Arc::clone(&repaint_ctx));

        let mut config = EconomicsConfig::load();
        hardware::spawn_background_detect();
        let (local_hw, local_hw_ready) = if hardware::try_cached_has_gpu().is_some() {
            let hw = hardware::LocalHardwareProfile::detect_cached();
            if !config.local_hosting.user_customized {
                config.local_hosting.hardware_label = hw.recommended_rig_label.clone();
                config.local_hosting.load_watts = hw.estimated_load_watts;
                config.local_hosting.electricity_usd_per_kwh = hw.electricity_usd_per_kwh;
            }
            (hw, true)
        } else {
            let _ = local_cmd_tx.send(LocalCmd::DetectHardware);
            (hardware::placeholder_profile(), false)
        };

        let catalog = Arc::new(PricingCatalogCache::load());
        let plan_store = AccountPlanStore::load();
        let canon_ws = current_workspace
            .as_deref()
            .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
        let scope = match (&canon_ws, &current_work) {
            (Some(ws), Some(wid)) if !wid.is_empty() => TrackerScope::Task {
                workspace: ws.clone(),
                work_id: wid.clone(),
            },
            (Some(ws), _) => TrackerScope::Workspace(ws.clone()),
            (None, _) => TrackerScope::Global,
        };
        Self {
            scope,
            window: TimeWindow::AllTime,
            tab: TrackerTab::Overview,
            econ_tab: EconomicsSubTab::Overview,
            breakdown: BreakdownKind::Tasks,
            sankey_mode: SankeyMode::ByPurpose,
            call_filter: CallFilter::All,
            call_search: String::new(),
            call_filter_cache: CallFilterCache::default(),
            constellation_cache: ConstellationLayoutCache::default(),
            model_search: String::new(),
            filter_account: None,
            filter_day_utc: None,
            config,
            catalog,
            plan_store,
            openrouter_quotas: Vec::new(),
            colab_live: None,
            fabric_sync: store::FabricSafetySyncSnapshot::default(),
            workspaces: Vec::new(),
            rollup: None,
            rollup_seq: 0,
            workspace_summary: TopBarSummary::default(),
            global_summary: TopBarSummary::default(),
            status_notice: None,
            editing_model: None,
            edit_in_str: String::new(),
            edit_cached_str: String::new(),
            edit_write_str: String::new(),
            edit_write_1h: None,
            edit_out_str: String::new(),
            renaming_account: None,
            rename_account_buf: String::new(),
            local_hw,
            local_hw_ready,
            live_vitals: VecDeque::with_capacity(LIVE_VITALS_MAX_SAMPLES),
            adding_credit_source: false,
            new_credit_account: String::new(),
            new_credit_label: String::new(),
            new_credit_kind: pricing::CreditKind::ClaimedFree,
            new_credit_amount_str: "100".to_owned(),
            adding_cloud_instance: false,
            new_inst_name: String::new(),
            new_inst_gpu: "1× A100 80GB".to_owned(),
            new_inst_account: String::new(),
            new_inst_hourly_str: "1.69".to_owned(),
            new_inst_hours_str: "0".to_owned(),
            new_inst_match_model: String::new(),
            current_workspace: canon_ws,
            last_raw_workspace: current_workspace,
            current_work,
            local_cmd_tx,
            net_cmd_tx,
            ev_rx,
            repaint_ctx,
            scan_in_flight: false,
            rollup_in_flight: false,
            pricing_in_flight: false,
            quota_in_flight: false,
            codex_account_in_flight: false,
            colab_account_in_flight: false,
            agy_usage_in_flight: false,
            agy_available: true,
            colab_probe_started: None,
            vitals_in_flight: false,
            last_scan: None,
            last_pricing_attempt: None,
            pricing_failure_streak: 0,
            last_quota_fetch: None,
            last_codex_fetch: None,
            last_colab_fetch: None,
            last_agy_fetch: None,
            last_vitals_sample: None,
            quota_attempted_once: false,
            codex_attempted_once: false,
            colab_attempted_once: false,
            was_console_open: false,
            was_on_audit: false,
            has_active_scan: false,
            has_full_scan: false,
            needs_full_scan: false,
            force_emit_next_scan: false,
            seen_or_key_files: BTreeSet::new(),
            seen_codex_routes: BTreeSet::new(),
            seen_colab_routes: BTreeSet::new(),
            seen_colab_account_hashes: BTreeSet::new(),
            seen_colab_calls: false,
            dirty_rollup: true,
            rollup_gen: 0,
            rollup_gen_applied: 0,
        }
    }

    pub(crate) fn bind_repaint_ctx(&self, ctx: &egui::Context) {
        register_repaint_ctx(ctx);
        if let Ok(mut guard) = self.repaint_ctx.lock() {
            if guard.is_none() {
                *guard = Some(ctx.clone());
            }
        }
    }

    pub fn set_context(&mut self, workspace: Option<&Path>, focused_work: Option<&str>) {
        let work_ref = focused_work.filter(|s| !s.is_empty());
        if self.last_raw_workspace.as_deref() != workspace {
            self.last_raw_workspace = workspace.map(Path::to_path_buf);
            let canon =
                workspace.map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
            if self.current_workspace != canon {
                self.current_workspace = canon.clone();
                self.last_scan = None;
                self.has_active_scan = false;
                self.has_full_scan = false;
                self.force_emit_next_scan = true;
                if let Some(ws) = canon {
                    if !self.was_console_open {
                        self.workspaces.retain(|w| w.dir == ws);
                        let _ = self.local_cmd_tx.send(LocalCmd::PruneClosed {
                            active_workspace: Some(ws.clone()),
                        });
                    }
                    self.scope = match work_ref {
                        Some(wid) => TrackerScope::Task {
                            workspace: ws,
                            work_id: wid.to_owned(),
                        },
                        None => TrackerScope::Workspace(ws),
                    };
                } else {
                    self.scope = TrackerScope::Global;
                }
                self.dirty_rollup = true;
            }
        }
        if self.current_work.as_deref() != work_ref {
            self.current_work = work_ref.map(ToOwned::to_owned);
            if let TrackerScope::Task {
                workspace: ref ws,
                work_id: ref mut wid,
            } = self.scope
            {
                if wid.is_empty() {
                    if let (Some(cws), Some(cw)) = (&self.current_workspace, &self.current_work) {
                        if ws == cws {
                            *wid = cw.clone();
                            self.dirty_rollup = true;
                        }
                    }
                }
            }
        }
    }

    pub fn current_workspace(&self) -> Option<&Path> {
        self.current_workspace.as_deref()
    }

    pub fn current_work(&self) -> Option<&str> {
        self.current_work.as_deref()
    }

    pub fn force_refresh(&mut self) {
        self.last_scan = None;
        self.last_pricing_attempt = None;
        self.pricing_failure_streak = 0;
        self.last_quota_fetch = None;
        self.last_codex_fetch = None;
        self.last_colab_fetch = None;
        self.last_agy_fetch = None;
        self.agy_available = true;
        self.needs_full_scan = true;
        self.force_emit_next_scan = true;
        if !self.scan_in_flight {
            self.needs_full_scan = false;
            self.force_emit_next_scan = false;
            self.trigger_scan(true, true);
        }
        self.trigger_pricing_fetch(true);
        self.quota_attempted_once = true;
        self.trigger_quota_fetch(true);
        self.codex_attempted_once = true;
        self.trigger_codex_account_fetch();
        if self.has_colab_workspace() {
            self.colab_attempted_once = true;
            self.trigger_colab_account_fetch();
        }
        self.trigger_agy_usage_fetch();
    }

    pub fn refresh_live_plans(&mut self) {
        self.last_quota_fetch = None;
        self.last_codex_fetch = None;
        self.last_colab_fetch = None;
        self.quota_attempted_once = true;
        self.codex_attempted_once = true;
        self.trigger_quota_fetch(true);
        self.trigger_codex_account_fetch();
        if self.has_colab_workspace() {
            self.colab_attempted_once = true;
            self.trigger_colab_account_fetch();
        }
        self.status_notice = Some("Refreshing live account plans from providers…".to_owned());
    }

    pub fn has_colab_workspace(&self) -> bool {
        self.seen_colab_calls
            || !self.seen_colab_routes.is_empty()
            || !self.seen_colab_account_hashes.is_empty()
            || self.workspaces.iter().any(|w| w.is_colab_cli_configured)
    }

    pub fn is_colab_probe_in_flight(&self) -> bool {
        self.colab_account_in_flight
    }

    pub fn colab_probe_elapsed_secs(&self) -> u64 {
        self.colab_probe_started
            .map(|t| t.elapsed().as_secs())
            .unwrap_or(0)
    }

    /// True when a managed Google Colab runtime is locally live or live `colab usage`
    /// reports active assignments / non-zero hourly CU burn.
    pub fn is_colab_runtime_running(&self) -> bool {
        if ai_personas::colab_cli::load_live_colab_state()
            .is_some_and(|s| s.status.eq_ignore_ascii_case("running"))
        {
            return true;
        }
        self.colab_live.as_ref().is_some_and(|s| {
            s.connected
                && (s.active_assignments.is_some_and(|n| n > 0)
                    || s.consumption_rate_hourly
                        .is_some_and(|r| r.is_finite() && r > 0.0))
        })
    }

    fn record_colab_workspace(&mut self, ws: &WorkspaceTelemetry) -> bool {
        let mut discovered = false;
        if let Some(route) = &ws.colab_route {
            if self.seen_colab_routes.insert(route.clone()) {
                discovered = true;
            }
        }
        if let Some(h) = ws
            .colab_account_sha256
            .as_deref()
            .filter(|s| !s.is_empty())
        {
            if self.seen_colab_account_hashes.insert(h.to_owned()) {
                discovered = true;
            }
        }
        for c in &ws.calls {
            let is_colab = c.transport_profile.to_ascii_lowercase().contains("colab")
                || c.provider_label.to_ascii_lowercase().contains("colab");
            if is_colab {
                if !self.seen_colab_calls {
                    self.seen_colab_calls = true;
                    discovered = true;
                }
                if !c.account_sha256.is_empty()
                    && self
                        .seen_colab_account_hashes
                        .insert(c.account_sha256.clone())
                {
                    discovered = true;
                }
            }
        }
        discovered
    }

    pub fn poll(&mut self, live_activity: bool, console_open: bool) -> bool {
        let mut changed = false;

        let on_audit_tab = console_open && self.tab == TrackerTab::Audit;
        let active_console = console_open && !on_audit_tab;
        let console_just_opened = console_open && !self.was_console_open;
        let console_just_closed = !console_open && self.was_console_open;
        let left_audit_tab = active_console && self.was_on_audit;
        self.was_console_open = console_open;
        self.was_on_audit = on_audit_tab;
        if !console_open {
            // Release full `Arc<TrackerRollup>` (`recent_calls`, `flow`, `series`),
            // console-only UI caches, and non-active workspaces while the Observatory
            // console is closed so steady-state UI RSS stays low.
            self.rollup = None;
            if !self.call_filter_cache.indices.is_empty()
                || !self.call_filter_cache.heights.is_empty()
                || !self.call_filter_cache.prefix_y.is_empty()
            {
                self.call_filter_cache = CallFilterCache::default();
            }
            if !self.constellation_cache.nodes.is_empty() {
                self.constellation_cache = ConstellationLayoutCache::default();
            }
            if !self.live_vitals.is_empty() {
                self.live_vitals.clear();
                self.live_vitals.shrink_to_fit();
            }
            if let Some(active) = self.current_workspace.as_deref() {
                let before = self.workspaces.len();
                self.workspaces.retain(|w| w.dir.as_path() == active);
                if self.workspaces.len() != before || console_just_closed {
                    self.has_full_scan = false;
                    let _ = self.local_cmd_tx.send(LocalCmd::PruneClosed {
                        active_workspace: Some(active.to_path_buf()),
                    });
                }
            }
        }
        if (console_just_opened && !on_audit_tab) || left_audit_tab {
            self.needs_full_scan = true;
            if !self.has_full_scan {
                self.force_emit_next_scan = true;
            }
            self.last_scan = None;
            self.dirty_rollup = true;
        }

        while let Ok(ev) = self.ev_rx.try_recv() {
            match ev {
                WorkerEvent::HardwareDetected(hw) => {
                    if !self.config.local_hosting.user_customized {
                        self.config.local_hosting.hardware_label = hw.recommended_rig_label.clone();
                        self.config.local_hosting.load_watts = hw.estimated_load_watts;
                        self.config.local_hosting.electricity_usd_per_kwh =
                            hw.electricity_usd_per_kwh;
                    }
                    self.local_hw = hw;
                    self.local_hw_ready = true;
                    self.dirty_rollup = true;
                    changed = true;
                }
                WorkerEvent::WorkspacesLoaded(list) => {
                    self.scan_in_flight = false;
                    self.has_active_scan = true;
                    self.has_full_scan = true;
                    let mut new_or_files = false;
                    let mut new_codex_routes = false;
                    let mut new_colab_routes = false;
                    for ws in &list {
                        if let Some(p) = &ws.openrouter_key_file {
                            if self.seen_or_key_files.insert(p.clone()) {
                                new_or_files = true;
                            }
                        }
                        if let Some(r) = &ws.codex_route {
                            if self.seen_codex_routes.insert(r.clone()) {
                                new_codex_routes = true;
                            }
                        }
                        if self.record_colab_workspace(ws) {
                            new_colab_routes = true;
                        }
                    }
                    if !console_open {
                        if let Some(active) = self.current_workspace.as_deref() {
                            self.workspaces = list
                                .into_iter()
                                .filter(|w| w.dir.as_path() == active)
                                .collect();
                            self.has_full_scan = false;
                            let _ = self.local_cmd_tx.send(LocalCmd::PruneClosed {
                                active_workspace: Some(active.to_path_buf()),
                            });
                        } else {
                            self.workspaces = list;
                        }
                    } else {
                        self.workspaces = list;
                    }
                    if new_or_files && !self.quota_in_flight {
                        self.last_quota_fetch = None;
                        self.quota_attempted_once = false;
                    }
                    if new_codex_routes && !self.codex_account_in_flight {
                        self.last_codex_fetch = None;
                        self.codex_attempted_once = false;
                    }
                    if new_colab_routes && !self.colab_account_in_flight {
                        self.last_colab_fetch = None;
                        self.colab_attempted_once = false;
                    }
                    self.dirty_rollup = true;
                    changed = true;
                }
                WorkerEvent::SingleWorkspaceLoaded(ws) => {
                    self.scan_in_flight = false;
                    self.has_active_scan = true;
                    let mut new_or_files = false;
                    let mut new_codex_routes = false;
                    if let Some(p) = &ws.openrouter_key_file {
                        if self.seen_or_key_files.insert(p.clone()) {
                            new_or_files = true;
                        }
                    }
                    if let Some(r) = &ws.codex_route {
                        if self.seen_codex_routes.insert(r.clone()) {
                            new_codex_routes = true;
                        }
                    }
                    let new_colab_routes = self.record_colab_workspace(&ws);
                    if !console_open
                        && self.current_workspace.as_deref() == Some(ws.dir.as_path())
                    {
                        self.workspaces = vec![ws];
                        self.has_full_scan = false;
                    } else if let Some(slot) = self.workspaces.iter_mut().find(|w| w.dir == ws.dir) {
                        *slot = ws;
                    } else {
                        self.workspaces.push(ws);
                    }
                    if new_or_files && !self.quota_in_flight {
                        self.last_quota_fetch = None;
                        self.quota_attempted_once = false;
                    }
                    if new_codex_routes && !self.codex_account_in_flight {
                        self.last_codex_fetch = None;
                        self.codex_attempted_once = false;
                    }
                    if new_colab_routes && !self.colab_account_in_flight {
                        self.last_colab_fetch = None;
                        self.colab_attempted_once = false;
                    }
                    self.dirty_rollup = true;
                    changed = true;
                }
                WorkerEvent::FabricSafetyLoaded(sync) => {
                    self.fabric_sync = sync;
                    self.dirty_rollup = true;
                    changed = true;
                }
                WorkerEvent::ScanUnchanged { full } => {
                    self.scan_in_flight = false;
                    self.has_active_scan = true;
                    if full {
                        self.has_full_scan = true;
                    }
                    if active_console && self.rollup.is_none() {
                        self.dirty_rollup = true;
                    }
                }
                WorkerEvent::RollupComputed {
                    gen,
                    rollup,
                    workspace_summary,
                    global_summary,
                    resolved_scope,
                } => {
                    if gen >= self.rollup_gen {
                        self.rollup_in_flight = false;
                    }
                    if gen >= self.rollup_gen_applied {
                        self.rollup_gen_applied = gen;
                        if let Some(s) = resolved_scope {
                            self.scope = s;
                        }
                        if let Some(r) = rollup {
                            if console_open {
                                self.rollup = Some(r);
                                self.rollup_seq = self.rollup_seq.wrapping_add(1).max(1);
                            }
                        }
                        if let Some(ws) = workspace_summary {
                            self.workspace_summary = ws;
                        }
                        if let Some(gl) = global_summary {
                            self.global_summary = gl;
                        }
                        changed = true;
                    }
                }
                WorkerEvent::ConfigSaved(res) => {
                    match res {
                        Ok(()) => {
                            self.status_notice =
                                Some("Economics & account settings saved.".to_owned());
                        }
                        Err(e) => {
                            self.status_notice = Some(format!("Save error: {e}"));
                        }
                    }
                    changed = true;
                }
                WorkerEvent::PricingLoaded(maybe_cat) => {
                    self.pricing_in_flight = false;
                    self.last_pricing_attempt = Some(Instant::now());
                    if let Some(cat) = maybe_cat.filter(|c| !c.models.is_empty()) {
                        self.pricing_failure_streak = 0;
                        self.catalog = cat;
                        self.dirty_rollup = true;
                        changed = true;
                    } else {
                        self.pricing_failure_streak = self.pricing_failure_streak.saturating_add(1);
                    }
                }
                WorkerEvent::QuotaLoaded(quotas) => {
                    self.quota_in_flight = false;
                    self.last_quota_fetch = Some(Instant::now());
                    if !quotas.is_empty() {
                        let ts = now_unix();
                        for q in &quotas {
                            let (plan_slug, plan_label, list_monthly) = if q.is_free_tier {
                                (
                                    "openrouter_free".to_owned(),
                                    "OpenRouter Free Tier".to_owned(),
                                    Some(0.0),
                                )
                            } else {
                                (
                                    "openrouter_paid".to_owned(),
                                    "OpenRouter Pay-Per-Token".to_owned(),
                                    None,
                                )
                            };
                            self.plan_store.record_in_memory(AccountPlanSnapshot {
                                provider_kind: "openrouter".to_owned(),
                                account_hashes: q.matched_account_hashes.clone(),
                                account_identity: q.label.clone(),
                                plan_slug,
                                plan_label,
                                list_monthly_usd: list_monthly,
                                included_monthly_cu: None,
                                remaining_cu: None,
                                payg_remaining_cu: None,
                                billing_month: utc_billing_month(ts),
                                retrieved_unix: ts,
                                source: "OpenRouter /api/v1/key".to_owned(),
                            });
                        }
                        let _ = self
                            .local_cmd_tx
                            .send(LocalCmd::SavePlanStore(self.plan_store.clone()));
                        self.openrouter_quotas = quotas;
                        self.last_scan = None;
                        self.dirty_rollup = true;
                        changed = true;
                    }
                }
                WorkerEvent::CodexAccountLoaded(infos) => {
                    self.codex_account_in_flight = false;
                    self.last_codex_fetch = Some(Instant::now());
                    let mut recorded = false;
                    for info in infos {
                        if info.connected {
                            let slug = info
                                .plan_slug
                                .as_deref()
                                .unwrap_or("")
                                .trim()
                                .to_ascii_lowercase();
                            let (plan_label, list_monthly) = chatgpt_plan_details(&slug);
                            self.plan_store.record_in_memory(AccountPlanSnapshot {
                                provider_kind: "chatgpt_oauth".to_owned(),
                                account_hashes: info.account_sha256.into_iter().collect(),
                                account_identity: info.email.clone(),
                                plan_slug: if slug.is_empty() {
                                    "unknown".to_owned()
                                } else {
                                    slug
                                },
                                plan_label,
                                list_monthly_usd: list_monthly,
                                included_monthly_cu: None,
                                remaining_cu: None,
                                payg_remaining_cu: None,
                                billing_month: utc_billing_month(info.retrieved_unix),
                                retrieved_unix: info.retrieved_unix,
                                source: "Codex account/read".to_owned(),
                            });
                            recorded = true;
                        }
                    }
                    if recorded {
                        let _ = self
                            .local_cmd_tx
                            .send(LocalCmd::SavePlanStore(self.plan_store.clone()));
                        self.dirty_rollup = true;
                        changed = true;
                    }
                }
                WorkerEvent::ColabAccountLoaded(maybe_snap) => {
                    self.colab_account_in_flight = false;
                    self.colab_probe_started = None;
                    self.last_colab_fetch = Some(Instant::now());
                    if let Some(mut snap) = maybe_snap {
                        if snap.connected {
                            let mut hashes: Vec<String> =
                                self.seen_colab_account_hashes.iter().cloned().collect();
                            for h in &snap.account_hashes {
                                if !h.is_empty() && !hashes.contains(h) {
                                    hashes.push(h.clone());
                                }
                            }
                            for ws in &self.workspaces {
                                if let Some(h) = ws
                                    .colab_account_sha256
                                    .as_deref()
                                    .filter(|s| !s.is_empty())
                                {
                                    if !hashes.iter().any(|x| x == h) {
                                        hashes.push(h.to_owned());
                                    }
                                }
                            }
                            if snap
                                .email
                                .as_deref()
                                .map(str::trim)
                                .is_none_or(str::is_empty)
                            {
                                let prev_email = self
                                    .colab_live
                                    .as_ref()
                                    .filter(|prev| prev.connected)
                                    .and_then(|prev| prev.email.clone())
                                    .or_else(|| {
                                        self.plan_store
                                            .latest_for_account("", "google_colab")
                                            .and_then(|s| s.account_identity.clone())
                                    })
                                    .or_else(|| {
                                        hashes.iter().find_map(|h| {
                                            self.plan_store
                                                .latest_for_account(h, "google_colab")
                                                .and_then(|s| s.account_identity.clone())
                                        })
                                    })
                                    .or_else(|| {
                                        self.plan_store
                                            .latest
                                            .values()
                                            .filter(|s| {
                                                s.provider_kind == "google_colab"
                                                    && s.account_identity
                                                        .as_deref()
                                                        .is_some_and(|id| !id.trim().is_empty())
                                            })
                                            .max_by_key(|s| s.retrieved_unix)
                                            .and_then(|s| s.account_identity.clone())
                                    });
                                if prev_email.is_some() {
                                    snap.email = prev_email;
                                }
                            }
                            if snap.balance_compute_units.is_none() {
                                let same_account = |prev_email: Option<&str>| -> bool {
                                    match (prev_email, snap.email.as_deref()) {
                                        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                                        _ => true,
                                    }
                                };
                                let prev_balance = self
                                    .colab_live
                                    .as_ref()
                                    .filter(|prev| {
                                        prev.connected && same_account(prev.email.as_deref())
                                    })
                                    .and_then(|prev| prev.balance_compute_units)
                                    .or_else(|| {
                                        self.plan_store
                                            .latest_for_account("", "google_colab")
                                            .filter(|s| {
                                                s.provider_kind == "google_colab"
                                                    && same_account(s.account_identity.as_deref())
                                            })
                                            .and_then(|s| s.remaining_cu)
                                    })
                                    .or_else(|| {
                                        hashes.iter().find_map(|h| {
                                            self.plan_store
                                                .latest_for_account(h, "google_colab")
                                                .filter(|s| {
                                                    s.provider_kind == "google_colab"
                                                        && same_account(
                                                            s.account_identity.as_deref(),
                                                        )
                                                })
                                                .and_then(|s| s.remaining_cu)
                                        })
                                    });
                                if prev_balance.is_some() {
                                    snap.balance_compute_units = prev_balance;
                                    if let Some(prev) = self.colab_live.as_ref().filter(|prev| {
                                        prev.connected
                                            && same_account(prev.email.as_deref())
                                            && prev.retrieved_unix > 0
                                            && now_unix().saturating_sub(prev.retrieved_unix)
                                                <= 1800
                                    }) {
                                        if snap.consumption_rate_hourly.is_none() {
                                            snap.consumption_rate_hourly =
                                                prev.consumption_rate_hourly;
                                        }
                                        if snap.active_assignments.is_none() {
                                            snap.active_assignments = prev.active_assignments;
                                        }
                                    }
                                }
                            }
                            // Store ONLY live-probed Colab CLI metadata here; user-selected plan
                            // pricing / CU tiers are applied dynamically in `compute_rollup` so
                            // switching plans (including back to "Auto / Live") takes effect at once.
                            let base_snap = AccountPlanSnapshot {
                                provider_kind: "google_colab".to_owned(),
                                account_hashes: Vec::new(),
                                account_identity: snap.email.clone(),
                                plan_slug: "colab_cli".to_owned(),
                                plan_label: "Google Colab CLI".to_owned(),
                                list_monthly_usd: None,
                                included_monthly_cu: None,
                                remaining_cu: snap.balance_compute_units,
                                payg_remaining_cu: None,
                                billing_month: utc_billing_month(snap.retrieved_unix),
                                retrieved_unix: snap.retrieved_unix,
                                source: "Google Colab CLI (whoami + usage)".to_owned(),
                            };
                            self.plan_store.record_in_memory(base_snap.clone());
                            if !hashes.is_empty() {
                                let mut bound = base_snap;
                                bound.account_hashes = hashes;
                                self.plan_store.record_in_memory(bound);
                            }
                            let _ = self
                                .local_cmd_tx
                                .send(LocalCmd::SavePlanStore(self.plan_store.clone()));
                        }
                        if snap.connected && snap.balance_compute_units.is_some() {
                            self.last_scan = None;
                        }
                        self.colab_live = Some(snap);
                        self.dirty_rollup = true;
                        changed = true;
                    }
                }
                WorkerEvent::AgyUsageLoaded { installed, updated } => {
                    self.agy_usage_in_flight = false;
                    self.last_agy_fetch = Some(Instant::now());
                    if !installed {
                        self.agy_available = false;
                    } else if updated {
                        self.last_scan = None;
                        self.dirty_rollup = true;
                        changed = true;
                    }
                }
                WorkerEvent::VitalsSampled(snap) => {
                    self.vitals_in_flight = false;
                    self.last_vitals_sample = Some(Instant::now());
                    if self.live_vitals.len() >= LIVE_VITALS_MAX_SAMPLES {
                        self.live_vitals.pop_front();
                    }
                    self.live_vitals.push_back(snap);
                    changed = true;
                }
            }
        }

        // Dispatch interactive rollups BEFORE starting slow full-library scans so
        // opening the API Tracker renders the active workspace immediately (<100ms)
        // instead of blocking behind a multi-workspace SQLite `load_all()` scan.
        let ready_for_rollup = match self.current_workspace.as_ref() {
            Some(cur) => {
                self.has_active_scan
                    || self.has_full_scan
                    || self.workspaces.iter().any(|w| &w.dir == cur)
            }
            None => !self.workspaces.is_empty() || self.has_full_scan,
        };
        if ready_for_rollup
            && (self.dirty_rollup
                || (active_console && self.rollup.is_none() && !self.rollup_in_flight))
        {
            self.dispatch_rollup(active_console);
        }

        let need_active_first = self.current_workspace.is_some()
            && !self.has_active_scan
            && !self.has_full_scan
            && !self
                .current_workspace
                .as_ref()
                .is_some_and(|cur| self.workspaces.iter().any(|w| &w.dir == cur));
        let want_full_scan = !need_active_first
            && (active_console || self.current_workspace.is_none() || self.needs_full_scan);
        let interval = if live_activity && !on_audit_tab {
            if crate::desktop::design::is_software_gl() && !console_open {
                POLL_INTERVAL_IDLE
            } else {
                POLL_INTERVAL_ACTIVE
            }
        } else if on_audit_tab || self.current_workspace.is_none() {
            POLL_INTERVAL_LIBRARY_IDLE
        } else {
            POLL_INTERVAL_IDLE
        };
        let scan_due = need_active_first
            || self.needs_full_scan
            || self.last_scan.is_none_or(|t| t.elapsed() >= interval);
        if scan_due && !self.scan_in_flight {
            if need_active_first {
                // Fast single-workspace scan first so the active workspace renders
                // immediately; keep `needs_full_scan` intact so the full library
                // scan runs in the background right after the active rollup renders.
                self.trigger_scan(false, true);
            } else {
                let force_emit = self.force_emit_next_scan;
                self.needs_full_scan = false;
                self.force_emit_next_scan = false;
                self.trigger_scan(want_full_scan, force_emit);
            }
        }

        let pricing_backoff = pricing_backoff_duration(self.pricing_failure_streak);
        let pricing_due = self
            .last_pricing_attempt
            .is_none_or(|t| t.elapsed() >= pricing_backoff);
        if (active_console || self.catalog.models.is_empty())
            && self.catalog.is_stale()
            && pricing_due
            && !self.pricing_in_flight
        {
            self.trigger_pricing_fetch(false);
        }

        let quota_due = self
            .last_quota_fetch
            .is_none_or(|t| t.elapsed() >= QUOTA_REFRESH_TTL);
        let quota_needs_initial =
            !self.quota_attempted_once && !self.plan_store.has_any_for_provider("openrouter");
        if (active_console
            || quota_needs_initial
            || self.workspace_summary.active_quota_alert.is_some())
            && quota_due
            && !self.quota_in_flight
        {
            self.quota_attempted_once = true;
            self.trigger_quota_fetch(false);
        }

        let codex_due = self
            .last_codex_fetch
            .is_none_or(|t| t.elapsed() >= QUOTA_REFRESH_TTL);
        let codex_needs_initial =
            !self.codex_attempted_once && !self.plan_store.has_any_for_provider("chatgpt_oauth");
        if (active_console || codex_needs_initial)
            && codex_due
            && !self.codex_account_in_flight
        {
            self.codex_attempted_once = true;
            self.trigger_codex_account_fetch();
        }

        // Probe Google Colab CLI auth & Compute Units on launch and on a 90s TTL
        // while the tracker console or workspace activity is active — zero subprocess
        // spawn if the user has no Colab workspaces or is idle on Receipt Audit!
        if self.has_colab_workspace() {
            let colab_due = self
                .last_colab_fetch
                .is_none_or(|t| t.elapsed() >= QUOTA_REFRESH_TTL);
            let colab_needs_initial = !self.colab_attempted_once;
            if (active_console
                || (live_activity && !on_audit_tab)
                || colab_needs_initial
                || self.workspace_summary.active_quota_alert.is_some())
                && colab_due
                && !self.colab_account_in_flight
            {
                self.colab_attempted_once = true;
                self.trigger_colab_account_fetch();
            }
        }

        // Zero-token Antigravity (`agy usage --json`) quota sync on a 90s TTL strictly when
        // `agy` is installed and the Usage console is open — zero subprocess spawn otherwise.
        if active_console && self.agy_available && !self.agy_usage_in_flight {
            let agy_due = self
                .last_agy_fetch
                .is_none_or(|t| t.elapsed() >= QUOTA_REFRESH_TTL);
            if agy_due {
                self.trigger_agy_usage_fetch();
            }
        }

        // Poll live host vitals at 0.5 Hz ONLY while the console is open on the Local Rig tab.
        // Strictly 0 Hz when console is closed or another tab is active.
        let local_rig_visible = console_open
            && self.tab == TrackerTab::Economics
            && self.econ_tab == EconomicsSubTab::LocalRig;
        if local_rig_visible && !self.vitals_in_flight {
            let need_initial_cpu_delta = self.live_vitals.len() == 1
                && self.live_vitals[0].cpu_percent.is_none();
            let vitals_interval = if need_initial_cpu_delta {
                VITALS_INITIAL_DELTA_INTERVAL
            } else {
                VITALS_POLL_INTERVAL
            };
            let vitals_due = self
                .last_vitals_sample
                .is_none_or(|t| t.elapsed() >= vitals_interval);
            if vitals_due {
                self.vitals_in_flight = true;
                self.last_vitals_sample = Some(Instant::now());
                let hw = self.local_hw_ready.then(|| Box::new(self.local_hw.clone()));
                let _ = self.local_cmd_tx.send(LocalCmd::SampleVitals { hw });
            }
        }

        changed
    }

    pub fn recompute(&mut self) {
        self.dispatch_rollup(true);
    }

    fn dispatch_rollup(&mut self, console_open: bool) {
        self.dirty_rollup = false;
        self.rollup_gen = self.rollup_gen.wrapping_add(1).max(1);
        self.rollup_in_flight = true;
        let _ = self
            .local_cmd_tx
            .send(LocalCmd::ComputeRollup(Box::new(ComputeRollupRequest {
                gen: self.rollup_gen,
                console_open,
                current_workspace: self.current_workspace.clone(),
                current_work: self.current_work.clone(),
                scope: self.scope.clone(),
                window: self.window,
                filter_account: self.filter_account.clone(),
                filter_day_utc: self.filter_day_utc,
                workspaces: self.workspaces.clone(),
                catalog: Arc::clone(&self.catalog),
                config: self.config.clone(),
                plan_store: self.plan_store.clone(),
                openrouter_quotas: self.openrouter_quotas.clone(),
                colab_live: self.colab_live.clone(),
                fabric_sync: self.fabric_sync.clone(),
            })));
    }

    pub fn save_config(&mut self) {
        self.dirty_rollup = true;
        let _ = self
            .local_cmd_tx
            .send(LocalCmd::SaveConfig(Box::new(self.config.clone())));
    }

    fn trigger_scan(&mut self, full: bool, force_emit: bool) {
        self.scan_in_flight = true;
        self.last_scan = Some(Instant::now());
        let _ = self.local_cmd_tx.send(LocalCmd::Scan {
            full,
            force_emit,
            extra_workspace: self.current_workspace.clone(),
        });
    }

    fn trigger_pricing_fetch(&mut self, force: bool) {
        if !force && !self.catalog.is_stale() {
            return;
        }
        self.pricing_in_flight = true;
        self.last_pricing_attempt = Some(Instant::now());
        let _ = self.net_cmd_tx.send(NetCmd::Pricing);
    }

    fn trigger_quota_fetch(&mut self, _force: bool) {
        self.quota_in_flight = true;
        self.last_quota_fetch = Some(Instant::now());
        let extra_files: Vec<PathBuf> = self.seen_or_key_files.iter().cloned().collect();
        let _ = self.net_cmd_tx.send(NetCmd::Quotas { extra_files });
    }

    fn trigger_codex_account_fetch(&mut self) {
        self.codex_account_in_flight = true;
        self.last_codex_fetch = Some(Instant::now());
        let seen_routes = self.seen_codex_routes.clone();
        let _ = self
            .net_cmd_tx
            .send(NetCmd::CodexAccounts { seen_routes });
    }

    fn trigger_colab_account_fetch(&mut self) {
        if !self.has_colab_workspace() || self.colab_account_in_flight {
            return;
        }
        self.colab_account_in_flight = true;
        self.colab_probe_started = Some(Instant::now());
        self.last_colab_fetch = Some(Instant::now());
        let active_route = self
            .current_workspace
            .as_ref()
            .and_then(|dir| self.workspaces.iter().find(|w| &w.dir == dir))
            .and_then(|w| w.colab_route.as_ref())
            .or_else(|| self.seen_colab_routes.iter().next());
        let auth_mode = active_route
            .map(|r| r.auth_mode.clone())
            .unwrap_or_else(|| "oauth2".to_owned());
        let account_hashes: Vec<String> = self.seen_colab_account_hashes.iter().cloned().collect();
        let _ = self.net_cmd_tx.send(NetCmd::ColabAccounts {
            auth_mode,
            account_hashes,
        });
    }

    fn trigger_agy_usage_fetch(&mut self) {
        if !self.agy_available || self.agy_usage_in_flight {
            return;
        }
        self.agy_usage_in_flight = true;
        self.last_agy_fetch = Some(Instant::now());
        let _ = self.net_cmd_tx.send(NetCmd::AgyUsage);
    }
}

/// Merge overlapping `[start_ms, end_ms]` wall-clock intervals so concurrent personas
/// sharing one VM never multiply billed wall-time, without bridging multi-minute idle gaps.
fn merge_wall_clock_hours_ms(intervals: &mut [(u64, u64)]) -> f64 {
    if intervals.is_empty() {
        return 0.0;
    }
    intervals.sort_unstable_by_key(|&(s, _)| s);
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

#[derive(Default)]
struct ColabVmWallClockAcc {
    intervals: Vec<(u64, u64)>,
    live_rate_sum: f64,
    live_rate_count: u64,
    ref_rate_sum: f64,
    ref_rate_count: u64,
    accel: String,
    high_mem: bool,
}

/// True strictly for completed calls that actually produced a provider response
/// (never failed, canceled/abandoned, in-flight, or crash-interrupted calls).
fn call_is_completed_for_usage(c: &store::CallRecord) -> bool {
    !c.is_live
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
        )
}

/// Only count *completed* calls missing provider usage metadata as unreported tokens.
/// Failed/canceled/in-flight calls with 0 tokens are already accounted for in call subcounts.
fn call_has_unreported_tokens(c: &store::CallRecord) -> bool {
    call_is_completed_for_usage(c) && !c.tokens_reported
}

/// Only count *completed* pay-per-token calls missing both measured cost and usage metadata
/// as unreported direct USD cost. Non-per-token modes (Colab CU, Local, Free, OAuth, Cloud
/// self-hosted) and failed/canceled calls do not carry unknown direct API charges.
fn call_has_unreported_cost(
    c: &store::CallRecord,
    billing: pricing::BillingMode,
    cost_is_unknown: bool,
) -> bool {
    call_is_completed_for_usage(c)
        && cost_is_unknown
        && matches!(billing, pricing::BillingMode::PayPerToken)
}

#[allow(clippy::too_many_arguments)]
fn normalize_unknown_usage_counts(
    rollup: &mut TrackerRollup,
    workspaces: &[Arc<WorkspaceTelemetry>],
    scope: &TrackerScope,
    window: TimeWindow,
    filter_account: Option<&str>,
    filter_day_utc: Option<u64>,
    catalog: &PricingCatalogCache,
    config: &EconomicsConfig,
) {
    let mut total_unk_tok = 0_u64;
    let mut total_unk_cost = 0_u64;
    let mut by_billing: BTreeMap<pricing::BillingMode, (u64, u64)> = BTreeMap::new();
    let mut by_account: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut by_acct_purpose: BTreeMap<(String, PathBuf, String), (u64, u64)> = BTreeMap::new();
    let mut by_provider: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut by_model: BTreeMap<(String, String), (u64, u64)> = BTreeMap::new();
    let mut by_flow_model: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut by_task: BTreeMap<(PathBuf, String), (u64, u64)> = BTreeMap::new();
    let mut by_persona: BTreeMap<(String, String), (u64, u64)> = BTreeMap::new();
    let mut by_workspace: BTreeMap<PathBuf, (u64, u64)> = BTreeMap::new();

    for ec in &rollup.recent_calls {
        let c = ec.raw.as_ref();
        let unk_tok = u64::from(call_has_unreported_tokens(c));
        let unk_cost = u64::from(call_has_unreported_cost(
            c,
            ec.billing_mode,
            ec.cost_observation.is_unknown(),
        ));
        if unk_tok == 0 && unk_cost == 0 {
            continue;
        }
        total_unk_tok += unk_tok;
        total_unk_cost += unk_cost;
        let bump = |entry: &mut (u64, u64)| {
            entry.0 += unk_tok;
            entry.1 += unk_cost;
        };
        bump(by_billing.entry(ec.billing_mode).or_default());
        bump(by_account.entry(c.account_key.clone()).or_default());
        bump(
            by_acct_purpose
                .entry((
                    c.account_key.clone(),
                    c.workspace_dir.clone(),
                    c.work_id.clone(),
                ))
                .or_default(),
        );
        bump(by_provider.entry(c.provider_label.clone()).or_default());
        bump(
            by_model
                .entry((c.model.clone(), c.provider_label.clone()))
                .or_default(),
        );
        bump(
            by_flow_model
                .entry(format!("{}::{}", c.provider_label, c.model))
                .or_default(),
        );
        bump(
            by_task
                .entry((c.workspace_dir.clone(), c.work_id.clone()))
                .or_default(),
        );
        bump(
            by_persona
                .entry((c.workspace_name.clone(), c.actor.clone()))
                .or_default(),
        );
        bump(by_workspace.entry(c.workspace_dir.clone()).or_default());
    }

    rollup.total.unreported_token_calls = total_unk_tok;
    rollup.total.unreported_cost_calls = total_unk_cost;

    for (mode, bucket) in &mut rollup.by_billing {
        let (ut, uc) = by_billing.get(mode).copied().unwrap_or((0, 0));
        bucket.unreported_token_calls = ut;
        bucket.unreported_cost_calls = uc;
    }
    for acct in &mut rollup.accounts {
        let (ut, uc) = if by_account.is_empty() {
            (0, 0)
        } else {
            by_account
                .get(acct.account_key.as_str())
                .copied()
                .unwrap_or((0, 0))
        };
        acct.metrics.unreported_token_calls = ut;
        acct.metrics.unreported_cost_calls = uc;
        for purp in &mut acct.purposes {
            let (put, puc) = if by_acct_purpose.is_empty() {
                (0, 0)
            } else {
                by_acct_purpose
                    .get(&(
                        acct.account_key.clone(),
                        purp.workspace_dir.clone(),
                        purp.work_id.clone(),
                    ))
                    .copied()
                    .unwrap_or((0, 0))
            };
            purp.metrics.unreported_token_calls = put;
            purp.metrics.unreported_cost_calls = puc;
        }
    }
    for prov in &mut rollup.providers {
        let (ut, uc) = if by_provider.is_empty() {
            (0, 0)
        } else {
            by_provider
                .get(prov.provider_label.as_str())
                .copied()
                .unwrap_or((0, 0))
        };
        prov.metrics.unreported_token_calls = ut;
        prov.metrics.unreported_cost_calls = uc;
    }
    for m in &mut rollup.models {
        let (ut, uc) = if by_model.is_empty() {
            (0, 0)
        } else {
            by_model
                .get(&(m.model.clone(), m.provider_label.clone()))
                .copied()
                .unwrap_or((0, 0))
        };
        m.metrics.unreported_token_calls = ut;
        m.metrics.unreported_cost_calls = uc;
    }
    for t in &mut rollup.tasks {
        let (ut, uc) = if by_task.is_empty() {
            (0, 0)
        } else {
            by_task
                .get(&(t.workspace_dir.clone(), t.work_id.clone()))
                .copied()
                .unwrap_or((0, 0))
        };
        t.metrics.unreported_token_calls = ut;
        t.metrics.unreported_cost_calls = uc;
    }
    for per in &mut rollup.personas {
        let (ut, uc) = if by_persona.is_empty() {
            (0, 0)
        } else {
            by_persona
                .get(&(per.workspace_name.clone(), per.actor.clone()))
                .copied()
                .unwrap_or((0, 0))
        };
        per.metrics.unreported_token_calls = ut;
        per.metrics.unreported_cost_calls = uc;
    }
    for ws in &mut rollup.workspaces {
        let (ut, uc) = if by_workspace.is_empty() {
            (0, 0)
        } else {
            by_workspace
                .get(ws.dir.as_path())
                .copied()
                .unwrap_or((0, 0))
        };
        ws.metrics.unreported_token_calls = ut;
        ws.metrics.unreported_cost_calls = uc;
    }

    // Keep FlowGraph nodes aligned with normalized account / model / task metrics.
    for node in &mut rollup.flow.accounts {
        let (ut, uc) = if by_account.is_empty() {
            (0, 0)
        } else {
            by_account
                .get(node.id.as_str())
                .copied()
                .unwrap_or((0, 0))
        };
        node.unreported_token_calls = ut;
        node.unreported_cost_calls = uc;
    }
    for node in &mut rollup.flow.models {
        let (ut, uc) = if by_flow_model.is_empty() {
            (0, 0)
        } else {
            by_flow_model
                .get(node.id.as_str())
                .copied()
                .unwrap_or((0, 0))
        };
        node.unreported_token_calls = ut;
        node.unreported_cost_calls = uc;
    }
    for node in &mut rollup.flow.purposes {
        let (ut, uc) = if by_task.is_empty() {
            (0, 0)
        } else {
            match (&node.workspace_dir, &node.work_id) {
                (Some(ws), Some(wid)) => by_task
                    .get(&(ws.clone(), wid.clone()))
                    .copied()
                    .unwrap_or((0, 0)),
                _ => (0, 0),
            }
        };
        node.unreported_token_calls = ut;
        node.unreported_cost_calls = uc;
    }
    for node in &mut rollup.flow_by_persona.accounts {
        let (ut, uc) = if by_account.is_empty() {
            (0, 0)
        } else {
            by_account
                .get(node.id.as_str())
                .copied()
                .unwrap_or((0, 0))
        };
        node.unreported_token_calls = ut;
        node.unreported_cost_calls = uc;
    }
    for node in &mut rollup.flow_by_persona.models {
        let (ut, uc) = if by_flow_model.is_empty() {
            (0, 0)
        } else {
            by_flow_model
                .get(node.id.as_str())
                .copied()
                .unwrap_or((0, 0))
        };
        node.unreported_token_calls = ut;
        node.unreported_cost_calls = uc;
    }
    for node in &mut rollup.flow_by_persona.purposes {
        let (ut, uc) = if by_persona.is_empty() {
            (0, 0)
        } else {
            node.actor_key
                .as_ref()
                .and_then(|a| by_persona.get(&(node.subtitle.clone(), a.clone())).copied())
                .unwrap_or((0, 0))
        };
        node.unreported_token_calls = ut;
        node.unreported_cost_calls = uc;
    }

    // Recompute per-series-bin unknown counts matching `store::build_series` slicing.
    let n_calls = rollup.recent_calls.len();
    let n_bins = rollup.series.len();
    if n_calls > 0 && n_bins > 0 {
        for (b, pt) in rollup.series.iter_mut().enumerate() {
            let lo = (b * n_calls) / n_bins;
            let hi = (((b + 1) * n_calls) / n_bins).max(lo + 1).min(n_calls);
            let rev_lo = n_calls - hi;
            let rev_hi = n_calls - lo;
            let mut ut = 0_u64;
            let mut uc = 0_u64;
            for ec in &rollup.recent_calls[rev_lo..rev_hi] {
                let c = ec.raw.as_ref();
                ut += u64::from(call_has_unreported_tokens(c));
                uc += u64::from(call_has_unreported_cost(
                    c,
                    ec.billing_mode,
                    ec.cost_observation.is_unknown(),
                ));
            }
            pt.unreported_token_calls = ut;
            pt.unreported_cost_calls = uc;
        }
    }

    // Recompute per-day unknown counts (note `daily` spans all days before `filter_day_utc`).
    if !rollup.daily.is_empty() {
        let mut by_day: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
        if filter_day_utc.is_none() {
            for ec in &rollup.recent_calls {
                let c = ec.raw.as_ref();
                if c.created_unix == 0 {
                    continue;
                }
                let ut = u64::from(call_has_unreported_tokens(c));
                let uc = u64::from(call_has_unreported_cost(
                    c,
                    ec.billing_mode,
                    ec.cost_observation.is_unknown(),
                ));
                if ut > 0 || uc > 0 {
                    let day_start = c.created_unix - (c.created_unix % 86_400);
                    let entry = by_day.entry(day_start).or_default();
                    entry.0 += ut;
                    entry.1 += uc;
                }
            }
        } else {
            let cutoff = window.cutoff_unix(now_unix());
            for ws in workspaces {
                let ws_matches = match scope {
                    TrackerScope::Global => true,
                    TrackerScope::Workspace(p) => &ws.dir == p,
                    TrackerScope::Task { workspace, .. } => &ws.dir == workspace,
                };
                if !ws_matches {
                    continue;
                }
                for c in &ws.calls {
                    if c.created_unix == 0 || c.created_unix < cutoff {
                        continue;
                    }
                    if let TrackerScope::Task { work_id, .. } = scope {
                        if &c.work_id != work_id {
                            continue;
                        }
                    }
                    if let Some(fa) = filter_account {
                        if c.account_key != fa {
                            continue;
                        }
                    }
                    if !call_has_unreported_tokens(c) {
                        continue;
                    }
                    let day_start = c.created_unix - (c.created_unix % 86_400);
                    let entry = by_day.entry(day_start).or_default();
                    entry.0 += 1;
                    if c.actual_cost_microusd.is_none() {
                        let billing = pricing::infer_billing_mode_for_call(
                            &c.transport_profile,
                            &c.provider_label,
                            &c.model,
                            c.actual_cost_microusd,
                            catalog,
                            config,
                        );
                        if matches!(billing, pricing::BillingMode::PayPerToken) {
                            entry.1 += 1;
                        }
                    }
                }
            }
        }
        for d in &mut rollup.daily {
            let (ut, uc) = by_day.get(&d.day_start_unix).copied().unwrap_or((0, 0));
            d.unreported_token_calls = ut;
            d.unreported_cost_calls = uc;
        }
    }
}

/// Compute a lightweight `TopBarSummary` without constructing full Sankey flow graphs,
/// time series, latency histograms, breakdown tables, or non-Colab `recent_calls`.
#[allow(clippy::too_many_arguments)]
fn compute_summary_rollup_normalized(
    workspaces: &[Arc<WorkspaceTelemetry>],
    scope: &TrackerScope,
    catalog: &PricingCatalogCache,
    config: &EconomicsConfig,
    plan_store: &AccountPlanStore,
    openrouter_quotas: &[OpenRouterKeyQuota],
    colab_live: Option<&ColabLiveSnapshot>,
    fabric_sync: &store::FabricSafetySyncSnapshot,
) -> TopBarSummary {
    let mut rollup = store::compute_summary_rollup(
        workspaces,
        scope,
        catalog,
        config,
        plan_store,
        openrouter_quotas,
        colab_live,
    );
    normalize_colab_rollup(&mut rollup, workspaces, config, colab_live);
    store::merge_fabric_safety_into_rollup(&mut rollup, fabric_sync, now_unix());
    summary_from_rollup(&rollup)
}

/// Compute ONLY the lightweight `TopBarSummary` while the Observatory console is closed,
/// skipping full Sankey/series/breakdown/`recent_calls` construction so steady-state RSS
/// and worker CPU stay low.
#[allow(clippy::too_many_arguments)]
fn compute_closed_console_summary(
    workspaces: &[Arc<WorkspaceTelemetry>],
    current_workspace: Option<&PathBuf>,
    catalog: &PricingCatalogCache,
    config: &EconomicsConfig,
    plan_store: &AccountPlanStore,
    openrouter_quotas: &[OpenRouterKeyQuota],
    colab_live: Option<&ColabLiveSnapshot>,
    fabric_sync: &store::FabricSafetySyncSnapshot,
) -> (
    Option<Arc<TrackerRollup>>,
    Option<TopBarSummary>,
    Option<TopBarSummary>,
) {
    if let Some(ws) = current_workspace {
        let summary = compute_summary_rollup_normalized(
            workspaces,
            &TrackerScope::Workspace(ws.clone()),
            catalog,
            config,
            plan_store,
            openrouter_quotas,
            colab_live,
            fabric_sync,
        );
        (None, Some(summary), None)
    } else {
        let summary = compute_summary_rollup_normalized(
            workspaces,
            &TrackerScope::Global,
            catalog,
            config,
            plan_store,
            openrouter_quotas,
            colab_live,
            fabric_sync,
        );
        (None, None, Some(summary))
    }
}

/// Compute `compute_rollup` and normalize unknown usage counts (excluding failed/canceled
/// 0-token calls) plus Colab CU burn using merged non-overlapping wall-clock intervals per
/// VM/endpoint and contiguous-session observed balance deltas.
#[allow(clippy::too_many_arguments)]
fn compute_rollup_normalized(
    workspaces: &[Arc<WorkspaceTelemetry>],
    scope: &TrackerScope,
    window: TimeWindow,
    filter_account: Option<&str>,
    filter_day_utc: Option<u64>,
    catalog: &PricingCatalogCache,
    config: &EconomicsConfig,
    plan_store: &AccountPlanStore,
    openrouter_quotas: &[OpenRouterKeyQuota],
    colab_live: Option<&ColabLiveSnapshot>,
    fabric_sync: &store::FabricSafetySyncSnapshot,
) -> TrackerRollup {
    let mut rollup = compute_rollup(
        workspaces,
        scope,
        window,
        filter_account,
        filter_day_utc,
        catalog,
        config,
        plan_store,
        openrouter_quotas,
        colab_live,
    );
    normalize_unknown_usage_counts(
        &mut rollup,
        workspaces,
        scope,
        window,
        filter_account,
        filter_day_utc,
        catalog,
        config,
    );
    normalize_colab_rollup(&mut rollup, workspaces, config, colab_live);
    store::merge_fabric_safety_into_rollup(&mut rollup, fabric_sync, now_unix());
    rollup
}

fn normalize_colab_rollup(
    rollup: &mut TrackerRollup,
    workspaces: &[Arc<WorkspaceTelemetry>],
    config: &EconomicsConfig,
    colab_live: Option<&ColabLiveSnapshot>,
) {
    let ws_routes: BTreeMap<&Path, &store::ColabRouteInfo> = workspaces
        .iter()
        .filter_map(|w| w.colab_route.as_ref().map(|r| (w.dir.as_path(), r)))
        .collect();

    let mut by_vm: BTreeMap<String, ColabVmWallClockAcc> = BTreeMap::new();
    let mut by_rt_key: BTreeMap<(String, bool, String), Vec<(u64, u64)>> = BTreeMap::new();
    let mut by_acct_vm: BTreeMap<String, BTreeMap<String, ColabVmWallClockAcc>> = BTreeMap::new();
    let mut all_intervals: Vec<(u64, u64)> = Vec::new();
    let mut balance_points: Vec<(u64, f64)> = Vec::new();

    for ec in &rollup.recent_calls {
        if ec.billing_mode != pricing::BillingMode::ColabCompute {
            continue;
        }
        let c = ec.raw.as_ref();
        if let Some(bal) = c
            .colab_runtime
            .as_ref()
            .and_then(|rt| rt.cu_balance_snapshot)
            .filter(|b| b.is_finite() && *b >= 0.0)
        {
            let ts = c.updated_unix.max(c.created_unix);
            if ts > 0 {
                balance_points.push((ts, bal));
            }
        }
        if !c.counts_for_inference_timing() || c.created_unix == 0 {
            continue;
        }
        let dur_ms = if c.elapsed_ms > 0 {
            c.elapsed_ms
        } else {
            c.updated_unix
                .saturating_sub(c.created_unix)
                .min(300)
                .saturating_mul(1000)
        };
        if dur_ms == 0 {
            continue;
        }
        let start_ms = c.created_unix.saturating_mul(1000);
        let end_ms = start_ms.saturating_add(dur_ms);
        all_intervals.push((start_ms, end_ms));

        let fallback_route = ws_routes.get(c.workspace_dir.as_path()).copied();
        let (accel_code, high_mem, engine_norm, vm_key, cu_rate, cu_rate_is_live) =
            if let Some(rt) = &c.colab_runtime {
                let preset = pricing::colab_preset_for(&rt.accelerator, rt.high_mem);
                let code = preset
                    .map(|p| p.code.to_owned())
                    .unwrap_or_else(|| rt.accelerator.to_ascii_uppercase());
                let eng = rt
                    .engine
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("auto")
                    .to_ascii_lowercase();
                let key = if let Some(ep) = rt
                    .endpoint_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    format!("ep:{ep}")
                } else if let Some(sess) = rt
                    .session_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    format!(
                        "sess:{sess}::{code}::{}",
                        if rt.high_mem { "hm" } else { "std" }
                    )
                } else if let Some(lep) = c
                    .local_endpoint
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    format!(
                        "local:{lep}::{code}::{}",
                        if rt.high_mem { "hm" } else { "std" }
                    )
                } else {
                    format!(
                        "accel:{code}::{}",
                        if rt.high_mem { "hm" } else { "std" }
                    )
                };
                (
                    code,
                    rt.high_mem,
                    eng,
                    key,
                    rt.cu_rate_per_hour,
                    rt.cu_rate_is_live,
                )
            } else if let Some(route) = fallback_route {
                let preset = pricing::colab_preset_for(&route.accelerator, route.high_mem);
                let code = preset
                    .map(|p| p.code.to_owned())
                    .unwrap_or_else(|| route.accelerator.to_ascii_uppercase());
                let eng = route.engine.trim().to_ascii_lowercase();
                let key = if let Some(sess) = route
                    .session_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    format!(
                        "sess:{sess}::{code}::{}",
                        if route.high_mem { "hm" } else { "std" }
                    )
                } else {
                    format!(
                        "route:{}::{code}::{}",
                        route.endpoint_base,
                        if route.high_mem { "hm" } else { "std" }
                    )
                };
                (code, route.high_mem, eng, key, None, false)
            } else {
                let key = c
                    .local_endpoint
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|ep| format!("local:{ep}"))
                    .unwrap_or_else(|| "colab:default".to_owned());
                ("GPU".to_owned(), false, "auto".to_owned(), key, None, false)
            };

        by_rt_key
            .entry((accel_code.to_ascii_uppercase(), high_mem, engine_norm))
            .or_default()
            .push((start_ms, end_ms));

        let record_vm = |acc: &mut ColabVmWallClockAcc| {
            acc.intervals.push((start_ms, end_ms));
            if acc.accel.is_empty() {
                acc.accel = accel_code.clone();
                acc.high_mem = high_mem;
            }
            if let Some(rate) = cu_rate.filter(|r| r.is_finite() && *r > 0.0) {
                if cu_rate_is_live {
                    acc.live_rate_sum += rate;
                    acc.live_rate_count += 1;
                } else {
                    acc.ref_rate_sum += rate;
                    acc.ref_rate_count += 1;
                }
            }
        };

        record_vm(by_vm.entry(vm_key.clone()).or_default());
        record_vm(
            by_acct_vm
                .entry(c.account_key.clone())
                .or_default()
                .entry(vm_key)
                .or_default(),
        );
    }

    // Recompute observed CU delta across contiguous sessions (ignores top-ups, multi-hour gaps,
    // and physically implausible stale-cache balance jumps from unrelated workloads on the same
    // Google account).
    if balance_points.len() >= 2 {
        balance_points.sort_by_key(|&(ts, _)| ts);
        let first_ts = balance_points.first().map(|p| p.0).unwrap_or(0);
        let last_ts = balance_points.last().map(|p| p.0).unwrap_or(0);
        if last_ts > first_ts {
            const MAX_SESSION_GAP_SECS: u64 = 7200;
            const MAX_PLAUSIBLE_CU_PER_HOUR: f64 = 25.0;
            let mut drop_sum = 0.0_f64;
            let mut prev = balance_points[0];
            for &cur in &balance_points[1..] {
                let dt_secs = cur.0.saturating_sub(prev.0);
                if dt_secs <= MAX_SESSION_GAP_SECS && cur.1 <= prev.1 {
                    let drop = prev.1 - cur.1;
                    let max_plausible =
                        (dt_secs as f64 / 3600.0) * MAX_PLAUSIBLE_CU_PER_HOUR + 1.0;
                    if drop <= max_plausible {
                        drop_sum += drop;
                    }
                }
                prev = cur;
            }
            if drop_sum.is_finite() {
                rollup.colab_summary.observed_cu_delta = Some(drop_sum.max(0.0));
            }
        }
    }

    if config.colab_hosting.use_manual_hours || all_intervals.is_empty() {
        return;
    }

    let live_rate_opt = colab_live
        .filter(|s| s.connected)
        .and_then(|s| s.consumption_rate_hourly)
        .filter(|r| r.is_finite() && *r > 0.0);
    let vm_count = by_vm.len();
    let resolve_vm_rate = |vm: &ColabVmWallClockAcc, single_vm: bool| -> f64 {
        if vm.live_rate_count > 0 {
            vm.live_rate_sum / vm.live_rate_count as f64
        } else if single_vm && live_rate_opt.is_some() {
            live_rate_opt.unwrap_or(0.0)
        } else if vm.ref_rate_count > 0 {
            vm.ref_rate_sum / vm.ref_rate_count as f64
        } else {
            pricing::colab_preset_for(&vm.accel, vm.high_mem)
                .map(|p| p.ref_cu_per_hour)
                .unwrap_or(0.0)
        }
    };

    let mut merged_cu = 0.0_f64;
    for vm in by_vm.values_mut() {
        let hrs = merge_wall_clock_hours_ms(&mut vm.intervals);
        let rate = resolve_vm_rate(vm, vm_count == 1);
        merged_cu += hrs * rate;
    }
    if !merged_cu.is_finite() || merged_cu.abs() < 1e-9 {
        merged_cu = 0.0;
    }

    let merged_active_hours = merge_wall_clock_hours_ms(&mut all_intervals);
    let is_free_plan = rollup
        .colab_summary
        .plan_monthly_usd
        .is_some_and(|m| m <= 0.0);
    let usd_per_cu = config.colab_hosting.effective_usd_per_cu();
    let merged_cost_usd = if is_free_plan {
        0.0
    } else {
        merged_cu * usd_per_cu
    };

    rollup.colab_summary.active_hours = merged_active_hours;
    rollup.colab_summary.billed_hours = merged_active_hours;
    rollup.colab_summary.estimated_cu_burned = merged_cu;
    rollup.colab_summary.estimated_cu_cost_usd = merged_cost_usd;
    rollup.colab_summary.savings_vs_api_usd =
        rollup.colab_summary.hypothetical_api_usd - merged_cost_usd;
    rollup.colab_summary.effective_usd_per_m_tokens = (rollup.colab_summary.total_tokens > 0)
        .then_some(merged_cost_usd * 1_000_000.0 / rollup.colab_summary.total_tokens as f64);

    for rt in &mut rollup.colab_summary.runtimes {
        let key = (
            rt.accelerator.to_ascii_uppercase(),
            rt.high_mem,
            rt.engine.to_ascii_lowercase(),
        );
        if let Some(intervals) = by_rt_key.get_mut(&key) {
            let hrs = merge_wall_clock_hours_ms(intervals);
            rt.active_hours = hrs;
            rt.estimated_cu_burned = hrs * rt.cu_rate_per_hour;
            rt.estimated_cu_cost_usd = if is_free_plan {
                0.0
            } else {
                rt.estimated_cu_burned * usd_per_cu
            };
        }
    }

    for acct in &mut rollup.accounts {
        if acct.billing_mode != pricing::BillingMode::ColabCompute {
            continue;
        }
        if let Some(vm_map) = by_acct_vm.get_mut(&acct.account_key) {
            let single = vm_map.len() == 1 && vm_count == 1;
            let mut acct_cu = 0.0_f64;
            for vm in vm_map.values_mut() {
                let hrs = merge_wall_clock_hours_ms(&mut vm.intervals);
                let rate = resolve_vm_rate(vm, single);
                acct_cu += hrs * rate;
            }
            if !acct_cu.is_finite() || acct_cu.abs() < 1e-9 {
                acct_cu = 0.0;
            }
            acct.colab_estimated_cu_burned = acct_cu;
            acct.colab_estimated_cu_cost_usd = if is_free_plan {
                0.0
            } else {
                acct_cu * usd_per_cu
            };
        }
    }
}

fn is_alert_from_paid_api(
    a: &store::QuotaAlert,
    accounts: &[store::AccountRow],
    is_global: bool,
    now: u64,
) -> bool {
    if a.is_colab_disconnect || a.is_daily_free_limit || a.http_status == 502 {
        return false;
    }
    let recent = a.last_seen_unix == 0 || now.saturating_sub(a.last_seen_unix) <= 86_400;
    if let Some(acct) = accounts.iter().find(|acc| acc.display_name == a.account_display) {
        return match acct.billing_mode {
            pricing::BillingMode::PayPerToken => {
                !is_global || recent || (acct.metrics.actual_billed_usd > 0.0005 && a.is_quota_exhausted)
            }
            pricing::BillingMode::SubscriptionOAuth => !is_global || recent,
            pricing::BillingMode::LocalSelfHosted
            | pricing::BillingMode::ColabCompute
            | pricing::BillingMode::CloudSelfHosted
            | pricing::BillingMode::FreeApi => false,
        };
    }
    let low = a.account_display.to_ascii_lowercase();
    if low.contains("local") || low.contains("colab") || low.contains("free") {
        return false;
    }
    !is_global || recent
}

fn summary_from_rollup(r: &TrackerRollup) -> TopBarSummary {
    let is_global = matches!(r.scope, TrackerScope::Global);
    let now = now_unix();
    let paid_alert = r.quota_alerts.iter().find(|a| {
        a.active_now
            && !a.is_colab_disconnect
            && a.http_status != 502
            && is_alert_from_paid_api(a, &r.accounts, is_global, now)
    });
    let fallback_alert = r
        .quota_alerts
        .iter()
        .find(|a| a.active_now && !a.is_colab_disconnect && a.http_status != 502);
    let (active_alert, quota_alert_is_paid_api) = match paid_alert {
        Some(a) => (Some(a), true),
        None => (fallback_alert, false),
    };

    let open_weight_tokens = r
        .by_billing
        .get(&pricing::BillingMode::LocalSelfHosted)
        .map_or(0, |b| b.total_tokens)
        .saturating_add(
            r.by_billing
                .get(&pricing::BillingMode::ColabCompute)
                .map_or(0, |b| b.total_tokens),
        )
        .saturating_add(
            r.by_billing
                .get(&pricing::BillingMode::CloudSelfHosted)
                .filter(|b| b.actual_billed_usd <= 0.0005)
                .map_or(0, |b| b.total_tokens),
        );

    let colab_is_free_plan = r
        .colab_summary
        .plan_monthly_usd
        .is_some_and(|m| m <= 0.0);
    let colab_exhausted_alert = r.quota_alerts.iter().any(|a| {
        a.active_now
            && a.is_quota_exhausted
            && a.account_display.to_ascii_lowercase().contains("colab")
    });
    let colab_low_cu_alert = !colab_is_free_plan
        && r.colab_summary.live_balance_cu.is_some_and(|b| {
            b.is_finite()
                && b < 10.0
                && (b > 0.0
                    || r.colab_summary
                        .cu_balance_first
                        .is_some_and(|first| first > 0.0)
                    || colab_exhausted_alert)
        });

    let colab_est_cu = if r.colab_summary.estimated_cu_burned.is_finite()
        && r.colab_summary.estimated_cu_burned > 0.005
    {
        r.colab_summary.estimated_cu_burned
    } else {
        0.0
    };
    // Pin topbar CU reporting to the workspace/scope merged wall-clock estimate so the Stage
    // topbar pill consistently matches the Observatory's `~X.XX CU used in scope` instead of
    // flickering to an unrelated account-wide balance drop from stale receipt snapshots.
    let topbar_colab_cu = (colab_est_cu > 0.005).then_some(colab_est_cu);

    let show_openrouter_free = is_global
        || r.accounts
            .iter()
            .any(|a| a.provider_label.to_ascii_lowercase().contains("openrouter"))
        || active_alert.is_some_and(|a| a.is_openrouter);
    let free_reqs_today = show_openrouter_free
        .then_some(r.openrouter_free.as_ref())
        .flatten()
        .map(|f| {
            (
                f.requests_today_utc,
                f.daily_cap,
                f.daily_limit_hit_today,
            )
        });
    let active_quota_is_openrouter_free = active_alert.is_some_and(|a| {
        a.is_openrouter && (a.is_daily_free_limit || free_reqs_today.is_some())
    });
    let mut fabric_breaker_count = 0usize;
    let mut fabric_cooldown_count = 0usize;
    let mut fabric_alert_surfaces = Vec::new();
    for snap in &r.fabric_surfaces {
        let breaker_active = snap
            .circuit_breaker
            .as_ref()
            .is_some_and(|cb| cb.requires_manual_reset || cb.reset_at_unix > now)
            || matches!(
                &snap.health,
                ai_personas::fabric::PoolHealthState::CircuitOpen {
                    reset_at_unix,
                    requires_manual_reset,
                    ..
                } if *requires_manual_reset || *reset_at_unix > now
            );
        if breaker_active {
            fabric_breaker_count += 1;
            fabric_alert_surfaces.push(store::fabric_surface_display_name(snap.surface).to_owned());
        } else {
            let cooldown_active = match &snap.health {
                ai_personas::fabric::PoolHealthState::Cooldown {
                    reset_at_unix,
                    reason,
                } => *reset_at_unix > now && !store::is_local_pacing_cooldown_reason(reason),
                ai_personas::fabric::PoolHealthState::Exhausted { reset_at_unix } => {
                    *reset_at_unix > now
                }
                ai_personas::fabric::PoolHealthState::RateLimited { retry_after_unix } => {
                    *retry_after_unix > now
                }
                _ => false,
            };
            if cooldown_active {
                fabric_cooldown_count += 1;
                fabric_alert_surfaces
                    .push(store::fabric_surface_display_name(snap.surface).to_owned());
            }
        }
    }
    TopBarSummary {
        has_data: r.total.calls > 0,
        total_tokens: r.total.total_tokens,
        open_weight_tokens,
        cache_hit_pct: r.total.cache_hit_ratio().map(|v| v * 100.0),
        actual_usd: r.total.actual_billed_usd,
        measured_usd: r.total.measured_billed_usd,
        estimated_usd: r.total.estimated_billed_usd,
        unreported_cost_calls: r.total.unreported_cost_calls,
        unreported_token_calls: r.total.unreported_token_calls,
        uncertain_calls: r.total.uncertain_calls,
        measured_cost_calls: r.total.measured_cost_calls,
        prompt_bytes: r.total.prompt_bytes,
        request_bytes: r.total.request_bytes,
        schema_bytes: r.total.schema_bytes,
        stream_bytes: r.total.stream_bytes,
        market_equiv_usd: r.total.market_equiv_usd,
        active_quota_alert: active_alert.map(|a| a.message.clone()),
        active_quota_provider: active_alert.map(|a| a.account_display.clone()),
        quota_alert_is_paid_api,
        active_quota_is_openrouter_free,
        colab_low_cu_alert,
        colab_estimated_cu_burned: colab_est_cu,
        colab_observed_cu_delta: topbar_colab_cu,
        colab_live_balance_cu: r.colab_summary.live_balance_cu,
        free_reqs_today,
        calls: r.total.calls,
        fabric_breaker_count,
        fabric_cooldown_count,
        fabric_alert_surfaces,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed_minimal_workspace_db(dir: &Path) {
        std::fs::create_dir_all(dir).expect("create workspace directory");
        let conn =
            rusqlite::Connection::open(dir.join("neural.sqlite")).expect("open workspace sqlite");
        conn.execute_batch(
            "CREATE TABLE objects (digest TEXT PRIMARY KEY, bytes BLOB NOT NULL);
             CREATE TABLE heads (kind TEXT NOT NULL, id TEXT NOT NULL, digest TEXT NOT NULL);
             CREATE TABLE invocations (
                 id TEXT PRIMARY KEY,
                 work TEXT NOT NULL,
                 actor TEXT NOT NULL,
                 state TEXT NOT NULL,
                 created INTEGER NOT NULL,
                 updated INTEGER NOT NULL,
                 receipt TEXT
             );
             INSERT INTO invocations (id, work, actor, state, created, updated, receipt)
             VALUES ('inv-1', 'work-1', 'ada', 'accepted', 1700000000, 1700000010, NULL);",
        )
        .expect("seed minimal telemetry tables");
    }

    #[test]
    fn workspace_display_label_uses_parent_folder_when_path_ends_in_state() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let state_dir = tmp.path().join("field-lean-10p-live-run2").join("state");
        seed_minimal_workspace_db(&state_dir);

        let mut cache = TelemetryCache::default();
        let ws = cache
            .load_single(&state_dir, true)
            .expect("load workspace ending in state");
        assert_eq!(ws.name, "field-lean-10p-live-run2");
        assert_ne!(ws.name, "state");
        assert_eq!(ws.calls.len(), 1);
        assert_eq!(ws.calls[0].workspace_name, "field-lean-10p-live-run2");

        // Rollup workspace rows must preserve the parent folder display name.
        let rollup = compute_rollup_normalized(
            std::slice::from_ref(&ws),
            &TrackerScope::Global,
            TimeWindow::AllTime,
            None,
            None,
            &PricingCatalogCache::default(),
            &EconomicsConfig::default(),
            &AccountPlanStore::default(),
            &[],
            None,
            &store::FabricSafetySyncSnapshot::default(),
        );
        assert_eq!(rollup.workspaces.len(), 1);
        assert_eq!(rollup.workspaces[0].name, "field-lean-10p-live-run2");

        // Case-insensitive `STATE` leaf also resolves to the parent folder name.
        let upper_state_dir = tmp.path().join("field-lean-case-run").join("STATE");
        seed_minimal_workspace_db(&upper_state_dir);
        let ws_upper = cache
            .load_single(&upper_state_dir, true)
            .expect("load workspace ending in STATE");
        assert_eq!(ws_upper.name, "field-lean-case-run");
        assert_eq!(ws_upper.calls[0].workspace_name, "field-lean-case-run");
    }

    #[test]
    fn workspace_display_label_preserves_normal_paths_and_non_state_leaves() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let mut cache = TelemetryCache::default();

        // Standard top-level workspace folder keeps its leaf name.
        let normal_dir = tmp.path().join("alpha-studio");
        seed_minimal_workspace_db(&normal_dir);
        let ws_normal = cache
            .load_single(&normal_dir, true)
            .expect("load normal workspace");
        assert_eq!(ws_normal.name, "alpha-studio");
        assert_eq!(ws_normal.calls[0].workspace_name, "alpha-studio");

        // Unchanged re-scan emits `None` (strict 0 Hz idle).
        assert!(cache.load_single(&normal_dir, false).is_none());

        // Nested normal folder keeps its leaf name rather than parent.
        let nested_dir = tmp.path().join("runs").join("beta-workspace");
        seed_minimal_workspace_db(&nested_dir);
        let ws_nested = cache
            .load_single(&nested_dir, true)
            .expect("load nested workspace");
        assert_eq!(ws_nested.name, "beta-workspace");
        assert_eq!(ws_nested.calls[0].workspace_name, "beta-workspace");

        // A folder merely starting with `state` (not exact leaf `state`) is kept intact.
        let non_state_leaf = tmp.path().join("outer").join("state-archive");
        seed_minimal_workspace_db(&non_state_leaf);
        let ws_non_state = cache
            .load_single(&non_state_leaf, true)
            .expect("load state-archive workspace");
        assert_eq!(ws_non_state.name, "state-archive");
        assert_eq!(ws_non_state.calls[0].workspace_name, "state-archive");
    }

    fn seed_workspace_with_receipts(dir: &Path, rows: &[(&str, &str, i64, serde_json::Value)]) {
        std::fs::create_dir_all(dir).expect("create workspace directory");
        let conn =
            rusqlite::Connection::open(dir.join("neural.sqlite")).expect("open workspace sqlite");
        conn.execute_batch(
            "CREATE TABLE objects (digest TEXT PRIMARY KEY, bytes BLOB NOT NULL);
             CREATE TABLE heads (kind TEXT NOT NULL, id TEXT NOT NULL, digest TEXT NOT NULL);
             CREATE TABLE invocations (
                 id TEXT PRIMARY KEY,
                 work TEXT NOT NULL,
                 actor TEXT NOT NULL,
                 state TEXT NOT NULL,
                 created INTEGER NOT NULL,
                 updated INTEGER NOT NULL,
                 receipt TEXT
             );",
        )
        .expect("create telemetry tables");
        for (inv_id, state, ts, receipt) in rows {
            let bytes = serde_json::to_vec(receipt).expect("serialize receipt");
            let digest = ai_personas::store::sha256_bytes(&bytes);
            conn.execute(
                "INSERT OR REPLACE INTO objects (digest, bytes) VALUES (?1, ?2)",
                rusqlite::params![digest, bytes],
            )
            .expect("insert receipt object");
            conn.execute(
                "INSERT INTO invocations (id, work, actor, state, created, updated, receipt)
                 VALUES (?1, 'work-1', 'ada', ?2, ?3, ?3, ?4)",
                rusqlite::params![inv_id, state, ts, digest],
            )
            .expect("insert invocation row");
        }
    }

    fn workspace_rollup_and_summary(dir: &Path) -> (TrackerRollup, TopBarSummary) {
        let mut cache = TelemetryCache::default();
        let ws = cache.load_single(dir, true).expect("load seeded workspace");
        let rollup = compute_rollup_normalized(
            std::slice::from_ref(&ws),
            &TrackerScope::Workspace(ws.dir.clone()),
            TimeWindow::AllTime,
            None,
            None,
            &PricingCatalogCache::default(),
            &EconomicsConfig::default(),
            &AccountPlanStore::default(),
            &[],
            None,
            &store::FabricSafetySyncSnapshot::default(),
        );
        let summary = summary_from_rollup(&rollup);
        (rollup, summary)
    }

    #[test]
    fn local_acp_pacing_429_is_excluded_from_topbar_quota_alert() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let ws_dir = tmp.path().join("acp-pacing-ws");
        let now = now_unix() as i64;
        seed_workspace_with_receipts(
            &ws_dir,
            &[(
                "inv-acp-pacing",
                "provider_failed",
                now,
                serde_json::json!({
                    "audit": {
                        "transport_profile": "acp_stdio_v1",
                        "account_sha256": "acp-pacing-acct"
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
                }),
            )],
        );

        let (rollup, summary) = workspace_rollup_and_summary(&ws_dir);
        assert!(rollup.quota_alerts.is_empty());
        assert!(summary.active_quota_alert.is_none());
        assert!(summary.active_quota_provider.is_none());
        assert!(!summary.active_quota_is_openrouter_free);
        assert!(!summary.has_actionable_quota_alert(false));
    }

    #[test]
    fn genuine_acp_429_does_not_leak_openrouter_free_flag_onto_topbar() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let ws_dir = tmp.path().join("acp-real-429-ws");
        let now = now_unix() as i64;
        seed_workspace_with_receipts(
            &ws_dir,
            &[
                (
                    "inv-or-ok",
                    "accepted",
                    now - 120,
                    serde_json::json!({
                        "audit": {
                            "transport_profile": "openrouter_chat_v1",
                            "account_sha256": "or-acct-prev"
                        },
                        "reported_model": "qwen/qwen3-coder:free",
                        "http_status": 200,
                        "usage": { "prompt_tokens": 100, "completion_tokens": 20 }
                    }),
                ),
                (
                    "inv-acp-cooldown",
                    "provider_failed",
                    now,
                    serde_json::json!({
                        "audit": {
                            "transport_profile": "acp_stdio_v1",
                            "account_sha256": "acp-acct-real"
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
                    }),
                ),
            ],
        );

        let (rollup, summary) = workspace_rollup_and_summary(&ws_dir);
        assert_eq!(rollup.quota_alerts.len(), 1);
        assert!(!rollup.quota_alerts[0].is_openrouter);
        assert!(summary.active_quota_alert.is_some());
        assert!(summary
            .active_quota_provider
            .as_deref()
            .is_some_and(|p| p.contains("ACP · Gemini CLI")));
        assert!(summary.free_reqs_today.is_some());
        assert!(!summary.active_quota_is_openrouter_free);
    }

    #[test]
    fn openrouter_429_and_402_alerts_set_active_quota_is_openrouter_free() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let now = now_unix() as i64;

        let ws_429 = tmp.path().join("or-429-ws");
        seed_workspace_with_receipts(
            &ws_429,
            &[(
                "inv-or-429",
                "provider_failed",
                now,
                serde_json::json!({
                    "audit": {
                        "transport_profile": "openrouter_chat_v1",
                        "account_sha256": "or-acct-429"
                    },
                    "requested_model": "qwen/qwen3-coder:free",
                    "http_status": 429,
                    "http_diagnostic": {
                        "message": "Rate limit exceeded: free-models-per-day."
                    }
                }),
            )],
        );
        let (rollup_429, summary_429) = workspace_rollup_and_summary(&ws_429);
        assert_eq!(rollup_429.quota_alerts.len(), 1);
        assert!(rollup_429.quota_alerts[0].is_openrouter);
        assert!(summary_429.active_quota_alert.is_some());
        assert!(summary_429.active_quota_is_openrouter_free);

        let ws_402 = tmp.path().join("or-402-ws");
        seed_workspace_with_receipts(
            &ws_402,
            &[(
                "inv-or-402",
                "provider_failed",
                now,
                serde_json::json!({
                    "audit": {
                        "transport_profile": "openrouter_chat_v1",
                        "account_sha256": "or-acct-402"
                    },
                    "requested_model": "anthropic/claude-sonnet-4",
                    "http_status": 402,
                    "http_diagnostic": {
                        "message": "Insufficient credits on OpenRouter account."
                    }
                }),
            )],
        );
        let (rollup_402, summary_402) = workspace_rollup_and_summary(&ws_402);
        assert_eq!(rollup_402.quota_alerts.len(), 1);
        assert!(rollup_402.quota_alerts[0].is_openrouter);
        assert!(summary_402.active_quota_alert.is_some());
        assert!(summary_402.active_quota_is_openrouter_free);
    }

    #[test]
    fn local_velocity_cap_does_not_trigger_topbar_alert_while_gemini_cli_exhaustion_does() {
        use ai_personas::fabric::{
            PoolHealthState, PoolSurfaceKind, SurfaceSafetyEnvelope, SurfaceSafetySnapshot,
        };

        let tmp = tempfile::tempdir().expect("create tempdir");
        let ws_dir = tmp.path().join("acp-vel-vs-exhaust-ws");
        let now = now_unix();
        seed_workspace_with_receipts(
            &ws_dir,
            &[(
                "inv-vel-cap",
                "provider_failed",
                now as i64,
                serde_json::json!({
                    "audit": {
                        "transport_profile": "acp_stdio_v1",
                        "account_sha256": "acp-vel-acct"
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
                            { "agent": "antigravity", "reason": "velocity_capped", "retry_after_unix": now + 120 }
                        ]
                    }
                }),
            )],
        );

        let mut cache = TelemetryCache::default();
        let ws = cache
            .load_single(&ws_dir, true)
            .expect("load seeded workspace");
        let mk_snap = |surface: PoolSurfaceKind, health: PoolHealthState| SurfaceSafetySnapshot {
            surface,
            surface_slug: surface.surface_slug().to_owned(),
            envelope: SurfaceSafetyEnvelope::default_for(surface),
            active_inflight: 0,
            used_last_minute: 0,
            used_last_hour: 10,
            used_last_day: 10,
            last_launch_unix_ms: None,
            spacing_wait_ms: 0,
            health,
            headroom: None,
            remaining_units: None,
            total_units: None,
            reset_at_unix: Some(now + 600),
            circuit_breaker: None,
            explicitly_disabled: false,
            next_velocity_slot_unix_ms: None,
            velocity_capped_window: None,
        };

        let pacing_only_sync = store::FabricSafetySyncSnapshot {
            surfaces: vec![mk_snap(
                PoolSurfaceKind::Antigravity,
                PoolHealthState::Cooldown {
                    reset_at_unix: now + 300,
                    reason: "local velocity cap reached".to_owned(),
                },
            )],
            ..Default::default()
        };
        let pacing_rollup = compute_rollup_normalized(
            std::slice::from_ref(&ws),
            &TrackerScope::Workspace(ws.dir.clone()),
            TimeWindow::AllTime,
            None,
            None,
            &PricingCatalogCache::default(),
            &EconomicsConfig::default(),
            &AccountPlanStore::default(),
            &[],
            None,
            &pacing_only_sync,
        );
        let pacing_summary = summary_from_rollup(&pacing_rollup);
        assert!(pacing_rollup.quota_alerts.is_empty());
        assert!(pacing_summary.active_quota_alert.is_none());
        assert_eq!(pacing_summary.fabric_cooldown_count, 0);
        assert!(pacing_summary.fabric_alert_surfaces.is_empty());
        assert!(!pacing_summary.has_actionable_quota_alert(false));

        let gemini_exhaust_sync = store::FabricSafetySyncSnapshot {
            surfaces: vec![
                mk_snap(
                    PoolSurfaceKind::Antigravity,
                    PoolHealthState::Cooldown {
                        reset_at_unix: now + 300,
                        reason: "local pacing backoff".to_owned(),
                    },
                ),
                mk_snap(
                    PoolSurfaceKind::GeminiCli,
                    PoolHealthState::Exhausted {
                        reset_at_unix: now + 3600,
                    },
                ),
            ],
            ..Default::default()
        };
        let exhaust_rollup = compute_rollup_normalized(
            std::slice::from_ref(&ws),
            &TrackerScope::Workspace(ws.dir.clone()),
            TimeWindow::AllTime,
            None,
            None,
            &PricingCatalogCache::default(),
            &EconomicsConfig::default(),
            &AccountPlanStore::default(),
            &[],
            None,
            &gemini_exhaust_sync,
        );
        let exhaust_summary = summary_from_rollup(&exhaust_rollup);
        assert_eq!(exhaust_rollup.quota_alerts.len(), 1);
        assert!(exhaust_summary.active_quota_alert.is_some());
        assert_eq!(
            exhaust_summary.active_quota_provider.as_deref(),
            Some("Gemini CLI")
        );
        assert_eq!(exhaust_summary.fabric_cooldown_count, 1);
        assert_eq!(
            exhaust_summary.fabric_alert_surfaces,
            vec!["Gemini CLI".to_owned()]
        );
        assert!(exhaust_summary.has_actionable_quota_alert(false));
    }

    #[test]
    fn closed_console_rollup_returns_none_with_identical_summary() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let ws_dir = tmp.path().join("closed-console-ws");
        let now = now_unix() as i64;
        seed_workspace_with_receipts(
            &ws_dir,
            &[(
                "inv-ok-1",
                "accepted",
                now,
                serde_json::json!({
                    "audit": {
                        "transport_profile": "openai_responses_v1",
                        "account_sha256": "acct-closed-1"
                    },
                    "reported_model": "gpt-5.4-mini",
                    "http_status": 200,
                    "usage": { "input_tokens": 1200, "cached_input_tokens": 600, "output_tokens": 300 }
                }),
            )],
        );

        let mut cache = TelemetryCache::default();
        let ws = cache
            .load_single(&ws_dir, true)
            .expect("load seeded workspace");
        let catalog = PricingCatalogCache::default();
        let config = EconomicsConfig::default();
        let plan_store = AccountPlanStore::default();
        let fabric_sync = store::FabricSafetySyncSnapshot::default();

        let open_ws = compute_rollup_normalized(
            std::slice::from_ref(&ws),
            &TrackerScope::Workspace(ws.dir.clone()),
            TimeWindow::AllTime,
            None,
            None,
            &catalog,
            &config,
            &plan_store,
            &[],
            None,
            &fabric_sync,
        );
        let expected_ws = summary_from_rollup(&open_ws);
        let (closed_rollup, closed_ws, closed_gl) = compute_closed_console_summary(
            std::slice::from_ref(&ws),
            Some(&ws.dir),
            &catalog,
            &config,
            &plan_store,
            &[],
            None,
            &fabric_sync,
        );
        assert!(closed_rollup.is_none());
        assert!(closed_gl.is_none());
        let closed_ws = closed_ws.expect("workspace summary when closed");
        assert_eq!(closed_ws.has_data, expected_ws.has_data);
        assert_eq!(closed_ws.calls, expected_ws.calls);
        assert_eq!(closed_ws.total_tokens, expected_ws.total_tokens);
        assert_eq!(closed_ws.actual_usd, expected_ws.actual_usd);
        assert_eq!(closed_ws.market_equiv_usd, expected_ws.market_equiv_usd);
        assert_eq!(closed_ws.active_quota_alert, expected_ws.active_quota_alert);
        assert_eq!(
            closed_ws.fabric_cooldown_count,
            expected_ws.fabric_cooldown_count
        );

        let open_gl = compute_rollup_normalized(
            std::slice::from_ref(&ws),
            &TrackerScope::Global,
            TimeWindow::AllTime,
            None,
            None,
            &catalog,
            &config,
            &plan_store,
            &[],
            None,
            &fabric_sync,
        );
        let expected_gl = summary_from_rollup(&open_gl);
        let (closed_gl_rollup, closed_gl_ws, closed_gl_sum) = compute_closed_console_summary(
            std::slice::from_ref(&ws),
            None,
            &catalog,
            &config,
            &plan_store,
            &[],
            None,
            &fabric_sync,
        );
        assert!(closed_gl_rollup.is_none());
        assert!(closed_gl_ws.is_none());
        let closed_gl_sum = closed_gl_sum.expect("global summary when closed");
        assert_eq!(closed_gl_sum.calls, expected_gl.calls);
        assert_eq!(closed_gl_sum.total_tokens, expected_gl.total_tokens);
        assert_eq!(closed_gl_sum.actual_usd, expected_gl.actual_usd);
    }

    #[test]
    fn closed_console_summary_matches_full_rollup_across_billing_modes_and_alerts() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let ws_dir = tmp.path().join("closed-parity-multi");
        let now = now_unix() as i64;
        seed_workspace_with_receipts(
            &ws_dir,
            &[
                (
                    "inv-paid-ok",
                    "accepted",
                    now - 120,
                    serde_json::json!({
                        "audit": {
                            "transport_profile": "openai_responses_v1",
                            "account_sha256": "acct-paid-1"
                        },
                        "reported_model": "gpt-5.4-mini",
                        "http_status": 200,
                        "usage": { "input_tokens": 1000, "cached_input_tokens": 400, "output_tokens": 250 }
                    }),
                ),
                (
                    "inv-paid-missing-usage",
                    "accepted",
                    now - 90,
                    serde_json::json!({
                        "audit": {
                            "transport_profile": "openai_responses_v1",
                            "account_sha256": "acct-paid-1"
                        },
                        "reported_model": "gpt-5.4-mini",
                        "http_status": 200
                    }),
                ),
                (
                    "inv-paid-failed",
                    "provider_failed",
                    now - 60,
                    serde_json::json!({
                        "audit": {
                            "transport_profile": "openai_responses_v1",
                            "account_sha256": "acct-paid-1"
                        },
                        "reported_model": "gpt-5.4-mini",
                        "http_status": 429,
                        "error_message": "Rate limit exceeded"
                    }),
                ),
                (
                    "inv-local-ok",
                    "accepted",
                    now - 50,
                    serde_json::json!({
                        "audit": {
                            "transport_profile": "local_llm_chat_v1",
                            "account_sha256": "acct-local-1"
                        },
                        "reported_model": "qwen3-32b",
                        "http_status": 200,
                        "elapsed_ms": 2000,
                        "usage": { "input_tokens": 800, "output_tokens": 200 }
                    }),
                ),
                (
                    "inv-colab-ok",
                    "accepted",
                    now - 30,
                    serde_json::json!({
                        "audit": {
                            "transport_profile": "colab_cli_chat_v1",
                            "account_sha256": "acct-colab-1",
                            "colab_runtime": {
                                "accelerator": "A100",
                                "variant": "GPU",
                                "high_mem": true,
                                "engine": "vllm",
                                "endpoint_id": "ep-colab-1",
                                "cu_rate_per_hour": 13.08,
                                "cu_rate_is_live": true,
                                "cu_balance_snapshot": 8.5
                            }
                        },
                        "reported_model": "qwen3-32b",
                        "http_status": 200,
                        "elapsed_ms": 180_000,
                        "usage": { "input_tokens": 1500, "output_tokens": 500 }
                    }),
                ),
            ],
        );

        let mut cache = TelemetryCache::default();
        let ws = cache
            .load_single(&ws_dir, true)
            .expect("load multi-mode workspace");
        let catalog = PricingCatalogCache::default();
        let config = EconomicsConfig::default();
        let plan_store = AccountPlanStore::default();
        let colab_live = ColabLiveSnapshot {
            connected: true,
            cli_available: true,
            auth_mode: "oauth2".to_owned(),
            cli_version: Some("1.0".to_owned()),
            email: Some("studio@example.com".to_owned()),
            status_summary: "Connected".to_owned(),
            account_hashes: vec!["acct-colab-1".to_owned()],
            balance_compute_units: Some(8.5),
            consumption_rate_hourly: Some(13.08),
            active_assignments: Some(1),
            retrieved_unix: now_unix(),
        };
        let fabric_sync = store::FabricSafetySyncSnapshot::default();

        let assert_summary_eq = |a: &TopBarSummary, b: &TopBarSummary| {
            assert_eq!(a.has_data, b.has_data);
            assert_eq!(a.calls, b.calls);
            assert_eq!(a.total_tokens, b.total_tokens);
            assert_eq!(a.open_weight_tokens, b.open_weight_tokens);
            assert_eq!(a.unreported_token_calls, b.unreported_token_calls);
            assert_eq!(a.unreported_cost_calls, b.unreported_cost_calls);
            assert_eq!(a.uncertain_calls, b.uncertain_calls);
            assert_eq!(a.measured_cost_calls, b.measured_cost_calls);
            assert!((a.actual_usd - b.actual_usd).abs() < 1e-9);
            assert!((a.market_equiv_usd - b.market_equiv_usd).abs() < 1e-9);
            assert_eq!(a.active_quota_alert, b.active_quota_alert);
            assert_eq!(a.active_quota_provider, b.active_quota_provider);
            assert_eq!(a.quota_alert_is_paid_api, b.quota_alert_is_paid_api);
            assert_eq!(a.colab_low_cu_alert, b.colab_low_cu_alert);
            assert!((a.colab_estimated_cu_burned - b.colab_estimated_cu_burned).abs() < 1e-9);
            assert_eq!(a.colab_live_balance_cu, b.colab_live_balance_cu);
            assert_eq!(a.free_reqs_today, b.free_reqs_today);
            assert_eq!(a.fabric_breaker_count, b.fabric_breaker_count);
            assert_eq!(a.fabric_cooldown_count, b.fabric_cooldown_count);
            assert_eq!(a.fabric_alert_surfaces, b.fabric_alert_surfaces);
        };

        let open_ws = compute_rollup_normalized(
            std::slice::from_ref(&ws),
            &TrackerScope::Workspace(ws.dir.clone()),
            TimeWindow::AllTime,
            None,
            None,
            &catalog,
            &config,
            &plan_store,
            &[],
            Some(&colab_live),
            &fabric_sync,
        );
        let expected_ws = summary_from_rollup(&open_ws);
        let (closed_rollup, closed_ws, closed_gl) = compute_closed_console_summary(
            std::slice::from_ref(&ws),
            Some(&ws.dir),
            &catalog,
            &config,
            &plan_store,
            &[],
            Some(&colab_live),
            &fabric_sync,
        );
        assert!(closed_rollup.is_none());
        assert!(closed_gl.is_none());
        let closed_ws = closed_ws.expect("workspace summary");
        assert_eq!(closed_ws.unreported_token_calls, 1);
        assert_eq!(closed_ws.unreported_cost_calls, 1);
        assert!(closed_ws.open_weight_tokens >= 3000);
        assert!(closed_ws.colab_low_cu_alert);
        assert!(closed_ws.colab_estimated_cu_burned > 0.5);
        assert_summary_eq(&closed_ws, &expected_ws);

        let open_gl = compute_rollup_normalized(
            std::slice::from_ref(&ws),
            &TrackerScope::Global,
            TimeWindow::AllTime,
            None,
            None,
            &catalog,
            &config,
            &plan_store,
            &[],
            Some(&colab_live),
            &fabric_sync,
        );
        let expected_gl = summary_from_rollup(&open_gl);
        let (closed_gl_rollup, closed_gl_ws, closed_gl_sum) = compute_closed_console_summary(
            std::slice::from_ref(&ws),
            None,
            &catalog,
            &config,
            &plan_store,
            &[],
            Some(&colab_live),
            &fabric_sync,
        );
        assert!(closed_gl_rollup.is_none());
        assert!(closed_gl_ws.is_none());
        assert_summary_eq(&closed_gl_sum.expect("global summary"), &expected_gl);
    }
}
